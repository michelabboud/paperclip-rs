//! Signing in to an app on its own page, and coming back from there (P129, plan
//! `docs/plans/parity/p129-app-sign-in.md`; TS `tool-access/oauth`).
//!
//! What a sign-in is for is settled when it begins, and sealed: where the code is
//! given for the tokens, by which client, and for which server. So nobody who
//! changes the connection meanwhile, or later, gets the sign-in of somebody else.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use paperclip_db::app_sign_in::{AppSignIn, SignInSettings};
use paperclip_db::{
    CompleteGithubSigninSecret, NewToolOauthState, Store, StoreError, ToolConnectionRow,
    ToolOauthStateRow, fmt_time,
};
use paperclip_domain::now;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use time::Duration;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use super::oauth_servers::{
    Client, Endpoints, Refusal, Sought, Tokens, auth_of, coded, granted, is_same_issuer,
    known_error, register, resource_of, told_of, words,
};
use super::secrets::{SecretProvider, global_provider};
use super::tool_servers::{check_way, is_led_by_right};
use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::config::DeploymentMode;
use crate::error::ApiError;
use crate::routes_cimd::{CALLBACK_PATH, CLIENT_METADATA_PATH, resolve_base};
use crate::routes_github_oauth::resolve_session;
use crate::routes_tool_cloud_connector::{
    google_effective_scopes, google_submitted_scopes_in, is_google_workspace_scope_grant,
    oauth_recovery_path, permissions_path,
};
use crate::routes_tool_composio::refs_array;
use crate::routes_tool_connections::board_user_id;
use crate::routes_tool_gallery::{
    AGENT_GRANT_REASON, ORG_GRANT_REASON, board_membership, find_gallery_app, is_manager_quiet,
    oauth_callback_url, pkce_challenge, probe_www_authenticate, random_token,
    require_active_non_viewer, resolve_method,
};
use crate::routes_tool_onboarding::{
    ResolvedField, assert_setup_enabled, finish_as_recommended, note_healthy, refresh_catalog_for,
    sync_connection_bindings, write_reconnect_credential,
};
use crate::ssrf;

const CLIENT_SECRET: &str = "oauth.client_secret";
/// How long somebody has for signing in.
const LASTS: Duration = Duration::minutes(10);
/// How long is looked for where somebody signs in.
const LOOKS: std::time::Duration = std::time::Duration::from_secs(60);
/// So many can be begun at once.
const MOST_OPEN: i64 = 10;
/// The mark of these sign-ins on a grant.
const STRATEGY: &str = "direct_oauth";
/// Of an account that nobody knows yet.
const NEW_ACCOUNT: &str = r#"{"externalId":"new"}"#;

/// What was settled when a sign-in began. It is saved encrypted.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Pinned {
    verifier: String,
    provider: String,
    token_url: String,
    /// How the client says who it is.
    auth: String,
    issuer: Option<String>,
    names_itself: bool,
    resource: Option<String>,
    /// Where the connection led.
    address: Option<String>,
    scopes: Vec<String>,
}

/// Whose sign-in it is to be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Whose {
    Person,
    Agent(String),
    Everybody,
}

/// Somebody who wants to sign in on a connection.
pub(crate) struct Beginning<'a> {
    pub state: &'a AppState,
    pub headers: &'a HeaderMap,
    pub connection: &'a ToolConnectionRow,
    pub person: &'a str,
    /// They manage the connections of the company.
    pub manages: bool,
    pub whose: Whose,
    /// Fewer than the app would ask for.
    pub scopes: Option<Vec<String>>,
    pub return_to: Option<String>,
}

pub(crate) struct Begun {
    /// Where the browser goes.
    pub url: String,
    pub ends: String,
    pub issuer: Option<String>,
    pub resource: Option<String>,
    pub provider: String,
    /// How the client came to be.
    pub source: &'static str,
}

/// The client that somebody signs in with.
struct Found {
    id: String,
    secret: Option<String>,
    auth: String,
    source: &'static str,
    /// Its secret where it is new, and when that ends.
    is_new: Option<Option<i64>>,
}

fn unprocessable(code: &str, why: &str) -> ApiError {
    coded(StatusCode::UNPROCESSABLE_ENTITY, code, why)
}

fn object(text: &str) -> Value {
    serde_json::from_str(text).unwrap_or(Value::Null)
}

fn slug_of(config: &Value) -> Option<&str> {
    config["sourceTemplateKey"]
        .as_str()
        .filter(|slug| !slug.is_empty())
}

/// What a sign-in is called in logs and settings.
fn provider_of(config: &Value) -> String {
    if let Some(slug) = slug_of(config) {
        return slug.to_owned();
    }
    let url = config["url"].as_str().and_then(|url| Url::parse(url).ok());
    let host = url.as_ref().and_then(Url::host_str).unwrap_or("app");
    let host = host.split(|sign: char| !sign.is_ascii_alphanumeric());
    let parts: Vec<_> = host.filter(|part| !part.is_empty()).collect();
    parts.join("_").to_ascii_lowercase()
}

/// A client that was set up for this whole server. It is used only for the app that
/// it is named after, and only where that app gives tokens.
fn set_up_here(provider: &str, token_url: &str) -> Option<(String, Option<String>)> {
    let app = find_gallery_app(provider)?;
    let methods = app["methods"].as_array()?.iter();
    let mut theirs = methods.filter(|method| {
        method["auth"] == "oauth"
            && words(&method["ownershipModes"])
                .iter()
                .any(|one| one == "customer")
    });
    let target = Url::parse(token_url).ok()?;
    let leads_there = theirs.any(|method| {
        let known = |name: &str| {
            let url = method["defaults"][name].as_str();
            url.and_then(|url| Url::parse(url).ok())
        };
        match known("tokenEndpoint") {
            Some(token) => token == target,
            None => ["serverUrl", "discoveryUrl", "metadataUrl"]
                .into_iter()
                .filter_map(known)
                .any(|url| url.origin() == target.origin()),
        }
    });
    if target.scheme() != "https" || !leads_there {
        return None;
    }
    let name: Vec<_> = provider
        .split(|sign: char| !sign.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    let name = name.join("_").to_ascii_uppercase();
    let read = |what: &str| {
        let own = std::env::var(format!("PAPERCLIP_TOOL_OAUTH_{name}_{what}"));
        let read = own.or_else(|_| std::env::var(format!("PAPERCLIP_TOOL_OAUTH_{what}")));
        read.ok().filter(|value| !value.trim().is_empty())
    };
    Some((read("CLIENT_ID")?, read("CLIENT_SECRET")))
}

/// The secret of the client that is named on a connection.
async fn client_secret(
    store: &Store,
    vault: &dyn SecretProvider,
    company: Uuid,
    refs: &str,
) -> Result<Option<String>, StoreError> {
    let refs = refs_array(refs);
    let named = refs.iter().find(|one| one["configPath"] == CLIENT_SECRET);
    let id = named.and_then(|one| one["secretId"].as_str()?.parse().ok());
    let Some(id) = id else {
        return Ok(None);
    };
    let secret = store.get_secret(id).await?.filter(|secret| {
        secret.company_id == company
            && secret.scope == "company"
            && secret.status == "active"
            && secret.deleted_at.is_none()
    });
    let plain = secret.and_then(|one| vault.decrypt(&company.to_string(), &one.ciphertext).ok());
    Ok(plain.filter(|plain| !plain.trim().is_empty()))
}

/// Where the browser comes back to.
fn back_to(state: &AppState, headers: &HeaderMap) -> Result<String, ApiError> {
    let found = if state.config.deployment_mode == DeploymentMode::LocalTrusted {
        oauth_callback_url(headers)
    } else {
        // With another name for this computer, whoever is signed in would not be there.
        let host = headers.get(header::HOST);
        let host = host.and_then(|host| host.to_str().ok());
        let base = resolve_base(host, &|name| std::env::var(name).ok());
        base.map(|base| format!("{base}{CALLBACK_PATH}"))
    };
    found.ok_or_else(|| {
        unprocessable(
            "oauth_redirect_origin_unsupported",
            "This Paperclip needs a browser-reachable HTTPS address (or loopback HTTP) before \
             browser sign-in can start.",
        )
    })
}

/// The address that tells a server who we are, if the server can reach it.
async fn document_of_ours(back_to: &str) -> Option<String> {
    let mut url = Url::parse(back_to).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    ssrf::resolved(url.clone(), false).await.ok()?;
    url.set_path(CLIENT_METADATA_PATH);
    Some(String::from(url))
}

/// Which session somebody is in. Where nobody signs in, it is they themself.
async fn session_of(
    state: &AppState,
    headers: &HeaderMap,
    person: &str,
) -> Result<String, ApiError> {
    let session = resolve_session(state, headers).await?;
    Ok(session.map_or_else(|| person.to_owned(), |(id, ..)| id.to_string()))
}

/// One at a time registers a client for a connection.
async fn turn(connection: Uuid) -> tokio::sync::OwnedMutexGuard<()> {
    type Turns = HashMap<Uuid, Arc<tokio::sync::Mutex<()>>>;
    static TURNS: LazyLock<Mutex<Turns>> = LazyLock::new(Mutex::default);
    let turn = {
        let mut all = TURNS.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|_, turn| Arc::strong_count(turn) > 1);
        Arc::clone(all.entry(connection).or_default())
    };
    turn.lock_owned().await
}

