//! OAuth handoff + runtime token broker (W3-10; plan
//! `docs/plans/parity/w3-10-oauth-handoff-broker.md`).
//! Companies start-authorization (generic start core), agents/me
//! start-authorization (saved-setup handoff, never provider
//! OAuth over HTTP), and the agents/me token broker.

use std::collections::HashSet;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use paperclip_db::{ConnectionGrantRow, ToolConnectionRow};

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gallery::{
    find_gallery_app, oauth_callback_url, pkce_challenge, random_token, resolve_method,
    urlencoding_component,
};
use crate::ssrf;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{company_id}/tools/connections/{connection_id}/start-authorization",
            post(companies_start_handler),
        )
        .route(
            "/api/agents/me/connections/{connection_id}/start-authorization",
            post(agent_start_handler),
        )
        .route(
            "/api/agents/me/connections/{connection_id}/token",
            post(agent_token_handler),
        )
}

// ----------------------------------------------------------------
// Shared small helpers (house bundles; managementGuard capability
// evaluator not ported — plan D3-family)
// ----------------------------------------------------------------

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Company not found"))
}

fn board_user_text(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => Some(user_id.to_string()),
        _ => None,
    }
}

fn is_unrestricted(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        }
    ) || matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    )
}

struct MembershipInfo {
    status: String,
    role: Option<String>,
}

async fn membership_of(
    state: &AppState,
    company_id: Uuid,
    user_id: &str,
) -> Result<Option<MembershipInfo>, ApiError> {
    let value = state
        .store
        .find_membership(company_id, "user", user_id)
        .await?;
    Ok(value.map(|value| MembershipInfo {
        status: value
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        role: value
            .get("membershipRole")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }))
}

fn require_active_non_viewer(info: Option<&MembershipInfo>, actor: &Actor) -> Result<(), ApiError> {
    if is_unrestricted(actor) {
        return Ok(());
    }
    match info {
        Some(info) if info.status == "active" => {
            if info.role.as_deref() == Some("viewer") {
                return Err(ApiError::forbidden("Viewer access is read-only"));
            }
            Ok(())
        }
        _ => Err(ApiError::forbidden(
            "User does not have active company access",
        )),
    }
}

/// Quiet-manager check (W3-08 helper shape, local copy).
async fn is_manager_quiet(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    user_id: &str,
    info: Option<&MembershipInfo>,
) -> Result<bool, ApiError> {
    if is_unrestricted(actor) {
        return Ok(true);
    }
    let Some(info) = info else { return Ok(false) };
    if info.status != "active" || info.role.as_deref() == Some("viewer") {
        return Ok(false);
    }
    let role = info.role.as_deref();
    crate::routes_access::manages_connections(&state.store, company_id, user_id, role).await
}

async fn load_connection(
    state: &AppState,
    company_id: Uuid,
    raw_id: &str,
) -> Result<ToolConnectionRow, ApiError> {
    let id =
        Uuid::parse_str(raw_id).map_err(|_| ApiError::not_found("Tool connection not found"))?;
    state
        .store
        .get_tool_connection_in_company(company_id, id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))
}

fn json_object(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// Real browser session id for the state row (W3-10 OD-5 fix):
/// cookie `pc_session` → session row; direct-call actors fall
/// back to the board user id text.
async fn session_stamp(state: &AppState, headers: &HeaderMap, fallback: &str) -> String {
    if let Some(cookie) = headers
        .get(axum::http::header::COOKIE)
        .and_then(|value| value.to_str().ok())
    {
        for part in cookie.split(';') {
            let part = part.trim();
            if let Some(token) = part.strip_prefix("pc_session=") {
                let hash = crate::auth::sha256_hex(token.trim());
                if let Ok(Some((session_id, _user, _expires))) =
                    state.store.get_session_user(&hash).await
                {
                    return session_id.to_string();
                }
            }
        }
    }
    fallback.to_owned()
}

// ----------------------------------------------------------------
// Strict start-authorization body (shared by both start routes)
// ----------------------------------------------------------------

struct StartBody {
    subject_user_id: String,
    scopes: Option<Vec<String>>,
    return_to: Option<String>,
}

fn parse_start_body(body: Option<&Json<Value>>) -> Result<StartBody, ApiError> {
    let invalid = || ApiError::bad_request("Validation error");
    let Some(Json(value)) = body else {
        return Err(invalid());
    };
    let object = value.as_object().ok_or_else(invalid)?;
    if object
        .keys()
        .any(|key| !matches!(key.as_str(), "subjectUserId" | "scopes" | "returnTo"))
    {
        return Err(invalid());
    }
    let subject = object
        .get("subjectUserId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty() && text.chars().count() <= 500)
        .ok_or_else(invalid)?
        .to_owned();
    let scopes = match object.get("scopes") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            if items.len() > 100 {
                return Err(invalid());
            }
            let mut out = Vec::new();
            for item in items {
                let text = item
                    .as_str()
                    .map(str::trim)
                    .filter(|text| !text.is_empty() && text.chars().count() <= 240)
                    .ok_or_else(invalid)?;
                out.push(text.to_owned());
            }
            Some(out)
        }
        Some(_) => return Err(invalid()),
    };
    let return_to = match object.get("returnTo") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 2000 => Some(text.clone()),
        Some(_) => return Err(invalid()),
    };
    Ok(StartBody {
        subject_user_id: subject,
        scopes,
        return_to,
    })
}

// ----------------------------------------------------------------
// startOAuth core (generic variant; vercel/cloud branches are
// divergences D3/D7 — generic discovery handles their endpoints)
// ----------------------------------------------------------------

struct StartCoreInput {
    redirect_uri: String,
    actor_user_id: String,
    session_id: String,
    subject_user_id: Option<String>,
    scopes: Option<Vec<String>>,
    return_to: Option<String>,
    issue_id: Option<String>,
}

fn source_template_key(state: &AppState, conn: &ToolConnectionRow) -> Option<String> {
    let _ = state;
    let config = json_object(&conn.config);
    if let Some(slug) = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return Some(slug.to_owned());
    }
    None
}

/// The one person whose sign-in a personal connection is for.
pub(crate) async fn fixed_personal_identity(
    state: &AppState,
    company_id: Uuid,
    conn: &ToolConnectionRow,
) -> Result<Option<String>, ApiError> {
    if conn.credential_policy != "per_user" {
        return Ok(None);
    }
    if let Some(creator) = &conn.created_by_user_id {
        return Ok(Some(creator.clone()));
    }
    let grants = state
        .store
        .list_tool_connection_grants(company_id, conn.id)
        .await?;
    let user_grants: Vec<&ConnectionGrantRow> =
        grants.iter().filter(|grant| grant.kind == "user").collect();
    for grant in &user_grants {
        if grant.subject_user_id.is_some() {
            return Ok(grant.subject_user_id.clone());
        }
    }
    Ok(None)
}