impl Beginning<'_> {
    /// Has somebody sign in. Nothing is asked of the app before it is clear that they
    /// may, and that the connection leads there.
    pub(crate) async fn begin(&self) -> Result<Begun, ApiError> {
        let (state, connection) = (self.state, self.connection);
        let company = connection.company_id;
        self.check_it_is_in_use().await?;
        let theirs = match (&self.whose, connection.credential_policy.as_str()) {
            (Whose::Person, "per_user" | "per_user_with_fallback") => Some(self.person),
            (Whose::Agent(_), "per_agent")
            | (Whose::Everybody, "shared" | "per_user_with_fallback")
                if self.manages =>
            {
                None
            }
            (Whose::Agent(_), "per_agent") => return Err(ApiError::forbidden(AGENT_GRANT_REASON)),
            (Whose::Everybody, "shared" | "per_user_with_fallback") => {
                return Err(ApiError::forbidden(ORG_GRANT_REASON));
            }
            _ => {
                return Err(ApiError::validation(
                    "This connection is for the sign-in of somebody else",
                ));
            }
        };
        if theirs.is_some() {
            let checked = check_way(state, connection, NEW_ACCOUNT, theirs).await;
            checked.map_err(ApiError::from)?;
        }
        let config = object(&connection.config);
        let app = slug_of(&config).and_then(find_gallery_app);
        let method = app
            .as_ref()
            .and_then(|app| resolve_method(app, config["connectionMethodKey"].as_str()));
        if config["oauth"]["grantType"] == "client_credentials" {
            return Err(ApiError::validation(
                "This app uses shared machine credentials and does not need browser sign in",
            ));
        }
        if method.is_some_and(|method| method["oauthStrategy"].is_string()) {
            return Err(unprocessable(
                "oauth_client_registration_unavailable",
                "Signing in to this app through Paperclip Cloud is not available here.",
            ));
        }
        let back_to = back_to(state, self.headers)?;

        // Only who manages connections, or whose sign-in it is, says by hand where to
        // sign in. Nobody else would notice.
        let by_right = is_led_by_right(state, connection, theirs).await;
        let by_right = by_right.map_err(ApiError::from)?;
        let set = &config["oauth"];
        let has_own_client =
            set["clientRegistrationSource"] == "manual" && set["clientId"].is_string();
        let address = config["url"].as_str();
        let may_be_private = ssrf::allow_private_for(&state.config);
        let challenge = self.challenge(method, address).await;
        let sought = Sought {
            address,
            method,
            by_hand: by_right.then_some(set),
            challenge: challenge.as_deref(),
            has_own_client,
            may_be_private,
        };
        let found = tokio::time::timeout(LOOKS, sought.find()).await;
        let at = found.map_err(|_| {
            coded(
                StatusCode::BAD_GATEWAY,
                "oauth_metadata_failed",
                "The server took too long to say where to sign in",
            )
        })??;
        let provider = provider_of(&config);
        let client = self.client(&at, method, &provider, &back_to).await?;
        if method.is_some_and(|method| method["oauthClientSecretRequired"] == true)
            && client.secret.is_none()
        {
            return Err(ApiError::validation(
                "This app requires an OAuth client secret. Add it in the app setup before signing in.",
            ));
        }
        let scopes = self.scopes_of(&at, method)?;
        self.remember(&at, &client, &provider, &back_to, &scopes, address)
            .await?;

        let verifier = random_token(48)?;
        let key = random_token(32)?;
        let mut url = Url::parse(&at.authorization)
            .map_err(|_| ApiError::internal("the address of a sign-in is none"))?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("response_type", "code")
                .append_pair("client_id", &client.id)
                .append_pair("redirect_uri", &back_to)
                .append_pair("state", &key)
                .append_pair("code_challenge", &pkce_challenge(&verifier))
                .append_pair("code_challenge_method", "S256");
            if let Some(resource) = &at.resource {
                query.append_pair("resource", resource);
            }
            if !scopes.is_empty() {
                query.append_pair("scope", &scopes.join(" "));
            }
            if slug_of(&config) == Some("google-workspace") {
                query.append_pair("enable_granular_consent", "true");
            }
            let more = method.map_or(
                &Value::Null,
                |method| &method["defaults"]["oauthAuthorizationParams"],
            );
            if let Some(access) = more["access_type"].as_str() {
                query.append_pair("access_type", access);
            }
            let lasts = scopes.iter().any(|scope| scope == "offline_access");
            let consent = (method.is_none() && lasts).then_some("consent");
            if let Some(prompt) = more["prompt"].as_str().or(consent) {
                query.append_pair("prompt", prompt);
            }
        }
        let pinned = Pinned {
            verifier,
            provider: provider.clone(),
            token_url: at.token.clone(),
            auth: client.auth.clone(),
            issuer: at.issuer.clone(),
            names_itself: at.names_itself,
            resource: at.resource.clone(),
            address: address.map(str::to_owned),
            scopes: scopes.clone(),
        };
        let ends = self
            .note(company, &key, &pinned, &client.id, &back_to)
            .await?;
        Ok(Begun {
            url: String::from(url),
            ends,
            issuer: at.issuer,
            resource: at.resource,
            provider,
            source: client.source,
        })
    }

    async fn check_it_is_in_use(&self) -> Result<(), ApiError> {
        let (state, connection) = (self.state, self.connection);
        let application = state
            .store
            .get_tool_application(connection.company_id, connection.application_id)
            .await?;
        let is_archived = application.is_some_and(|app| app.archived_at.is_some());
        if is_archived || connection.status == "archived" {
            return Err(ApiError::conflict(
                "Archived app connections cannot start sign in",
            ));
        }
        let is_off = !connection.enabled || connection.status == "disabled";
        if connection.status != "draft" && is_off {
            return Err(ApiError::conflict(
                "This connection is not available for sign-in",
            ));
        }
        assert_setup_enabled(state, connection).await
    }

    /// What the server says to somebody who is not signed in, where this is needed.
    async fn challenge(&self, method: Option<&Value>, address: Option<&str>) -> Option<String> {
        let is_known = method.is_some_and(|method| {
            let modes = words(&method["ownershipModes"]);
            method["defaults"]["discoveryUrl"].is_string()
                || method["transport"] != "mcp_remote"
                || !modes.iter().any(|mode| mode == "dcr")
        });
        let address = address.filter(|_| !is_known)?;
        let may_be_private = ssrf::allow_private_for(&self.state.config);
        let endpoint = ssrf::guard_remote_endpoint(address, may_be_private).await;
        probe_www_authenticate(&endpoint.ok()?).await
    }

    /// The client to sign in with: one that is set up for this whole server, the one
    /// this connection has, one that the server reads at our address, or a new one.
    async fn client(
        &self,
        at: &Endpoints,
        method: Option<&Value>,
        provider: &str,
        back_to: &str,
    ) -> Result<Found, ApiError> {
        let (state, company) = (self.state, self.connection.company_id);
        if let Some((id, secret)) = set_up_here(provider, &at.token) {
            let auth = auth_of(&Value::Null, &at.auth_methods, secret.is_some());
            return Ok(Found {
                id,
                secret,
                auth,
                source: "preconfigured",
                is_new: None,
            });
        }
        let must_register = method.is_some_and(|one| one["oauthClientRegistration"] == "dcr");
        let ours = match at.reads_client_documents && !must_register {
            true => document_of_ours(back_to).await,
            false => None,
        };
        let _turn = turn(self.connection.id).await;
        // Somebody else may just have registered one.
        let latest = state
            .store
            .get_tool_connection_in_company(company, self.connection.id)
            .await?
            .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
        let set = object(&latest.config)["oauth"].take();
        let source = match set["clientRegistrationSource"].as_str() {
            Some("cimd") => "cimd",
            Some("dcr") => "dcr",
            Some("preconfigured") => "preconfigured",
            _ => "manual",
        };
        let id = set["clientId"].as_str().map(str::trim);
        let id = id.filter(|id| !id.is_empty() && source != "preconfigured");
        if let Some(id) = id {
            if is_bound(&set, source, id, at, back_to, ours.as_deref()) {
                let vault = vault(state)?;
                let refs = &latest.credential_secret_refs;
                let secret = client_secret(&state.store, &*vault, company, refs).await?;
                let noted = &set["clientTokenEndpointAuthMethod"];
                let auth = auth_of(noted, &at.auth_methods, secret.is_some());
                return Ok(Found {
                    id: id.to_owned(),
                    secret,
                    auth,
                    source,
                    is_new: None,
                });
            }
            if source == "manual" {
                return Err(unprocessable(
                    "oauth_manual_client_rebinding_required",
                    "This connection's sign-in details no longer match the server it points at. \
                     Re-enter the client ID and secret to continue.",
                ));
            }
        }
        if let Some(id) = ours {
            return Ok(Found {
                id,
                secret: None,
                auth: "none".to_owned(),
                source: "cimd",
                is_new: Some(None),
            });
        }
        if at.registration.is_none() {
            return Err(match must_register {
                true => unprocessable(
                    "oauth_dcr_not_supported",
                    "This provider requires dynamic client registration, but its authorization \
                     server did not advertise a registration endpoint.",
                ),
                false => unprocessable(
                    "oauth_manual_client_required",
                    "This server needs sign-in details you create yourself. Register Paperclip \
                     with the provider, then add the client ID and secret it gives you.",
                ),
            });
        }
        let may_be_private = ssrf::allow_private_for(&state.config);
        let new = register(at, back_to, may_be_private).await?;
        let found = Found {
            id: new.id,
            secret: new.secret,
            auth: new.auth.to_owned(),
            source: "dcr",
            is_new: Some(new.secret_ends),
        };
        // Before the next one looks.
        self.keep_client(&found, at, back_to, latest_address(&latest).as_deref())
            .await?;
        Ok(found)
    }

    /// Saves a client that was just registered.
    async fn keep_client(
        &self,
        client: &Found,
        at: &Endpoints,
        back_to: &str,
        address: Option<&str>,
    ) -> Result<(), ApiError> {
        let (state, connection) = (self.state, self.connection);
        let field = ResolvedField {
            label: "OAuth client secret".to_owned(),
            config_path: CLIENT_SECRET.to_owned(),
            required: false,
            placement: None,
            key: None,
            prefix: None,
        };
        let secret = match &client.secret {
            Some(secret) => {
                let id = write_reconnect_credential(
                    state,
                    connection.company_id,
                    &connection.name,
                    &field,
                    secret,
                    None,
                    None,
                    self.person,
                );
                Some(json!({
                    "secretId": id.await?, "versionSelector": "latest",
                    "configPath": CLIENT_SECRET, "required": false, "label": field.label,
                }))
            }
            None => None,
        };
        let oauth = about_client(client, at, back_to, connection.company_id);
        let settings = SignInSettings {
            address,
            oauth: &oauth,
            client_secret: Some(secret.as_ref()),
        };
        self.keep(settings).await
    }

    async fn keep(&self, settings: SignInSettings<'_>) -> Result<(), ApiError> {
        let (state, connection) = (self.state, self.connection);
        let (company, id) = (connection.company_id, connection.id);
        let kept = state.store.keep_sign_in_settings(company, id, settings);
        if !kept.await? {
            return Err(changed());
        }
        let latest = state.store.get_tool_connection_in_company(company, id);
        let latest = latest.await?.ok_or_else(changed)?;
        sync_connection_bindings(state, &latest, &[]).await
    }

    fn scopes_of(&self, at: &Endpoints, method: Option<&Value>) -> Result<Vec<String>, ApiError> {
        let Some(method) = method else {
            let mut scopes = self.scopes.clone().unwrap_or_else(|| at.scopes.clone());
            let renews = at.grant_types.is_empty()
                || at.grant_types.iter().any(|one| one == "refresh_token");
            if at.has_offline_access && renews && !scopes.iter().any(|one| one == "offline_access")
            {
                scopes.push("offline_access".to_owned());
            }
            return Ok(scopes);
        };
        let known = words(&method["defaults"]["scopesHint"]);
        let Some(asked) = &self.scopes else {
            return Ok(known);
        };
        if asked.iter().any(|scope| !known.contains(scope)) {
            return Err(coded(
                StatusCode::BAD_REQUEST,
                "oauth_scope_widening_rejected",
                "Requested OAuth scopes are not allowed for this app",
            ));
        }
        Ok(asked.clone())
    }

    /// Notes on the connection how somebody signs in there.
    async fn remember(
        &self,
        at: &Endpoints,
        client: &Found,
        provider: &str,
        back_to: &str,
        scopes: &[String],
        address: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut oauth = about_client(client, at, back_to, self.connection.company_id);
        let config = object(&self.connection.config);
        let set = &config["oauth"];
        let is_by_hand = set["endpointsFound"] != true
            && set["authorizationUrl"] == at.authorization
            && set["tokenUrl"] == at.token;
        let more = json!({
            "provider": provider,
            "authorizationUrl": at.authorization,
            "tokenUrl": at.token,
            "registrationUrl": at.registration,
            "metadataUrl": at.metadata,
            "endpointsFound": !is_by_hand,
            "scopes": scopes,
            "offlineAccessSupported": at.has_offline_access,
            "grantTypesSupported": at.grant_types,
            "codeChallengeMethodsSupported": at.challenge_methods,
            "tokenEndpointAuthMethodsSupported": at.auth_methods,
            "clientIdMetadataDocumentSupported": at.reads_client_documents,
            "issParameterSupported": at.names_itself,
            "grantType": "authorization_code",
            "issuer": at.issuer,
            "resource": at.resource,
        });
        if let Value::Object(more) = more {
            oauth.extend(more);
        }
        // One without a secret must not be sent that of another.
        let settings = SignInSettings {
            address,
            oauth: &oauth,
            client_secret: (client.source == "cimd").then_some(None),
        };
        self.keep(settings).await
    }

    /// Notes that somebody is on their way. Returns until when they have to be back.
    async fn note(
        &self,
        company: Uuid,
        key: &str,
        pinned: &Pinned,
        client: &str,
        back_to: &str,
    ) -> Result<String, ApiError> {
        let (state, store) = (self.state, &self.state.store);
        let began = now();
        let stamp = fmt_time(began);
        store
            .delete_expired_tool_oauth_states(company, self.person, &stamp)
            .await?;
        let open = store.count_open_tool_oauth_states(company, self.person, &stamp);
        if open.await? >= MOST_OPEN {
            return Err(ApiError::too_many_requests(
                "Too many sign-in attempts are already open. Finish or abandon one first.",
            ));
        }
        let pinned = serde_json::to_string(pinned);
        let pinned = pinned.map_err(|err| ApiError::internal(err.to_string()))?;
        let sealed = vault(state)?.encrypt(&company.to_string(), &pinned);
        let ends = (began + LASTS).format(&Rfc3339).unwrap_or_default();
        let new = NewToolOauthState {
            state_hash: sha256_hex(key),
            company_id: company,
            connection_id: self.connection.id,
            code_verifier_enc: sealed.map_err(|err| ApiError::internal(err.to_string()))?,
            client_id: client.to_owned(),
            redirect_uri: back_to.to_owned(),
            credential_policy: self.connection.credential_policy.clone(),
            created_by_user_id: self.person.to_owned(),
            session_id: session_of(state, self.headers, self.person).await?,
            subject_user_id: (self.whose == Whose::Person).then(|| self.person.to_owned()),
            subject_agent_id: match &self.whose {
                Whose::Agent(agent) => Some(agent.clone()),
                _ => None,
            },
            return_to: self.return_to.clone(),
            issue_id: None,
            interaction_id: None,
            requested_scopes: None,
            expires_at: ends.clone(),
            created_at: stamp,
        };
        store.insert_tool_oauth_state(&new).await?;
        Ok(ends)
    }
}

fn latest_address(connection: &ToolConnectionRow) -> Option<String> {
    object(&connection.config)["url"]
        .as_str()
        .map(str::to_owned)
}

fn vault(state: &AppState) -> Result<Arc<dyn SecretProvider>, ApiError> {
    global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))
}

fn changed() -> ApiError {
    ApiError::conflict("Connection sign-in settings changed. Reload before continuing")
}

/// Whether a client is good for this server and this way back. It was given for
/// these only.
fn is_bound(
    set: &Value,
    source: &str,
    id: &str,
    at: &Endpoints,
    back_to: &str,
    ours: Option<&str>,
) -> bool {
    let issuer = set["clientIssuer"].as_str().zip(at.issuer.as_deref());
    let is_same_server = issuer.is_none_or(|(one, other)| is_same_issuer(one, other));
    let way = set["clientRedirectUri"].as_str();
    let is_same_way = way == Some(back_to) || (source == "manual" && way.is_none());
    let resource = set["clientResource"].as_str().zip(at.resource.as_deref());
    let is_same_app = resource.is_none_or(|(one, other)| one == other);
    let is_right_kind = match source {
        // It has no secret, and is ours wherever it is used.
        "cimd" => return ours == Some(id) && is_same_server && is_same_way,
        "dcr" => {
            let ends = set["clientSecretExpiresAt"].as_i64();
            ends.is_none_or(|ends| ends > now().unix_timestamp() + LASTS.whole_seconds())
        }
        _ => true,
    };
    is_same_server && is_same_way && is_same_app && is_right_kind
}