async fn retained_subject_agent(
    state: &AppState,
    company_id: Uuid,
    conn: &ToolConnectionRow,
) -> Result<Option<String>, ApiError> {
    if conn.credential_policy != "per_agent" {
        return Ok(None);
    }
    let config = json_object(&conn.config);
    if let Some(agent) = config
        .get("oauth")
        .and_then(|oauth| oauth.get("connectorSubjectAgentId"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
    {
        return Ok(Some(agent.to_owned()));
    }
    let grants = state
        .store
        .list_tool_connection_grants(company_id, conn.id)
        .await?;
    let active_agents: Vec<String> = grants
        .iter()
        .filter(|grant| grant.kind == "agent" && grant.status == "active")
        .filter_map(|grant| grant.subject_agent_id.clone())
        .collect();
    if active_agents.len() == 1 {
        return Ok(active_agents.into_iter().next());
    }
    let installs = state
        .store
        .list_installs_for_agent_scope(company_id, Uuid::nil())
        .await
        .unwrap_or_default();
    let _ = installs;
    Ok(None)
}

struct DiscoveredEndpoints {
    authorization_endpoint: Option<String>,
    token_endpoint: Option<String>,
    registration_endpoint: Option<String>,
    issuer: Option<String>,
    scopes_supported: Vec<String>,
    offline_access_supported: bool,
    metadata_url: Option<String>,
}

async fn fetch_metadata_json(state: &AppState, url: &str) -> Result<Option<Value>, ApiError> {
    let allow_private = ssrf::allow_private_for(&state.config);
    let endpoint = ssrf::guard_remote_endpoint(url, allow_private).await?;
    let client = ssrf::pinned_client(&endpoint)?;
    let headers = vec![(
        reqwest::header::ACCEPT,
        reqwest::header::HeaderValue::from_static("application/json"),
    )];
    let (status, _headers, bytes) = ssrf::guarded_request(
        &client,
        reqwest::Method::GET,
        &endpoint.url,
        &headers,
        None,
        256 * 1024,
    )
    .await?;
    if !(200..300).contains(&status) {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&bytes).ok())
}

async fn start_oauth_core(
    state: &AppState,
    company_id: Uuid,
    conn: &ToolConnectionRow,
    input: &StartCoreInput,
) -> Result<Value, ApiError> {
    // Archived fence.
    let app_opt = state
        .store
        .get_tool_application(company_id, conn.application_id)
        .await?;
    let app_archived = app_opt
        .as_ref()
        .and_then(|app| app.archived_at.clone())
        .is_some();
    if app_archived || matches!(conn.status.as_str(), "removed" | "cancelled" | "archived") {
        return Err(ApiError::conflict(
            "Archived app connections cannot start sign in",
        ));
    }
    let provider = source_template_key(state, conn)
        .or_else(|| {
            app_opt.as_ref().and_then(|app| {
                json_object(&app.metadata)
                    .get("sourceTemplateKey")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
        })
        .unwrap_or_else(|| "oauth".to_owned());
    let gallery_def = find_gallery_app(&provider);
    let gallery_method = gallery_def
        .as_ref()
        .and_then(|def| resolve_method(def, None).cloned());
    let method_defaults = gallery_method
        .as_ref()
        .and_then(|method| method.get("defaults").cloned())
        .unwrap_or_else(|| json!({}));
    let config = json_object(&conn.config);
    let oauth_config = config
        .get("oauth")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // client_credentials gallery methods never browser-start.
    if method_defaults.get("grantType").and_then(Value::as_str) == Some("client_credentials")
        || oauth_config.get("grantType").and_then(Value::as_str) == Some("client_credentials")
    {
        return Err(ApiError::validation(
            "This app uses shared machine credentials and does not need browser sign in",
        ));
    }
    // Fixed personal identity fences (per_user only).
    let mut subject_user_id = input.subject_user_id.clone();
    if conn.credential_policy == "per_user" {
        let fixed = fixed_personal_identity(state, company_id, conn).await?;
        let Some(fixed) = fixed else {
            return Err(ApiError::forbidden(
                "Reconnect this personal connection as the user it belongs to",
            ));
        };
        if input.actor_user_id != fixed {
            return Err(ApiError::forbidden(
                "Board users may only reconnect their own personal connection",
            ));
        }
        if let Some(wanted) = &subject_user_id
            && *wanted != fixed
        {
            return Err(ApiError::forbidden(
                "Only the existing personal identity can reconnect this connection",
            ));
        }
        subject_user_id = Some(fixed);
    }
    // Retained dedicated agent (per_agent only).
    let subject_agent_id = retained_subject_agent(state, company_id, conn).await?;
    if let Some(agent_text) = &subject_agent_id {
        if conn.credential_policy != "per_agent" {
            return Err(ApiError::bad_request(
                "This connection is not configured for a dedicated agent identity",
            ));
        }
        let agent_uuid = Uuid::parse_str(agent_text).map_err(|_| {
            ApiError::bad_request("Dedicated identity requires an agent in this company")
        })?;
        let agent = state
            .store
            .get_agent(agent_uuid)
            .await
            .map_err(ApiError::from)?;
        if agent.company_id != company_id {
            return Err(ApiError::bad_request(
                "Dedicated identity requires an agent in this company",
            ));
        }
    }

    // Discovery: defaults first, then metadata candidates.
    let pick_default = |key: &str| -> Option<String> {
        method_defaults
            .get(key)
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                oauth_config
                    .get(key)
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
    };
    let mut endpoints = DiscoveredEndpoints {
        authorization_endpoint: pick_default("authorizationEndpoint"),
        token_endpoint: pick_default("tokenEndpoint"),
        registration_endpoint: None,
        issuer: pick_default("issuer"),
        scopes_supported: Vec::new(),
        offline_access_supported: false,
        metadata_url: None,
    };
    if endpoints.authorization_endpoint.is_none() {
        let resource_url = config
            .get("url")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| {
                method_defaults
                    .get("serverUrl")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
        let mut candidates: Vec<String> = Vec::new();
        for key in ["discoveryUrl", "metadataUrl"] {
            if let Some(url) = pick_default(key) {
                candidates.push(url);
            }
        }
        if let Some(resource) = &resource_url
            && let Ok(parsed) = reqwest::Url::parse(resource)
            && let Some(host) = parsed.host_str()
        {
            let origin = match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            };
            candidates.push(format!("{origin}/.well-known/oauth-authorization-server"));
            candidates.push(format!("{origin}/.well-known/openid-configuration"));
            candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
        }
        for candidate in candidates {
            if let Ok(Some(body)) = fetch_metadata_json(state, &candidate).await {
                if endpoints.authorization_endpoint.is_none() {
                    endpoints.authorization_endpoint = body
                        .get("authorization_endpoint")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if endpoints.token_endpoint.is_none() {
                    endpoints.token_endpoint = body
                        .get("token_endpoint")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if endpoints.issuer.is_none() {
                    endpoints.issuer = body
                        .get("issuer")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if endpoints.registration_endpoint.is_none() {
                    endpoints.registration_endpoint = body
                        .get("registration_endpoint")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if let Some(scopes) = body.get("scopes_supported").and_then(Value::as_array) {
                    endpoints.scopes_supported = scopes
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                }
                if body.get("scopes_supported").is_some() {
                    endpoints.offline_access_supported = endpoints
                        .scopes_supported
                        .iter()
                        .any(|scope| scope == "offline_access");
                }
                if endpoints.metadata_url.is_none() {
                    endpoints.metadata_url = Some(candidate.clone());
                }
                if endpoints.authorization_endpoint.is_some() {
                    break;
                }
            }
        }
    }
    let Some(authorization_endpoint) = endpoints.authorization_endpoint.clone() else {
        return Err(ApiError::validation(format!(
            "OAuth authorization endpoint is not configured for {provider}"
        )));
    };

    // Scopes: gallery widening fence, else requested/discovered.
    let scopes_hint: Vec<String> = method_defaults
        .get("scopesHint")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let is_gallery = gallery_method.is_some();
    let mut authorization_scopes: Vec<String> = if is_gallery {
        match &input.scopes {
            None => scopes_hint.clone(),
            Some(requested) => {
                let widened: Vec<String> = requested
                    .iter()
                    .filter(|scope| !scopes_hint.contains(scope))
                    .cloned()
                    .collect();
                if !widened.is_empty() {
                    let name = gallery_def
                        .as_ref()
                        .and_then(|def| def.get("name").and_then(Value::as_str))
                        .unwrap_or(&provider);
                    return Err(ApiError::bad_request(format!(
                        "Requested OAuth scopes are not allowed for {name}"
                    )));
                }
                requested.clone()
            }
        }
    } else {
        input
            .scopes
            .clone()
            .unwrap_or_else(|| endpoints.scopes_supported.clone())
    };
    if !is_gallery
        && endpoints.offline_access_supported
        && !authorization_scopes
            .iter()
            .any(|scope| scope == "offline_access")
    {
        authorization_scopes.push("offline_access".to_owned());
    }

    // Client resolution: env preconfigured, then stored manual.
    let provider_env = provider
        .to_uppercase()
        .replace(|ch: char| !ch.is_ascii_alphanumeric(), "_");
    let env_client_id = std::env::var(format!("PAPERCLIP_TOOL_OAUTH_{provider_env}_CLIENT_ID"))
        .ok()
        .filter(|text| !text.is_empty())
        .or_else(|| {
            std::env::var("PAPERCLIP_TOOL_OAUTH_CLIENT_ID")
                .ok()
                .filter(|text| !text.is_empty())
        });
    let stored_client_id = oauth_config
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let client_id = env_client_id.clone().or_else(|| stored_client_id.clone());
    let secret_required = gallery_method
        .as_ref()
        .and_then(|method| method.get("oauthClientSecretRequired"))
        .and_then(Value::as_bool)
        == Some(true);
    let client_secret_present =
        std::env::var(format!("PAPERCLIP_TOOL_OAUTH_{provider_env}_CLIENT_SECRET"))
            .ok()
            .filter(|text| !text.is_empty())
            .is_some()
            || std::env::var("PAPERCLIP_TOOL_OAUTH_CLIENT_SECRET")
                .ok()
                .filter(|text| !text.is_empty())
                .is_some()
            || oauth_config.get("clientSecretRef").is_some()
            || oauth_config.get("client_secret").is_some();
    if secret_required && !client_secret_present {
        return Err(ApiError::validation(
            "This app requires an OAuth client secret. Add it in the app setup before signing in.",
        ));
    }
    let Some(client_id) = client_id else {
        return Err(ApiError::validation(format!(
            "OAuth client id is not configured for {provider}"
        )));
    };
    if input.session_id.is_empty() {
        return Err(ApiError::forbidden(
            "OAuth sign-in requires an authenticated board session",
        ));
    }

    // State row (10-minute expiry, TS generic shape; subject
    // agent intentionally not persisted on the generic path).
    let now = time::OffsetDateTime::now_utc();
    let created_at = now
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let expires_at = (now + time::Duration::minutes(10))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    state
        .store
        .delete_expired_tool_oauth_states(company_id, &input.actor_user_id, &created_at)
        .await?;
    let verifier = random_token(48)?;
    let challenge = pkce_challenge(&verifier);
    let state_raw = random_token(32)?;
    let state_hash = crate::auth::sha256_hex(&state_raw);
    let provider_secrets = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let verifier_enc = provider_secrets
        .encrypt(&company_id.to_string(), &verifier)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let requested_scopes = if authorization_scopes.is_empty() {
        None
    } else {
        Some(authorization_scopes.join(" "))
    };
    state
        .store
        .insert_tool_oauth_state(&paperclip_db::NewToolOauthState {
            state_hash: state_hash.clone(),
            company_id,
            connection_id: conn.id,
            code_verifier_enc: verifier_enc,
            client_id: client_id.clone(),
            redirect_uri: input.redirect_uri.clone(),
            credential_policy: conn.credential_policy.clone(),
            created_by_user_id: input.actor_user_id.clone(),
            session_id: input.session_id.clone(),
            subject_user_id: subject_user_id.clone(),
            subject_agent_id: None,
            return_to: input.return_to.clone(),
            issue_id: input.issue_id.clone(),
            interaction_id: None,
            requested_scopes: requested_scopes.clone(),
            expires_at: expires_at.clone(),
            created_at: created_at.clone(),
        })
        .await?;

    // Stamp oauth binding onto connection config (final tx in TS).
    let resource = pick_default("resource")
        .or_else(|| config.get("url").and_then(Value::as_str).map(str::to_owned));
    let mut stamped_oauth = json_object(&conn.config);
    stamped_oauth.insert(
        "oauth".to_owned(),
        json!({
            "provider": provider,
            "authorizationUrl": authorization_endpoint,
            "tokenUrl": endpoints.token_endpoint,
            "registrationUrl": endpoints.registration_endpoint,
            "metadataUrl": endpoints.metadata_url,
            "scopes": authorization_scopes,
            "offlineAccessSupported": endpoints.offline_access_supported,
            "grantTypesSupported": Value::Null,
            "codeChallengeMethodsSupported": ["S256"],
            "tokenEndpointAuthMethodsSupported": Value::Null,
            "grantType": "authorization_code",
            "issuer": endpoints.issuer,
            "expectedIssuer": endpoints.issuer,
            "resource": resource.clone(),
            "clientId": client_id.clone(),
        }),
    );
    state
        .store
        .stamp_connection_oauth_config(
            company_id,
            conn.id,
            &Value::Object(stamped_oauth.clone()).to_string(),
            &Value::Object(stamped_oauth).to_string(),
            &rfc3339_now(),
        )
        .await?;

    // Authorization URL.
    let redirect_uri = input.redirect_uri.clone();
    let mut params: Vec<(String, String)> = vec![
        ("response_type".to_owned(), "code".to_owned()),
        ("client_id".to_owned(), client_id.clone()),
        ("redirect_uri".to_owned(), redirect_uri),
        ("state".to_owned(), state_raw.clone()),
        ("code_challenge".to_owned(), challenge.clone()),
        ("code_challenge_method".to_owned(), "S256".to_owned()),
    ];
    if let Some(resource_url) = &resource {
        params.push(("resource".to_owned(), resource_url.clone()));
    }
    if !authorization_scopes.is_empty() {
        params.push(("scope".to_owned(), authorization_scopes.join(" ")));
    }
    if provider == "google-workspace" {
        params.push(("enable_granular_consent".to_owned(), "true".to_owned()));
    }
    if !is_gallery
        && authorization_scopes
            .iter()
            .any(|scope| scope == "offline_access")
    {
        params.push(("prompt".to_owned(), "consent".to_owned()));
    }
    let separator = if authorization_endpoint.contains('?') {
        '&'
    } else {
        '?'
    };
    let encoded: Vec<String> = params
        .iter()
        .map(|(key, value)| {
            format!(
                "{}={}",
                urlencoding_component(key),
                urlencoding_component(value)
            )
        })
        .collect();
    let authorization_url = format!("{authorization_endpoint}{separator}{}", encoded.join("&"));
    Ok(json!({
        "authorizationUrl": authorization_url,
        "expiresAt": expires_at,
        "issuer": endpoints.issuer,
        "resource": resource,
    }))
}

// ----------------------------------------------------------------
// POST companies start-authorization
// ----------------------------------------------------------------

async fn companies_start_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path((raw_company, raw_connection)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let parsed = parse_start_body(body.as_ref())?;
    let company_id = parse_company(&raw_company)?;
    actor.require_board()?;
    actor
        .require_company(company_id)
        .map_err(|_| ApiError::not_found("Company not found"))?;
    let caller = board_user_text(&actor).unwrap_or_else(|| "local-board".to_owned());
    let membership = membership_of(&state, company_id, &caller).await?;
    require_active_non_viewer(membership.as_ref(), &actor)?;
    if parsed.subject_user_id != caller {
        return Err(ApiError::forbidden(
            "Board users may only authorize their own connection subject",
        ));
    }
    let conn = load_connection(&state, company_id, &raw_connection).await?;
    // assertToolConnectionAccess: manager/creator/grants.
    let manager =
        is_manager_quiet(&state, &actor, company_id, &caller, membership.as_ref()).await?;
    let creator = conn.created_by_user_id.as_deref() == Some(caller.as_str());
    let grants = state
        .store
        .list_tool_connection_grants(company_id, conn.id)
        .await?;
    let has_access = manager
        || creator
        || grants.iter().any(|grant| {
            grant.status == "active"
                && (grant.kind == "organization"
                    || (grant.kind == "user"
                        && grant.subject_user_id.as_deref() == Some(caller.as_str())))
        });
    if !has_access {
        return Err(ApiError::forbidden(
            "You need access to this connection before you can install it on an agent",
        ));
    }
    let redirect_uri = oauth_callback_url(&headers).ok_or_else(|| {
        ApiError::validation(
            "This Paperclip needs a browser-reachable HTTPS address (or loopback HTTP) before browser sign-in can start.",
        )
    })?;
    let session_id = session_stamp(&state, &headers, &caller).await;
    let result = start_oauth_core(
        &state,
        company_id,
        &conn,
        &StartCoreInput {
            redirect_uri,
            actor_user_id: caller.clone(),
            session_id,
            subject_user_id: Some(parsed.subject_user_id.clone()),
            scopes: parsed.scopes.clone(),
            return_to: parsed.return_to.clone(),
            issue_id: None,
        },
    )
    .await?;
    Ok(Json(json!({"url": result["authorizationUrl"]})).into_response())
}

// ----------------------------------------------------------------
// Run context (shared by agent start + token broker admission)
// ----------------------------------------------------------------

struct RunContext {
    issue_id: Option<Uuid>,
    responsible_user_id: String,
    invocation_source: String,
}

/// TS loadBrokerRunContext admission (no issuance on failure).
async fn load_run_context(
    state: &AppState,
    actor: &Actor,
    agent_id: Uuid,
    company_id: Uuid,
    run_id: Uuid,
) -> Result<RunContext, ApiError> {
    let run = state
        .store
        .get_broker_run_context(run_id)
        .await?
        .ok_or_else(|| {
            ApiError::forbidden("Agent run context does not match the authenticated actor")
        })?;
    if run.company_id != company_id || run.agent_id != agent_id {
        return Err(ApiError::forbidden(
            "Agent run context does not match the authenticated actor",
        ));
    }
    if run.status != "running" {
        return Err(ApiError::forbidden("Agent run is not active"));
    }
    let responsible = run
        .responsible_user_id
        .clone()
        .filter(|text| !text.is_empty())
        .or_else(|| match actor {
            Actor::Agent {
                responsible_user_id,
                ..
            } if !["", "unknown", crate::auth::EVERYBODY]
                .contains(&responsible_user_id.as_str()) =>
            {
                Some(responsible_user_id.clone())
            }
            _ => None,
        })
        .ok_or_else(|| {
            ApiError::forbidden("Agent run has no responsible user for delegated connection access")
        })?;
    let membership = membership_of(state, company_id, &responsible).await?;
    let authorized = matches!(
        &membership,
        Some(info) if info.status == "active" && info.role.as_deref() != Some("viewer") && info.role.is_some()
    );
    if !authorized {
        return Err(ApiError::forbidden(
            "Responsible user is no longer authorized for company write access",
        ));
    }
    Ok(RunContext {
        issue_id: run
            .issue_id
            .as_ref()
            .and_then(|text| Uuid::parse_str(text).ok()),
        responsible_user_id: responsible,
        invocation_source: run.invocation_source,
    })
}

// ----------------------------------------------------------------
// POST agents/me start-authorization (handoff only)
// ----------------------------------------------------------------

async fn agent_start_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_connection): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let parsed = parse_start_body(body.as_ref())?;
    let (agent_id, company_id, run_id) = match &actor {
        Actor::Agent {
            agent_id,
            company_id,
            run_id: Some(run_id),
            ..
        } => (*agent_id, *company_id, *run_id),
        _ => {
            return Err(ApiError::unauthorized(
                "Active agent run authentication required",
            ));
        }
    };
    let run_context = load_run_context(&state, &actor, agent_id, company_id, run_id).await?;
    let conn = load_connection(&state, company_id, &raw_connection).await?;
    if parsed.subject_user_id != run_context.responsible_user_id {
        return Err(ApiError::forbidden(
            "The agent run cannot start authorization for the requested user",
        ));
    }
    if conn.credential_policy == "per_user" {
        let has_grant = state
            .store
            .has_active_personal_tool_grant(company_id, conn.id, &run_context.responsible_user_id)
            .await?;
        let is_creator =
            conn.created_by_user_id.as_deref() == Some(run_context.responsible_user_id.as_str());
        if !has_grant && !is_creator {
            return Err(ApiError::forbidden(
                "Another user's personal account is not available for delegated management",
            ));
        }
    }
    // Google pending workspace-service selection rides the
    // handoff (TS saves it in tx before returning).
    if let Some(scopes) = &parsed.scopes
        && !scopes.is_empty()
    {
        let mut config = json_object(&conn.config);
        let mut pending = config
            .get("pendingWorkspaceServiceRequests")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        pending.insert(
            run_context.responsible_user_id.clone(),
            json!({"requestedScopes": scopes, "requestedAt": rfc3339_now()}),
        );
        config.insert(
            "pendingWorkspaceServiceRequests".to_owned(),
            Value::Object(pending),
        );
        let _ = state
            .store
            .update_tool_connection(
                company_id,
                conn.id,
                &paperclip_db::ToolConnectionPatch {
                    auth_kind: None,
                    name: None,
                    status: None,
                    enabled: None,
                    agent_instructions: None,
                    config: Some(Value::Object(config.clone()).to_string()),
                    transport_config: Some(Value::Object(config).to_string()),
                    credential_refs: None,
                    credential_secret_refs: None,
                    credential_policy: None,
                },
            )
            .await;
    }
    // Saved-setup path (TS agent branch; relative, no state row).
    let prefix = state
        .store
        .get_company(company_id)
        .await
        .ok()
        .filter(|company| !company.issue_prefix.is_empty())
        .map(|company| company.issue_prefix)
        .unwrap_or_else(|| company_id.to_string());
    let template_key = source_template_key(&state, &conn);
    let setup_path = if template_key.is_some() {
        let verb = if conn.status == "draft" {
            "resume"
        } else {
            "reconnect"
        };
        format!("/{prefix}/apps/connect?{verb}={}", conn.id)
    } else {
        format!("/{prefix}/apps/{}/permissions", conn.id)
    };
    Ok(Json(json!({
        "requiredUserAction": {
            "kind": "authenticate",
            "userId": run_context.responsible_user_id,
            "resource": {"type": "connection", "id": raw_connection, "companyId": company_id.to_string()},
            "setupPath": setup_path,
            "reason": "Authenticate the selected account and consent to the requested provider access.",
            "continuation": "Inspect this saved setup after the addressed user completes the required step.",
        },
        "url": setup_path,
    }))
    .into_response())
}

// ----------------------------------------------------------------
// POST agents/me token (broker)
// ----------------------------------------------------------------

struct TokenBody {
    subject_user_id: Option<String>,
    scopes: Vec<String>,
    requested_ttl_seconds: Option<i64>,
}

fn parse_token_body(body: Option<&Json<Value>>) -> Result<TokenBody, ApiError> {
    let invalid = || ApiError::bad_request("Validation error");
    let Some(Json(value)) = body else {
        return Err(invalid());
    };
    let object = value.as_object().ok_or_else(invalid)?;
    if object.keys().any(|key| {
        !matches!(
            key.as_str(),
            "subject" | "scope" | "requestedTtlSeconds" | "grantId"
        )
    }) {
        return Err(invalid());
    }
    // grantId is validated (guid) but IGNORED by the broker (OD-2).
    if let Some(grant) = object.get("grantId")
        && !grant.is_null()
        && grant
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
            .is_none()
    {
        return Err(invalid());
    }
    let subject_user_id = match object.get("subject") {
        None | Some(Value::Null) | Some(Value::String(_)) => None,
        Some(Value::Object(subject)) => {
            if subject.get("type").and_then(Value::as_str) == Some("user") {
                let user = subject
                    .get("userId")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                    .ok_or_else(invalid)?
                    .to_owned();
                Some(user)
            } else if subject.get("type").and_then(Value::as_str) == Some("app") {
                None
            } else {
                return Err(invalid());
            }
        }
        Some(_) => return Err(invalid()),
    };
    let scopes: Vec<String> = match object.get("scope") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(text)) => {
            if text.is_empty() || text.chars().count() > 500 {
                return Err(invalid());
            }
            vec![text.clone()]
        }
        Some(Value::Array(items)) => {
            if items.len() > 100 {
                return Err(invalid());
            }
            let mut out = Vec::new();
            for item in items {
                let text = item
                    .as_str()
                    .filter(|text| !text.is_empty() && text.chars().count() <= 240)
                    .ok_or_else(invalid)?;
                out.push(text.to_owned());
            }
            out
        }
        Some(_) => return Err(invalid()),
    };
    let requested_ttl_seconds = match object.get("requestedTtlSeconds") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .filter(|ttl| *ttl >= 1 && *ttl <= 86400)
            .map(Some)
            .ok_or_else(invalid),
        Some(_) => Err(invalid()),
    }?;
    Ok(TokenBody {
        subject_user_id,
        scopes,
        requested_ttl_seconds,
    })
}

fn broker_config(conn: &ToolConnectionRow) -> Map<String, Value> {
    let config = json_object(&conn.config);
    let transport = json_object(&conn.transport_config);
    let mut merged = transport
        .get("tokenBroker")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(broker) = config.get("tokenBroker").and_then(Value::as_object) {
        for (key, value) in broker {
            merged.insert(key.clone(), value.clone());
        }
    }
    if let Some(broker) = config.get("broker").and_then(Value::as_object) {
        for (key, value) in broker {
            merged.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
    merged
}

#[derive(Clone)]
struct IssuanceCtx {
    company_id: Uuid,
    application_id: Uuid,
    connection_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    issue_id: Option<Uuid>,
    responsible_user_id: String,
    path: String,
    requested_scope: Vec<String>,
    ttl_seconds: Option<i64>,
}

#[allow(clippy::too_many_arguments)]
async fn record_issuance(
    state: &AppState,
    ctx: &IssuanceCtx,
    outcome: &str,
    issued_scope: &[String],
    expires_at: Option<String>,
    token_hash: Option<String>,
    error_code: Option<&str>,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .record_connection_token_issuance(&paperclip_db::NewConnectionTokenIssuance {
            company_id: ctx.company_id,
            connection_id: ctx.connection_id,
            created_at: rfc3339_now(),
            outcome: outcome.to_owned(),
            path: ctx.path.clone(),
            application_id: Some(ctx.application_id),
            agent_id: Some(ctx.agent_id),
            run_id: Some(ctx.run_id),
            issue_id: ctx.issue_id,
            project_id: None,
            responsible_user_id: ctx.responsible_user_id.clone(),
            requested_scope: json!(ctx.requested_scope).to_string(),
            issued_scope: json!(issued_scope).to_string(),
            ttl_seconds: ctx.ttl_seconds,
            expires_at,
            token_hash,
            error_code: error_code.map(str::to_owned),
            metadata: details.to_string(),
        })
        .await
        .map_err(ApiError::from)?;
    state
        .store
        .log_activity(
            ctx.company_id,
            "agent",
            &ctx.agent_id.to_string(),
            if outcome == "success" {
                "connection_token.minted"
            } else {
                "connection_token.denied"
            },
            "tool_connection",
            &ctx.connection_id.to_string(),
            Some(ctx.agent_id),
            Some(ctx.run_id),
            &details,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

fn connection_name(conn: &ToolConnectionRow) -> String {
    conn.name.clone()
}

async fn agent_has_explicit_mint_profile_grant(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<bool, ApiError> {
    let mut profile_ids: Vec<Uuid> = Vec::new();
    for binding in state
        .store
        .list_bindings_for_company_scope(company_id)
        .await?
    {
        profile_ids.push(binding.profile_id);
    }
    for binding in state
        .store
        .list_bindings_for_agent_scope(company_id, agent_id)
        .await?
    {
        profile_ids.push(binding.profile_id);
    }
    profile_ids.dedup();
    let profiles = state.store.list_tool_profiles(company_id).await?;
    let active: HashSet<Uuid> = profiles
        .iter()
        .filter(|profile| profile.status == "active")
        .map(|profile| profile.id)
        .collect();
    let mut allowed = false;
    for profile_id in profile_ids {
        if !active.contains(&profile_id) {
            continue;
        }
        for entry in state.store.list_profile_entries(profile_id).await? {
            if entry.selector_type == "tool_name"
                && entry.tool_name.as_deref() == Some("connection_token.mint")
            {
                if entry.effect == "exclude" {
                    return Ok(false);
                }
                if entry.effect == "include" {
                    allowed = true;
                }
            }
        }
    }
    Ok(allowed)
}

async fn agent_token_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path(raw_connection): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let parsed = parse_token_body(body.as_ref())?;
    let (agent_id, company_id, run_id) = match &actor {
        Actor::Agent {
            agent_id,
            company_id,
            run_id,
            ..
        } => {
            let Some(run_id) = run_id else {
                return Err(ApiError::unauthorized("Agent run id required"));
            };
            (*agent_id, *company_id, *run_id)
        }
        _ => return Err(ApiError::unauthorized("Agent authentication required")),
    };
    if let Some(header_run) = headers
        .get("x-paperclip-run-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        && header_run != run_id.to_string()
    {
        return Err(ApiError::forbidden(
            "Run id header does not match agent token",
        ));
    }
    let run_context = load_run_context(&state, &actor, agent_id, company_id, run_id).await?;
    let conn = load_connection(&state, company_id, &raw_connection).await?;
    let application = state
        .store
        .get_tool_application(company_id, conn.application_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool connection not found"))?;
    let config = json_object(&conn.config);
    let slug = source_template_key(&state, &conn);
    // Early throws — NO issuance row (TS service.ts:61-75).
    if application.type_ == "paperclip_plugin"
        && let Some(plugin_id) = &application.plugin_id
    {
        let plugin = state.store.get_plugin_by_key(plugin_id).await;
        let available = matches!(plugin, Ok(Some(row)) if row.status == "ready");
        if !available {
            return Err(ApiError::not_found(
                "This connector is not available. Its plugin is disabled or no longer provides it.",
            ));
        }
    }
    if conn.connection_purpose == "ai" {
        return Err(ApiError::validation(
            "AI credentials are available only through the runtime resolver",
        ));
    }
    if slug.as_deref() == Some("browser-use") {
        return Err(ApiError::forbidden(
            "Browser Use credentials stay in the governed tool gateway and cannot be exported.",
        ));
    }
    if conn.transport == "plugin" {
        return Err(ApiError::forbidden(format!(
            "{} credentials stay in the governed tool gateway and cannot be exported.",
            connection_name(&conn)
        )));
    }
    if config.get("connectorKind").and_then(Value::as_str) == Some("rest_deployment") {
        return Err(ApiError::forbidden(
            "Deployment connection credentials stay in the governed tool gateway and cannot be exported.",
        ));
    }

    let broker = broker_config(&conn);
    let broker_enabled = broker.get("enabled").and_then(Value::as_bool) == Some(true);
    let requested_ttl: i64 = (parsed
        .requested_ttl_seconds
        .or_else(|| broker.get("defaultTtlSeconds").and_then(Value::as_i64))
        .or_else(|| broker.get("ttlSeconds").and_then(Value::as_i64))
        .unwrap_or(900))
    .clamp(1, 900);
    // Path inference (forced static when broker disabled; the
    // broker_not_enabled gate still fires first — OD-7).
    let explicit_path = broker
        .get("path")
        .and_then(Value::as_str)
        .filter(|path| matches!(*path, "exchange" | "oauth_access" | "static"))
        .or_else(|| {
            config
                .get("tokenPath")
                .and_then(Value::as_str)
                .filter(|path| matches!(*path, "exchange" | "oauth_access" | "static"))
        })
        .map(str::to_owned);
    let inferred_path = explicit_path.unwrap_or_else(|| {
        if slug.as_deref() == Some("pages")
            || broker.get("tokenUrl").and_then(Value::as_str).is_some()
            || broker
                .get("exchangeTokenUrl")
                .and_then(Value::as_str)
                .is_some()
            || config
                .get("tokenExchangeUrl")
                .and_then(Value::as_str)
                .is_some()
        {
            "exchange".to_owned()
        } else {
            "static".to_owned()
        }
    });
    let effective_path = if broker_enabled {
        inferred_path.clone()
    } else {
        "static".to_owned()
    };
    let ctx = IssuanceCtx {
        company_id,
        application_id: application.id,
        connection_id: conn.id,
        agent_id,
        run_id,
        issue_id: run_context.issue_id,
        responsible_user_id: run_context.responsible_user_id.clone(),
        path: effective_path.clone(),
        requested_scope: parsed.scopes.clone(),
        ttl_seconds: Some(requested_ttl),
    };
    // fail() equivalent: record issuance+audit, then throw.
    macro_rules! fail {
        ($status:expr, $msg:expr, $code:expr, $outcome:expr) => {{
            let _ = record_issuance(
                &state,
                &ctx,
                $outcome,
                &parsed.scopes,
                None,
                None,
                Some($code),
                json!({"path": effective_path, "outcome": $outcome, "runId": run_id.to_string(), "errorCode": $code}),
            )
            .await;
            return Err($status($msg));
        }};
    }

    // Install gate (recorded).
    let installs = state
        .store
        .list_installs_for_agent_scope(company_id, agent_id)
        .await?;
    if !installs
        .iter()
        .any(|install| install.connection_id == conn.id)
    {
        fail!(
            ApiError::forbidden,
            format!(
                "Connection {} must be installed for this agent before it can mint a token",
                connection_name(&conn)
            ),
            "installation_required",
            "denied"
        );
    }
    // Subject gate (recorded).
    if let Some(wanted) = &parsed.subject_user_id
        && *wanted != run_context.responsible_user_id
    {
        fail!(
            ApiError::forbidden,
            "The agent run cannot act as the requested user",
            "subject_not_permitted",
            "denied"
        );
    }
    let acting_user = run_context.responsible_user_id.clone();
    let autonomous = matches!(
        run_context.invocation_source.as_str(),
        "automation" | "timer"
    );
    // Grant resolution order (OD-1 dead delegation preserved).
    let all_grants = state
        .store
        .list_tool_connection_grants(company_id, conn.id)
        .await?;
    let mut grant: Option<&ConnectionGrantRow> = None;
    if conn.credential_policy == "per_agent" {
        let grant_ids: Vec<String> = all_grants.iter().map(|g| g.id.clone()).collect();
        let delegations = state
            .store
            .list_connection_grant_delegations(company_id, &grant_ids)
            .await?;
        let delegated_agents: HashSet<String> =
            delegations.iter().map(|d| d.agent_id.clone()).collect();
        let mut candidates: Vec<&ConnectionGrantRow> = all_grants
            .iter()
            .filter(|g| {
                g.kind == "agent"
                    && (g.subject_agent_id.as_deref() == Some(agent_id.to_string().as_str())
                        || g.subject_agent_id
                            .as_deref()
                            .map(|subject| delegated_agents.contains(subject))
                            .unwrap_or(false))
            })
            .collect();
        candidates.sort_by(|a, b| {
            let pref = |g: &ConnectionGrantRow| {
                (
                    g.status == "active",
                    g.subject_agent_id.as_deref() == Some(agent_id.to_string().as_str()),
                )
            };
            pref(b).cmp(&pref(a))
        });
        grant = candidates.into_iter().next();
        if grant.is_none() {
            fail!(
                ApiError::conflict,
                "This agent's dedicated authorization is required",
                "agent_authorization_required",
                "denied"
            );
        }
    } else if conn.credential_policy != "shared" {
        let owner_info = membership_of(&state, company_id, &acting_user).await?;
        if !matches!(&owner_info, Some(info) if info.status == "active") {
            fail!(
                ApiError::forbidden,
                "The personal grant owner is not an active company member",
                "grant_owner_membership_inactive",
                "denied"
            );
        }
        grant = all_grants.iter().find(|g| {
            g.kind == "user" && g.subject_user_id.as_deref() == Some(acting_user.as_str())
        });
        if grant.is_none() && conn.credential_policy == "per_user" && autonomous {
            // Delegation branch (unreachable parity, OD-1).
            let grant_ids: Vec<String> = all_grants.iter().map(|g| g.id.clone()).collect();
            let delegations = state
                .store
                .list_connection_grant_delegations(company_id, &grant_ids)
                .await?;
            let delegated: Vec<&ConnectionGrantRow> = delegations
                .iter()
                .filter(|d| d.agent_id == agent_id.to_string())
                .filter_map(|d| {
                    all_grants
                        .iter()
                        .find(|g| g.id == d.grant_id && g.kind == "user")
                })
                .collect();
            if delegated.len() > 1 {
                fail!(
                    ApiError::conflict,
                    "More than one delegated personal authorization matches this run",
                    "subject_not_permitted",
                    "denied"
                );
            }
            grant = delegated.into_iter().next();
        }
        if grant.is_none() && conn.credential_policy == "per_user" {
            fail!(
                ApiError::conflict,
                "User authorization is required",
                "user_authorization_required",
                "denied"
            );
        }
    }
    let inserted_grant;
    let grant: &ConnectionGrantRow = match grant {
        Some(grant) => grant,
        None => {
            // ensureDefaultOrganizationGrant equivalent.
            let existing = all_grants
                .iter()
                .find(|g| g.kind == "organization" && g.is_default && g.status == "active");
            match existing {
                Some(existing) => existing,
                None => {
                    inserted_grant = state
                        .store
                        .insert_connection_grant(
                            company_id,
                            conn.id,
                            "organization",
                            None,
                            None,
                            "{}",
                            &conn.credential_secret_refs,
                            true,
                            Some(&acting_user),
                            None,
                            &rfc3339_now(),
                        )
                        .await
                        .map_err(ApiError::from)?;
                    &inserted_grant
                }
            }
        }
    };
    // Post-selection checks (recorded).
    if grant.kind == "user"
        && let Some(owner) = &grant.subject_user_id
        && *owner != acting_user
    {
        let owner_info = membership_of(&state, company_id, owner).await?;
        if !matches!(&owner_info, Some(info) if info.status == "active") {
            fail!(
                ApiError::forbidden,
                "The delegated personal grant owner is not an active company member",
                "grant_owner_membership_inactive",
                "denied"
            );
        }
    }
    if grant.kind == "organization" {
        let acting_info = membership_of(&state, company_id, &acting_user).await?;
        let members = state
            .store
            .list_connection_grant_members(company_id, std::slice::from_ref(&grant.id))
            .await?;
        let in_audience = members
            .iter()
            .any(|member| member.subject_type == "user" && member.subject_id == acting_user);
        let audience_ok = matches!(&acting_info, Some(info) if info.status == "active")
            && (members.is_empty() || in_audience);
        if !audience_ok {
            fail!(
                ApiError::forbidden,
                "The acting user is not in this grant's audience",
                "grant_audience_denied",
                "denied"
            );
        }
    }
    if grant.status != "active" {
        let code = if grant.revoked_at.is_some() {
            "grant_revoked"
        } else {
            "needs_reauthorization"
        };
        fail!(
            ApiError::conflict,
            "The selected connection grant is not active",
            code,
            "denied"
        );
    }
    // Scoped secret-ref selection.
    let raw_refs: Vec<Value> = serde_json::from_str::<Value>(&grant.credential_secret_refs)
        .ok()
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let key_scope_of = |reference: &Value| -> Option<String> {
        reference
            .get("keyScope")
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let matching_scoped = raw_refs
        .iter()
        .filter(|reference| {
            key_scope_of(reference)
                .map(|scope| parsed.scopes.contains(&scope))
                .unwrap_or(false)
        })
        .count();
    let selected_refs: Vec<Value> = raw_refs
        .iter()
        .filter(|reference| {
            let scoped = key_scope_of(reference);
            match (matching_scoped > 0, scoped) {
                (true, None) => true,
                (true, Some(scope)) => parsed.scopes.contains(&scope),
                (false, None) => true,
                (false, Some(_)) => false,
            }
        })
        .cloned()
        .collect();
    if !conn.enabled || conn.status != "active" {
        fail!(
            ApiError::conflict,
            "Connection is not active",
            "connection_not_active",
            "denied"
        );
    }
    // Missing-secret health (selected refs must resolve).
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let mut missing_secret = false;
    for reference in &selected_refs {
        if let Some(secret_text) = reference.get("secretId").and_then(Value::as_str)
            && let Ok(secret_id) = Uuid::parse_str(secret_text)
        {
            match state.store.get_secret(secret_id).await {
                Ok(Some(_)) => {}
                _ => missing_secret = true,
            }
        }
    }
    let health_status = config
        .get("healthStatus")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if missing_secret
        || matches!(
            health_status.as_str(),
            "failed" | "error" | "missing_secret"
        )
    {
        fail!(
            ApiError::conflict,
            "Connection credential needs attention",
            "credential_revoked",
            "denied"
        );
    }
    // Broker gates (OD-7 order).
    if !broker_enabled {
        fail!(
            ApiError::forbidden,
            "Connection token broker is not enabled for this connection",
            "broker_not_enabled",
            "denied"
        );
    }
    let parent_scopes: Vec<String> = {
        let mut scopes: Vec<String> = raw_refs.iter().filter_map(key_scope_of).collect();
        scopes.dedup();
        scopes
    };
    let issued_scope: Vec<String> = if parsed.scopes.is_empty() {
        parent_scopes.clone()
    } else {
        parsed.scopes.clone()
    };
    if !parsed.scopes.is_empty()
        && (parent_scopes.is_empty()
            || parsed
                .scopes
                .iter()
                .any(|scope| !parent_scopes.contains(scope)))
    {
        fail!(
            ApiError::forbidden,
            "Requested token scope exceeds the connection parent scope",
            "scope_exceeds_parent",
            "denied"
        );
    }
    if !agent_has_explicit_mint_profile_grant(&state, company_id, agent_id).await? {
        fail!(
            ApiError::forbidden,
            "Connection token minting requires an explicit broker profile grant",
            "broker_mint_not_granted",
            "denied"
        );
    }
    let rate_limit: i64 = broker
        .get("rateLimitPerHour")
        .and_then(Value::as_i64)
        .unwrap_or(30);
    let window_start = (time::OffsetDateTime::now_utc() - time::Duration::hours(1))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let recent = state
        .store
        .count_successful_token_issuances_since(company_id, conn.id, agent_id, &window_start)
        .await?;
    if recent >= rate_limit {
        fail!(
            ApiError::too_many_requests,
            "Connection token mint rate limit exceeded",
            "rate_limited",
            "rate_limited"
        );
    }
    // Path refusals.
    if effective_path == "static" {
        let mut lease_ctx = ctx.clone();
        lease_ctx.ttl_seconds = None;
        record_issuance(
            &state,
            &lease_ctx,
            "use_env_lease",
            &issued_scope,
            None,
            None,
            Some("use_env_lease"),
            json!({"path": "static", "outcome": "use_env_lease", "runId": run_id.to_string(), "errorCode": "use_env_lease", "reason": "Connection uses durable static credentials; broker token delivery is refused."}),
        )
        .await?;
        return Ok((
            axum::http::StatusCode::CONFLICT,
            Json(json!({
                "status": "use_env_lease",
                "code": "use_env_lease",
                "connectionId": conn.id,
                "connection": {"id": conn.id, "uid": conn.uid},
                "grantId": grant.id,
                "path": "static",
                "message": "This connection uses static credentials. Use an audited environment lease projection instead.",
                "scope": issued_scope,
                "attribution": {
                    "agentId": agent_id,
                    "runId": run_id,
                    "issueId": run_context.issue_id,
                    "projectId": Value::Null,
                    "responsibleUserId": acting_user,
                },
            })),
        )
            .into_response());
    }
    if effective_path == "oauth_access" {
        fail!(
            ApiError::validation,
            "OAuth access-token projection is disabled; configure a short-lived exchange mint path instead",
            "oauth_access_projection_disabled",
            "denied"
        );
    }
    // Exchange path: responsible membership recheck (recorded
    // failure — OD-6 split), parent resolve, guarded mint.
    let recheck = membership_of(&state, company_id, &acting_user).await?;
    if !matches!(&recheck, Some(info) if info.status == "active" && info.role.as_deref() != Some("viewer"))
    {
        fail!(
            ApiError::forbidden,
            "Responsible user is no longer authorized for company write access",
            "responsible_user_unauthorized",
            "failure"
        );
    }
    let parent =
        resolve_parent_credential(&state, &provider, company_id, &broker, &selected_refs).await;
    let Some((parent_token, _parent_ref)) = parent else {
        fail!(
            ApiError::validation,
            "Connection token exchange requires a vault-backed parent credential",
            "parent_credential_missing",
            "failure"
        );
    };
    let of_connection = broker
        .get("tokenUrl")
        .and_then(Value::as_str)
        .or_else(|| broker.get("exchangeTokenUrl").and_then(Value::as_str))
        .or_else(|| config.get("tokenExchangeUrl").and_then(Value::as_str))
        .map(str::to_owned);
    // The sign-in goes there. Whoever made the connection chose the place.
    let person = grant.subject_user_id.as_deref();
    let is_by_right = crate::services::tool_servers::is_led_by_right(&state, &conn, person).await;
    if of_connection.is_some() && !is_by_right.map_err(ApiError::from)? {
        fail!(
            ApiError::forbidden,
            "Somebody who manages connections has to set where tokens are exchanged",
            "exchange_url_not_reviewed",
            "denied"
        );
    }
    let exchange_url = of_connection.or_else(|| {
        std::env::var("PAPERCLIP_PAGES_API_URL")
            .ok()
            .filter(|text| !text.is_empty())
            .map(|base| format!("{}/v1/tokens/exchange", base.trim_end_matches('/')))
    });
    let Some(exchange_url) = exchange_url else {
        fail!(
            ApiError::validation,
            "Connection token exchange URL is not configured",
            "exchange_url_missing",
            "failure"
        );
    };
    let protocol = broker
        .get("protocol")
        .and_then(Value::as_str)
        .or_else(|| config.get("exchangeProtocol").and_then(Value::as_str))
        .unwrap_or(if slug.as_deref() == Some("pages") {
            "pages"
        } else {
            "generic"
        })
        .to_owned();
    let allow_private = ssrf::allow_private_for(&state.config);
    let endpoint = match ssrf::guard_remote_endpoint(&exchange_url, allow_private).await {
        Ok(endpoint) => endpoint,
        Err(err) => return Err(err),
    };
    let client = ssrf::pinned_client(&endpoint)?;
    let actor_json = json!({
        "type": "agent",
        "id": agent_id.to_string(),
        "runId": run_id.to_string(),
        "onBehalfOf": format!("user:{acting_user}"),
    });
    let (request_headers, request_body) = if protocol == "rfc8693" {
        let mut params: Vec<(String, String)> = vec![
            (
                "grant_type".to_owned(),
                "urn:ietf:params:oauth:grant-type:token-exchange".to_owned(),
            ),
            ("subject_token".to_owned(), parent_token.clone()),
            (
                "subject_token_type".to_owned(),
                "urn:ietf:params:oauth:token-type:access_token".to_owned(),
            ),
            ("actor_token".to_owned(), {
                use base64::Engine as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(actor_json.to_string())
            }),
            (
                "actor_token_type".to_owned(),
                "urn:ietf:params:oauth:token-type:access_token".to_owned(),
            ),
        ];
        if let Some(audience) = broker.get("audience").and_then(Value::as_str) {
            params.push(("audience".to_owned(), audience.to_owned()));
        }
        if !issued_scope.is_empty() {
            params.push(("scope".to_owned(), issued_scope.join(" ")));
        }
        let encoded: Vec<String> = params
            .iter()
            .map(|(key, value)| {
                format!(
                    "{}={}",
                    urlencoding_component(key),
                    urlencoding_component(value)
                )
            })
            .collect();
        (
            vec![(
                reqwest::header::CONTENT_TYPE,
                reqwest::header::HeaderValue::from_static("application/x-www-form-urlencoded"),
            )],
            encoded.join("&"),
        )
    } else {
        let auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {parent_token}"))
            .map_err(|_| ApiError::internal("invalid parent credential"))?;
        let body = if protocol == "pages" {
            let namespace = issued_scope
                .first()
                .map(|scope| scope.split(':').nth(1).unwrap_or(scope.as_str()))
                .unwrap_or("default");
            json!({
                "namespace": namespace,
                "ttlSeconds": requested_ttl,
                "actions": ["publish"],
                "actor": actor_json,
            })
        } else {
            json!({
                "scope": issued_scope.join(" "),
                "ttlSeconds": requested_ttl,
                "actor": actor_json,
            })
        };
        (
            vec![
                (reqwest::header::AUTHORIZATION, auth),
                (
                    reqwest::header::CONTENT_TYPE,
                    reqwest::header::HeaderValue::from_static("application/json"),
                ),
            ],
            body.to_string(),
        )
    };
    let (status, _resp_headers, bytes) = ssrf::guarded_request(
        &client,
        reqwest::Method::POST,
        &endpoint.url,
        &request_headers,
        Some(request_body),
        256 * 1024,
    )
    .await?;
    let upstream: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    if !(200..300).contains(&status) {
        let upstream_code = upstream
            .get("code")
            .or_else(|| upstream.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("upstream_error")
            .to_owned();
        let (err, code, outcome) = if upstream_code == "parent_revoked" {
            (
                ApiError::conflict("Connection token exchange failed"),
                "credential_revoked",
                "failure",
            )
        } else if matches!(status, 401 | 403) {
            (
                ApiError::conflict("Connection token exchange failed"),
                "upstream_error",
                "upstream_error",
            )
        } else {
            (
                ApiError::internal("Connection token exchange failed"),
                "upstream_error",
                "upstream_error",
            )
        };
        let _ = record_issuance(
            &state,
            &ctx,
            outcome,
            &issued_scope,
            None,
            None,
            Some(code),
            json!({"path": effective_path, "outcome": outcome, "runId": run_id.to_string(), "errorCode": code}),
        )
        .await;
        return Err(err);
    }
    let minted_token = upstream
        .get("token")
        .or_else(|| upstream.get("access_token"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let Some(minted_token) = minted_token else {
        fail!(
            ApiError::internal,
            "Connection token exchange did not return a token",
            "upstream_token_missing",
            "upstream_error"
        );
    };
    let now = time::OffsetDateTime::now_utc();
    let expires_at_dt = parse_upstream_expiry(&upstream, now, requested_ttl);
    let expires_at = expires_at_dt
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default();
    let effective_ttl = (((expires_at_dt - now).whole_seconds()) as i64).clamp(1, 900);
    let token_hash = crate::auth::sha256_hex(&minted_token);
    let minted_scope: Vec<String> = match upstream.get("scope") {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => {
            text.split_whitespace().map(str::to_owned).collect()
        }
        _ => issued_scope.clone(),
    };
    let token_type = upstream
        .get("token_type")
        .and_then(Value::as_str)
        .unwrap_or("Bearer")
        .to_owned();
    let mut success_ctx = ctx.clone();
    success_ctx.ttl_seconds = Some(effective_ttl);
    record_issuance(
        &state,
        &success_ctx,
        "success",
        &minted_scope,
        Some(expires_at.clone()),
        Some(token_hash.clone()),
        None,
        json!({"path": "exchange", "outcome": "success", "runId": run_id.to_string(), "tokenRef": token_hash, "tokenType": token_type, "ttlSeconds": effective_ttl, "scopeCount": minted_scope.len()}),
    )
    .await?;
    let tenant_id = json_object(&grant.provider_tenant)
        .get("externalId")
        .cloned()
        .unwrap_or(Value::Null);
    let mut response = json!({
        "status": "minted",
        "connectionId": conn.id,
        "connection": {"id": conn.id, "uid": conn.uid},
        "grantId": grant.id,
        "path": "exchange",
        "token": minted_token,
        "tokenType": token_type,
        "expiresAt": expires_at,
        "ttlSeconds": effective_ttl,
        "scope": minted_scope,
        "attribution": {
            "agentId": agent_id,
            "runId": run_id,
            "issueId": run_context.issue_id,
            "projectId": Value::Null,
            "responsibleUserId": acting_user,
        },
    });
    if tenant_id != Value::Null {
        response["providerTenantId"] = tenant_id;
    }
    let mut resp = Json(response).into_response();
    resp.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(resp)
}

fn parse_upstream_expiry(
    upstream: &Value,
    now: time::OffsetDateTime,
    requested_ttl: i64,
) -> time::OffsetDateTime {
    for key in ["expiresAt", "expires_at"] {
        if let Some(text) = upstream.get(key).and_then(Value::as_str)
            && let Ok(parsed) =
                time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
        {
            return parsed;
        }
    }
    if let Some(secs) = upstream.get("expires_in").and_then(Value::as_i64)
        && secs > 0
    {
        return now + time::Duration::seconds(secs.min(requested_ttl));
    }
    now + time::Duration::seconds(requested_ttl)
}

/// Parent credential selection (TS findBrokerCredentialRef):
/// configured configPath → preferred secret refs → header refs.
/// Returns (plaintext, config_path).
async fn resolve_parent_credential(
    state: &AppState,
    provider: &std::sync::Arc<dyn crate::services::secrets::SecretProvider>,
    company_id: Uuid,
    broker: &Map<String, Value>,
    selected_refs: &[Value],
) -> Option<(String, String)> {
    let configured_paths: Vec<String> = [
        "parentCredentialConfigPath",
        "credentialConfigPath",
        "secretConfigPath",
    ]
    .iter()
    .filter_map(|key| broker.get(*key).and_then(Value::as_str).map(str::to_owned))
    .collect();
    let excluded = |path: &str| {
        matches!(
            path,
            "oauth.access_token" | "oauth.refresh_token" | "oauth.client_secret"
        )
    };
    let mut chosen: Option<Value> = None;
    for path in &configured_paths {
        if let Some(reference) = selected_refs.iter().find(|reference| {
            reference.get("configPath").and_then(Value::as_str) == Some(path.as_str())
        }) {
            chosen = Some(reference.clone());
            break;
        }
    }
    if chosen.is_none() {
        let candidates: Vec<&Value> = selected_refs
            .iter()
            .filter(|reference| {
                reference
                    .get("configPath")
                    .and_then(Value::as_str)
                    .map(|path| !excluded(path))
                    .unwrap_or(false)
            })
            .collect();
        for preferred in ["credentials.deploy_token", "pages.deploy_token"] {
            if let Some(reference) = candidates.iter().find(|reference| {
                reference.get("configPath").and_then(Value::as_str) == Some(preferred)
            }) {
                chosen = Some((*reference).clone());
                break;
            }
        }
        if chosen.is_none()
            && let Some(reference) = candidates.first()
        {
            chosen = Some((*reference).clone());
        }
    }
    let reference = chosen?;
    let secret_id = Uuid::parse_str(reference.get("secretId").and_then(Value::as_str)?).ok()?;
    let row = state.store.get_secret(secret_id).await.ok()??;
    if row.company_id != company_id {
        return None;
    }
    let plaintext = provider
        .decrypt(&company_id.to_string(), &row.ciphertext)
        .ok()?;
    let config_path = reference
        .get("configPath")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Some((plaintext, config_path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};
    use paperclip_domain::{AdapterType, AgentRole};
    use std::sync::Arc;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w310-route-test-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::now_v7()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, cid: Uuid, run_id: Option<Uuid>, responsible: &str) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: responsible.to_owned(),
            run_id,
            relayed_human_user_id: None,
        }
    }

    async fn respond(result: Result<Response, ApiError>) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn host_header() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::header::HeaderValue::from_static("127.0.0.1:3100"),
        );
        headers
    }

    async fn spawn_stub<F>(handler: F) -> u16
    where
        F: Fn(&str) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind stub");
        let port = listener.local_addr().expect("addr").port();
        let handler = Arc::new(handler);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let handler = handler.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
                    let mut buf = vec![0u8; 65536];
                    let mut received: Vec<u8> = Vec::new();
                    loop {
                        match tokio::time::timeout(
                            std::time::Duration::from_secs(2),
                            stream.read(&mut buf),
                        )
                        .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                            Ok(Ok(n)) => {
                                received.extend_from_slice(&buf[..n]);
                                let text = String::from_utf8_lossy(&received);
                                if let Some(idx) = text.find("\r\n\r\n") {
                                    let head = &text[..idx];
                                    let body_len: usize = head
                                        .lines()
                                        .find_map(|line| {
                                            line.to_lowercase()
                                                .strip_prefix("content-length:")
                                                .and_then(|value| value.trim().parse().ok())
                                        })
                                        .unwrap_or(0);
                                    if received.len() >= idx + 4 + body_len {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&received).into_owned();
                    // Handlers see the full request (headers+body):
                    // the exchange parent credential rides a header.
                    let (status, extra, payload) = handler(&text);
                    let mut response = format!(
                        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                        payload.len()
                    );
                    for (name, value) in &extra {
                        response.push_str(&format!("{name}: {value}\r\n"));
                    }
                    response.push_str("\r\n");
                    response.push_str(&payload);
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        port
    }

    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        creator: Option<Uuid>,
        policy: &str,
        config: Value,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-w310-{}", Uuid::now_v7())),
                    name: format!("App {}", Uuid::now_v7()),
                    type_: "mcp_http".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("app");
        let conn_id = Uuid::now_v7();
        let conn = state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: conn_id,
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {}", Uuid::now_v7()),
                    uid: format!("conn/w310-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_owned(),
                    connection_purpose: "tool".to_owned(),
                    ownership: "customer".to_owned(),
                    transport: "mcp_remote".to_owned(),
                    auth_kind: "oauth".to_owned(),
                    credential_policy: policy.to_owned(),
                    status: "active".to_owned(),
                    enabled: true,
                    agent_instructions: None,
                    config: config.to_string(),
                    transport_config: config.to_string(),
                    credential_refs: "[]".to_owned(),
                    credential_secret_refs: "[]".to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: creator.map(|id| id.to_string()),
                },
            )
            .await
            .expect("connection");
        (app.id, conn.id)
    }

    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        responsible: &str,
        status: &str,
    ) -> Uuid {
        let run_id = Uuid::now_v7();
        let stamp = "2026-06-01T12:00:00.000Z";
        sqlx::query(
            "INSERT INTO heartbeat_runs \
             (id, company_id, agent_id, status, responsible_user_id, invocation_source, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'on_demand', ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(status)
        .bind(responsible)
        .bind(stamp)
        .bind(stamp)
        .execute(state.store.pool())
        .await
        .expect("run seed");
        run_id
    }

    async fn seed_agent(state: &AppState, cid: Uuid) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                "Broker Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    }

    async fn issuance_rows(
        state: &AppState,
        conn: Uuid,
    ) -> Vec<(String, Option<String>, Option<String>)> {
        sqlx::query_as::<_, (String, Option<String>, Option<String>)>(
            "SELECT outcome, error_code, token_hash FROM connection_token_issuances \
             WHERE connection_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(conn.to_string())
        .fetch_all(state.store.pool())
        .await
        .expect("issuance rows")
    }

    #[tokio::test]
    async fn companies_start_happy_and_guards() {
        let port_cell = std::sync::Arc::new(std::sync::atomic::AtomicU16::new(0));
        let cell = port_cell.clone();
        let port = spawn_stub(move |body: &str| {
            let port = cell.load(std::sync::atomic::Ordering::SeqCst);
            if body.contains(".well-known") {
                (
                    200,
                    vec![],
                    format!(
                        "{{\"authorization_endpoint\":\"http://127.0.0.1:{port}/authorize\",\"token_endpoint\":\"http://127.0.0.1:{port}/token\",\"issuer\":\"http://127.0.0.1:{port}\"}}"
                    ),
                )
            } else {
                (404, vec![], "{}".to_owned())
            }
        })
        .await;
        port_cell.store(port, std::sync::atomic::Ordering::SeqCst);
        let state = local_state().await;
        let cid = seed_company(&state, "W310A").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW310").await;
        let (_app, conn) = seed_connection(
            &state,
            cid,
            Some(owner),
            "shared",
            json!({
                "url": format!("http://127.0.0.1:{port}/mcp"),
                "oauth": {"clientId": "cid-123"},
            }),
        )
        .await;
        let call = |state: &AppState, subject: Uuid| {
            let state = state.clone();
            async move {
                respond(
                    companies_start_handler(
                        State(state),
                        session_board(owner, vec![cid]),
                        host_header(),
                        Path((cid.to_string(), conn.to_string())),
                        Some(Json(json!({"subjectUserId": subject.to_string()}))),
                    )
                    .await,
                )
                .await
            }
        };
        // Subject mismatch → 403 verbatim.
        let (status, body) = call(&state, Uuid::now_v7()).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Board users may only authorize their own connection subject"
        );

        let (status, body) = call(&state, owner).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let url = body["url"].as_str().expect("url");
        assert!(url.contains("/authorize?"), "{url}");
        assert!(url.contains("code_challenge="), "{url}");
        assert!(url.contains("state="), "{url}");
        let state_param = url
            .split("state=")
            .nth(1)
            .and_then(|rest| rest.split('&').next())
            .expect("state param");
        let row = state
            .store
            .get_tool_oauth_state(&crate::auth::sha256_hex(state_param))
            .await
            .expect("state row read")
            .expect("state row");
        assert_eq!(
            row.subject_user_id.as_deref(),
            Some(owner.to_string().as_str())
        );
        assert_eq!(row.client_id, "cid-123");
        assert!(
            row.redirect_uri.ends_with("/api/tools/oauth/callback"),
            "{}",
            row.redirect_uri
        );
    }

    #[tokio::test]
    async fn agent_start_handoff_and_401() {
        let state = local_state().await;
        let cid = seed_company(&state, "W310B").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW310B").await;
        let agent_id = seed_agent(&state, cid).await;
        let run_id = seed_run(&state, cid, agent_id, &owner.to_string(), "running").await;
        let (_app, conn) = seed_connection(&state, cid, Some(owner), "per_user", json!({})).await;
        // Active personal grant for the responsible user.
        state
            .store
            .insert_connection_grant(
                cid,
                conn,
                "user",
                Some(&owner.to_string()),
                None,
                "{}",
                "[]",
                false,
                Some(&owner.to_string()),
                None,
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("personal grant");

        // No run id on the actor → 401 verbatim.
        let (status, body) = respond(
            agent_start_handler(
                State(state.clone()),
                agent_actor(agent_id, cid, None, &owner.to_string()),
                Path(conn.to_string()),
                Some(Json(json!({"subjectUserId": owner.to_string()}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "Active agent run authentication required");

        // Subject mismatch → 403 subject_not_permitted text.
        let (status, body) = respond(
            agent_start_handler(
                State(state.clone()),
                agent_actor(agent_id, cid, Some(run_id), &owner.to_string()),
                Path(conn.to_string()),
                Some(Json(json!({"subjectUserId": Uuid::now_v7().to_string()}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "The agent run cannot start authorization for the requested user"
        );

        // Happy handoff.
        let (status, body) = respond(
            agent_start_handler(
                State(state.clone()),
                agent_actor(agent_id, cid, Some(run_id), &owner.to_string()),
                Path(conn.to_string()),
                Some(Json(json!({"subjectUserId": owner.to_string()}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["requiredUserAction"]["kind"], "authenticate");
        assert_eq!(body["requiredUserAction"]["userId"], owner.to_string());
        assert_eq!(
            body["requiredUserAction"]["resource"]["id"],
            conn.to_string()
        );
        assert_eq!(body["url"], body["requiredUserAction"]["setupPath"]);
        // Handoff created NO oauth state rows.
        let states: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_oauth_states")
            .fetch_one(state.store.pool())
            .await
            .expect("state count");
        assert_eq!(states, 0);
    }

    #[tokio::test]
    async fn token_route_guards_and_gates() {
        let state = local_state().await;
        let cid = seed_company(&state, "W310C").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW310C").await;
        let agent_id = seed_agent(&state, cid).await;
        let run_id = seed_run(&state, cid, agent_id, &owner.to_string(), "running").await;
        let (_app, conn) = seed_connection(&state, cid, Some(owner), "shared", json!({})).await;
        let actor = agent_actor(agent_id, cid, Some(run_id), &owner.to_string());
        let call = |state: &AppState, actor: Actor, headers: HeaderMap, body: Value| {
            let state = state.clone();
            async move {
                respond(
                    agent_token_handler(
                        State(state),
                        actor,
                        headers,
                        Path(conn.to_string()),
                        Some(Json(body)),
                    )
                    .await,
                )
                .await
            }
        };

        // Board actor → 401 Agent authentication required.
        let (status, body) = call(
            &state,
            session_board(owner, vec![cid]),
            host_header(),
            json!({}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "Agent authentication required");

        // Agent without run id → 401 run_id_required text.
        let (status, body) = call(
            &state,
            agent_actor(agent_id, cid, None, &owner.to_string()),
            host_header(),
            json!({}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "Agent run id required");

        // Header mismatch → 403.
        let mut headers = host_header();
        headers.insert(
            axum::http::header::HeaderName::from_static("x-paperclip-run-id"),
            axum::http::header::HeaderValue::from_static("00000000-0000-7000-8000-000000000000"),
        );
        let (status, body) = call(&state, actor.clone(), headers, json!({})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Run id header does not match agent token");

        // No install → 403 + recorded issuance denied/installation_required.
        let (status, body) = call(&state, actor.clone(), host_header(), json!({})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("must be installed for this agent"),
            "{body}"
        );
        let rows = issuance_rows(&state, conn).await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].0, "denied");
        // row tuple is (outcome, error_code, token_hash) via SELECT order below fix:
        assert_eq!(rows[0].1.as_deref(), Some("installation_required"));

        // Install company-wide → next gate: broker_not_enabled.
        sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_at) \
             VALUES (?, ?, ?, 'company', ?, '2026-06-01T12:00:00.000Z')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(cid.to_string())
        .execute(state.store.pool())
        .await
        .expect("install seed");
        let (status, body) = call(&state, actor.clone(), host_header(), json!({})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Connection token broker is not enabled for this connection"
        );
        let rows = issuance_rows(&state, conn).await;
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert_eq!(rows[1].1.as_deref(), Some("broker_not_enabled"));
    }

    #[tokio::test]
    async fn token_static_lease_and_exchange() {
        // Exchange stub: generic mint returning a child token.
        let port = spawn_stub(|body: &str| {
            if body.contains("parent-secret-value") {
                (
                    200,
                    vec![],
                    json!({"token": "child-token-1", "expires_in": 5000, "scope": "production"})
                        .to_string(),
                )
            } else {
                (503, vec![], json!({"error": "boom"}).to_string())
            }
        })
        .await;
        let state = local_state().await;
        let cid = seed_company(&state, "W310D").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW310D").await;
        let agent_id = seed_agent(&state, cid).await;
        let run_id = seed_run(&state, cid, agent_id, &owner.to_string(), "running").await;
        let exchange_url = format!("http://127.0.0.1:{port}/exchange");
        let (_app, conn) = seed_connection(
            &state,
            cid,
            Some(owner),
            "shared",
            json!({"tokenBroker": {"enabled": true, "tokenUrl": exchange_url}}),
        )
        .await;
        sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_at) \
             VALUES (?, ?, ?, 'company', ?, '2026-06-01T12:00:00.000Z')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(cid.to_string())
        .execute(state.store.pool())
        .await
        .expect("install seed");
        // Parent secret + org grant with scoped ref.
        let provider = crate::services::secrets::global_provider(&state.config).expect("provider");
        let ciphertext = provider
            .encrypt(&cid.to_string(), "parent-secret-value")
            .expect("encrypt");
        let secret_id = state
            .store
            .create_secret(
                cid,
                "deploy_token",
                "company",
                &ciphertext,
                Some(&owner.to_string()),
            )
            .await
            .expect("secret");
        let refs = json!([{"secretId": secret_id.to_string(), "configPath": "credentials.deploy_token", "keyScope": "production"}]);
        state
            .store
            .insert_connection_grant(
                cid,
                conn,
                "organization",
                None,
                None,
                "{}",
                &refs.to_string(),
                true,
                Some(&owner.to_string()),
                None,
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("org grant");
        let actor = agent_actor(agent_id, cid, Some(run_id), &owner.to_string());
        let call = |state: &AppState, body: Value| {
            let state = state.clone();
            let actor = actor.clone();
            async move {
                respond(
                    agent_token_handler(
                        State(state),
                        actor,
                        host_header(),
                        Path(conn.to_string()),
                        Some(Json(body)),
                    )
                    .await,
                )
                .await
            }
        };

        // No explicit profile grant yet → 403 broker_mint_not_granted.
        let (status, body) = call(&state, json!({"scope": ["production"]})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Connection token minting requires an explicit broker profile grant"
        );

        // Widened scope → 403 scope_exceeds_parent (fires before profile).
        let (status, body) = call(&state, json!({"scope": ["bogus"]})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Requested token scope exceeds the connection parent scope"
        );

        // Seed explicit profile grant (company binding + include entry).
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: "broker-mint".to_owned(),
                    name: "Broker Mint".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "tool_name".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: None,
                        tool_name: Some("connection_token.mint".to_owned()),
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("profile");
        state
            .store
            .create_profile_binding(
                cid,
                profile.id,
                "company",
                &cid.to_string(),
                0,
                &json!({}),
                None,
                Some(&owner.to_string()),
            )
            .await
            .expect("binding");

        // Happy exchange mint (TTL clamped 5000 → 900).
        let (status, body) = call(
            &state,
            json!({"scope": ["production"], "requestedTtlSeconds": 5000}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["status"], "minted");
        assert_eq!(body["token"], "child-token-1");
        assert_eq!(body["ttlSeconds"], 900);
        assert_eq!(body["scope"], json!(["production"]));
        assert_eq!(body["attribution"]["responsibleUserId"], owner.to_string());
        let rows = issuance_rows(&state, conn).await;
        let success = rows
            .iter()
            .find(|row| row.0 == "success")
            .expect("success row");
        assert_eq!(
            success.2.as_deref(),
            Some(crate::auth::sha256_hex("child-token-1").as_str())
        );
        assert!(
            !format!("{body}").contains("parent-secret-value"),
            "parent leaked: {body}"
        );

        // Somebody who does not manage connections said where the exchange is.
        sqlx::query("UPDATE tool_connections SET created_by_user_id = 'gone' WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("another maker");
        let (status, body) = call(&state, json!({"scope": ["production"]})).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        let rows = issuance_rows(&state, conn).await;
        assert_eq!(rows.iter().filter(|row| row.0 == "success").count(), 1);
    }

    #[tokio::test]
    async fn token_static_use_env_lease() {
        let state = local_state().await;
        let cid = seed_company(&state, "W310E").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW310E").await;
        let agent_id = seed_agent(&state, cid).await;
        let run_id = seed_run(&state, cid, agent_id, &owner.to_string(), "running").await;
        // Broker enabled but no tokenUrl → inferred static path.
        let (_app, conn) = seed_connection(
            &state,
            cid,
            Some(owner),
            "shared",
            json!({"tokenBroker": {"enabled": true}}),
        )
        .await;
        sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_at) \
             VALUES (?, ?, ?, 'company', ?, '2026-06-01T12:00:00.000Z')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(cid.to_string())
        .execute(state.store.pool())
        .await
        .expect("install seed");
        // Profile grant so gates pass through to the static return.
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: "broker-mint-static".to_owned(),
                    name: "Broker Mint Static".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "tool_name".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: None,
                        tool_name: Some("connection_token.mint".to_owned()),
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("profile");
        state
            .store
            .create_profile_binding(
                cid,
                profile.id,
                "company",
                &cid.to_string(),
                0,
                &json!({}),
                None,
                Some(&owner.to_string()),
            )
            .await
            .expect("binding");
        let (status, body) = respond(
            agent_token_handler(
                State(state.clone()),
                agent_actor(agent_id, cid, Some(run_id), &owner.to_string()),
                host_header(),
                Path(conn.to_string()),
                Some(Json(json!({}))),
            )
            .await,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT, "{body}");
        assert_eq!(body["status"], "use_env_lease");
        assert_eq!(body["path"], "static");
        let rows = issuance_rows(&state, conn).await;
        assert!(rows.iter().any(|row| row.0 == "use_env_lease"), "{rows:?}");
    }
}