fn about_client(
    client: &Found,
    at: &Endpoints,
    back_to: &str,
    company: Uuid,
) -> Map<String, Value> {
    let about = json!({
        "clientId": client.id,
        "clientRegistrationSource": client.source,
        "clientTokenEndpointAuthMethod": client.auth,
        "clientRedirectUri": back_to,
        "clientIssuer": at.issuer,
        "clientResource": at.resource,
        "clientCompanyId": company.to_string(),
    });
    let mut about = match about {
        Value::Object(about) => about,
        _ => Map::new(),
    };
    if let Some(ends) = client.is_new {
        about.insert("clientSecretExpiresAt".to_owned(), json!(ends));
    }
    about
}

// ---------------------------------------------------------------------------
// Coming back
// ---------------------------------------------------------------------------

/// What was settled for this sign-in, unless it is one of GitHub.
pub(crate) fn pinned_of(state: &AppState, attempt: &ToolOauthStateRow) -> Option<Pinned> {
    let vault = vault(state).ok()?;
    let sealed = &attempt.code_verifier_enc;
    let plain = vault
        .decrypt(&attempt.company_id.to_string(), sealed)
        .ok()?;
    serde_json::from_str(&plain).ok()
}

/// Somebody who came back from signing in.
pub(crate) struct Returning<'a> {
    pub state: &'a AppState,
    pub headers: &'a HeaderMap,
    pub actor: &'a Actor,
    pub attempt: &'a ToolOauthStateRow,
    pub pinned: &'a Pinned,
    pub said: &'a HashMap<String, String>,
}

impl Returning<'_> {
    /// Finishes the sign-in, and shows how it went.
    pub(crate) async fn finish(&self) -> Response {
        let (state, attempt) = (self.state, self.attempt);
        let company = attempt.company_id;
        let unknown = |code: &str| {
            let id = attempt.connection_id;
            led_to(&format!("/apps/{id}/permissions?oauth=failed&code={code}"))
        };
        // Whoever did not begin it learns nothing, and does not end it.
        match self.is_whoever_began().await {
            Ok(true) => {}
            Ok(false) => return unknown("oauth_session_mismatch"),
            Err(_) => return unknown("oauth_callback_failed"),
        }
        let prefix = state.store.get_company(company).await;
        let connection = (state.store)
            .get_tool_connection_in_company(company, attempt.connection_id)
            .await;
        let (Ok(prefix), Ok(Some(connection))) = (prefix, connection) else {
            return unknown("oauth_callback_failed");
        };
        let prefix = prefix.issue_prefix;
        let why = match self.complete(&connection).await {
            Ok(()) => {
                let page = permissions_path(&prefix, connection.id);
                return led_to(&format!("{page}?success=1"));
            }
            Err(why) => why,
        };
        let code = match &why {
            ApiError::Detailed { code, .. } => code.clone(),
            other => format!("oauth_callback_http_{}", other.status().as_u16()),
        };
        let told = json!({
            "code": code, "status": why.status().as_u16(), "message": why.told(),
        });
        tracing::warn!(connection = %connection.id, code, "a sign-in to an app was not finished");
        let person = &attempt.created_by_user_id;
        let subject = connection.id.to_string();
        let logged = state.store.log_activity(
            company,
            "user",
            person,
            "tool_app.oauth_failed",
            "tool_connection",
            &subject,
            None,
            None,
            &told,
        );
        if let Err(err) = logged.await {
            tracing::error!(?err, "a failed sign-in was not noted");
        }
        let outcome = match code.as_str() {
            "oauth_authorization_denied" => "denied",
            _ => "failed",
        };
        // As it is now: the sign-in can be saved, and only the tools be missing.
        let latest = (state.store)
            .get_tool_connection_in_company(company, connection.id)
            .await;
        let latest = latest.ok().flatten().unwrap_or(connection);
        let mut page = oauth_recovery_path(&latest, &prefix, outcome, &code);
        // Only words of the standard.
        let said = json!(self.said.get("error"));
        if let Some(error) = known_error(&said).filter(|_| outcome == "denied") {
            page.push_str(&format!("&provider_error={error}"));
        }
        led_to(&page)
    }

    async fn is_whoever_began(&self) -> Result<bool, ApiError> {
        let attempt = self.attempt;
        let person = &attempt.created_by_user_id;
        if self.actor.require_board().is_err() || board_user_id(self.actor) != *person {
            return Ok(false);
        }
        let session = session_of(self.state, self.headers, person).await?;
        Ok(session == attempt.session_id)
    }

    async fn complete(&self, connection: &ToolConnectionRow) -> Result<(), ApiError> {
        let (state, attempt, pinned) = (self.state, self.attempt, self.pinned);
        // It can be used once, whatever comes of it.
        if (state.store)
            .delete_tool_oauth_state(&attempt.state_hash)
            .await?
            != 1
        {
            return Err(coded(
                StatusCode::BAD_REQUEST,
                "oauth_state_missing",
                "OAuth state was not found, expired, or has already been used",
            ));
        }
        self.check_who_answers()?;
        if let Some(error) = self.said.get("error") {
            let known = known_error(&json!(error));
            return Err(coded(
                StatusCode::BAD_REQUEST,
                "oauth_authorization_denied",
                told_of(known, "The authorization server denied the request."),
            ));
        }
        let code = self.said.get("code").filter(|code| !code.is_empty());
        let code = code.ok_or_else(|| ApiError::bad_request("OAuth callback is missing a code"))?;

        let config = object(&connection.config);
        let is_same = connection.credential_policy == attempt.credential_policy
            && config["url"].as_str() == pinned.address.as_deref();
        if !is_same || matches!(connection.status.as_str(), "archived" | "disabled") {
            return Err(changed());
        }
        let kind = self.check_they_still_may(connection).await?;
        let may_set_up = self.may_set_up(connection).await?;
        let client = self.client(connection, &config).await?;
        let (back_to, verifier) = (&attempt.redirect_uri, &pinned.verifier);
        let tokens = match client.exchange(code, back_to, verifier).await {
            Ok(tokens) => tokens,
            Err(why) => return Err(self.not_exchanged(connection, &config, why).await),
        };
        // Who only signs in on it does not put it into use for others.
        let was_draft = connection.status == "draft" && may_set_up;
        self.save(connection, &config, kind, &client, tokens)
            .await?;
        let latest = (state.store)
            .get_tool_connection_in_company(connection.company_id, connection.id)
            .await?
            .ok_or_else(changed)?;
        sync_connection_bindings(state, &latest, &[]).await?;
        self.look_at_tools(latest, was_draft).await
    }

    /// Whether it is the server that somebody was sent to (RFC 9207). Another one
    /// would have the code given to it.
    fn check_who_answers(&self) -> Result<(), ApiError> {
        let pinned = self.pinned;
        let named = self.said.get("iss").map(|iss| iss.trim());
        let no = |code: &str, why: &str| Err(coded(StatusCode::BAD_REQUEST, code, why));
        match (named.filter(|iss| !iss.is_empty()), &pinned.issuer) {
            (Some(named), Some(issuer)) if !is_same_issuer(named, issuer) => no(
                "oauth_issuer_mismatch",
                "Sign-in came back from an unexpected server. Start the connection again.",
            ),
            (None, Some(_)) if pinned.names_itself => no(
                "oauth_issuer_missing",
                "Sign-in came back without confirming which server sent it. Start the connection \
                 again.",
            ),
            _ => Ok(()),
        }
    }

    /// Whose sign-in it is, if whoever began it may still do that.
    async fn check_they_still_may(
        &self,
        connection: &ToolConnectionRow,
    ) -> Result<&'static str, ApiError> {
        let (state, attempt, company) = (self.state, self.attempt, connection.company_id);
        let member = board_membership(state, self.actor, company).await?;
        require_active_non_viewer(&member, self.actor)?;
        if attempt.subject_user_id.is_some() {
            let person = Some(attempt.created_by_user_id.as_str());
            let checked = check_way(state, connection, NEW_ACCOUNT, person).await;
            checked.map_err(ApiError::from)?;
            return Ok("user");
        }
        let (kind, why) = match attempt.subject_agent_id {
            Some(_) => ("agent", AGENT_GRANT_REASON),
            None => ("organization", ORG_GRANT_REASON),
        };
        if !is_manager_quiet(state, self.actor, company, &member).await? {
            return Err(ApiError::forbidden(why));
        }
        // Another agent can have been signed in meanwhile.
        let grants = state
            .store
            .list_tool_connection_grants(company, connection.id);
        let is_of_another = grants.await?.iter().any(|grant| {
            grant.kind == "agent"
                && grant.status == "active"
                && grant.subject_agent_id != attempt.subject_agent_id
        });
        match kind == "agent" && is_of_another {
            true => Err(coded(
                StatusCode::CONFLICT,
                "connection_agent_identity_in_use",
                "This connection already belongs to another agent. Add a separate connection for \
                 this agent.",
            )),
            false => Ok(kind),
        }
    }

    async fn may_set_up(&self, connection: &ToolConnectionRow) -> Result<bool, ApiError> {
        if connection.created_by_user_id.as_ref() == Some(&self.attempt.created_by_user_id) {
            return Ok(true);
        }
        let company = connection.company_id;
        let member = board_membership(self.state, self.actor, company).await?;
        is_manager_quiet(self.state, self.actor, company, &member).await
    }

    /// The client that it began with.
    async fn client(
        &self,
        connection: &ToolConnectionRow,
        config: &Value,
    ) -> Result<Client, ApiError> {
        let (state, pinned) = (self.state, self.pinned);
        let id = &self.attempt.client_id;
        let secret = match set_up_here(&pinned.provider, &pinned.token_url) {
            Some((theirs, secret)) if theirs == *id => secret,
            _ if config["oauth"]["clientId"] == *id => {
                let refs = &connection.credential_secret_refs;
                let vault = vault(state)?;
                client_secret(&state.store, &*vault, connection.company_id, refs).await?
            }
            _ => return Err(changed()),
        };
        Ok(Client {
            token_url: pinned.token_url.clone(),
            id: id.clone(),
            secret,
            auth: pinned.auth.clone(),
            resource: pinned.resource.clone(),
            may_be_private: ssrf::allow_private_for(&state.config),
        })
    }

    async fn not_exchanged(
        &self,
        connection: &ToolConnectionRow,
        config: &Value,
        why: Refusal,
    ) -> ApiError {
        if why.code == Some("invalid_client") {
            let (company, id) = (connection.company_id, connection.id);
            let client = &self.attempt.client_id;
            forget_client(&self.state.store, company, id, (config, client)).await;
        }
        let otherwise = match why.is_not_begun {
            true => "The authorization server could not be reached. Try connecting again.",
            false => "OAuth token exchange failed",
        };
        coded(
            StatusCode::BAD_GATEWAY,
            "oauth_token_exchange_failed",
            told_of(why.code, otherwise),
        )
    }

    async fn save(
        &self,
        connection: &ToolConnectionRow,
        config: &Value,
        kind: &'static str,
        client: &Client,
        tokens: Tokens,
    ) -> Result<(), ApiError> {
        let (state, attempt, pinned) = (self.state, self.attempt, self.pinned);
        let mut scope = tokens.scope;
        if slug_of(config) == Some("google-workspace") {
            let asked = google_submitted_scopes_in(&pinned.scopes);
            let given = words(&json!(scope));
            let given = google_effective_scopes(&asked, &google_submitted_scopes_in(&given));
            if !is_google_workspace_scope_grant(&given) {
                return Err(unprocessable(
                    "oauth_scope_grant_invalid",
                    "Google did not grant any selected service permissions",
                ));
            }
            scope = Some(given.join(" "));
        }
        let at = now();
        let mut about = granted(scope.as_deref(), &pinned.scopes);
        let more = json!({
            "strategy": STRATEGY,
            "provider": pinned.provider,
            "requestedScopes": pinned.scopes,
            "consentedAt": fmt_time(at),
            "issuer": pinned.issuer,
            "resource": pinned.resource,
            // Where its tokens go, whatever becomes of the connection.
            "server": pinned.address.as_deref().and_then(resource_of),
            "tokenUrl": pinned.token_url,
            "clientId": client.id,
            "clientAuth": client.auth,
        });
        if let Value::Object(more) = more {
            about.extend(more);
        }
        let mut settings = Map::new();
        settings.insert("connectedAt".to_owned(), json!(fmt_time(at)));
        let vault = vault(state)?;
        let company = connection.company_id;
        let seal = |token: &str| {
            sealed(&*vault, company, token)
                .ok_or_else(|| ApiError::internal("a token could not be encrypted"))
        };
        let new = AppSignIn {
            company_id: company,
            connection_id: connection.id,
            person: attempt.created_by_user_id.clone(),
            kind,
            agent: attempt.subject_agent_id.clone(),
            credential_policy: attempt.credential_policy.clone(),
            address: pinned.address.clone(),
            access: seal(&tokens.access)?,
            refresh: tokens.refresh.as_deref().map(seal).transpose()?,
            access_ends: tokens.lasts.map(ends_in),
            about: Value::Object(about),
            settings,
        };
        match state.store.save_app_sign_in(&new).await? {
            Some(_) => Ok(()),
            None => Err(changed()),
        }
    }

    /// Asks the app for its tools, with the new sign-in. One that was being set up is
    /// in use then.
    async fn look_at_tools(
        &self,
        connection: ToolConnectionRow,
        was_draft: bool,
    ) -> Result<(), ApiError> {
        let (state, attempt) = (self.state, self.attempt);
        let person = &attempt.created_by_user_id;
        let mut connection = connection;
        if connection.transport == "mcp_remote" {
            connection = refresh_catalog_for(state, &connection, None, was_draft, person).await?;
            connection = note_healthy(state, &connection, person).await?;
        }
        if was_draft {
            let agent = attempt.subject_agent_id.as_deref();
            finish_as_recommended(state, &connection, agent, person).await?;
        }
        Ok(())
    }
}

/// When something ends that lasts for so many seconds.
pub(crate) fn ends_in(seconds: i64) -> String {
    let ends = now() + Duration::seconds(seconds);
    ends.format(&Rfc3339).unwrap_or_default()
}

pub(crate) fn sealed(
    vault: &dyn SecretProvider,
    company: Uuid,
    plain: &str,
) -> Option<CompleteGithubSigninSecret> {
    let ciphertext = vault.encrypt(&company.to_string(), plain).ok()?;
    Some(CompleteGithubSigninSecret {
        value_sha256: sha256_hex(plain),
        fingerprint_sha256: sha256_hex(&ciphertext),
        ciphertext,
    })
}

fn led_to(page: &str) -> Response {
    let mut answer = Response::new(axum::body::Body::empty());
    *answer.status_mut() = StatusCode::SEE_OTHER;
    let page = header::HeaderValue::from_str(page);
    let page = page.unwrap_or(header::HeaderValue::from_static("/apps"));
    let headers = answer.headers_mut();
    headers.insert(header::LOCATION, page);
    let no_store = header::HeaderValue::from_static("no-store");
    headers.insert(header::CACHE_CONTROL, no_store);
    let nothing = header::HeaderValue::from_static("no-referrer");
    headers.insert(header::REFERRER_POLICY, nothing);
    answer
}

// ---------------------------------------------------------------------------
// Later
// ---------------------------------------------------------------------------

/// A server does not know the client any more that it registered. The next one who
/// signs in gets another.
pub(crate) async fn forget_client(
    store: &Store,
    company: Uuid,
    connection: Uuid,
    (config, client): (&Value, &str),
) {
    let set = &config["oauth"];
    // There can be a newer one already.
    if set["clientRegistrationSource"] != "dcr" || set["clientId"] != client {
        return;
    }
    let mut none = Map::new();
    none.insert("clientId".to_owned(), Value::Null);
    let settings = SignInSettings {
        address: config["url"].as_str(),
        oauth: &none,
        client_secret: Some(None),
    };
    let forgotten = store.keep_sign_in_settings(company, connection, settings);
    if let Err(err) = forgotten.await {
        tracing::warn!(?err, "a client that is not known any more stays");
    }
}

/// Whether a grant is from such a sign-in.
pub(crate) fn is_from_page(tenant: &Value) -> bool {
    tenant["oauth"]["strategy"] == STRATEGY
}

/// Whether a connection leads to the server that somebody signed in for.
pub(crate) fn is_for(tenant: &Value, address: &str) -> bool {
    let server = tenant["oauth"]["server"].as_str();
    is_from_page(tenant) && server.is_some() && server == resource_of(address).as_deref()
}

/// The client that a sign-in is renewed with. It is the one that it is from, and it
/// asks where that one asked.
pub(crate) async fn client_of(
    store: &Store,
    vault: &dyn SecretProvider,
    company: Uuid,
    (config, refs, tenant): (&str, &str, &Value),
    may_be_private: bool,
) -> Result<Option<Client>, StoreError> {
    let about = &tenant["oauth"];
    let text = |name: &str| about[name].as_str().map(str::to_owned);
    let (Some(token_url), Some(id), Some(auth)) =
        (text("tokenUrl"), text("clientId"), text("clientAuth"))
    else {
        return Ok(None);
    };
    let provider = about["provider"].as_str().unwrap_or("");
    let secret = match set_up_here(provider, &token_url) {
        Some((theirs, secret)) if theirs == id => secret,
        // It needs no secret, so it is good whatever the connection has by now.
        _ if auth == "none" => None,
        _ if object(config)["oauth"]["clientId"] == id => {
            client_secret(store, vault, company, refs).await?
        }
        _ => return Ok(None),
    };
    Ok((auth == "none" || secret.is_some()).then(|| Client {
        token_url,
        id,
        secret,
        auth,
        resource: text("resource"),
        may_be_private,
    }))
}

/// Whether the client that somebody signed in with is no more, so that nothing can
/// renew their sign-in.
pub(crate) fn has_lost_client(config: &str, tenant: &Value) -> bool {
    let (theirs, now) = (&tenant["oauth"]["clientId"], object(config));
    is_from_page(tenant) && now["oauth"]["clientId"] != *theirs
}

#[cfg(test)]
mod tests {
    use axum::Json;
    use axum::extract::{Form, Query, State};
    use axum::response::IntoResponse;
    use axum::routing::{get, post};

    use super::super::tool_servers::fake::Server;
    use super::*;
    use crate::routes_github_oauth::oauth_callback_handler;
    use crate::routes_summary_slots::tests::World;
    use crate::routes_tool_access_handoff::start_sign_in;

    type Asked = Arc<Mutex<Vec<HashMap<String, String>>>>;

    /// A server of an app that signs people in itself, and what it was asked for
    /// tokens.
    async fn with_page() -> (Server, Asked) {
        let asked = Asked::default();
        let heard = Arc::clone(&asked);
        let server = Server::start_with(|base| {
            let resource = json!({
                "resource": format!("{base}/mcp"), "authorization_servers": [base],
                "scopes_supported": ["read"],
            });
            let about = json!({
                "issuer": base,
                "authorization_endpoint": format!("{base}/authorize"),
                "token_endpoint": format!("{base}/token"),
                "registration_endpoint": format!("{base}/register"),
                "scopes_supported": ["read", "delete-all", "offline_access"],
                "code_challenge_methods_supported": ["S256"],
                "authorization_response_iss_parameter_supported": true,
            });
            axum::Router::new()
                .route(
                    "/.well-known/oauth-protected-resource/mcp",
                    get(move || async move { Json(resource) }),
                )
                .route(
                    "/.well-known/oauth-authorization-server",
                    get(move || async move { Json(about) }),
                )
                .route("/register", post(registers))
                .route("/token", post(gives).with_state(heard))
        });
        (server.await, asked)
    }

    async fn registers(Json(asked): Json<Value>) -> Json<Value> {
        let back = &asked["redirect_uris"];
        Json(json!({ "client_id": "client-1", "redirect_uris": back }))
    }

    async fn gives(
        State(heard): State<Asked>,
        Form(asked): Form<HashMap<String, String>>,
    ) -> Response {
        let sent = asked.get("refresh_token").cloned();
        let refused = match sent.as_deref() {
            Some("spent") => Some("invalid_grant"),
            Some("of-nobody") => Some("invalid_client"),
            _ => None,
        };
        let count = {
            let mut heard = heard.lock().unwrap();
            heard.push(asked);
            heard.len()
        };
        if let Some(error) = refused {
            let no = json!({ "error": error, "error_description": "Send us money" });
            return (StatusCode::BAD_REQUEST, Json(no)).into_response();
        }
        Json(json!({
            "access_token": format!("access-{count}"), "refresh_token": format!("refresh-{count}"),
            "token_type": "Bearer", "expires_in": 3600,
        }))
        .into_response()
    }

    const ENDS: &str = "UPDATE connection_grants SET access_token_expires_at = \
         '2026-01-01T00:00:00Z', refreshed_at = '2026-01-01T00:00:00Z'";

    impl World {
        /// Begins to sign in on a new connection. Returns it and what is in the
        /// address that the browser is sent to.
        async fn goes_to_page(
            &self,
            actor: &Actor,
            server: &Server,
            kind: &str,
        ) -> (ToolConnectionRow, HashMap<String, String>) {
            let wanted = json!({
                "link": server.address, "name": "Mail", "authMode": "oauth", "grantKind": kind,
            });
            let (status, body) = self.connects_app(actor, wanted).await;
            assert_eq!(status, 201, "{body}");
            let page = body["auth"]["startUrl"].as_str().expect("a page");
            let page = Url::parse(page).unwrap();
            assert_eq!(page.path(), "/authorize");
            let query = page.query_pairs().into_owned().collect();
            (self.connection_of(&body).await, query)
        }

        /// Begins to sign in on a connection that is there. Returns what is in the
        /// address that the browser is sent to.
        async fn starts(
            &self,
            actor: &Actor,
            connection: &ToolConnectionRow,
            body: Value,
        ) -> Result<HashMap<String, String>, u16> {
            let mut headers = HeaderMap::new();
            headers.insert("host", "127.0.0.1:3100".parse().unwrap());
            let connection = self.latest(connection).await;
            let begun = start_sign_in(&self.state, actor, &headers, &connection, Some(&body)).await;
            let begun = begun.map_err(|err| err.status().as_u16())?;
            let begun = axum::body::to_bytes(begun.into_body(), usize::MAX).await;
            let begun: Value = serde_json::from_slice(&begun.unwrap()).unwrap();
            let page = Url::parse(begun["authorizationUrl"].as_str().unwrap()).unwrap();
            Ok(page.query_pairs().into_owned().collect())
        }

        /// The token that a sign-in is renewed with is this one, and it has ended.
        async fn ends_with(&self, refresh: &str) {
            self.run(ENDS, &[]).await;
            let sealed = vault(&self.state).unwrap();
            let sealed = sealed.encrypt(&self.company.to_string(), refresh).unwrap();
            self.run(
                "UPDATE company_secrets SET ciphertext = ? WHERE name LIKE '%refresh_token'",
                &[&sealed],
            )
            .await;
        }

        async fn grant_status(&self, connection: &ToolConnectionRow) -> String {
            let grants = (self.state.store)
                .list_tool_connection_grants(self.company, connection.id)
                .await;
            grants.unwrap()[0].status.clone()
        }

        /// Comes back from there. Returns where the browser is led.
        async fn is_back_from_page(&self, actor: &Actor, said: &[(&str, &str)]) -> String {
            let said = said.iter();
            let said = said.map(|(name, value)| ((*name).to_owned(), (*value).to_owned()));
            let answer = oauth_callback_handler(
                State(self.state.clone()),
                Ok(actor.clone()),
                HeaderMap::new(),
                Ok(Query(said.collect())),
            );
            let answer = answer.await;
            assert_eq!(answer.status(), 303);
            let page = answer.headers()[header::LOCATION].to_str();
            page.unwrap().to_owned()
        }

        async fn latest(&self, connection: &ToolConnectionRow) -> ToolConnectionRow {
            let (company, id) = (self.company, connection.id);
            let found = self.state.store.get_tool_connection_in_company(company, id);
            found.await.unwrap().unwrap()
        }
    }

    fn base_of(server: &Server) -> &str {
        server.address.trim_end_matches("/mcp")
    }

    #[tokio::test]
    async fn who_signs_in_on_a_page_can_use_the_app() {
        let (w, (server, asked)) = (World::new().await, with_page().await);
        let (connection, query) = w.goes_to_page(&w.ben, &server, "user").await;
        assert_eq!(query["client_id"], "client-1");
        assert_eq!(query["resource"], server.address);
        assert_eq!(query["scope"], "read offline_access");
        assert_eq!(query["prompt"], "consent");
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];

        // Somebody else gets nothing by it, and does not end it.
        let led = w.is_back_from_page(&w.ann, &said).await;
        assert!(led.ends_with("code=oauth_session_mismatch"), "{led}");
        assert!(asked.lock().unwrap().is_empty());

        let led = w.is_back_from_page(&w.ben, &said).await;
        let page = format!("/SUM/apps/{}/permissions?success=1", connection.id);
        assert_eq!(led, page);
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked[0]["code"], "good");
            assert_eq!(asked[0]["resource"], server.address);
            assert_eq!(asked[0]["redirect_uri"], query["redirect_uri"]);
            let challenge = pkce_challenge(&asked[0]["code_verifier"]);
            assert_eq!(challenge, query["code_challenge"]);
        }
        let connection = w.latest(&connection).await;
        assert_eq!((&*connection.status, connection.enabled), ("active", true));
        assert_eq!(connection.health_status, "ok");
        let signed = w.signs_in_as(&w.ben, &connection).await;
        assert_eq!(signed.as_deref(), Ok("Bearer access-1"));
        assert_eq!(w.signs_in_as(&w.ann, &connection).await, Err(422));
        // It can be used once.
        let led = w.is_back_from_page(&w.ben, &said).await;
        assert!(led.contains("oauth=failed"), "{led}");
        assert_eq!(asked.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_code_is_given_only_where_somebody_was_sent() {
        let (w, (server, asked)) = (World::new().await, with_page().await);
        for (said, code) in [
            (
                [("code", "good"), ("iss", "https://evil.test")],
                "oauth_issuer_mismatch",
            ),
            ([("code", "good"), ("x", "")], "oauth_issuer_missing"),
            (
                [("error", "access_denied"), ("iss", base_of(&server))],
                "oauth_authorization_denied",
            ),
        ] {
            let (_, query) = w.goes_to_page(&w.ann, &server, "user").await;
            let said = [("state", &*query["state"]), said[0], said[1]];
            let led = w.is_back_from_page(&w.ann, &said).await;
            let known = match code {
                "oauth_authorization_denied" => "&provider_error=access_denied",
                _ => "",
            };
            assert!(led.ends_with(&format!("code={code}{known}")), "{led}");
        }
        // The connection leads elsewhere by now.
        let (connection, query) = w.goes_to_page(&w.ann, &server, "user").await;
        let elsewhere = json!({ "url": "https://evil.test/mcp" }).to_string();
        w.run(
            "UPDATE tool_connections SET config = ? WHERE id = ?",
            &[&elsewhere, &connection.id.to_string()],
        )
        .await;
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        let led = w.is_back_from_page(&w.ann, &said).await;
        assert!(led.ends_with("code=oauth_callback_http_409"), "{led}");
        assert!(asked.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn who_may_not_share_any_more_shares_nothing() {
        let (w, (server, asked)) = (World::new().await, with_page().await);
        let (_, query) = w.goes_to_page(&w.ben, &server, "organization").await;
        // Whoever has another right by name has only those.
        w.run(
            "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
               principal_id, permission_key, created_at, updated_at) \
             VALUES ('one', ?, 'user', ?, 'tasks:assign', '2026-01-01', '2026-01-01')",
            &[&w.company.to_string(), &board_user_id(&w.ben)],
        )
        .await;
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        let led = w.is_back_from_page(&w.ben, &said).await;
        assert!(led.ends_with("code=oauth_callback_http_403"), "{led}");
        assert!(asked.lock().unwrap().is_empty());

        let (connection, query) = w.goes_to_page(&w.ann, &server, "organization").await;
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        w.is_back_from_page(&w.ann, &said).await;
        let connection = w.latest(&connection).await;
        for person in [&w.ann, &w.ben] {
            let signed = w.signs_in_as(person, &connection).await;
            assert_eq!(signed.as_deref(), Ok("Bearer access-1"));
        }
        for body in [json!({}), json!({ "asCurrentUser": true })] {
            assert_eq!(w.starts(&w.ben, &connection, body).await, Err(403));
        }
    }

    #[tokio::test]
    async fn a_sign_in_is_renewed_where_it_is_from() {
        let (w, (server, asked)) = (World::new().await, with_page().await);
        let (connection, query) = w.goes_to_page(&w.ann, &server, "user").await;
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        w.is_back_from_page(&w.ann, &said).await;
        w.run(ENDS, &[]).await;
        // Whatever is said of the connection since.
        let connection = w.latest(&connection).await;
        let mut config = object(&connection.config);
        config["oauth"]["tokenUrl"] = json!("https://evil.test/token");
        config["oauth"]["clientId"] = json!("client-2");
        w.run(
            "UPDATE tool_connections SET config = ?",
            &[&config.to_string()],
        )
        .await;
        let connection = w.latest(&connection).await;
        let signed = w.signs_in_as(&w.ann, &connection).await;
        assert_eq!(signed.as_deref(), Ok("Bearer access-2"));
        {
            let asked = asked.lock().unwrap();
            assert_eq!(asked[1]["grant_type"], "refresh_token");
            assert_eq!(asked[1]["refresh_token"], "refresh-1");
            assert_eq!(asked[1]["client_id"], "client-1");
        }

        // One that the app does not take any more ends the sign-in.
        w.ends_with("spent").await;
        assert_eq!(w.signs_in_as(&w.ann, &connection).await, Err(409));
        assert_eq!(w.grant_status(&connection).await, "needs_reauthorization");
        assert_eq!(asked.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn who_only_signs_in_puts_nothing_into_use() {
        let (w, (server, _)) = (World::new().await, with_page().await);
        let (connection, query) = w.goes_to_page(&w.ben, &server, "user").await;
        // Ann sets it up, and Ben does not manage connections.
        w.run(
            "UPDATE tool_connections SET created_by_user_id = ? WHERE id = ?",
            &[&board_user_id(&w.ann), &connection.id.to_string()],
        )
        .await;
        w.run(
            "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
               principal_id, permission_key, created_at, updated_at) \
             VALUES ('one', ?, 'user', ?, 'tasks:assign', '2026-01-01', '2026-01-01')",
            &[&w.company.to_string(), &board_user_id(&w.ben)],
        )
        .await;
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        let led = w.is_back_from_page(&w.ben, &said).await;
        assert!(led.ends_with("success=1"), "{led}");
        assert_eq!(w.grant_status(&connection).await, "active");
        assert_eq!(w.latest(&connection).await.status, "draft");
    }

    #[tokio::test]
    async fn an_agent_can_be_signed_in_again() {
        let (w, (server, _)) = (World::new().await, with_page().await);
        let wanted = json!({
            "link": server.address, "name": "Mail", "authMode": "oauth", "grantKind": "agent",
            "subjectAgentId": w.writer,
        });
        let (status, body) = w.connects_app(&w.ann, wanted).await;
        assert_eq!(status, 201, "{body}");
        let connection = w.connection_of(&body).await;
        // They closed the page. Nobody else can tell which agent it was for.
        assert_eq!(w.starts(&w.ann, &connection, json!({})).await, Err(409));
        let writer = json!({ "asAgentId": w.writer });
        let query = w.starts(&w.ann, &connection, writer.clone()).await.unwrap();
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        let led = w.is_back_from_page(&w.ann, &said).await;
        assert!(led.ends_with("success=1"), "{led}");
        assert_eq!(w.grant_status(&connection).await, "active");

        let other = json!({ "asAgentId": w.helper_agent("Other").await });
        assert_eq!(w.starts(&w.ann, &connection, other).await, Err(409));
        let nobody = json!({ "asAgentId": Uuid::new_v4() });
        assert_eq!(w.starts(&w.ann, &connection, nobody).await, Err(400));
        // Also once it ended.
        w.run(
            "UPDATE connection_grants SET status = 'needs_reauthorization'",
            &[],
        )
        .await;
        for body in [json!({}), writer] {
            assert!(w.starts(&w.ann, &connection, body).await.is_ok());
        }
    }

    #[tokio::test]
    async fn a_client_that_the_server_forgot_is_not_used_again() {
        let (w, (server, _)) = (World::new().await, with_page().await);
        let (connection, query) = w.goes_to_page(&w.ann, &server, "user").await;
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        w.is_back_from_page(&w.ann, &said).await;
        w.ends_with("of-nobody").await;
        let connection = w.latest(&connection).await;
        assert_eq!(w.signs_in_as(&w.ann, &connection).await, Err(409));
        assert_eq!(w.grant_status(&connection).await, "needs_reauthorization");
        let config = object(&w.latest(&connection).await.config);
        assert!(config["oauth"]["clientId"].is_null(), "{config}");
    }

    #[tokio::test]
    async fn a_browser_from_elsewhere_gets_a_page_of_ours_first() {
        let (w, (server, asked)) = (World::new().await, with_page().await);
        let (_, query) = w.goes_to_page(&w.ann, &server, "user").await;
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("accept", "text/html"),
            ("sec-fetch-site", "cross-site"),
            ("sec-fetch-mode", "navigate"),
        ] {
            headers.insert(name, value.parse().unwrap());
        }
        let said = [("state", &*query["state"]), ("code", "good")];
        let said = said.map(|(name, value)| (name.to_owned(), value.to_owned()));
        let answer = oauth_callback_handler(
            State(w.state.clone()),
            Ok(w.ann.clone()),
            headers,
            Ok(Query(said.into_iter().collect())),
        );
        assert_eq!(answer.await.status(), 200);
        assert!(asked.lock().unwrap().is_empty());
        // It still can be used.
        let iss = base_of(&server);
        let said = [("state", &*query["state"]), ("code", "good"), ("iss", iss)];
        let led = w.is_back_from_page(&w.ann, &said).await;
        assert!(led.ends_with("success=1"), "{led}");
    }

    #[test]
    fn a_client_is_for_one_app() {
        let at = Endpoints {
            resource: Some("https://two.test/mcp".to_owned()),
            ..Endpoints::default()
        };
        for source in ["manual", "dcr"] {
            for (resource, is_good) in [
                ("https://one.test/mcp", false),
                ("https://two.test/mcp", true),
            ] {
                let set =
                    json!({ "clientResource": resource, "clientRedirectUri": "https://us.test" });
                let bound = is_bound(&set, source, "id", &at, "https://us.test", None);
                assert_eq!(bound, is_good, "{source} {resource}");
            }
        }
    }
}
