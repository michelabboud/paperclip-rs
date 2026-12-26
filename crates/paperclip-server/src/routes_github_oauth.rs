//! GitHub sign-in (W3-01; plan
//! `docs/plans/parity/w3-01-github-sign-in.md`, contract
//! `docs/plans/2026-12-14-github-sign-in-contract.md` slices
//! 1+2). Renewal (slice 3) and grant use (slice 4) belong to
//! W3-10. Secrets are stored only encrypted; GitHub error
//! descriptions are never shown — codes map to fixed house
//! texts. No redirects are followed; response bodies are
//! size-bounded on every status.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post, put};
use base64::Engine as _;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_chat_slack_app::{AGAIN, comes_from_elsewhere};
use crate::routes_cimd::{CALLBACK_PATH, is_loopback_hostname, resolve_base};
use crate::routes_tool_access_handoff::start_sign_in;
use crate::services::app_sign_in::{Returning, pinned_of};
use crate::services::secrets::global_provider;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/tool-connections/{connection_id}/oauth-client",
            put(put_oauth_client_handler),
        )
        .route(
            "/api/tools/oauth/{connection_id}/start",
            post(start_oauth_handler),
        )
        .route(
            crate::routes_cimd::CALLBACK_PATH,
            get(oauth_callback_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants",
            get(list_grants_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/{grant_id}/members",
            put(put_grant_members_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/{grant_id}",
            axum::routing::delete(delete_grant_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/installations",
            post(create_installation_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/{grant_id}/delegations",
            post(create_delegation_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/{grant_id}/delegations/{delegation_id}",
            axum::routing::delete(delete_delegation_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/grants/{grant_id}/shared-agents",
            put(put_shared_agents_handler),
        )
}

pub(crate) const BODY_CAP: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum GitHubHttpError {
    /// Connection never opened, so that nothing was sent.
    NotOpened,
    /// Timed out / transport failure.
    Transport,
    /// Body exceeded the cap.
    TooLarge,
    /// 3xx answer (redirects are never followed).
    Redirect,
    /// Provider answered with an `error` field (any status) or
    /// a non-2xx status. `code` is the raw GitHub error code
    /// (allowlisted before display mapping).
    Provider { status: u16, code: Option<String> },
    /// Body was not the expected JSON shape.
    Malformed,
}

impl GitHubHttpError {
    // Route handlers deliberately never surface provider
    // text; pinned by tests.
    #[allow(dead_code)]
    pub(crate) fn house_text(&self) -> &'static str {
        match self {
            GitHubHttpError::NotOpened | GitHubHttpError::Transport => {
                "GitHub could not be reached. Try again shortly."
            }
            GitHubHttpError::TooLarge => "GitHub returned an oversized response.",
            GitHubHttpError::Redirect => "GitHub redirected the request, which is not allowed.",
            GitHubHttpError::Malformed => "GitHub returned an unexpected response.",
            GitHubHttpError::Provider { code, .. } => match code.as_deref() {
                Some("bad_verification_code") => {
                    "GitHub rejected the authorization code. Start the sign-in again."
                }
                Some("incorrect_client_credentials") => {
                    "GitHub rejected the app credentials. Check the client secret."
                }
                Some("application_suspended") => "The GitHub app is suspended.",
                Some("bad_refresh_token") => "GitHub rejected the refresh token.",
                _ => "GitHub refused the sign-in request.",
            },
        }
    }
}

/// Bounded all-status JSON request: 3xx fails, body is capped
/// on every status, and a JSON `error` field fails under any
/// status (contract GitHub rules). Descriptions never read.
async fn github_request_json(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    body: Option<String>,
) -> Result<Value, GitHubHttpError> {
    let mut request = client.request(method, url);
    for (name, value) in headers {
        request = request.header(name.clone(), value.clone());
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let mut response = request.send().await.map_err(|err| {
        if err.is_connect() {
            GitHubHttpError::NotOpened
        } else {
            GitHubHttpError::Transport
        }
    })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(GitHubHttpError::Redirect);
    }
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| GitHubHttpError::Transport)?;
        let Some(chunk) = chunk else { break };
        if chunk.len() > BODY_CAP.saturating_sub(bytes.len()) {
            return Err(GitHubHttpError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    let parsed: Value = match serde_json::from_slice(&bytes) {
        Ok(parsed) => parsed,
        // Too many at once, however it says so: nothing was done.
        Err(_) if status == reqwest::StatusCode::TOO_MANY_REQUESTS => json!({}),
        Err(_) => return Err(GitHubHttpError::Malformed),
    };
    if let Some(code) = parsed.get("error").and_then(Value::as_str) {
        return Err(GitHubHttpError::Provider {
            status: status.as_u16(),
            code: Some(code.to_owned()),
        });
    }
    if !status.is_success() {
        return Err(GitHubHttpError::Provider {
            status: status.as_u16(),
            code: None,
        });
    }
    Ok(parsed)
}

#[derive(Clone, PartialEq)]
pub(crate) struct GithubTokens {
    pub access_token: String,
    pub refresh_token: Option<String>,
    pub access_expires_at: Option<String>,
    pub refresh_expires_at: Option<String>,
}

impl std::fmt::Debug for GithubTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubTokens")
            .field("access_expires_at", &self.access_expires_at)
            .field("refresh_expires_at", &self.refresh_expires_at)
            .finish_non_exhaustive()
    }
}

fn rfc3339_plus_seconds(seconds: i64) -> String {
    (OffsetDateTime::now_utc() + time::Duration::seconds(seconds))
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn expiry_from(value: Option<&Value>) -> Option<String> {
    let seconds = value.and_then(Value::as_i64)?;
    (seconds > 0).then(|| rfc3339_plus_seconds(seconds))
}

/// Authorization-code exchange (contract slice 1 step 5).
pub(crate) async fn exchange_github_code(
    client: &reqwest::Client,
    web_base: &str,
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<GithubTokens, GitHubHttpError> {
    let url = format!("{web_base}/login/oauth/access_token");
    let accept = reqwest::header::HeaderValue::from_static("application/json");
    let form = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
    ];
    let body = form_urlencoded_body(&form);
    let content_type =
        reqwest::header::HeaderValue::from_static("application/x-www-form-urlencoded");
    let response = github_request_with_body(
        client,
        reqwest::Method::POST,
        &url,
        &[
            (reqwest::header::ACCEPT, accept),
            (reqwest::header::CONTENT_TYPE, content_type),
        ],
        body,
    )
    .await?;
    tokens_in(&response)
}

/// A new pair of tokens for the refresh token, which ends with the old
/// access token (contract slice 3).
pub(crate) async fn renew_github_tokens(
    client: &reqwest::Client,
    web_base: &str,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<GithubTokens, GitHubHttpError> {
    let form = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
    ];
    let of = reqwest::header::HeaderValue::from_static;
    let headers = [
        (reqwest::header::ACCEPT, of("application/json")),
        (
            reqwest::header::CONTENT_TYPE,
            of("application/x-www-form-urlencoded"),
        ),
    ];
    let url = format!("{web_base}/login/oauth/access_token");
    let (post, body) = (reqwest::Method::POST, form_urlencoded_body(&form));
    let response = github_request_with_body(client, post, &url, &headers, body).await?;
    tokens_in(&response)
}

fn tokens_in(response: &Value) -> Result<GithubTokens, GitHubHttpError> {
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or(GitHubHttpError::Malformed)?
        .to_owned();
    Ok(GithubTokens {
        access_token,
        refresh_token: response
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        access_expires_at: expiry_from(response.get("expires_in")),
        refresh_expires_at: expiry_from(response.get("refresh_token_expires_in")),
    })
}

pub(crate) fn form_urlencoded_body(pairs: &[(&str, &str)]) -> String {
    let mut params = reqwest::Url::parse("http://localhost/").expect("base");
    params.query_pairs_mut().clear().extend_pairs(pairs.iter());
    params.query().unwrap_or_default().to_owned()
}

async fn github_request_with_body(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    body: String,
) -> Result<Value, GitHubHttpError> {
    github_request_json(client, method, url, headers, Some(body)).await
}

/// `GET {apiBase}/user` identity fetch (contract step 5).
pub(crate) async fn fetch_github_user(
    client: &reqwest::Client,
    api_base: &str,
    access_token: &str,
) -> Result<(String, String), GitHubHttpError> {
    let url = format!("{api_base}/user");
    let mut auth = reqwest::header::HeaderValue::from_str(&format!("Bearer {access_token}"))
        .map_err(|_| GitHubHttpError::Malformed)?;
    auth.set_sensitive(true);
    let accept = reqwest::header::HeaderValue::from_static("application/vnd.github+json");
    let response = github_request_json(
        client,
        reqwest::Method::GET,
        &url,
        &[
            (reqwest::header::AUTHORIZATION, auth),
            (reqwest::header::ACCEPT, accept),
        ],
        None,
    )
    .await?;
    let id = response
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id > 0)
        .ok_or(GitHubHttpError::Malformed)?;
    let login = response
        .get("login")
        .and_then(Value::as_str)
        .filter(|login| valid_github_login(login))
        .ok_or(GitHubHttpError::Malformed)?;
    Ok((id.to_string(), login.to_owned()))
}

fn valid_github_login(login: &str) -> bool {
    !login.is_empty()
        && login.len() <= 39
        && login.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Best-effort token revocation (contract: DELETE
/// `/applications/{client_id}/token`, Basic auth, expect 204;
/// never `/grant`). Returns whether GitHub confirmed.
pub(crate) async fn revoke_github_token(
    client: &reqwest::Client,
    api_base: &str,
    client_id: &str,
    client_secret: &str,
    access_token: &str,
) -> bool {
    let url = format!("{api_base}/applications/{client_id}/token");
    let credentials =
        base64::engine::general_purpose::STANDARD.encode(format!("{client_id}:{client_secret}"));
    let Ok(mut auth) = reqwest::header::HeaderValue::from_str(&format!("Basic {credentials}"))
    else {
        return false;
    };
    auth.set_sensitive(true);
    let content_type = reqwest::header::HeaderValue::from_static("application/json");
    let body = json!({ "access_token": access_token }).to_string();
    match github_request_raw(
        client,
        reqwest::Method::DELETE,
        &url,
        &[
            (reqwest::header::AUTHORIZATION, auth),
            (reqwest::header::CONTENT_TYPE, content_type),
        ],
        Some(body),
    )
    .await
    {
        Ok(status) => status == 204 || status == 200,
        Err(_) => false,
    }
}

async fn github_request_raw(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    headers: &[(reqwest::header::HeaderName, reqwest::header::HeaderValue)],
    body: Option<String>,
) -> Result<u16, GitHubHttpError> {
    let mut request = client.request(method, url);
    for (name, value) in headers {
        request = request.header(name.clone(), value.clone());
    }
    if let Some(body) = body {
        request = request.body(body);
    }
    let mut response = request
        .send()
        .await
        .map_err(|_| GitHubHttpError::Transport)?;
    if response.status().is_redirection() {
        return Err(GitHubHttpError::Redirect);
    }
    let status = response.status().as_u16();
    let mut total = 0usize;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| GitHubHttpError::Transport)?
    {
        total += chunk.len();
        if total > BODY_CAP {
            return Err(GitHubHttpError::TooLarge);
        }
    }
    Ok(status)
}

/// Validate an operator-configured GitHub base: https, or http
/// only for loopback hosts (tests). Returns the trimmed origin
/// (no trailing slash, no userinfo).
pub(crate) fn validate_github_base(raw: &str) -> Option<String> {
    let url = reqwest::Url::parse(raw.trim()).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = url.host_str()?;
    let scheme_ok =
        url.scheme() == "https" || (url.scheme() == "http" && is_loopback_hostname(host));
    if !scheme_ok {
        return None;
    }
    let mut origin = format!("{}://{}", url.scheme(), url.authority());
    let path = url.path().trim_end_matches('/');
    if !path.is_empty() && path != "/" {
        origin.push_str(path);
    }
    Some(origin)
}

/// Where people sign in and sign-ins are renewed. `None` when
/// the address is not a usable one, or when the operator
/// pointed the API at another host but never said where the web
/// pages live (contract shared rule). The house default
/// (`https://api.github.com`) is the unset case, not a set
/// enterprise host.
pub(crate) fn sign_in_base(config: &crate::config::Config) -> Option<String> {
    let api_base = config.github_api_base_url.trim_end_matches('/');
    let known = config.github_web_base_url_set
        || api_base == "https://api.github.com"
        || host_of_base(api_base).as_deref() == Some("github.com");
    // The client secret goes to both of them.
    validate_github_base(api_base)?;
    validate_github_base(&config.github_web_base_url).filter(|_| known)
}

pub(crate) fn host_of_base(base: &str) -> Option<String> {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
}

pub(crate) fn rfc3339_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

pub(crate) fn rfc3339_plus_minutes(minutes: i64) -> String {
    (OffsetDateTime::now_utc() + time::Duration::minutes(minutes))
        .format(&Rfc3339)
        .unwrap_or_default()
}

const CONNECTION_NOT_FOUND: &str = "Tool connection not found";

/// People-only gate (contract shared rules): only a browser
/// session board actor may start/finish/manage a sign-in.
/// Agents, API keys, and the local-implicit board (no DB
/// session) are refused.
fn session_actor_user(actor: &Actor) -> Result<Uuid, ApiError> {
    actor
        .browser_user_id()
        .ok_or_else(|| ApiError::forbidden("A signed-in user session is required"))
}

struct MembershipInfo {
    status: String,
    role: Option<String>,
}

async fn membership_info(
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

fn is_admin(actor: &Actor, membership: Option<&MembershipInfo>) -> bool {
    if matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        }
    ) {
        return true;
    }
    matches!(
        membership,
        Some(m) if m.status == "active" && matches!(m.role.as_deref(), Some("owner") | Some("admin"))
    )
}

fn is_active(membership: Option<&MembershipInfo>) -> bool {
    matches!(membership, Some(m) if m.status == "active")
}

fn is_viewer(membership: Option<&MembershipInfo>) -> bool {
    matches!(membership, Some(m) if m.status == "active" && m.role.as_deref() == Some("viewer"))
}

/// Masked single-connection load: parse, slim-target lookup,
/// company fence masked to the connection 404, then the full
/// row + application.
async fn load_connection(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<
    (
        paperclip_db::ToolConnectionRow,
        Option<paperclip_db::ToolApplicationRow>,
    ),
    ApiError,
> {
    let not_found = || ApiError::not_found(CONNECTION_NOT_FOUND);
    let id = Uuid::parse_str(raw_id).map_err(|_| not_found())?;
    let target = state
        .store
        .get_tool_connection_read_target(id)
        .await?
        .ok_or_else(&not_found)?;
    if actor.require_company(target.company_id).is_err() {
        return Err(not_found());
    }
    let row = state
        .store
        .get_tool_connection_in_company(target.company_id, id)
        .await?
        .ok_or_else(&not_found)?;
    let app = state
        .store
        .get_tool_application(target.company_id, row.application_id)
        .await?;
    Ok((row, app))
}

fn config_object(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

/// GitHub identification: gallery application key `github` or
/// the skill-source `sourceTemplateKey: github` config marker
/// (house precedents; either marks the connection GitHub).
fn is_github_connection(
    row: &paperclip_db::ToolConnectionRow,
    app: Option<&paperclip_db::ToolApplicationRow>,
) -> bool {
    if app.and_then(|app| app.application_key.as_deref()) == Some("github") {
        return true;
    }
    config_object(&row.config)
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        == Some("github")
}

pub(crate) async fn is_github_connection_row(
    state: &AppState,
    row: &paperclip_db::ToolConnectionRow,
) -> bool {
    let app = state
        .store
        .get_tool_application(row.company_id, row.application_id)
        .await
        .ok()
        .flatten();
    is_github_connection(row, app.as_ref())
}

pub(crate) fn oauth_client_id(row: &paperclip_db::ToolConnectionRow) -> Option<String> {
    config_object(&row.config)
        .get("oauth")
        .and_then(|oauth| oauth.get("clientId"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

pub(crate) fn client_secret_name(connection_id: Uuid) -> String {
    format!("tool_oauth:{connection_id}:oauth.client_secret")
}

async fn find_client_secret(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
) -> Result<Option<paperclip_db::SecretRow>, ApiError> {
    let name = client_secret_name(connection_id);
    Ok(state
        .store
        .get_secret_by_name(company_id, &name, "company")
        .await?)
}

pub(crate) async fn decrypt_client_secret(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let Some(secret) = find_client_secret(state, company_id, connection_id).await? else {
        return Ok(None);
    };
    let provider =
        global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))?;
    let plaintext = provider
        .decrypt(&company_id.to_string(), &secret.ciphertext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(Some(plaintext))
}

fn callback_base(headers: &HeaderMap) -> Option<String> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok());
    resolve_base(host, &|key| std::env::var(key).ok())
}

/// Route A: `PUT /api/tool-connections/{id}/oauth-client`.
/// D-TX divergence: secret create/rotate and ref sync commit
/// in their own store transactions before the config merge +
/// needs_reauthorization marking (house store ops do not join
/// a caller transaction); every step is idempotent on retry.
async fn put_oauth_client_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let user_id = session_actor_user(&actor)?;
    let (row, app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &user_id.to_string()).await?;
    if !is_admin(&actor, membership.as_ref()) {
        return Err(ApiError::forbidden("Company administrator access required"));
    }
    if !is_github_connection(&row, app.as_ref()) || row.auth_kind != "oauth" {
        return Err(ApiError::validation(
            "This connection is not a GitHub OAuth connection",
        ));
    }
    let Some(base) = callback_base(&headers) else {
        return Err(ApiError::validation(
            "A public callback address is not configured for this deployment",
        ));
    };
    let body = body.map(|Json(value)| value);
    let client_id = body
        .as_ref()
        .and_then(|value| value.get("clientId"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            ApiError::validation("clientId and clientSecret are required non-empty strings")
        })?
        .to_owned();
    let client_secret = body
        .as_ref()
        .and_then(|value| value.get("clientSecret"))
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| {
            ApiError::validation("clientId and clientSecret are required non-empty strings")
        })?
        .to_owned();

    let provider =
        global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))?;
    let ciphertext = provider
        .encrypt(&company_id.to_string(), &client_secret)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let value_hash = sha256_hex(&client_secret);
    let fingerprint = sha256_hex(&ciphertext);
    let secret_row = match find_client_secret(&state, company_id, row.id).await? {
        Some(existing) => {
            state
                .store
                .rotate_secret(
                    existing.id,
                    &ciphertext,
                    &value_hash,
                    &fingerprint,
                    Some(&user_id.to_string()),
                    None,
                )
                .await?
        }
        None => {
            state
                .store
                .create_secret_wide(paperclip_db::NewSecret {
                    company_id,
                    name: client_secret_name(row.id),
                    key: None,
                    scope: "company".to_owned(),
                    ciphertext: ciphertext.clone(),
                    created_by_user_id: Some(user_id.to_string()),
                    provider: Some("local_encrypted".to_owned()),
                    description: None,
                    external_ref: None,
                    provider_config_id: None,
                    owner_user_id: None,
                    user_secret_definition_id: None,
                    owner_agent_id: None,
                    owner_project_id: None,
                    owner_plugin_id: None,
                    value_sha256: value_hash,
                    fingerprint_sha256: fingerprint,
                })
                .await?
        }
    };
    state
        .store
        .sync_secret_refs_for_target(
            company_id,
            "tool_connection",
            &row.id.to_string(),
            &[paperclip_db::SecretRef {
                secret_id: secret_row.id,
                config_path: "oauth.client_secret".to_owned(),
                version_selector: Some("latest".to_owned()),
                required: Some(false),
                label: None,
                projection_class: None,
                projection_allowlist_key: None,
            }],
            false,
        )
        .await?;

    let previous_client_id = oauth_client_id(&row);
    let mut config = config_object(&row.config);
    {
        let oauth = config
            .as_object_mut()
            .expect("object config")
            .entry("oauth".to_owned())
            .or_insert_with(|| json!({}));
        if !oauth.is_object() {
            *oauth = json!({});
        }
        oauth["clientId"] = Value::String(client_id.clone());
    }
    state
        .store
        .update_tool_connection(
            company_id,
            row.id,
            &paperclip_db::ToolConnectionPatch {
                config: Some(config.to_string()),
                ..Default::default()
            },
        )
        .await?;
    if previous_client_id.as_deref() != Some(client_id.as_str()) && previous_client_id.is_some() {
        state
            .store
            .mark_connection_grants_needing_reauthorization(company_id, row.id, &rfc3339_now())
            .await?;
    }
    Ok(Json(json!({
        "clientId": client_id,
        "callbackAddress": format!("{base}{CALLBACK_PATH}"),
        "secretStored": true,
    }))
    .into_response())
}

fn random_bytes(count: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(count);
    while out.len() < count {
        out.extend_from_slice(Uuid::new_v4().as_bytes());
    }
    out.truncate(count);
    out
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// Re-resolve the DB session behind the request cookie
/// (contract step binding): returns (session row id, user id,
/// instance-admin flag).
pub(crate) async fn resolve_session(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<Option<(Uuid, Uuid, bool)>, ApiError> {
    let Some(token) = crate::auth::session_token_from_headers(headers) else {
        return Ok(None);
    };
    let Some((session_id, user, _expires)) =
        state.store.get_session_user(&sha256_hex(&token)).await?
    else {
        return Ok(None);
    };
    Ok(Some((session_id, user.id, user.is_instance_admin)))
}

/// Route B: `POST /api/tools/oauth/{connectionId}/start`.
async fn start_oauth_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    if let Ok((row, app)) = load_connection(&state, &actor, &connection_id).await
        && !is_github_connection(&row, app.as_ref())
        && row.auth_kind == "oauth"
    {
        let body = body.as_ref().map(|Json(body)| body);
        return start_sign_in(&state, &actor, &headers, &row, body).await;
    }
    let user_id = session_actor_user(&actor)?;
    let (row, app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &user_id.to_string()).await?;
    if !is_active(membership.as_ref()) || is_viewer(membership.as_ref()) {
        return Err(ApiError::forbidden(
            "An active company membership is required",
        ));
    }
    let body = body.map(|Json(value)| value);
    let as_current_user = match body.as_ref().and_then(|value| value.get("asCurrentUser")) {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return Err(ApiError::validation("asCurrentUser must be a boolean"));
        }
    };
    let subject_user_id: Option<String> = match row.credential_policy.as_str() {
        "per_user" => {
            if as_current_user != Some(true) {
                return Err(ApiError::validation(
                    "Per-user connections require asCurrentUser=true",
                ));
            }
            Some(user_id.to_string())
        }
        "shared" => {
            if !is_admin(&actor, membership.as_ref()) {
                return Err(ApiError::forbidden("Company administrator access required"));
            }
            if as_current_user == Some(true) {
                return Err(ApiError::validation(
                    "Shared connections do not accept asCurrentUser",
                ));
            }
            None
        }
        _ => {
            return Err(ApiError::validation(
                "This connection's credential policy does not support GitHub sign-in",
            ));
        }
    };
    if !row.enabled || row.status == "archived" {
        return Err(ApiError::conflict(
            "This connection is not available for sign-in",
        ));
    }
    if !is_github_connection(&row, app.as_ref()) || row.auth_kind != "oauth" {
        return Err(ApiError::validation(
            "This connection is not a GitHub OAuth connection",
        ));
    }
    let Some(client_id) = oauth_client_id(&row) else {
        return Err(ApiError::validation(
            "GitHub client id is not configured for this connection",
        ));
    };
    if find_client_secret(&state, company_id, row.id)
        .await?
        .is_none()
    {
        return Err(ApiError::validation(
            "GitHub client secret is not configured for this connection",
        ));
    }
    let Some(web_base) = validate_github_base(&state.config.github_web_base_url) else {
        return Err(ApiError::validation(
            "GitHub web base URL is not configured correctly",
        ));
    };
    if sign_in_base(&state.config).is_none() {
        return Err(ApiError::validation(
            "Set PAPERCLIP_GITHUB_WEB_BASE_URL when the GitHub API host is not github.com",
        ));
    }
    let Some(base) = callback_base(&headers) else {
        return Err(ApiError::validation(
            "A public callback address is not configured for this deployment",
        ));
    };
    let redirect_uri = format!("{base}{CALLBACK_PATH}");
    let (session_id, session_user, _) = resolve_session(&state, &headers)
        .await?
        .ok_or_else(|| ApiError::forbidden("A signed-in user session is required"))?;
    if session_user != user_id {
        return Err(ApiError::forbidden("A signed-in user session is required"));
    }

    let now = rfc3339_now();
    state
        .store
        .delete_expired_tool_oauth_states(company_id, &user_id.to_string(), &now)
        .await?;
    let open = state
        .store
        .count_open_tool_oauth_states(company_id, &user_id.to_string(), &now)
        .await?;
    if open >= 10 {
        return Err(ApiError::too_many_requests(
            "Too many sign-in attempts are already open. Finish or abandon one first.",
        ));
    }

    let state_raw = b64url(&random_bytes(32));
    let verifier = b64url(&random_bytes(48));
    let challenge = {
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(verifier.as_bytes());
        b64url(&digest)
    };
    let provider =
        global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))?;
    let verifier_enc = provider
        .encrypt(&company_id.to_string(), &verifier)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let expires_at = rfc3339_plus_minutes(10);
    state
        .store
        .insert_tool_oauth_state(&paperclip_db::NewToolOauthState {
            state_hash: sha256_hex(&state_raw),
            company_id,
            connection_id: row.id,
            code_verifier_enc: verifier_enc,
            client_id: client_id.clone(),
            redirect_uri: redirect_uri.clone(),
            credential_policy: row.credential_policy.clone(),
            created_by_user_id: user_id.to_string(),
            session_id: session_id.to_string(),
            subject_user_id,
            expires_at: expires_at.clone(),
            created_at: now,
            subject_agent_id: None,
            return_to: None,
            issue_id: None,
            interaction_id: None,
            requested_scopes: None,
        })
        .await?;

    let url = reqwest::Url::parse_with_params(
        &format!("{web_base}/login/oauth/authorize"),
        [
            ("client_id", client_id.as_str()),
            ("redirect_uri", redirect_uri.as_str()),
            ("state", state_raw.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("scope", "offline_access"),
            ("prompt", "select_account"),
        ],
    )
    .map_err(|_| ApiError::internal("failed to build authorization URL"))?;
    Ok(Json(json!({
        "authorizationUrl": url.to_string(),
        "expiresAt": expires_at,
    }))
    .into_response())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CallbackOutcome {
    Connected,
    Denied,
    DifferentAccount,
    Failed,
}

/// The callback never answers JSON (contract): every outcome
/// is the same 303 shape with anti-cache headers. Unknown
/// attempts redirect under the `unknown` app id (no company
/// info leaks before step 1 resolves).
fn callback_redirect(
    connection_id: Option<Uuid>,
    outcome: CallbackOutcome,
) -> axum::response::Response {
    let (oauth, code) = match outcome {
        CallbackOutcome::Connected => ("connected", "connected"),
        CallbackOutcome::Denied => ("failed", "denied"),
        CallbackOutcome::DifferentAccount => ("failed", "different_account"),
        CallbackOutcome::Failed => ("failed", "failed"),
    };
    let id = connection_id
        .map(|id| id.to_string())
        .unwrap_or_else(|| "unknown".to_owned());
    axum::response::Response::builder()
        .status(axum::http::StatusCode::SEE_OTHER)
        .header(
            axum::http::header::LOCATION,
            format!("/apps/{id}/permissions?oauth={oauth}&code={code}"),
        )
        .header(
            axum::http::header::CACHE_CONTROL,
            axum::http::HeaderValue::from_static("no-store"),
        )
        .header(
            "Referrer-Policy",
            axum::http::HeaderValue::from_static("no-referrer"),
        )
        .body(axum::body::Body::empty())
        .expect("static response parts")
}

/// Contract step-3 rights recheck (also re-run inside the
/// step-6 transaction against the live connection row).
async fn callback_rights_ok(
    state: &AppState,
    attempt: &paperclip_db::ToolOauthStateRow,
    instance_admin: bool,
) -> bool {
    let Ok(Some(row)) = state
        .store
        .get_tool_connection_in_company(attempt.company_id, attempt.connection_id)
        .await
    else {
        return false;
    };
    if row.status == "archived" || !row.enabled {
        return false;
    }
    if oauth_client_id(&row).as_deref() != Some(attempt.client_id.as_str()) {
        return false;
    }
    if row.credential_policy != attempt.credential_policy {
        return false;
    }
    let Ok(membership) =
        membership_info(state, attempt.company_id, &attempt.created_by_user_id).await
    else {
        return false;
    };
    if !is_active(membership.as_ref()) {
        return false;
    }
    if attempt.credential_policy == "shared" {
        let role_admin = matches!(
            membership.as_ref().and_then(|m| m.role.as_deref()),
            Some("owner") | Some("admin")
        );
        if !instance_admin && !role_admin {
            return false;
        }
    }
    true
}

fn prepare_secret(
    state: &AppState,
    company_id: Uuid,
    plaintext: &str,
) -> Result<paperclip_db::CompleteGithubSigninSecret, ApiError> {
    let provider =
        global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))?;
    let ciphertext = provider
        .encrypt(&company_id.to_string(), plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(paperclip_db::CompleteGithubSigninSecret {
        fingerprint_sha256: sha256_hex(&ciphertext),
        value_sha256: sha256_hex(plaintext),
        ciphertext,
    })
}

/// Route C: `GET /api/tools/oauth/callback` — contract steps
/// 1-6 literal. Always 303; never JSON; the attempt is
/// consumed exactly once (step 4) only after steps 1-3 pass.
pub(crate) async fn oauth_callback_handler(
    State(state): State<AppState>,
    actor: Result<Actor, ApiError>,
    headers: HeaderMap,
    query: Result<
        axum::extract::Query<std::collections::HashMap<String, String>>,
        axum::extract::rejection::QueryRejection,
    >,
) -> axum::response::Response {
    let failed = |id: Option<Uuid>| callback_redirect(id, CallbackOutcome::Failed);
    let Ok(axum::extract::Query(params)) = query else {
        return failed(None);
    };
    // Step 1: hash-load (missing/expired produce the same
    // generic failure; expired rows still name the app page).
    let Some(state_raw) = params.get("state").filter(|s| !s.is_empty()) else {
        return failed(None);
    };
    let state_hash = sha256_hex(state_raw);
    let attempt = match state.store.get_tool_oauth_state(&state_hash).await {
        Ok(Some(attempt)) => attempt,
        _ => return failed(None),
    };
    let connection_id = attempt.connection_id;
    if attempt.expires_at <= rfc3339_now() {
        return failed(Some(connection_id));
    }
    if let Some(pinned) = pinned_of(&state, &attempt) {
        if comes_from_elsewhere(&headers) {
            let unkept = [
                (axum::http::header::CACHE_CONTROL, "no-store"),
                (axum::http::header::REFERRER_POLICY, "no-referrer"),
            ];
            let page = (unkept, axum::response::Html(AGAIN));
            return axum::response::IntoResponse::into_response(page);
        }
        let actor = actor.unwrap_or(Actor::None);
        let returning = Returning {
            state: &state,
            headers: &headers,
            actor: &actor,
            attempt: &attempt,
            pinned: &pinned,
            said: &params,
        };
        return returning.finish().await;
    }
    // Step 2: same user + same session, not consumed on miss.
    let session = match resolve_session(&state, &headers).await {
        Ok(Some(session)) => session,
        _ => return failed(Some(connection_id)),
    };
    let (session_id, session_user, instance_admin) = session;
    if session_id.to_string() != attempt.session_id
        || session_user.to_string() != attempt.created_by_user_id
    {
        return failed(Some(connection_id));
    }
    // Step 3: rights + snapshot recheck, not consumed on miss.
    if !callback_rights_ok(&state, &attempt, instance_admin).await {
        return failed(Some(connection_id));
    }
    // Refusal carries no code to exchange: consume + denied.
    let code = params.get("code").filter(|s| !s.is_empty());
    if params.contains_key("error") || code.is_none() {
        let _ = state.store.delete_tool_oauth_state(&state_hash).await;
        return callback_redirect(Some(connection_id), CallbackOutcome::Denied);
    }
    let code = code.expect("checked").clone();
    // Step 4: single consumption (concurrent callback loser).
    match state.store.delete_tool_oauth_state(&state_hash).await {
        Ok(1) => {}
        _ => return failed(Some(connection_id)),
    }
    // Step 5: exchange + identity fetch outside the transaction.
    let company_id = attempt.company_id;
    let client_secret = match decrypt_client_secret(&state, company_id, connection_id).await {
        Ok(Some(secret)) => secret,
        _ => return failed(Some(connection_id)),
    };
    let Some(web_base) = validate_github_base(&state.config.github_web_base_url) else {
        return failed(Some(connection_id));
    };
    let Some(api_base) = validate_github_base(&state.config.github_api_base_url) else {
        return failed(Some(connection_id));
    };
    let client = &state.skill_scan_shared.client;
    let provider = match global_provider(&state.config) {
        Ok(provider) => provider,
        Err(_) => return failed(Some(connection_id)),
    };
    let verifier = match provider.decrypt(&company_id.to_string(), &attempt.code_verifier_enc) {
        Ok(verifier) => verifier,
        Err(_) => return failed(Some(connection_id)),
    };
    let tokens = match exchange_github_code(
        client,
        &web_base,
        &attempt.client_id,
        &client_secret,
        &code,
        &attempt.redirect_uri,
        &verifier,
    )
    .await
    {
        Ok(tokens) => tokens,
        Err(_) => return failed(Some(connection_id)),
    };
    let (github_id, github_login) =
        match fetch_github_user(client, &api_base, &tokens.access_token).await {
            Ok(identity) => identity,
            Err(_) => {
                revoke_github_token(
                    client,
                    &api_base,
                    &attempt.client_id,
                    &client_secret,
                    &tokens.access_token,
                )
                .await;
                return failed(Some(connection_id));
            }
        };
    // Step 6: one transaction (db), revoke-on-failure.
    let access = match prepare_secret(&state, company_id, &tokens.access_token) {
        Ok(prepared) => prepared,
        Err(_) => {
            revoke_github_token(
                client,
                &api_base,
                &attempt.client_id,
                &client_secret,
                &tokens.access_token,
            )
            .await;
            return failed(Some(connection_id));
        }
    };
    let refresh = tokens
        .refresh_token
        .as_deref()
        .and_then(|refresh_token| prepare_secret(&state, company_id, refresh_token).ok());
    let outcome = state
        .store
        .complete_github_oauth_signin(&paperclip_db::CompleteGithubSigninInput {
            company_id,
            connection_id,
            actor_user_id: attempt.created_by_user_id.clone(),
            expected_client_id: attempt.client_id.clone(),
            expected_policy: attempt.credential_policy.clone(),
            access,
            refresh,
            access_expires_at: tokens.access_expires_at.clone(),
            refresh_expires_at: tokens.refresh_expires_at.clone(),
            github_id,
            github_login,
            now: rfc3339_now(),
        })
        .await;
    match outcome {
        Ok(paperclip_db::CompleteGithubSigninOutcome::Connected { .. }) => {
            callback_redirect(Some(connection_id), CallbackOutcome::Connected)
        }
        Ok(paperclip_db::CompleteGithubSigninOutcome::DifferentAccount) => {
            revoke_github_token(
                client,
                &api_base,
                &attempt.client_id,
                &client_secret,
                &tokens.access_token,
            )
            .await;
            callback_redirect(Some(connection_id), CallbackOutcome::DifferentAccount)
        }
        Err(_) => {
            revoke_github_token(
                client,
                &api_base,
                &attempt.client_id,
                &client_secret,
                &tokens.access_token,
            )
            .await;
            failed(Some(connection_id))
        }
    }
}

/// Narrow grant projection (contract slice 2): never secret
/// ids, never raw provider tenant (upstream leaks both).
fn grant_projection(
    grant: &paperclip_db::ConnectionGrantRow,
    viewer_id: &str,
    viewer_is_admin: bool,
) -> Value {
    let login = serde_json::from_str::<Value>(&grant.provider_tenant)
        .ok()
        .and_then(|tenant| {
            tenant
                .get("github")
                .and_then(|github| github.get("login"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let own = grant.subject_user_id.as_deref() == Some(viewer_id);
    let creator = grant.created_by_user_id.as_deref() == Some(viewer_id);
    json!({
        "id": grant.id,
        "kind": grant.kind,
        "login": login,
        "status": grant.status,
        "accessTokenExpiresAt": grant.access_token_expires_at,
        "refreshTokenExpiresAt": grant.refresh_token_expires_at,
        "subjectAgentId": grant.subject_agent_id,
        "createdByUserId": grant.created_by_user_id,
        "isDefault": grant.is_default,
        "updatedAt": grant.updated_at,
        "capabilities": {
            "canRevoke": own || creator || viewer_is_admin,
            "canEditAudience": grant.kind == "organization" && (creator || viewer_is_admin),
        },
    })
}

async fn load_grant(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    grant_id: &str,
) -> Result<paperclip_db::ConnectionGrantRow, ApiError> {
    let grants = state
        .store
        .list_tool_connection_grants(company_id, connection_id)
        .await?;
    grants
        .into_iter()
        .find(|grant| grant.id == grant_id)
        .ok_or_else(|| ApiError::not_found("Connection grant not found"))
}

/// Route D: `GET /api/tool-connections/{id}/grants`.
async fn list_grants_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    if row.status == "archived" {
        return Err(ApiError::not_found(CONNECTION_NOT_FOUND));
    }
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &viewer.to_string()).await?;
    let admin = is_admin(&actor, membership.as_ref());
    let grants = state
        .store
        .list_tool_connection_grants(company_id, row.id)
        .await?;
    let viewer_text = viewer.to_string();
    let all_grant_ids: Vec<String> = grants.iter().map(|grant| grant.id.clone()).collect();
    let all_delegations = state
        .store
        .list_connection_grant_delegations(company_id, &all_grant_ids)
        .await?;
    let visible: Vec<Value> = grants
        .iter()
        .filter(|grant| match grant.kind.as_str() {
            "organization" => true,
            "user" => admin || grant.subject_user_id.as_deref() == Some(viewer_text.as_str()),
            _ => admin,
        })
        .map(|grant| {
            let mut projection = grant_projection(grant, &viewer_text, admin);
            let own: Vec<Value> = all_delegations
                .iter()
                .filter(|d| d.grant_id == grant.id)
                .map(delegation_json)
                .collect();
            projection["delegations"] = Value::Array(own);
            projection
        })
        .collect();
    // W3-02 S8: dedicated identities on per_agent connections,
    // computed from the unfiltered grant list (TS parity).
    let (dedicated_ids, can_share_dedicated) = if row.credential_policy == "per_agent" {
        let mut ids: Vec<String> = Vec::new();
        let mut can_share = false;
        for grant in grants
            .iter()
            .filter(|g| g.kind == "agent" && g.status == "active")
        {
            if let Some(subject) = &grant.subject_agent_id
                && !ids.contains(subject)
            {
                ids.push(subject.clone());
            }
            for delegation in all_delegations.iter().filter(|d| d.grant_id == grant.id) {
                if !ids.contains(&delegation.agent_id) {
                    ids.push(delegation.agent_id.clone());
                }
            }
            let creator = grant.created_by_user_id.as_deref() == Some(viewer_text.as_str());
            if admin || (is_active(membership.as_ref()) && creator) {
                can_share = true;
            }
        }
        (ids, can_share)
    } else {
        (Vec::new(), false)
    };
    let members: Vec<String> = if admin {
        match grants
            .iter()
            .find(|grant| grant.kind == "organization" && grant.is_default)
        {
            Some(default_grant) => state
                .store
                .list_connection_grant_members(company_id, std::slice::from_ref(&default_grant.id))
                .await?
                .iter()
                .map(|member| member.subject_id.clone())
                .collect(),
            None => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(Json(json!({
        "connectionId": row.id.to_string(),
        "grants": visible,
        "currentUserId": viewer_text,
        "canConfigure": admin,
        "canViewOtherPersonalIdentities": admin,
        "members": members,
        "dedicatedAgentIds": dedicated_ids,
        "canShareDedicatedIdentity": can_share_dedicated,
    }))
    .into_response())
}

fn delegation_json(row: &paperclip_db::ConnectionGrantDelegationRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "grantId": row.grant_id,
        "agentId": row.agent_id,
        "createdByUserId": row.created_by_user_id,
        "createdAt": row.created_at,
    })
}

/// `tools:manage_connections` holder for the session viewer
/// (W3-02 OD-3): instance admin, role-derived grant
/// (`grantsForHumanRole` substrate), or an explicit
/// company-scoped principal permission grant.
async fn is_tool_connection_manager(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    viewer_text: &str,
    membership: Option<&MembershipInfo>,
) -> Result<bool, ApiError> {
    if matches!(
        actor,
        Actor::Board {
            instance_admin: true,
            ..
        }
    ) {
        return Ok(true);
    }
    let role = membership.and_then(|m| m.role.as_deref());
    crate::routes_access::manages_connections(&state.store, company_id, viewer_text, role).await
}

async fn route_activity(
    state: &AppState,
    company_id: Uuid,
    viewer_text: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            viewer_text,
            action,
            entity_type,
            entity_id,
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

/// Route F: `POST /api/tool-connections/{id}/grants/installations`
/// (W3-02 R1). Creates a new organization grant row (never a
/// `tool_connection_installs` row — plan D7); no idempotency.
pub(crate) async fn create_installation_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let viewer_text = viewer.to_string();
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &viewer_text).await?;
    if !is_active(membership.as_ref()) || is_viewer(membership.as_ref()) {
        return Err(ApiError::forbidden(
            "An active company membership is required",
        ));
    }
    let creator = row.created_by_user_id.as_deref() == Some(viewer_text.as_str());
    let manager = is_tool_connection_manager(
        &state,
        &actor,
        company_id,
        &viewer_text,
        membership.as_ref(),
    )
    .await?;
    if !creator && !manager {
        return Err(ApiError::forbidden(
            "Only the connection creator or a connection manager can configure, reconnect, or delete this connection",
        ));
    }
    // Stricter than TS: an AI account has the one credential its own
    // setup saved, never an extra one named here.
    if row.connection_purpose == "ai" {
        return Err(ApiError::bad_request(
            "Use AI account setup to add an AI credential",
        ));
    }
    let empty = json!({});
    let body = body
        .map(|Json(value)| value)
        .unwrap_or_else(|| empty.clone());
    let body = if body.is_object() { &body } else { &empty };
    let tenant_value = body
        .get("providerTenant")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));
    let refs_value: Vec<Value> = body
        .get("credentialSecretRefs")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // Class-3 allowlist fence (TS credential-validation.ts):
    // only the two tool_connection triples pass.
    for reference in &refs_value {
        if reference.get("projectionClass").and_then(Value::as_str) == Some("class_3_static_lease")
        {
            let key = reference
                .get("projectionAllowlistKey")
                .and_then(Value::as_str);
            let config_path = reference.get("configPath").and_then(Value::as_str);
            let allowed = matches!(
                (key, config_path),
                (Some("slack.bot_token"), Some("credentials.bot_token"))
                    | (Some("discord.bot_token"), Some("credentials.bot_token"))
            );
            if !allowed {
                let message = if key.is_none() || config_path.is_none() {
                    "class_3_static_lease_allowlist_required"
                } else {
                    "class_3_static_lease_not_allowed"
                };
                return Err(ApiError::validation(message));
            }
        }
    }
    let secret_ids: Vec<String> = refs_value
        .iter()
        .filter_map(|reference| {
            reference
                .get("secretId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect();
    let is_default = body.get("isDefault") == Some(&Value::Bool(true));
    let outcome = state
        .store
        .add_connection_installation(
            company_id,
            row.id,
            &tenant_value.to_string(),
            &Value::Array(refs_value).to_string(),
            &secret_ids,
            is_default,
            Some(viewer_text.as_str()),
            &viewer_text,
            &rfc3339_now(),
        )
        .await?;
    match outcome {
        paperclip_db::AddInstallationOutcome::ForeignSecret => Err(ApiError::validation(
            "Tool connection credential secrets must belong to the same company",
        )),
        paperclip_db::AddInstallationOutcome::Created(grant) => {
            route_activity(
                &state,
                company_id,
                &viewer_text,
                "tool_connection.grant_added",
                "connection_grant",
                &grant.id,
                json!({"connectionId": row.id.to_string(), "kind": grant.kind}),
            )
            .await?;
            let admin = is_admin(&actor, membership.as_ref());
            Ok((
                axum::http::StatusCode::CREATED,
                Json(grant_projection(&grant, &viewer_text, admin)),
            )
                .into_response())
        }
    }
}

/// Route G: `POST /api/tool-connections/{id}/grants/{grantId}/delegations`
/// (W3-02 R2). Owner-only, idempotent create.
async fn create_delegation_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, grant_id)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let viewer_text = viewer.to_string();
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let agent_id = body
        .as_ref()
        .and_then(|Json(value)| value.get("agentId"))
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    if row.connection_purpose == "ai" {
        return Err(ApiError::bad_request(
            "AI credentials use the connection's human access settings, not agent delegation",
        ));
    }
    let company_id = row.company_id;
    let outcome = state
        .store
        .create_connection_grant_delegation(
            company_id,
            row.id,
            &grant_id,
            agent_id,
            &viewer_text,
            &rfc3339_now(),
        )
        .await?;
    match outcome {
        paperclip_db::CreateGrantDelegationOutcome::NotActiveMember => Err(ApiError::forbidden(
            "Only an active company member can delegate their personal grant",
        )),
        paperclip_db::CreateGrantDelegationOutcome::NotOwner => Err(ApiError::forbidden(
            "Only the active personal grant owner can create a delegation",
        )),
        paperclip_db::CreateGrantDelegationOutcome::AgentNotFound => {
            Err(ApiError::not_found("Agent not found"))
        }
        paperclip_db::CreateGrantDelegationOutcome::Row(delegation) => {
            route_activity(
                &state,
                company_id,
                &viewer_text,
                "tool_connection.grant_delegated",
                "connection_grant",
                &grant_id,
                json!({
                    "connectionId": row.id.to_string(),
                    "delegationId": delegation.id,
                    "agentId": delegation.agent_id,
                }),
            )
            .await?;
            Ok((
                axum::http::StatusCode::CREATED,
                Json(delegation_json(&delegation)),
            )
                .into_response())
        }
    }
}

/// Route H: `DELETE .../grants/{grantId}/delegations/{delegationId}`
/// (W3-02 R3). Owner or connection manager; zero secret cleanup.
async fn delete_delegation_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, grant_id, delegation_id)): Path<(String, String, String)>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let viewer_text = viewer.to_string();
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let grant = load_grant(&state, company_id, row.id, &grant_id).await?;
    let membership = membership_info(&state, company_id, &viewer_text).await?;
    let owner = grant.subject_user_id.as_deref() == Some(viewer_text.as_str());
    let manager = is_tool_connection_manager(
        &state,
        &actor,
        company_id,
        &viewer_text,
        membership.as_ref(),
    )
    .await?;
    if !owner && !manager {
        return Err(ApiError::forbidden(
            "Only the personal grant owner or a connection manager can revoke a delegation",
        ));
    }
    let deleted = state
        .store
        .delete_connection_grant_delegation(
            company_id,
            row.id,
            &grant_id,
            &delegation_id,
            &viewer_text,
        )
        .await?;
    let Some(delegation) = deleted else {
        return Err(ApiError::not_found("Connection grant delegation not found"));
    };
    route_activity(
        &state,
        company_id,
        &viewer_text,
        "tool_connection.grant_delegation_revoked",
        "connection_grant",
        &grant_id,
        json!({
            "connectionId": row.id.to_string(),
            "delegationId": delegation.id,
            "agentId": delegation.agent_id,
        }),
    )
    .await?;
    Ok(Json(delegation_json(&delegation)).into_response())
}

/// Route I: `PUT .../grants/{grantId}/shared-agents` (W3-02 R4).
/// Strict body first (TS validate order), then masked loads and
/// the creator-or-role-admin share predicate (rechecked on the
/// locked row inside the store tx).
#[allow(clippy::too_many_arguments)]
async fn put_shared_agents_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, grant_id)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let viewer_text = viewer.to_string();
    let agent_ids = parse_shared_agents_body(body.as_ref())?;
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let grants = state
        .store
        .list_tool_connection_grants(company_id, row.id)
        .await?;
    let grant = grants
        .iter()
        .find(|grant| grant.id == grant_id && grant.kind == "agent")
        .ok_or_else(|| ApiError::not_found("Dedicated account not found"))?;
    let membership = membership_info(&state, company_id, &viewer_text).await?;
    let admin = is_admin(&actor, membership.as_ref());
    let creator = grant.created_by_user_id.as_deref() == Some(viewer_text.as_str());
    let can_share = admin || (is_active(membership.as_ref()) && creator);
    if !can_share {
        return Err(ApiError::forbidden(
            "Only the person who connected this account or a company admin can share it with other agents",
        ));
    }
    let outcome = state
        .store
        .replace_shared_agents(
            company_id,
            row.id,
            &grant_id,
            &agent_ids,
            &viewer_text,
            admin,
            &rfc3339_now(),
        )
        .await?;
    match outcome {
        paperclip_db::ReplaceSharedAgentsOutcome::GrantNotFound => {
            Err(ApiError::not_found("Dedicated account not found"))
        }
        paperclip_db::ReplaceSharedAgentsOutcome::CannotShare => Err(ApiError::forbidden(
            "Only the person who connected this account or a company admin can share it with other agents",
        )),
        paperclip_db::ReplaceSharedAgentsOutcome::Inactive => Err(ApiError::conflict(
            "Reconnect this dedicated account before you share it",
        )),
        paperclip_db::ReplaceSharedAgentsOutcome::InvalidAgents => Err(ApiError::validation(
            "Share a dedicated account only with active agents in this company",
        )),
        paperclip_db::ReplaceSharedAgentsOutcome::Replaced(remaining) => {
            route_activity(
                &state,
                company_id,
                &viewer_text,
                "tool_connection.dedicated_account_shared",
                "connection_grant",
                &grant_id,
                json!({
                    "connectionId": row.id.to_string(),
                    "agentIds": remaining,
                }),
            )
            .await?;
            Ok(Json(json!({"grantId": grant_id, "agentIds": remaining})).into_response())
        }
    }
}

/// Strict shared-agents body (TS `replaceDedicatedAccountAgentsSchema`):
/// `{agentIds: guid[]}` max 1000 raw entries, no extra keys;
/// `[]` clears all shares.
fn parse_shared_agents_body(body: Option<&Json<Value>>) -> Result<Vec<String>, ApiError> {
    let invalid = || ApiError::bad_request("Validation error");
    let Some(Json(value)) = body else {
        return Err(invalid());
    };
    let object = value.as_object().ok_or_else(invalid)?;
    if object.keys().any(|key| key != "agentIds") {
        return Err(invalid());
    }
    let raw_ids = object
        .get("agentIds")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if raw_ids.len() > 1000 {
        return Err(invalid());
    }
    let mut agent_ids = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let text = raw.as_str().ok_or_else(invalid)?;
        if Uuid::parse_str(text).is_err() {
            return Err(invalid());
        }
        agent_ids.push(text.to_owned());
    }
    Ok(agent_ids)
}

/// Route E: `PUT /api/tool-connections/{id}/grants/{grantId}/members`.
/// D-AUDERR: the house error envelope carries `{error}` only,
/// so upstream's `unknownUserIds`/code fields are not echoed.
async fn put_grant_members_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, grant_id)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &viewer.to_string()).await?;
    if !is_active(membership.as_ref()) || is_viewer(membership.as_ref()) {
        return Err(ApiError::forbidden(
            "An active company membership is required",
        ));
    }
    let grant = load_grant(&state, company_id, row.id, &grant_id).await?;
    if grant.kind != "organization" {
        return Err(ApiError::bad_request(
            "Only organization grants have an audience",
        ));
    }
    let admin = is_admin(&actor, membership.as_ref());
    let creator = grant.created_by_user_id.as_deref() == Some(viewer.to_string().as_str());
    if !admin && !creator {
        return Err(ApiError::forbidden("Company administrator access required"));
    }
    let body = body.map(|Json(value)| value);
    let raw_members = body
        .as_ref()
        .and_then(|value| value.get("memberUserIds"))
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::validation("memberUserIds must be an array of user ids"))?;
    let mut member_ids: Vec<String> = Vec::new();
    for entry in raw_members {
        let Some(text) = entry.as_str() else {
            return Err(ApiError::validation(
                "memberUserIds must be an array of user ids",
            ));
        };
        let trimmed = text.trim().to_owned();
        if !member_ids.contains(&trimmed) {
            member_ids.push(trimmed);
        }
    }
    if member_ids.len() > 1000 {
        return Err(ApiError::validation(
            "memberUserIds must contain at most 1000 entries",
        ));
    }
    let active_ids: std::collections::HashSet<String> = state
        .store
        .list_active_user_member_ids(company_id)
        .await?
        .into_iter()
        .collect();
    if member_ids.iter().any(|id| !active_ids.contains(id)) {
        return Err(ApiError::validation(
            "Audience members must be active company members",
        ));
    }
    if member_ids.is_empty() {
        let current = state
            .store
            .list_connection_grant_members(company_id, std::slice::from_ref(&grant_id))
            .await?;
        if current
            .iter()
            .any(|member| !active_ids.contains(&member.subject_id))
        {
            return Err(ApiError::conflict(
                "Clearing the audience would widen access while a former member is still listed",
            ));
        }
    }
    state
        .store
        .replace_connection_grant_audience(
            company_id,
            &grant_id,
            &member_ids,
            &viewer.to_string(),
            &rfc3339_now(),
        )
        .await?;
    let updated = load_grant(&state, company_id, row.id, &grant_id).await?;
    let everyone = member_ids.is_empty();
    Ok(Json(json!({
        "grant": grant_projection(&updated, &viewer.to_string(), admin),
        "members": member_ids,
        "everyone": everyone,
    }))
    .into_response())
}

/// Decrypt one grant's access token before its transaction
/// revokes and deletes the secret (Route F pre-tx read).
pub(crate) async fn decrypt_grant_access_token(
    state: &AppState,
    company_id: Uuid,
    grant: &paperclip_db::ConnectionGrantRow,
) -> Option<String> {
    let refs: Value = serde_json::from_str(&grant.credential_secret_refs).ok()?;
    let secret_id = refs.as_array()?.iter().find_map(|entry| {
        (entry.get("configPath").and_then(Value::as_str) == Some("oauth.access_token"))
            .then(|| entry.get("secretId").and_then(Value::as_str))
            .flatten()
    })?;
    let secret = state
        .store
        .get_secret(Uuid::parse_str(secret_id).ok()?)
        .await
        .ok()??;
    let provider = global_provider(&state.config).ok()?;
    provider
        .decrypt(&company_id.to_string(), &secret.ciphertext)
        .ok()
}

/// Sign-ins that are about to be removed here, to be ended at GitHub after
/// that. Until then nobody renews them.
struct Leaving {
    company_id: Uuid,
    lease: String,
    /// And whether somebody was renewing it.
    held: Vec<(String, bool)>,
    /// How many tokens there are to be ended.
    wanted: usize,
    /// The id and secret of the app, and the tokens it gave.
    apps: Vec<(String, String, Vec<String>)>,
}

impl Leaving {
    async fn of(
        state: &AppState,
        company_id: Uuid,
        connections: &[paperclip_db::ToolConnectionRow],
        which: &(impl Fn(&paperclip_db::ConnectionGrantRow) -> bool + Sync),
    ) -> Result<Self, ApiError> {
        let mut all = Self {
            company_id,
            lease: Uuid::new_v4().to_string(),
            held: Vec::new(),
            wanted: 0,
            apps: Vec::new(),
        };
        for row in connections {
            if let Err(err) = all.add(state, row, which).await {
                all.let_go(state).await;
                return Err(err);
            }
        }
        Ok(all)
    }

    async fn add(
        &mut self,
        state: &AppState,
        row: &paperclip_db::ToolConnectionRow,
        which: &(impl Fn(&paperclip_db::ConnectionGrantRow) -> bool + Sync),
    ) -> Result<(), ApiError> {
        if row.company_id != self.company_id || !is_github_connection_row(state, row).await {
            return Ok(());
        }
        let store = &state.store;
        let until = rfc3339_plus_minutes(2);
        for grant in store
            .list_tool_connection_grants(row.company_id, row.id)
            .await?
        {
            if grant.status == "active" && which(&grant) {
                let hold =
                    store.hold_grant_for_removal(row.company_id, &grant.id, &self.lease, &until);
                if let Some(renewed) = hold.await? {
                    self.held.push((grant.id, renewed));
                    self.wanted += 1;
                }
            }
        }
        let secret = decrypt_client_secret(state, row.company_id, row.id).await;
        let (Some(id), Ok(Some(secret))) = (oauth_client_id(row), secret) else {
            return Ok(());
        };
        let mut tokens = Vec::new();
        // As they are now that nobody renews them. One whose person has to
        // sign in again can still be good.
        for grant in store
            .list_tool_connection_grants(row.company_id, row.id)
            .await?
        {
            let held = self.held.iter().any(|(id, _)| *id == grant.id);
            let stale = grant.status == "needs_reauthorization" && which(&grant);
            if held || stale {
                let token = decrypt_grant_access_token(state, row.company_id, &grant).await;
                self.wanted += usize::from(stale && token.is_some());
                tokens.extend(token);
            }
        }
        self.apps.push((id, secret, tokens));
        Ok(())
    }

    /// They stay after all. Where somebody was renewing, the refresh token
    /// may be spent.
    async fn let_go(self, state: &AppState) {
        let (store, company, lease) = (&state.store, self.company_id, &self.lease);
        for (grant, renewed) in &self.held {
            let done = if *renewed {
                let holder = paperclip_db::grant_renewal::Ending::Holder(lease);
                let ended = store.end_grant_sign_in(company, grant, holder, false);
                ended.await.map(|_| ())
            } else {
                store.drop_renewal_lease(company, grant, lease).await
            };
            if let Err(err) = done {
                tracing::error!(
                    ?err,
                    grant,
                    "a GitHub sign-in is still held for its removal"
                );
            }
        }
    }

    /// They are gone here. Whether GitHub ended them all, and there was one.
    async fn end(self, state: &AppState) -> bool {
        let Some(api_base) = validate_github_base(&state.config.github_api_base_url) else {
            return false;
        };
        let client = &state.skill_scan_shared.client;
        let mut ended = 0;
        for (id, secret, tokens) in &self.apps {
            for token in tokens {
                if revoke_github_token(client, &api_base, id, secret, token).await {
                    ended += 1;
                }
            }
        }
        ended > 0 && ended == self.wanted
    }
}

/// Do a removal that takes GitHub sign-ins along, those of these connections
/// that `which` says, and have them ended at GitHub. That comes after it, and
/// says whether it was done; nobody has to wait for it.
pub(crate) async fn remove_with_sign_ins<T: Send + 'static>(
    state: &AppState,
    company_id: Uuid,
    connections: Vec<paperclip_db::ToolConnectionRow>,
    which: impl Fn(&paperclip_db::ConnectionGrantRow) -> bool + Send + Sync + 'static,
    removal: impl Future<Output = Result<T, paperclip_db::StoreError>> + Send + 'static,
) -> Result<(T, tokio::task::JoinHandle<bool>), ApiError> {
    use crate::services::github_renewal::on_its_own;
    let state = state.clone();
    let done = on_its_own(async move {
        let leaving = Leaving::of(&state, company_id, &connections, &which).await?;
        match removal.await {
            Ok(done) => {
                let ending = on_its_own(async move { leaving.end(&state).await });
                Ok((done, ending))
            }
            Err(err) => {
                leaving.let_go(&state).await;
                Err(ApiError::from(err))
            }
        }
    });
    done.await.map_err(|err| {
        tracing::error!(?err, "a removal with its GitHub sign-ins broke off");
        ApiError::internal("The removal broke off")
    })?
}

/// Route F: `DELETE /api/tool-connections/{id}/grants/{grantId}`.
async fn delete_grant_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, grant_id)): Path<(String, String)>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse as _;
    let viewer = session_actor_user(&actor)?;
    let (row, _app) = load_connection(&state, &actor, &connection_id).await?;
    let company_id = row.company_id;
    let membership = membership_info(&state, company_id, &viewer.to_string()).await?;
    if !is_active(membership.as_ref()) || is_viewer(membership.as_ref()) {
        return Err(ApiError::forbidden(
            "An active company membership is required",
        ));
    }
    let grant = load_grant(&state, company_id, row.id, &grant_id).await?;
    let viewer_text = viewer.to_string();
    let admin = is_admin(&actor, membership.as_ref());
    let own = grant.subject_user_id.as_deref() == Some(viewer_text.as_str());
    let creator = grant.created_by_user_id.as_deref() == Some(viewer_text.as_str());
    if !own && !creator && !admin {
        return Err(ApiError::forbidden("Company administrator access required"));
    }
    let (store, id, by) = (state.store.clone(), grant_id.clone(), viewer_text.clone());
    let removal = async move {
        store
            .revoke_github_connection_grant(company_id, &id, &by, &rfc3339_now())
            .await
    };
    let which = move |one: &paperclip_db::ConnectionGrantRow| one.id == grant_id;
    let removed = remove_with_sign_ins(&state, company_id, vec![row], which, removal).await;
    let (updated, ending) = removed.map_err(|error| match error {
        ApiError::NotFound(_) => ApiError::not_found("Connection grant not found"),
        other => other,
    })?;
    let github_revoked = ending.await.unwrap_or(false);
    Ok(Json(json!({
        "grant": grant_projection(&updated, &viewer_text, admin),
        "githubRevoked": github_revoked,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("client")
    }

    fn http_response(status_line: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Serve one canned HTTP response on loopback; returns the
    /// base URL and a handle yielding the captured request.
    async fn serve_once(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake github");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("accept");
            let mut request = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let read = socket.read(&mut buf).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&buf[..read]);
                let text = String::from_utf8_lossy(&request);
                if let Some(pos) = text.find("\r\n\r\n") {
                    let header = &text[..pos];
                    let content_length: usize = header
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    if request.len() >= pos + 4 + content_length {
                        break;
                    }
                }
            }
            socket
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            String::from_utf8_lossy(&request).into_owned()
        });
        (format!("http://{addr}"), handle)
    }

    #[tokio::test]
    async fn exchange_reads_both_expiries() {
        let (base, server) = serve_once(http_response(
            "200 OK",
            r#"{"access_token":"ghu_at","refresh_token":"ghr_rt","expires_in":28800,"refresh_token_expires_in":15897600,"token_type":"bearer"}"#,
        ))
        .await;
        let client = test_client();
        let tokens = exchange_github_code(
            &client,
            &base,
            "cid",
            "csecret",
            "code-1",
            "http://127.0.0.1/cb",
            "verifier-1",
        )
        .await
        .expect("exchange");
        assert_eq!(tokens.access_token, "ghu_at");
        assert_eq!(tokens.refresh_token.as_deref(), Some("ghr_rt"));
        assert!(tokens.access_expires_at.is_some());
        assert!(tokens.refresh_expires_at.is_some());
        let request = server.await.expect("server task");
        assert!(
            request.starts_with("POST /login/oauth/access_token"),
            "{request}"
        );
        assert!(request.contains("code_verifier=verifier-1"), "{request}");
        assert!(request.contains("client_secret=csecret"), "{request}");
    }

    #[tokio::test]
    async fn exchange_absent_expiries_are_null() {
        let (base, server) = serve_once(http_response(
            "200 OK",
            r#"{"access_token":"ghu_at","token_type":"bearer"}"#,
        ))
        .await;
        let client = test_client();
        let tokens = exchange_github_code(
            &client,
            &base,
            "cid",
            "csecret",
            "code-1",
            "http://127.0.0.1/cb",
            "verifier-1",
        )
        .await
        .expect("exchange");
        assert_eq!(tokens.access_expires_at, None);
        assert_eq!(tokens.refresh_expires_at, None);
        assert_eq!(tokens.refresh_token, None);
        let _ = server.await.expect("server task");
    }

    #[tokio::test]
    async fn exchange_error_body_fails_any_status_without_leaking() {
        for (status_line, body) in [
            (
                "200 OK",
                r#"{"error":"bad_verification_code","error_description":"CANARY-DESC"}"#,
            ),
            (
                "401 Unauthorized",
                r#"{"error":"incorrect_client_credentials","error_description":"CANARY-DESC"}"#,
            ),
        ] {
            let (base, server) = serve_once(http_response(status_line, body)).await;
            let client = test_client();
            let err = exchange_github_code(
                &client,
                &base,
                "cid",
                "csecret",
                "code-1",
                "http://127.0.0.1/cb",
                "verifier-1",
            )
            .await
            .unwrap_err();
            let text = err.house_text();
            assert!(!text.contains("CANARY"), "description leaked: {text}");
            match &err {
                GitHubHttpError::Provider { code, .. } => assert!(code.is_some()),
                other => panic!("expected Provider, got {other:?}"),
            }
            let _ = server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn exchange_oversized_and_redirect_fail() {
        let big = format!("{{\"access_token\":\"{}\"}}", "x".repeat(BODY_CAP + 16));
        let (base, server) = serve_once(http_response("200 OK", &big)).await;
        let client = test_client();
        let err = exchange_github_code(
            &client,
            &base,
            "cid",
            "csecret",
            "code-1",
            "http://127.0.0.1/cb",
            "verifier-1",
        )
        .await
        .unwrap_err();
        assert_eq!(err, GitHubHttpError::TooLarge);
        let _ = server.await.expect("server task");

        let (base, server) = serve_once(
            "HTTP/1.1 302 Found\r\nLocation: https://example.com/elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_owned(),
        )
        .await;
        let err = exchange_github_code(
            &client,
            &base,
            "cid",
            "csecret",
            "code-1",
            "http://127.0.0.1/cb",
            "verifier-1",
        )
        .await
        .unwrap_err();
        assert_eq!(err, GitHubHttpError::Redirect);
        let _ = server.await.expect("server task");
    }

    #[tokio::test]
    async fn fetch_user_validates_identity() {
        let client = test_client();
        let (base, server) =
            serve_once(http_response("200 OK", r#"{"id":42,"login":"octocat"}"#)).await;
        let (id, login) = fetch_github_user(&client, &base, "ghu_at")
            .await
            .expect("user");
        assert_eq!(id, "42");
        assert_eq!(login, "octocat");
        let request = server.await.expect("server task");
        assert!(request.starts_with("GET /user"), "{request}");
        assert!(
            request.contains("authorization: Bearer ghu_at")
                || request.contains("Authorization: Bearer ghu_at"),
            "{request}"
        );

        for body in [
            r#"{"id":0,"login":"octocat"}"#,
            r#"{"id":42,"login":"bad login!"}"#,
        ] {
            let (base, server) = serve_once(http_response("200 OK", body)).await;
            let err = fetch_github_user(&client, &base, "ghu_at")
                .await
                .unwrap_err();
            assert_eq!(err, GitHubHttpError::Malformed, "{body}");
            let _ = server.await.expect("server task");
        }
    }

    #[tokio::test]
    async fn revoke_shape_and_confirmation() {
        let client = test_client();
        let (base, server) = serve_once(
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        )
        .await;
        assert!(revoke_github_token(&client, &base, "cid", "csecret", "ghu_at").await);
        let request = server.await.expect("server task");
        assert!(
            request.starts_with("DELETE /applications/cid/token"),
            "{request}"
        );
        let auth_line = request
            .lines()
            .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
            .expect("basic auth header");
        let encoded = auth_line.split_whitespace().nth(2).expect("basic payload");
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .expect("decode");
        assert_eq!(String::from_utf8_lossy(&decoded), "cid:csecret");
        assert!(request.contains("\"access_token\":\"ghu_at\""), "{request}");
        assert!(
            !request.contains("/grant"),
            "never the grant endpoint: {request}"
        );

        let (base, server) = serve_once(http_response("500 Internal Server Error", "{}")).await;
        assert!(!revoke_github_token(&client, &base, "cid", "csecret", "ghu_at").await);
        let _ = server.await.expect("server task");
    }

    #[test]
    fn validate_base_cases() {
        assert_eq!(
            validate_github_base("https://github.com"),
            Some("https://github.com".to_owned())
        );
        assert_eq!(
            validate_github_base("https://github.example.com/"),
            Some("https://github.example.com".to_owned())
        );
        assert_eq!(
            validate_github_base("http://127.0.0.1:9999"),
            Some("http://127.0.0.1:9999".to_owned())
        );
        assert_eq!(validate_github_base("http://github.com"), None);
        assert_eq!(validate_github_base("https://user:pw@github.com"), None);
        assert_eq!(validate_github_base("notaurl"), None);
        assert_eq!(
            host_of_base("https://github.com"),
            Some("github.com".to_owned())
        );
    }

    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, Store};

    const AT: &str = "2026-01-01T00:00:00.000Z";

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-github-oauth-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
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
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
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

    async fn seed_github_connection(
        state: &AppState,
        cid: Uuid,
        app_key: Option<&str>,
        auth_kind: &str,
        config: &str,
    ) -> Uuid {
        seed_github_connection_p(state, cid, app_key, auth_kind, "per_user", config).await
    }

    async fn seed_github_connection_p(
        state: &AppState,
        cid: Uuid,
        app_key: Option<&str>,
        auth_kind: &str,
        credential_policy: &str,
        config: &str,
    ) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: app_key.map(str::to_owned),
                    name: format!("App {}-{}", app_key.unwrap_or("none"), Uuid::now_v7()),
                    type_: "rest_api".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("application");
        let conn_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, enabled, auth_kind, credential_policy, config, created_at, updated_at) VALUES (?, ?, ?, 'GitHub', ?, 'plugin', 'active', 1, ?, ?, ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(auth_kind)
        .bind(credential_policy)
        .bind(config)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("connection");
        conn_id
    }

    fn host_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::HOST,
            axum::http::HeaderValue::from_static("127.0.0.1:3100"),
        );
        headers
    }

    async fn call_put_oauth_client(
        state: &AppState,
        actor: Actor,
        connection_id: Uuid,
        headers: HeaderMap,
        body: Option<Value>,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = put_oauth_client_handler(
            State(state.clone()),
            actor,
            Path(connection_id.to_string()),
            headers,
            body.map(Json),
        )
        .await;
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

    fn client_body(client_id: &str, secret: &str) -> Option<Value> {
        Some(json!({ "clientId": client_id, "clientSecret": secret }))
    }

    #[tokio::test]
    async fn put_oauth_client_admin_stores_encrypted_secret() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301A").await;
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (status, body) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            conn,
            host_headers(),
            client_body("cid-123", "CANARY-SECRET"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["clientId"], "cid-123");
        assert_eq!(body["secretStored"], true);
        assert!(
            body["callbackAddress"]
                .as_str()
                .expect("callback")
                .ends_with(CALLBACK_PATH),
            "{body}"
        );
        assert!(!body.to_string().contains("CANARY-SECRET"));
        // Stored encrypted under the frozen name; decrypts back.
        let decrypted = decrypt_client_secret(&state, cid, conn)
            .await
            .expect("decrypt")
            .expect("secret present");
        assert_eq!(decrypted, "CANARY-SECRET");
        let row = state
            .store
            .get_tool_connection_in_company(cid, conn)
            .await
            .expect("row")
            .expect("connection");
        let config: Value = serde_json::from_str(&row.config).expect("config json");
        assert_eq!(config["oauth"]["clientId"], "cid-123");
        assert!(!row.config.contains("CANARY-SECRET"));
    }

    #[tokio::test]
    async fn put_oauth_client_gates() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301G").await;
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let member = member_with_role(&state, cid, "member", "Member").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        // Non-admin member -> 403.
        let (status, body) = call_put_oauth_client(
            &state,
            session_board(member, vec![cid]),
            conn,
            host_headers(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        // Agent actor -> 403 people-only.
        let (status, _) = call_put_oauth_client(
            &state,
            Actor::Agent {
                agent_id: Uuid::new_v4(),
                company_id: cid,
                responsible_user_id: String::new(),
                run_id: None,
                relayed_human_user_id: None,
            },
            conn,
            host_headers(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Non-GitHub connection -> 422.
        let other = seed_github_connection(&state, cid, Some("gitlab"), "oauth", "{}").await;
        let (status, _) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            other,
            host_headers(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // GitHub (config marker) but auth_kind != oauth -> 422.
        let apikey = seed_github_connection(
            &state,
            cid,
            Some("github2"),
            "api_key",
            r#"{"sourceTemplateKey":"github"}"#,
        )
        .await;
        let (status, _) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            apikey,
            host_headers(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // No resolvable callback -> 422 and ZERO secret writes.
        let (status, _) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            conn,
            HeaderMap::new(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            find_client_secret(&state, cid, conn)
                .await
                .expect("find")
                .is_none()
        );
        // Missing clientSecret -> 422.
        let (status, _) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            conn,
            host_headers(),
            Some(json!({ "clientId": "cid" })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // Unknown connection -> masked 404.
        let (status, body) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            Uuid::new_v4(),
            host_headers(),
            client_body("cid", "s"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
        assert_eq!(body["error"], CONNECTION_NOT_FOUND);
    }

    #[tokio::test]
    async fn client_id_change_marks_grants_needing_reauthorization() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301C").await;
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let conn = seed_github_connection(
            &state,
            cid,
            Some("github"),
            "oauth",
            r#"{"oauth":{"clientId":"old-id"}}"#,
        )
        .await;
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, status, created_at, updated_at) VALUES ('grant-1', ?, ?, 'user', ?, 'active', ?, ?)",
        )
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(owner.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant");
        // Secret-only rotation (same clientId) keeps the grant active.
        let (status, body) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            conn,
            host_headers(),
            client_body("old-id", "secret-v1"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants[0].status, "active");
        // Client-id change marks needs_reauthorization.
        let (status, body) = call_put_oauth_client(
            &state,
            session_board(owner, vec![cid]),
            conn,
            host_headers(),
            client_body("new-id", "secret-v2"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants 2");
        assert_eq!(grants[0].status, "needs_reauthorization");
        assert_eq!(
            decrypt_client_secret(&state, cid, conn)
                .await
                .expect("decrypt")
                .as_deref(),
            Some("secret-v2")
        );
    }

    async fn seed_session(state: &AppState, user_id: Uuid, token: &str) -> Uuid {
        state
            .store
            .create_session(
                user_id,
                &sha256_hex(token),
                time::OffsetDateTime::now_utc() + time::Duration::days(1),
            )
            .await
            .expect("session")
    }

    fn session_headers(token: &str) -> HeaderMap {
        let mut headers = host_headers();
        headers.insert(
            axum::http::header::COOKIE,
            axum::http::HeaderValue::from_str(&format!("pc_session={token}")).expect("cookie"),
        );
        headers
    }

    async fn configure_client(state: &AppState, admin: Uuid, cid: Uuid, conn: Uuid) {
        let (status, body) = call_put_oauth_client(
            state,
            session_board(admin, vec![cid]),
            conn,
            host_headers(),
            client_body("cid-123", "client-secret-value"),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    }

    async fn call_start(
        state: &AppState,
        actor: Actor,
        connection_id: Uuid,
        headers: HeaderMap,
        body: Option<Value>,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = start_oauth_handler(
            State(state.clone()),
            actor,
            Path(connection_id.to_string()),
            headers,
            body.map(Json),
        )
        .await;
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

    fn query_param(url: &str, name: &str) -> String {
        let query = url.split('?').nth(1).unwrap_or_default();
        for pair in query.split('&') {
            if let Some((key, value)) = pair.split_once('=')
                && key == name
            {
                return value.to_owned();
            }
        }
        String::new()
    }

    fn percent_decode(text: &str) -> String {
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'%' && i + 2 < bytes.len() {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("00");
                out.push(u8::from_str_radix(hex, 16).unwrap_or(0));
                i += 3;
            } else {
                out.push(bytes[i]);
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    #[tokio::test]
    async fn start_per_user_happy_and_shared_admin() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301S").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        let session_id = seed_session(&state, starter, "tok-starter").await;

        let (status, body) = call_start(
            &state,
            session_board(starter, vec![cid]),
            conn,
            session_headers("tok-starter"),
            Some(json!({ "asCurrentUser": true })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let url = body["authorizationUrl"].as_str().expect("url");
        assert!(
            url.starts_with("https://github.com/login/oauth/authorize?"),
            "{url}"
        );
        assert_eq!(query_param(url, "client_id"), "cid-123");
        assert_eq!(query_param(url, "code_challenge_method"), "S256");
        assert_eq!(query_param(url, "scope"), "offline_access");
        assert_eq!(query_param(url, "prompt"), "select_account");
        assert_eq!(query_param(url, "code_challenge").len(), 43);
        let redirect = percent_decode(&query_param(url, "redirect_uri"));
        assert!(redirect.ends_with(CALLBACK_PATH), "{redirect}");
        assert!(body["expiresAt"].as_str().is_some_and(|t| t > AT));

        // Stored attempt: hashed state, encrypted verifier that
        // reproduces the challenge, subject = starter.
        let state_raw = query_param(url, "state");
        let attempt = state
            .store
            .get_tool_oauth_state(&sha256_hex(&state_raw))
            .await
            .expect("load attempt")
            .expect("attempt stored");
        assert_eq!(
            attempt.subject_user_id.as_deref(),
            Some(starter.to_string().as_str())
        );
        assert_eq!(attempt.session_id, session_id.to_string());
        assert_eq!(attempt.client_id, "cid-123");
        assert_eq!(attempt.credential_policy, "per_user");
        let provider = global_provider(&state.config).expect("provider");
        let verifier = provider
            .decrypt(&cid.to_string(), &attempt.code_verifier_enc)
            .expect("decrypt verifier");
        assert_eq!(verifier.len(), 64);
        use sha2::Digest as _;
        let digest = sha2::Sha256::digest(verifier.as_bytes());
        assert_eq!(b64url(&digest), query_param(url, "code_challenge"));
        assert!(!attempt.code_verifier_enc.contains(&verifier));

        // Shared connection: admin starter, subject NULL.
        let shared = seed_github_connection_p(
            &state,
            cid,
            Some("github2"),
            "oauth",
            "shared",
            r#"{"sourceTemplateKey":"github"}"#,
        )
        .await;
        configure_client(&state, admin, cid, shared).await;
        seed_session(&state, admin, "tok-admin").await;
        let (status, body) = call_start(
            &state,
            session_board(admin, vec![cid]),
            shared,
            session_headers("tok-admin"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let url = body["authorizationUrl"].as_str().expect("url");
        let attempt = state
            .store
            .get_tool_oauth_state(&sha256_hex(&query_param(url, "state")))
            .await
            .expect("load attempt")
            .expect("attempt stored");
        assert_eq!(attempt.subject_user_id, None);
    }

    #[tokio::test]
    async fn start_gates() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301T").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let member = member_with_role(&state, cid, "member", "Member").await;
        let viewer = member_with_role(&state, cid, "viewer", "Viewer").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        seed_session(&state, member, "tok-member").await;
        seed_session(&state, viewer, "tok-viewer").await;
        seed_session(&state, admin, "tok-admin").await;
        let as_me = Some(json!({ "asCurrentUser": true }));

        // Viewer -> 403.
        let (status, _) = call_start(
            &state,
            session_board(viewer, vec![cid]),
            conn,
            session_headers("tok-viewer"),
            as_me.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Agent actor -> 403.
        let (status, _) = call_start(
            &state,
            Actor::Agent {
                agent_id: Uuid::new_v4(),
                company_id: cid,
                responsible_user_id: String::new(),
                run_id: None,
                relayed_human_user_id: None,
            },
            conn,
            session_headers("tok-member"),
            as_me.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Per-user without asCurrentUser -> 422.
        let (status, _) = call_start(
            &state,
            session_board(member, vec![cid]),
            conn,
            session_headers("tok-member"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // Missing session cookie -> 403.
        let (status, _) = call_start(
            &state,
            session_board(member, vec![cid]),
            conn,
            host_headers(),
            as_me.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Shared: member starter -> 403 admin required.
        let shared = seed_github_connection_p(
            &state,
            cid,
            Some("github2"),
            "oauth",
            "shared",
            r#"{"sourceTemplateKey":"github"}"#,
        )
        .await;
        configure_client(&state, admin, cid, shared).await;
        let (status, _) = call_start(
            &state,
            session_board(member, vec![cid]),
            shared,
            session_headers("tok-member"),
            Some(json!({})),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Shared with asCurrentUser=true by admin -> 422.
        let (status, _) = call_start(
            &state,
            session_board(admin, vec![cid]),
            shared,
            session_headers("tok-admin"),
            as_me.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // Archived connection -> 409.
        sqlx::query("UPDATE tool_connections SET status = 'archived' WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive");
        let (status, _) = call_start(
            &state,
            session_board(member, vec![cid]),
            conn,
            session_headers("tok-member"),
            as_me.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
        // Unconfigured client -> 422.
        sqlx::query("UPDATE tool_connections SET status = 'active' WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("unarchive");
        let fresh = seed_github_connection(&state, cid, Some("github3"), "oauth", "{}").await;
        let (status, _) = call_start(
            &state,
            session_board(member, vec![cid]),
            fresh,
            session_headers("tok-member"),
            as_me,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn start_cap_and_expired_sweep() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301U").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        seed_session(&state, admin, "tok-admin").await;
        for index in 0..10 {
            state
                .store
                .insert_tool_oauth_state(&paperclip_db::NewToolOauthState {
                    state_hash: format!("seed-{index}"),
                    company_id: cid,
                    connection_id: conn,
                    code_verifier_enc: "enc".to_owned(),
                    client_id: "cid-123".to_owned(),
                    redirect_uri: "https://x/cb".to_owned(),
                    credential_policy: "per_user".to_owned(),
                    created_by_user_id: admin.to_string(),
                    session_id: "s".to_owned(),
                    subject_user_id: Some(admin.to_string()),
                    subject_agent_id: None,
                    return_to: None,
                    issue_id: None,
                    interaction_id: None,
                    requested_scopes: None,
                    expires_at: "2999-01-01T00:00:00.000Z".to_owned(),
                    created_at: AT.to_owned(),
                })
                .await
                .expect("seed attempt");
        }
        let body = Some(json!({ "asCurrentUser": true }));
        let (status, _) = call_start(
            &state,
            session_board(admin, vec![cid]),
            conn,
            session_headers("tok-admin"),
            body.clone(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::TOO_MANY_REQUESTS);
        // Expire one attempt; the sweep frees a slot.
        sqlx::query("UPDATE tool_oauth_states SET expires_at = '2000-01-01T00:00:00.000Z' WHERE state_hash = 'seed-0'")
            .execute(state.store.pool())
            .await
            .expect("expire one");
        let (status, body) = call_start(
            &state,
            session_board(admin, vec![cid]),
            conn,
            session_headers("tok-admin"),
            body,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert!(
            state
                .store
                .get_tool_oauth_state("seed-0")
                .await
                .expect("get swept")
                .is_none()
        );
    }

    /// Scripted fake GitHub: serves each canned response to
    /// consecutive connections in order; returns base URL and
    /// the captured requests once the script is exhausted
    /// (empty script: one short accept window, then empty).
    async fn serve_scripted(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        serve_gated(responses, None).await
    }

    /// Says when the first request is there, and answers it when it is told.
    type Gate = (
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    async fn serve_gated(
        responses: Vec<String>,
        mut gate: Option<Gate>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake github");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let mut captured = Vec::new();
            if responses.is_empty() {
                let _ =
                    tokio::time::timeout(std::time::Duration::from_millis(700), listener.accept())
                        .await;
                return captured;
            }
            for response in responses {
                let accepted =
                    tokio::time::timeout(std::time::Duration::from_secs(10), listener.accept())
                        .await
                        .expect("accept within timeout")
                        .expect("accept");
                let mut socket = accepted.0;
                let mut request = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    let read = socket.read(&mut buf).await.expect("read request");
                    if read == 0 {
                        break;
                    }
                    request.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&request);
                    if let Some(pos) = text.find("\r\n\r\n") {
                        let header = &text[..pos];
                        let content_length: usize = header
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse().ok())
                            })
                            .unwrap_or(0);
                        if request.len() >= pos + 4 + content_length {
                            break;
                        }
                    }
                }
                if let Some((there, go)) = gate.take() {
                    let _ = there.send(());
                    let _ = go.await;
                }
                socket
                    .write_all(response.as_bytes())
                    .await
                    .expect("write response");
                captured.push(String::from_utf8_lossy(&request).into_owned());
            }
            captured
        });
        (format!("http://{addr}"), handle)
    }

    async fn github_config_state(web_base: &str, api_base: &str) -> AppState {
        let home = std::env::temp_dir().join(format!(
            "paperclip-github-oauth-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let web_base = web_base.to_owned();
        let api_base = api_base.to_owned();
        let config = crate::config::Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_GITHUB_WEB_BASE_URL" => Some(web_base.clone()),
            "PAPERCLIP_GITHUB_API_BASE_URL" => Some(api_base.clone()),
            _ => None,
        })
        .expect("config");
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, config)
    }

    async fn call_callback(
        state: &AppState,
        headers: HeaderMap,
        params: std::collections::HashMap<String, String>,
    ) -> (axum::http::StatusCode, HeaderMap) {
        let response = oauth_callback_handler(
            State(state.clone()),
            Ok(Actor::None),
            headers,
            Ok(axum::extract::Query(params)),
        )
        .await;
        (response.status(), response.headers().clone())
    }

    fn location_of(headers: &HeaderMap) -> String {
        headers
            .get(axum::http::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    fn exchange_ok_body() -> String {
        http_response(
            "200 OK",
            r#"{"access_token":"ghu_new","refresh_token":"ghr_new","expires_in":28800,"refresh_token_expires_in":100000}"#,
        )
    }

    fn user_ok_body(id: i64) -> String {
        http_response("200 OK", &format!(r#"{{"id":{id},"login":"octocat"}}"#))
    }

    /// Starter plumbing: configured per-user connection + open
    /// attempt; returns (cid, starter, conn, state_raw, session_id).
    async fn open_attempt(
        state: &AppState,
        cid: Uuid,
        admin: Uuid,
        starter: Uuid,
        conn: Uuid,
        token: &str,
    ) -> (String, Uuid) {
        configure_client(state, admin, cid, conn).await;
        let session_id = seed_session(state, starter, token).await;
        let (status, body) = call_start(
            state,
            session_board(starter, vec![cid]),
            conn,
            session_headers(token),
            Some(json!({ "asCurrentUser": true })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let url = body["authorizationUrl"].as_str().expect("url");
        (query_param(url, "state"), session_id)
    }

    #[tokio::test]
    async fn callback_happy_personal_stores_and_redirects() {
        let (base, server) = serve_scripted(vec![exchange_ok_body(), user_ok_body(42)]).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301W").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (state_raw, _session_id) =
            open_attempt(&state, cid, admin, starter, conn, "tok-cb").await;

        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw.clone());
        params.insert("code".to_owned(), "code-1".to_owned());
        let (status, headers) = call_callback(&state, session_headers("tok-cb"), params).await;
        assert_eq!(status, axum::http::StatusCode::SEE_OTHER);
        let location = location_of(&headers);
        assert_eq!(
            location,
            format!("/apps/{conn}/permissions?oauth=connected&code=connected")
        );
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        // Attempt consumed.
        assert!(
            state
                .store
                .get_tool_oauth_state(&sha256_hex(&state_raw))
                .await
                .expect("get attempt")
                .is_none()
        );
        // Grant + tenant + expiries.
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants.len(), 1);
        let grant = &grants[0];
        assert_eq!(grant.kind, "user");
        assert_eq!(grant.status, "active");
        assert_eq!(
            grant.subject_user_id.as_deref(),
            Some(starter.to_string().as_str())
        );
        let tenant: Value = serde_json::from_str(&grant.provider_tenant).expect("tenant");
        assert_eq!(tenant["github"]["id"], "42");
        assert_eq!(tenant["github"]["login"], "octocat");
        assert!(grant.access_token_expires_at.is_some());
        assert!(grant.refresh_token_expires_at.is_some());
        assert_eq!(grant.refresh_lease_id, None);
        // Personal secrets decrypt; declaration present.
        let defs = state
            .store
            .list_user_secret_definitions(cid)
            .await
            .expect("defs");
        let access_def = defs
            .iter()
            .find(|def| def.key == format!("tool_oauth.{conn}.oauth.access_token"))
            .expect("access definition");
        let value = state
            .store
            .get_user_secret_value(cid, &starter.to_string(), access_def.id)
            .await
            .expect("secret value")
            .expect("value stored");
        let provider = global_provider(&state.config).expect("provider");
        assert_eq!(
            provider
                .decrypt(&cid.to_string(), &value.ciphertext)
                .expect("decrypt"),
            "ghu_new"
        );
        assert!(
            state
                .store
                .is_user_secret_declared(
                    cid,
                    &access_def.id.to_string(),
                    "tool_connection",
                    &conn.to_string(),
                    "oauth.access_token",
                )
                .await
                .expect("declared")
        );
        // Exchange carried the stored verifier + code.
        let requests = server.await.expect("server task");
        assert_eq!(requests.len(), 2, "{requests:?}");
        assert!(requests[0].contains("code=code-1"), "{}", requests[0]);
        assert!(requests[1].starts_with("GET /user"), "{}", requests[1]);
        // The API of GitHub refuses who does not say what it is.
        for request in &requests {
            let request = request.to_ascii_lowercase();
            assert!(
                request.contains("\r\nuser-agent: paperclip\r\n"),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn callback_failures_uniform_and_not_consumed() {
        let (base, server) = serve_scripted(vec![]).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301X").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (state_raw, _s) = open_attempt(&state, cid, admin, starter, conn, "tok-cb2").await;
        let hash = sha256_hex(&state_raw);

        // Missing state -> unknown app failure.
        let (status, headers) = call_callback(
            &state,
            session_headers("tok-cb2"),
            std::collections::HashMap::new(),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::SEE_OTHER);
        assert_eq!(
            location_of(&headers),
            "/apps/unknown/permissions?oauth=failed&code=failed"
        );
        // Wrong session -> failed, attempt NOT consumed.
        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw.clone());
        params.insert("code".to_owned(), "code-1".to_owned());
        let (status, headers) =
            call_callback(&state, session_headers("tok-wrong"), params.clone()).await;
        assert_eq!(status, axum::http::StatusCode::SEE_OTHER);
        assert!(location_of(&headers).contains("code=failed"));
        assert!(
            state
                .store
                .get_tool_oauth_state(&hash)
                .await
                .expect("get attempt")
                .is_some()
        );
        // Error param -> denied + consumed.
        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw.clone());
        params.insert("error".to_owned(), "access_denied".to_owned());
        let (_, headers) = call_callback(&state, session_headers("tok-cb2"), params).await;
        assert!(
            location_of(&headers).contains("code=denied"),
            "{}",
            location_of(&headers)
        );
        assert!(
            state
                .store
                .get_tool_oauth_state(&hash)
                .await
                .expect("get attempt")
                .is_none()
        );
        // No GitHub request was ever made.
        let requests = server.await.expect("server task");
        assert!(requests.is_empty(), "{requests:?}");
    }

    #[tokio::test]
    async fn callback_rights_removed_never_exchanges() {
        let (base, server) = serve_scripted(vec![]).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301Y").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (state_raw, _s) = open_attempt(&state, cid, admin, starter, conn, "tok-cb3").await;
        sqlx::query(
            "UPDATE company_memberships SET status = 'inactive' \
             WHERE company_id = ? AND principal_id = ?",
        )
        .bind(cid.to_string())
        .bind(starter.to_string())
        .execute(state.store.pool())
        .await
        .expect("deactivate membership");
        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw.clone());
        params.insert("code".to_owned(), "code-1".to_owned());
        let (_, headers) = call_callback(&state, session_headers("tok-cb3"), params).await;
        assert!(location_of(&headers).contains("code=failed"));
        // Not consumed (step 3 exits before step 4).
        assert!(
            state
                .store
                .get_tool_oauth_state(&sha256_hex(&state_raw))
                .await
                .expect("get attempt")
                .is_some()
        );
        let requests = server.await.expect("server task");
        assert!(requests.is_empty(), "exchange spy saw: {requests:?}");
    }

    #[tokio::test]
    async fn callback_concurrent_exactly_one_exchange() {
        let (base, server) = serve_scripted(vec![exchange_ok_body(), user_ok_body(42)]).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301Z").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (state_raw, _s) = open_attempt(&state, cid, admin, starter, conn, "tok-cb4").await;
        let make_params = |state_raw: &str| {
            let mut params = std::collections::HashMap::new();
            params.insert("state".to_owned(), state_raw.to_owned());
            params.insert("code".to_owned(), "code-1".to_owned());
            params
        };
        let first = call_callback(&state, session_headers("tok-cb4"), make_params(&state_raw));
        let second = call_callback(&state, session_headers("tok-cb4"), make_params(&state_raw));
        let (one, two) = tokio::join!(first, second);
        let locations = [location_of(&one.1), location_of(&two.1)];
        let connected = locations
            .iter()
            .filter(|l| l.contains("code=connected"))
            .count();
        let failed = locations
            .iter()
            .filter(|l| l.contains("code=failed"))
            .count();
        assert_eq!((connected, failed), (1, 1), "{locations:?}");
        let requests = server.await.expect("server task");
        assert_eq!(requests.len(), 2, "exactly one exchange+user: {requests:?}");
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants.len(), 1);
    }

    #[tokio::test]
    async fn callback_different_account_revokes_new_token() {
        let (base, server) = serve_scripted(vec![
            exchange_ok_body(),
            user_ok_body(42),
            exchange_ok_body(),
            user_ok_body(99),
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        ])
        .await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301D").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (state_raw, _s) = open_attempt(&state, cid, admin, starter, conn, "tok-cb5").await;
        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw);
        params.insert("code".to_owned(), "code-1".to_owned());
        let (_, headers) = call_callback(&state, session_headers("tok-cb5"), params).await;
        assert!(location_of(&headers).contains("code=connected"));

        // Second sign-in as a different GitHub account.
        let (state_raw2, _s2) = open_attempt(&state, cid, admin, starter, conn, "tok-cb5b").await;
        let mut params = std::collections::HashMap::new();
        params.insert("state".to_owned(), state_raw2);
        params.insert("code".to_owned(), "code-2".to_owned());
        let (_, headers) = call_callback(&state, session_headers("tok-cb5b"), params).await;
        assert!(
            location_of(&headers).contains("code=different_account"),
            "{}",
            location_of(&headers)
        );
        let requests = server.await.expect("server task");
        assert_eq!(requests.len(), 5, "{requests:?}");
        assert!(
            requests[4].starts_with("DELETE /applications/cid-123/token"),
            "{}",
            requests[4]
        );
        // Original grant untouched.
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants.len(), 1);
        assert_eq!(grants[0].status, "active");
    }

    #[tokio::test]
    async fn start_api_host_rule_422_when_web_unset() {
        // Enterprise API base with no web base configured.
        let home = std::env::temp_dir().join(format!(
            "paperclip-github-oauth-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        let config = crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_GITHUB_API_BASE_URL" => Some("https://github.example.com/api/v3".to_owned()),
            _ => None,
        })
        .expect("config");
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, config);
        let cid = seed_company(&state, "W301V").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        seed_session(&state, admin, "tok-admin").await;
        let (status, body) = call_start(
            &state,
            session_board(admin, vec![cid]),
            conn,
            session_headers("tok-admin"),
            Some(json!({ "asCurrentUser": true })),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("PAPERCLIP_GITHUB_WEB_BASE_URL")
        );
    }

    async fn seed_grant(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        kind: &str,
        subject_user: Option<Uuid>,
        created_by: Uuid,
        is_default: bool,
    ) -> String {
        let subject_agent: Option<Uuid> = if kind == "agent" {
            Some(
                state
                    .store
                    .create_agent(
                        cid,
                        "Grant Agent",
                        paperclip_domain::AgentRole::Engineer,
                        &paperclip_domain::AdapterType::new("process").expect("adapter"),
                        &json!({}),
                        None,
                        false,
                    )
                    .await
                    .expect("agent")
                    .id,
            )
        } else {
            None
        };
        let grant_id = Uuid::now_v7().to_string();
        let tenant = r#"{"github":{"id":"42","login":"octocat"},"tokenHash":"CANARY-TENANT"}"#;
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, subject_agent_id, provider_tenant, credential_secret_refs, status, is_default, created_by_user_id, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, '[]', 'active', ?, ?, ?, ?)",
        )
        .bind(&grant_id)
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(kind)
        .bind(subject_user.map(|id| id.to_string()))
        .bind(subject_agent.map(|id| id.to_string()))
        .bind(tenant)
        .bind(i64::from(is_default))
        .bind(created_by.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed grant");
        grant_id
    }

    async fn call_list_grants(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = list_grants_handler(State(state.clone()), actor, Path(conn.to_string())).await;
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

    async fn call_put_members(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        grant_id: &str,
        body: Option<Value>,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = put_grant_members_handler(
            State(state.clone()),
            actor,
            Path((conn.to_string(), grant_id.to_owned())),
            body.map(Json),
        )
        .await;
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

    async fn call_delete_grant(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        grant_id: &str,
    ) -> (axum::http::StatusCode, Value) {
        use axum::response::IntoResponse as _;
        let result = delete_grant_handler(
            State(state.clone()),
            actor,
            Path((conn.to_string(), grant_id.to_owned())),
        )
        .await;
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

    #[tokio::test]
    async fn grants_list_visibility_matrix() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301L").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let other = member_with_role(&state, cid, "member", "Other").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let org_grant = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        let own_grant = seed_grant(&state, cid, conn, "user", Some(starter), starter, false).await;
        seed_grant(&state, cid, conn, "user", Some(other), other, false).await;
        seed_grant(&state, cid, conn, "agent", None, admin, false).await;
        sqlx::query(
            "INSERT INTO connection_grant_members (id, company_id, grant_id, subject_type, subject_id, created_at) VALUES (?, ?, ?, 'user', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&org_grant)
        .bind(starter.to_string())
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("audience row");

        // Member: org + own only; canConfigure false; members hidden.
        let (status, body) =
            call_list_grants(&state, session_board(starter, vec![cid]), conn).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let ids: Vec<&str> = body["grants"]
            .as_array()
            .expect("grants")
            .iter()
            .map(|grant| grant["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![org_grant.as_str(), own_grant.as_str()]);
        assert_eq!(body["canConfigure"], false);
        assert_eq!(body["members"].as_array().expect("members").len(), 0);
        let rendered = body.to_string();
        assert!(
            !rendered.contains("CANARY-TENANT"),
            "tenant leaked: {rendered}"
        );
        assert!(!rendered.contains("credentialSecretRefs"), "refs leaked");
        assert_eq!(body["grants"][0]["login"], "octocat");

        // Admin: all four kinds visible; members exposed.
        let (status, body) = call_list_grants(&state, session_board(admin, vec![cid]), conn).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["grants"].as_array().expect("grants").len(), 4);
        assert_eq!(body["canConfigure"], true);
        assert_eq!(
            body["members"].as_array().expect("members"),
            &vec![json!(starter.to_string())]
        );

        // Foreign-company member -> masked 404.
        let (status, body) =
            call_list_grants(&state, session_board(other, vec![Uuid::new_v4()]), conn).await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], CONNECTION_NOT_FOUND);
    }

    #[tokio::test]
    async fn put_members_audience_rules() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301M").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let other = member_with_role(&state, cid, "member", "Other").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let org_grant = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        let user_grant = seed_grant(&state, cid, conn, "user", Some(starter), starter, false).await;

        // Non-admin non-creator -> 403.
        let (status, _) = call_put_members(
            &state,
            session_board(starter, vec![cid]),
            conn,
            &org_grant,
            Some(json!({ "memberUserIds": [other.to_string()] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Non-org grant -> 400.
        let (status, _) = call_put_members(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &user_grant,
            Some(json!({ "memberUserIds": [] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        // Unknown member -> 422.
        let (status, _) = call_put_members(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &org_grant,
            Some(json!({ "memberUserIds": [Uuid::new_v4().to_string()] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        // Happy replace (dedup + trim).
        let (status, body) = call_put_members(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &org_grant,
            Some(json!({ "memberUserIds": [
                format!(" {} ", starter),
                starter.to_string(),
                other.to_string()
            ] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["everyone"], false);
        assert_eq!(body["members"].as_array().expect("members").len(), 2);
        let rows = state
            .store
            .list_connection_grant_members(cid, std::slice::from_ref(&org_grant))
            .await
            .expect("members");
        assert_eq!(rows.len(), 2);
        // Empty clears to everyone.
        let (status, body) = call_put_members(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &org_grant,
            Some(json!({ "memberUserIds": [] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["everyone"], true);
        // Empty with inactive former member listed -> 409.
        sqlx::query(
            "INSERT INTO connection_grant_members (id, company_id, grant_id, subject_type, subject_id, created_at) VALUES (?, ?, ?, 'user', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&org_grant)
        .bind(Uuid::new_v4().to_string())
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("stale audience row");
        let (status, _) = call_put_members(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &org_grant,
            Some(json!({ "memberUserIds": [] })),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CONFLICT);
    }

    async fn seed_token_secret(state: &AppState, cid: Uuid, name: &str, plaintext: &str) -> Uuid {
        let provider = global_provider(&state.config).expect("provider");
        let ciphertext = provider
            .encrypt(&cid.to_string(), plaintext)
            .expect("encrypt");
        state
            .store
            .create_secret_wide(paperclip_db::NewSecret {
                company_id: cid,
                name: name.to_owned(),
                key: None,
                scope: "company".to_owned(),
                ciphertext: ciphertext.clone(),
                created_by_user_id: None,
                provider: Some("local_encrypted".to_owned()),
                description: None,
                external_ref: None,
                provider_config_id: None,
                owner_user_id: None,
                user_secret_definition_id: None,
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: sha256_hex(plaintext),
                fingerprint_sha256: sha256_hex(&ciphertext),
            })
            .await
            .expect("secret")
            .id
    }

    #[tokio::test]
    async fn delete_grant_revokes_secrets_and_github() {
        let (base, server) = serve_scripted(vec![
            "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
        ])
        .await;
        // By the API: the web address has no such route.
        let state = github_config_state("https://web.example.test", &base).await;
        let cid = seed_company(&state, "W301N").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let other = member_with_role(&state, cid, "member", "Other").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        let token_secret = seed_token_secret(
            &state,
            cid,
            &format!("tool_oauth:{conn}:oauth.access_token"),
            "ghu_tok",
        )
        .await;
        let grant_id = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        let refs =
            json!([{ "secretId": token_secret.to_string(), "configPath": "oauth.access_token" }])
                .to_string();
        sqlx::query("UPDATE connection_grants SET credential_secret_refs = ? WHERE id = ?")
            .bind(&refs)
            .bind(&grant_id)
            .execute(state.store.pool())
            .await
            .expect("set refs");

        // Other member -> 403 (not subject/creator/admin).
        let (status, _) =
            call_delete_grant(&state, session_board(other, vec![cid]), conn, &grant_id).await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN);
        // Admin creator deletes: local revoke + secret gone + GitHub 204.
        let (status, body) =
            call_delete_grant(&state, session_board(admin, vec![cid]), conn, &grant_id).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["githubRevoked"], true);
        assert_eq!(body["grant"]["status"], "revoked");
        assert!(
            state
                .store
                .get_secret(token_secret)
                .await
                .expect("secret read")
                .is_none()
        );
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert_eq!(grants[0].status, "revoked");
        assert_eq!(grants[0].refresh_lease_id, None);
        let requests = server.await.expect("server task");
        assert_eq!(requests.len(), 1, "{requests:?}");
        assert!(
            requests[0].starts_with("DELETE /applications/cid-123/token"),
            "{}",
            requests[0]
        );
        assert!(
            requests[0].contains("\"access_token\":\"ghu_tok\""),
            "{}",
            requests[0]
        );

        // Unknown grant -> 404.
        let (status, _) = call_delete_grant(
            &state,
            session_board(admin, vec![cid]),
            conn,
            "no-such-grant",
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn delete_grant_github_failure_still_revokes_locally() {
        let (base, server) =
            serve_scripted(vec![http_response("500 Internal Server Error", "{}")]).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301O").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        let token_secret = seed_token_secret(
            &state,
            cid,
            &format!("tool_oauth:{conn}:oauth.access_token"),
            "ghu_tok",
        )
        .await;
        let grant_id = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        let refs =
            json!([{ "secretId": token_secret.to_string(), "configPath": "oauth.access_token" }])
                .to_string();
        sqlx::query("UPDATE connection_grants SET credential_secret_refs = ? WHERE id = ?")
            .bind(&refs)
            .bind(&grant_id)
            .execute(state.store.pool())
            .await
            .expect("set refs");
        let (status, body) =
            call_delete_grant(&state, session_board(admin, vec![cid]), conn, &grant_id).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["githubRevoked"], false);
        assert_eq!(body["grant"]["status"], "revoked");
        let _ = server.await.expect("server task");
    }

    /// An organization that signed in, with a token that ends in so many
    /// seconds, and what renews it.
    async fn signed_in(
        web_base: &str,
        name: &str,
        ends_in: Option<i64>,
    ) -> (AppState, Uuid, Uuid, String) {
        let state = github_config_state(web_base, web_base).await;
        signed_in_on(state, name, ends_in).await
    }

    async fn signed_in_on(
        state: AppState,
        name: &str,
        ends_in: Option<i64>,
    ) -> (AppState, Uuid, Uuid, String) {
        let cid = seed_company(&state, name).await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        let mut refs = Vec::new();
        for (path, value) in [
            // In this order: only the exact path counts.
            ("oauth.refresh_token", "ghr_old"),
            ("oauth.access_token", "ghu_old"),
        ] {
            let name = format!("tool_oauth:{conn}:{path}");
            let secret = seed_token_secret(&state, cid, &name, value).await;
            refs.push(json!({ "secretId": secret.to_string(), "configPath": path }));
        }
        let grant = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        sqlx::query(
            "UPDATE connection_grants SET credential_secret_refs = ?, \
             access_token_expires_at = ?, refreshed_at = ? WHERE id = ?",
        )
        .bind(json!(refs).to_string())
        .bind(ends_in.map(rfc3339_plus_seconds))
        .bind(AT)
        .bind(&grant)
        .execute(state.store.pool())
        .await
        .expect("sign in");
        (state, cid, conn, grant)
    }

    fn renewal(state: &AppState) -> crate::services::github_renewal::Renewal {
        let shared = &state.skill_scan_shared;
        crate::services::github_renewal::Renewal {
            store: state.store.clone(),
            provider: global_provider(&state.config).expect("provider"),
            client: shared.client.clone(),
            web_base: shared.web_base.clone(),
            api_base: state.config.github_api_base_url.clone(),
            refused: shared.refused.clone(),
            may_be_private: true,
        }
    }

    async fn grant_now(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
    ) -> paperclip_db::ConnectionGrantRow {
        let grants = state.store.list_tool_connection_grants(cid, conn).await;
        grants.expect("grants").remove(0)
    }

    #[tokio::test]
    async fn a_sign_in_is_renewed_once_for_all_who_need_it() {
        use crate::services::github_renewal::SignIn;
        let (base, server) = serve_scripted(vec![exchange_ok_body()]).await;
        let (state, cid, conn, grant) = signed_in(&base, "W301R", Some(-60)).await;
        let (one, two) = (renewal(&state), renewal(&state));
        let both = tokio::join!(one.keep_usable(cid, &grant), two.keep_usable(cid, &grant));
        assert_eq!(both.0.expect("one"), SignIn::Usable);
        assert_eq!(both.1.expect("two"), SignIn::Usable);
        let requests = server.await.expect("server task");
        assert_eq!(requests.len(), 1, "{requests:?}");
        for part in [
            "POST /login/oauth/access_token",
            "grant_type=refresh_token",
            "refresh_token=ghr_old",
            "client_secret=client-secret-value",
        ] {
            assert!(requests[0].contains(part), "{part}");
        }
        assert!(!requests[0].contains("ghu_old"));
        let now = grant_now(&state, cid, conn).await;
        assert_eq!(now.status, "active");
        assert_eq!(now.refresh_lease_id, None);
        assert_ne!(now.refreshed_at.as_deref(), Some(AT));
        assert!(now.access_token_expires_at > Some(rfc3339_plus_seconds(3600)));
        let token = decrypt_grant_access_token(&state, cid, &now).await;
        assert_eq!(token.as_deref(), Some("ghu_new"));
    }

    #[tokio::test]
    async fn a_sign_in_that_lasts_is_left_alone_until_it_is_refused() {
        use crate::services::github_renewal::SignIn;
        // Without an end, and with one far off.
        for (at, ends_in) in [None, Some(3600)].into_iter().enumerate() {
            let (base, server) = serve_scripted(vec![exchange_ok_body()]).await;
            let (state, cid, conn, grant) = signed_in(&base, &format!("W301S{at}"), ends_in).await;
            let renewal = renewal(&state);
            let kept = renewal.keep_usable(cid, &grant).await.expect("kept");
            assert_eq!(kept, SignIn::Usable);
            assert_eq!(
                grant_now(&state, cid, conn).await.refreshed_at.as_deref(),
                Some(AT)
            );
            // One that was renewed since then was not what GitHub refused.
            renewal.refused.note(&grant, Some("before"));
            renewal.keep_usable(cid, &grant).await.expect("kept");
            assert!(!server.is_finished());
            renewal.refused.note(&grant, Some(AT));
            let kept = renewal.keep_usable(cid, &grant).await.expect("kept");
            assert_eq!(kept, SignIn::Usable);
            let renewed = grant_now(&state, cid, conn).await.refreshed_at;
            assert_eq!(renewed.as_deref() != Some(AT), ends_in.is_some());
            server.abort();
        }
    }

    #[tokio::test]
    async fn what_github_answers_decides_over_a_sign_in() {
        use crate::services::github_renewal::SignIn;
        let error = |code: &str| http_response("200 OK", &format!(r#"{{"error":"{code}"}}"#));
        for (at, (answer, status, refs)) in [
            (Some(error("bad_refresh_token")), "needs_reauthorization", 0),
            (Some(error("incorrect_client_credentials")), "active", 2),
            (Some(error("application_suspended")), "active", 2),
            // It may have been done.
            (
                Some(http_response("502 Bad Gateway", "nope")),
                "needs_reauthorization",
                2,
            ),
            (
                Some(http_response("302 Found", "")),
                "needs_reauthorization",
                2,
            ),
            // Not so many at once.
            (
                Some(http_response("429 Too Many Requests", "slow down")),
                "active",
                2,
            ),
            // Nobody is there.
            (None, "active", 2),
        ]
        .into_iter()
        .enumerate()
        {
            let (base, server) = serve_scripted(answer.iter().cloned().collect()).await;
            if answer.is_none() {
                server.abort();
                let _ = server.await;
            }
            let (state, cid, conn, grant) =
                signed_in(&base, &format!("W301T{at}"), Some(-60)).await;
            let kept = renewal(&state)
                .keep_usable(cid, &grant)
                .await
                .expect("kept");
            let now = grant_now(&state, cid, conn).await;
            assert_eq!(now.status, status, "{at}");
            assert_eq!(now.refresh_lease_id, None, "{at}");
            let left: Value = serde_json::from_str(&now.credential_secret_refs).expect("refs");
            assert_eq!(left.as_array().expect("refs").len(), refs, "{at}");
            if status == "active" {
                assert!(matches!(kept, SignIn::Later(_)), "{at} {kept:?}");
            } else {
                assert_eq!(kept, SignIn::Ended, "{at}");
            }
        }
    }

    #[tokio::test]
    async fn a_renewal_belongs_to_whoever_holds_it() {
        use crate::services::github_renewal::SignIn;
        use paperclip_db::grant_renewal::RenewedTokens;
        let (state, cid, conn, grant) = signed_in("http://127.0.0.1:9", "W301U", Some(60)).await;
        let store = &state.store;
        let found = store.grant_to_renew(cid, &grant).await.expect("read");
        let found = found.expect("there");
        let later = rfc3339_plus_seconds(120);
        let take = async |id: &str| {
            let taken = store.take_renewal_lease(cid, &found, id, &later).await;
            taken.expect("taken")
        };
        assert!(take("one").await);
        assert!(!take("two").await);
        // It can still be used while somebody else renews it.
        let kept = renewal(&state)
            .keep_usable(cid, &grant)
            .await
            .expect("kept");
        assert_eq!(kept, SignIn::Usable);
        let sealed = prepare_secret(&state, cid, "ghu_new").expect("sealed");
        let renewed = RenewedTokens {
            access: sealed.clone(),
            refresh: Some(sealed),
            access_expires_at: Some(later.clone()),
            refresh_expires_at: None,
            keeps_refresh: false,
            about: None,
        };
        let saved = store.save_renewed_grant(cid, &grant, "two", &renewed).await;
        assert!(!saved.expect("saved"));
        // Whoever held it is gone, and may have sent the token.
        sqlx::query("UPDATE connection_grants SET refresh_lease_expires_at = ? WHERE id = ?")
            .bind(AT)
            .bind(&grant)
            .execute(store.pool())
            .await
            .expect("lease ends");
        let kept = renewal(&state)
            .keep_usable(cid, &grant)
            .await
            .expect("kept");
        assert_eq!(kept, SignIn::Ended);
        assert_eq!(
            grant_now(&state, cid, conn).await.status,
            "needs_reauthorization"
        );
        let saved = store.save_renewed_grant(cid, &grant, "one", &renewed).await;
        assert!(!saved.expect("saved"));
        assert!(!take("three").await);
    }

    #[tokio::test]
    async fn a_new_sign_in_is_not_ended_for_the_one_before() {
        use paperclip_db::grant_renewal::Ending;
        let (state, cid, conn, grant) = signed_in("http://127.0.0.1:9", "W301V", Some(-60)).await;
        let end = async |at: Option<&'static str>| {
            let store = &state.store;
            let ended = store.end_grant_sign_in(cid, &grant, Ending::AsRead(at), false);
            ended.await.expect("ended")
        };
        assert!(!end(Some("before")).await);
        assert_eq!(grant_now(&state, cid, conn).await.status, "active");
        assert!(end(Some(AT)).await);
    }

    /// Packets that nobody answers: the connection never opens, and nothing
    /// was sent.
    #[tokio::test]
    async fn a_sign_in_outlasts_that_github_cannot_be_reached() {
        use crate::services::github_renewal::SignIn;
        let socket = tokio::net::TcpSocket::new_v4().expect("socket");
        socket
            .bind("127.0.0.1:0".parse().expect("address"))
            .expect("bind");
        let listener = socket.listen(1).expect("listen");
        let addr = listener.local_addr().expect("addr");
        // Fill what waits to be accepted. From then on it is silent.
        let mut waiting = Vec::new();
        let short = std::time::Duration::from_millis(500);
        while let Ok(one) = tokio::time::timeout(short, tokio::net::TcpStream::connect(addr)).await
        {
            waiting.push(one.expect("connected"));
            assert!(waiting.len() < 50, "it never fills up");
        }
        let (state, cid, conn, grant) =
            signed_in(&format!("http://{addr}"), "W301X", Some(-60)).await;
        let kept = renewal(&state).keep_usable(cid, &grant).await;
        assert!(matches!(kept, Ok(SignIn::Later(_))), "{kept:?}");
        let now = grant_now(&state, cid, conn).await;
        assert_eq!(
            (now.status.as_str(), now.refresh_lease_id),
            ("active", None)
        );
    }

    #[tokio::test]
    async fn a_renewal_goes_on_when_nobody_waits_for_it() {
        let (there, is_there) = tokio::sync::oneshot::channel();
        let (go, may_go) = tokio::sync::oneshot::channel();
        let (base, _server) = serve_gated(vec![exchange_ok_body()], Some((there, may_go))).await;
        let (state, cid, conn, grant) = signed_in(&base, "W301Y", Some(-60)).await;
        let renewal = renewal(&state);
        let waits = tokio::spawn(async move { renewal.keep_usable(cid, &grant).await });
        is_there.await.expect("request");
        waits.abort();
        let _ = waits.await;
        go.send(()).expect("answer");
        for _ in 0..100 {
            let now = grant_now(&state, cid, conn).await;
            if now.refreshed_at.as_deref() != Some(AT) {
                let token = decrypt_grant_access_token(&state, cid, &now).await;
                assert_eq!(token.as_deref(), Some("ghu_new"));
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("it was not saved");
    }

    #[tokio::test]
    async fn a_token_that_comes_after_the_removal_is_ended() {
        use crate::services::github_renewal::SignIn;
        let (there, is_there) = tokio::sync::oneshot::channel();
        let (go, may_go) = tokio::sync::oneshot::channel();
        let ended = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let answers = vec![exchange_ok_body(), ended.to_owned()];
        let (base, server) = serve_gated(answers, Some((there, may_go))).await;
        let (state, cid, conn, grant) = signed_in(&base, "W301Z", Some(-60)).await;
        let (renewal, id) = (renewal(&state), grant.clone());
        let waits = tokio::spawn(async move { renewal.keep_usable(cid, &id).await });
        is_there.await.expect("request");
        let until = rfc3339_plus_seconds(120);
        let store = &state.store;
        let held = store.hold_grant_for_removal(cid, &grant, "removal", &until);
        assert_eq!(held.await.expect("held"), Some(true));
        go.send(()).expect("answer");
        let kept = waits.await.expect("task").expect("kept");
        assert_eq!(kept, SignIn::Ended);
        let requests = server.await.expect("server task");
        assert!(requests[1].starts_with("DELETE /applications/cid-123/token"));
        assert!(requests[1].contains("\"access_token\":\"ghu_new\""));
        // What is saved is still what the removal ends.
        let now = grant_now(&state, cid, conn).await;
        assert_eq!(now.refresh_lease_id.as_deref(), Some("removal"));
        let token = decrypt_grant_access_token(&state, cid, &now).await;
        assert_eq!(token.as_deref(), Some("ghu_old"));
    }

    /// A removal that fails leaves the sign-in, unless its refresh token may
    /// be spent by now.
    #[tokio::test]
    async fn a_sign_in_outlasts_a_removal_that_fails() {
        for (at, (renewed, status)) in [(false, "active"), (true, "needs_reauthorization")]
            .into_iter()
            .enumerate()
        {
            let (state, cid, conn, grant) =
                signed_in("http://127.0.0.1:9", &format!("W301AF{at}"), Some(3600)).await;
            let store = &state.store;
            if renewed {
                let found = store.grant_to_renew(cid, &grant).await.expect("read");
                let found = found.expect("there");
                let later = rfc3339_plus_seconds(120);
                let taken = store.take_renewal_lease(cid, &found, "renewal", &later);
                assert!(taken.await.expect("taken"));
            }
            let row = store.get_tool_connection_in_company(cid, conn).await;
            let row = row.expect("read").expect("there");
            let failing = async {
                let why = "not this time".to_owned();
                Err::<(), _>(paperclip_db::StoreError::Conflict(why))
            };
            let removed = remove_with_sign_ins(&state, cid, vec![row], |_| true, failing).await;
            assert!(removed.is_err());
            let now = grant_now(&state, cid, conn).await;
            assert_eq!(now.status, status);
            assert_eq!(now.refresh_lease_id, None);
        }
    }

    #[tokio::test]
    async fn one_that_was_just_renewed_is_not_renewed_for_a_refusal() {
        use crate::services::github_renewal::SignIn;
        let (state, cid, conn, grant) = signed_in("http://127.0.0.1:9", "W301AG", Some(3600)).await;
        let just = rfc3339_now();
        sqlx::query("UPDATE connection_grants SET refreshed_at = ? WHERE id = ?")
            .bind(&just)
            .bind(&grant)
            .execute(state.store.pool())
            .await
            .expect("just now");
        let renewal = renewal(&state);
        renewal.refused.note(&grant, Some(&just));
        // Nobody is at that address, so asking would not make it usable.
        let kept = renewal.keep_usable(cid, &grant).await.expect("kept");
        assert_eq!(kept, SignIn::Usable);
        let refreshed = grant_now(&state, cid, conn).await.refreshed_at;
        assert_eq!(refreshed, Some(just));
    }

    #[tokio::test]
    async fn a_spent_refresh_token_is_not_kept() {
        use crate::services::github_renewal::SignIn;
        let answer = r#"{"access_token":"ghu_new","expires_in":28800}"#;
        let (base, _server) = serve_scripted(vec![http_response("200 OK", answer)]).await;
        let (state, cid, conn, grant) = signed_in(&base, "W301AA", Some(-60)).await;
        let kept = renewal(&state).keep_usable(cid, &grant).await;
        assert_eq!(kept.expect("kept"), SignIn::Usable);
        let now = grant_now(&state, cid, conn).await;
        assert!(now.credential_secret_refs.contains("oauth.access_token"));
        assert!(!now.credential_secret_refs.contains("oauth.refresh_token"));
    }

    #[tokio::test]
    async fn two_servers_renew_a_sign_in_once() {
        use crate::services::github_renewal::SignIn;
        let folder = std::env::temp_dir().join(format!("paperclip-renewal-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&folder).expect("folder");
        let url = format!("sqlite://{}/one.db?mode=rwc", folder.display());
        // Before GitHub begins to wait for them, as this takes a while.
        let first = Store::connect(&url).await.expect("first");
        let second = Store::connect(&url).await.expect("second");
        let (base, server) = serve_scripted(vec![exchange_ok_body()]).await;
        let mut state = github_config_state(&base, &base).await;
        state.store = first;
        let (state, cid, conn, grant) = signed_in_on(state, "W301AB", Some(-60)).await;
        let one = renewal(&state);
        let two = crate::services::github_renewal::Renewal {
            store: second,
            refused: Default::default(),
            ..one.clone()
        };
        let both = tokio::join!(one.keep_usable(cid, &grant), two.keep_usable(cid, &grant));
        assert_eq!(both.0.expect("one"), SignIn::Usable);
        assert_eq!(both.1.expect("two"), SignIn::Usable);
        assert_eq!(server.await.expect("server task").len(), 1);
        assert_eq!(grant_now(&state, cid, conn).await.status, "active");
        std::fs::remove_dir_all(&folder).expect("cleared");
    }

    /// Somebody who signed in through the callback.
    #[tokio::test]
    async fn a_personal_sign_in_github_does_not_renew_takes_its_secrets_along() {
        use crate::services::github_renewal::SignIn;
        let refusal = http_response("200 OK", r#"{"error":"bad_refresh_token"}"#);
        let answers = vec![exchange_ok_body(), user_ok_body(42), refusal];
        let (base, _server) = serve_scripted(answers).await;
        let state = github_config_state(&base, &base).await;
        let cid = seed_company(&state, "W301AC").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let person = member_with_role(&state, cid, "member", "Person").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let (raw, _) = open_attempt(&state, cid, admin, person, conn, "tok-ac").await;
        let params = [("state", raw), ("code", "code-1".to_owned())];
        let params = params.map(|(key, value)| (key.to_owned(), value)).into();
        call_callback(&state, session_headers("tok-ac"), params).await;
        let own = async || -> i64 {
            sqlx::query_scalar(
                "SELECT COUNT(*) FROM company_secrets \
                 WHERE owner_user_id = ? AND deleted_at IS NULL",
            )
            .bind(person.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("count")
        };
        assert_eq!(own().await, 2);
        sqlx::query("UPDATE connection_grants SET access_token_expires_at = ?")
            .bind(AT)
            .execute(state.store.pool())
            .await
            .expect("ends");
        let grant = grant_now(&state, cid, conn).await.id;
        let kept = renewal(&state).keep_usable(cid, &grant).await;
        assert_eq!(kept.expect("kept"), SignIn::Ended);
        assert_eq!(own().await, 0);
    }

    /// What reads a repository uses the token as it was renewed, never the
    /// refresh token, whichever is named first.
    #[tokio::test]
    async fn a_reader_has_the_renewed_token() {
        use crate::services::skill_github_auth::{resolve_github_readers, scan_caller};
        let fine = || http_response("200 OK", r#"{"id":1}"#);
        let refused = http_response("401 Unauthorized", "{}");
        for (at, (ends_in, answers)) in [
            (-60, vec![exchange_ok_body(), fine()]),
            (3600, vec![refused, exchange_ok_body(), fine()]),
        ]
        .into_iter()
        .enumerate()
        {
            let (base, server) = serve_scripted(answers).await;
            let (state, cid, conn, grant) =
                signed_in(&base, &format!("W301AD{at}"), Some(ends_in)).await;
            sqlx::query(
                "UPDATE tool_connections SET credential_policy = 'shared', \
                 config = json_set(config, '$.sourceTemplateKey', 'github') WHERE id = ?",
            )
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("shared");
            let person = member_with_role(&state, cid, "member", "Person").await;
            let actor = session_board(person, vec![cid]);
            let provider = global_provider(&state.config).expect("provider");
            let read = async || {
                let readers = resolve_github_readers(
                    &state.store,
                    &provider,
                    &state.skill_scan_shared,
                    &state.config.github_api_base_url,
                    &scan_caller(&actor, cid),
                    &actor,
                    Some(conn),
                    Some(&grant),
                )
                .await
                .expect("readers");
                let cancel = tokio_util::sync::CancellationToken::new();
                readers[0].reader.api_path("/repos/a/b", &cancel).await
            };
            if ends_in > 0 {
                read().await.expect_err("refused");
            }
            read().await.expect("read");
            let requests = server.await.expect("server task");
            let api: Vec<String> = requests
                .iter()
                .filter(|request| request.starts_with("GET /repos/a/b"))
                .map(|request| request.to_ascii_lowercase())
                .collect();
            assert!(api.last().expect("last").contains("bearer ghu_new"));
            assert!(api.len() == 1 || api[0].contains("bearer ghu_old"));
            assert!(api.iter().all(|request| !request.contains("ghr_")));
        }
    }

    /// Whoever removes a connection or a member has the tokens ended at
    /// GitHub: by the API, as the web address has no such route.
    #[tokio::test]
    async fn removing_a_connection_or_a_member_ends_the_tokens() {
        use axum::response::IntoResponse as _;
        for (at, member) in [false, true].into_iter().enumerate() {
            let ended = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            let (base, server) = serve_scripted(vec![ended.to_owned()]).await;
            let state = github_config_state("https://web.example.test", &base).await;
            let (state, cid, conn, grant) =
                signed_in_on(state, &format!("W301AE{at}"), Some(3600)).await;
            let admin = member_with_role(&state, cid, "owner", "Boss").await;
            let person = member_with_role(&state, cid, "member", "Person").await;
            let actor = session_board(admin, vec![cid]);
            let status = if member {
                sqlx::query(
                    "UPDATE connection_grants SET kind = 'user', is_default = 0, \
                     subject_user_id = ? WHERE id = ?",
                )
                .bind(person.to_string())
                .bind(&grant)
                .execute(state.store.pool())
                .await
                .expect("personal");
                let id: String = sqlx::query_scalar(
                    "SELECT id FROM company_memberships WHERE company_id = ? AND principal_id = ?",
                )
                .bind(cid.to_string())
                .bind(person.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("membership");
                let gone = crate::routes_access::archive_member(
                    State(state.clone()),
                    actor,
                    Path((cid.to_string(), id)),
                    Json(json!({})),
                );
                gone.await.into_response().status()
            } else {
                let gone = crate::routes_tool_connections::delete_tool_connection(
                    State(state.clone()),
                    actor,
                    Path(conn.to_string()),
                );
                gone.await.into_response().status()
            };
            assert_eq!(status, axum::http::StatusCode::OK, "{member}");
            assert_eq!(grant_now(&state, cid, conn).await.status, "revoked");
            let requests = server.await.expect("server task");
            assert!(requests[0].starts_with("DELETE /applications/cid-123/token"));
            assert!(requests[0].contains("\"access_token\":\"ghu_old\""));
        }
    }

    #[tokio::test]
    async fn removal_hooks_connection_and_member() {
        let state = local_state().await;
        let cid = seed_company(&state, "W301R").await;
        let admin = member_with_role(&state, cid, "owner", "Admin").await;
        let starter = member_with_role(&state, cid, "member", "Starter").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        configure_client(&state, admin, cid, conn).await;
        let token_secret = seed_token_secret(
            &state,
            cid,
            &format!("tool_oauth:{conn}:oauth.access_token"),
            "ghu_tok",
        )
        .await;
        let org_grant = seed_grant(&state, cid, conn, "organization", None, admin, true).await;
        let user_grant = seed_grant(&state, cid, conn, "user", Some(starter), starter, false).await;
        let refs =
            json!([{ "secretId": token_secret.to_string(), "configPath": "oauth.access_token" }])
                .to_string();
        sqlx::query("UPDATE connection_grants SET credential_secret_refs = ? WHERE id = ?")
            .bind(&refs)
            .bind(&org_grant)
            .execute(state.store.pool())
            .await
            .expect("set refs");
        // Open attempt that removal must discard.
        state
            .store
            .insert_tool_oauth_state(&paperclip_db::NewToolOauthState {
                state_hash: "hook-state".to_owned(),
                company_id: cid,
                connection_id: conn,
                code_verifier_enc: "enc".to_owned(),
                client_id: "cid-123".to_owned(),
                redirect_uri: "https://x/cb".to_owned(),
                credential_policy: "per_user".to_owned(),
                created_by_user_id: starter.to_string(),
                session_id: "s".to_owned(),
                subject_user_id: Some(starter.to_string()),
                expires_at: "2999-01-01T00:00:00.000Z".to_owned(),
                created_at: AT.to_owned(),
                subject_agent_id: None,
                return_to: None,
                issue_id: None,
                interaction_id: None,
                requested_scopes: None,
            })
            .await
            .expect("attempt");

        // Member removal first: user grant revoked; sole-audience
        // marker on the org grant retained.
        sqlx::query(
            "INSERT INTO connection_grant_members (id, company_id, grant_id, subject_type, subject_id, created_at) VALUES (?, ?, ?, 'user', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&org_grant)
        .bind(starter.to_string())
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("sole audience row");
        let membership_id_text: String = sqlx::query_scalar(
            "SELECT id FROM company_memberships WHERE company_id = ? AND principal_id = ?",
        )
        .bind(cid.to_string())
        .bind(starter.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("membership id");
        let membership_id = Uuid::parse_str(&membership_id_text).expect("membership uuid");
        state
            .store
            .archive_member_tx(cid, membership_id)
            .await
            .expect("archive member");
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        let user_grant_row = grants
            .iter()
            .find(|g| g.id == user_grant)
            .expect("user grant");
        assert_eq!(user_grant_row.status, "revoked");
        let audience = state
            .store
            .list_connection_grant_members(cid, std::slice::from_ref(&org_grant))
            .await
            .expect("audience");
        assert_eq!(audience.len(), 1, "sole-audience marker retained");

        // Connection removal: org grant revoked, secret deleted,
        // attempt discarded, client secret deleted.
        state
            .store
            .archive_tool_connection(cid, conn)
            .await
            .expect("archive connection")
            .expect("archived row");
        let grants = state
            .store
            .list_tool_connection_grants(cid, conn)
            .await
            .expect("grants");
        assert!(grants.iter().all(|g| g.status == "revoked"), "{grants:?}");
        assert!(
            state
                .store
                .get_tool_oauth_state("hook-state")
                .await
                .expect("attempt read")
                .is_none()
        );
        assert!(
            state
                .store
                .get_secret(token_secret)
                .await
                .expect("secret read")
                .is_none()
        );
        assert!(
            find_client_secret(&state, cid, conn)
                .await
                .expect("client secret read")
                .is_none()
        );
    }
    // ---- W3-02: delegations / installations / shared agents ----

    async fn respond(
        result: Result<axum::response::Response, ApiError>,
    ) -> (axum::http::StatusCode, Value) {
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

    #[allow(clippy::too_many_arguments)]
    async fn seed_grant_full(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        kind: &str,
        subject_user: Option<Uuid>,
        subject_agent: Option<Uuid>,
        status: &str,
        created_by_user: Option<Uuid>,
        is_default: bool,
    ) -> String {
        let id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
             subject_user_id, subject_agent_id, provider_tenant, credential_secret_refs, \
             status, is_default, created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, '{}', '[]', ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(kind)
        .bind(subject_user.map(|u| u.to_string()))
        .bind(subject_agent.map(|a| a.to_string()))
        .bind(status)
        .bind(i64::from(is_default))
        .bind(created_by_user.map(|u| u.to_string()))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant seed");
        id
    }

    async fn seed_agent_in(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent seed")
            .id
    }

    async fn call_create_installation(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        respond(
            create_installation_handler(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_create_delegation(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        grant_id: &str,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        respond(
            create_delegation_handler(
                State(state.clone()),
                actor,
                Path((conn.to_string(), grant_id.to_owned())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_delete_delegation(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        grant_id: &str,
        delegation_id: &str,
    ) -> (axum::http::StatusCode, Value) {
        respond(
            delete_delegation_handler(
                State(state.clone()),
                actor,
                Path((
                    conn.to_string(),
                    grant_id.to_owned(),
                    delegation_id.to_owned(),
                )),
            )
            .await,
        )
        .await
    }

    async fn call_put_shared_agents(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        grant_id: &str,
        body: Value,
    ) -> (axum::http::StatusCode, Value) {
        respond(
            put_shared_agents_handler(
                State(state.clone()),
                actor,
                Path((conn.to_string(), grant_id.to_owned())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_list_grants_w302(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
    ) -> (axum::http::StatusCode, Value) {
        respond(list_grants_handler(State(state.clone()), actor, Path(conn.to_string())).await)
            .await
    }

    #[tokio::test]
    async fn installations_creator_fence_and_default() {
        let state = local_state().await;
        let cid = seed_company(&state, "W302A").await;
        let owner = member_with_role(&state, cid, "owner", "OwnerW302").await;
        let mallory = member_with_role(&state, cid, "member", "MalloryW302").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        sqlx::query("UPDATE tool_connections SET created_by_user_id = ? WHERE id = ?")
            .bind(owner.to_string())
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("creator stamp");

        // Creator creates the installation (201, organization kind).
        let (status, body) = call_create_installation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            json!({"providerTenant": {"name": "Acme"}, "credentialSecretRefs": [], "isDefault": true}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["kind"], "organization");
        assert_eq!(body["isDefault"], true);
        assert_eq!(body["status"], "active");

        // Plain member: neither creator nor manager → 403 verbatim.
        let (status, body) = call_create_installation(
            &state,
            session_board(mallory, vec![cid]),
            conn,
            json!({"providerTenant": {"name": "Evil"}}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the connection creator or a connection manager can configure, reconnect, or delete this connection"
        );

        // Foreign secret reference → 422 same-company fence.
        let (status, body) = call_create_installation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            json!({"credentialSecretRefs": [{"secretId": Uuid::now_v7().to_string()}]}),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("same company"),
            "{body}"
        );

        // Class-3 ref without allowlisted key → 422.
        let (status, body) = call_create_installation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            json!({"credentialSecretRefs": [{"secretId": Uuid::now_v7().to_string(), "projectionClass": "class_3_static_lease", "configPath": "credentials.bot_token"}]}),
        )
        .await;
        assert_eq!(
            status,
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "{body}"
        );

        // Cross-company actor → masked 404.
        let cid_b = seed_company(&state, "W302B").await;
        let outsider = member_with_role(&state, cid_b, "owner", "OutsiderW302").await;
        let (status, body) = call_create_installation(
            &state,
            session_board(outsider, vec![cid_b]),
            conn,
            json!({}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
    }

    #[tokio::test]
    async fn delegations_owner_idempotent_and_errors() {
        let state = local_state().await;
        let cid = seed_company(&state, "W302C").await;
        let owner = member_with_role(&state, cid, "member", "OwnerW302C").await;
        let mallory = member_with_role(&state, cid, "member", "MalloryW302C").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let target = seed_agent_in(&state, cid, "Delegatee").await;
        let grant_id = seed_grant_full(
            &state,
            cid,
            conn,
            "user",
            Some(owner),
            None,
            "active",
            Some(owner),
            false,
        )
        .await;

        let (status, body) = call_create_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": target.to_string()}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["grantId"], grant_id);
        assert_eq!(body["agentId"], target.to_string());
        let first_id = body["id"].as_str().expect("id").to_owned();

        // Idempotent repeat: same row, still 201.
        let (status, body) = call_create_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": target.to_string()}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::CREATED, "{body}");
        assert_eq!(body["id"], first_id);

        // Non-owner → 403 verbatim.
        let (status, body) = call_create_delegation(
            &state,
            session_board(mallory, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": target.to_string()}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the active personal grant owner can create a delegation"
        );

        // Bad guid → 400; unknown agent → 404.
        let (status, body) = call_create_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": "not-a-guid"}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = call_create_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": Uuid::now_v7().to_string()}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Agent not found");

        // AI-purpose connection → 400.
        sqlx::query("UPDATE tool_connections SET connection_purpose = 'ai' WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("ai purpose");
        let (status, body) = call_create_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            json!({"agentId": target.to_string()}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("human access settings"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn delete_delegation_owner_manager_and_404s() {
        let state = local_state().await;
        let cid = seed_company(&state, "W302D").await;
        let owner = member_with_role(&state, cid, "member", "OwnerW302D").await;
        let mallory = member_with_role(&state, cid, "member", "MalloryW302D").await;
        let operator = member_with_role(&state, cid, "operator", "OperatorW302D").await;
        let conn = seed_github_connection(&state, cid, Some("github"), "oauth", "{}").await;
        let target = seed_agent_in(&state, cid, "DelegateeD").await;
        let grant_id = seed_grant_full(
            &state,
            cid,
            conn,
            "user",
            Some(owner),
            None,
            "active",
            Some(owner),
            false,
        )
        .await;
        let mk = |state: &AppState, target: Uuid, grant_id: String| {
            let state = state.clone();
            async move {
                match state
                    .store
                    .create_connection_grant_delegation(
                        cid,
                        conn,
                        &grant_id,
                        target,
                        &owner.to_string(),
                        AT,
                    )
                    .await
                    .expect("seed delegation")
                {
                    paperclip_db::CreateGrantDelegationOutcome::Row(row) => row,
                    other => panic!("seed delegation outcome {other:?}"),
                }
            }
        };
        let first = mk(&state, target, grant_id.clone()).await;

        // Unrelated member → 403 verbatim.
        let (status, body) = call_delete_delegation(
            &state,
            session_board(mallory, vec![cid]),
            conn,
            &grant_id,
            &first.id,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the personal grant owner or a connection manager can revoke a delegation"
        );

        // Operator (tools:manage_connections via role) revokes → 200.
        let (status, body) = call_delete_delegation(
            &state,
            session_board(operator, vec![cid]),
            conn,
            &grant_id,
            &first.id,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["id"], first.id);

        // Double delete → 404 verbatim.
        let (status, body) = call_delete_delegation(
            &state,
            session_board(operator, vec![cid]),
            conn,
            &grant_id,
            &first.id,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection grant delegation not found");

        // Owner self-revoke → 200.
        let second_target = seed_agent_in(&state, cid, "DelegateeD2").await;
        let second = mk(&state, second_target, grant_id.clone()).await;
        let (status, body) = call_delete_delegation(
            &state,
            session_board(owner, vec![cid]),
            conn,
            &grant_id,
            &second.id,
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn shared_agents_creator_admin_and_limits() {
        let state = local_state().await;
        let cid = seed_company(&state, "W302E").await;
        let connector = member_with_role(&state, cid, "member", "ConnectorW302").await;
        let operator = member_with_role(&state, cid, "operator", "OperatorW302").await;
        let admin = member_with_role(&state, cid, "admin", "AdminW302").await;
        let conn =
            seed_github_connection_p(&state, cid, Some("github"), "oauth", "per_agent", "{}").await;
        let subject = seed_agent_in(&state, cid, "Subject").await;
        let shared = seed_agent_in(&state, cid, "Shared").await;
        let grant_id = seed_grant_full(
            &state,
            cid,
            conn,
            "agent",
            None,
            Some(subject),
            "active",
            Some(connector),
            false,
        )
        .await;

        // Operator holds tools:manage_connections but is neither
        // grant creator nor owner/admin → 403 verbatim.
        let (status, body) = call_put_shared_agents(
            &state,
            session_board(operator, vec![cid]),
            conn,
            &grant_id,
            json!({"agentIds": [shared.to_string()]}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the person who connected this account or a company admin can share it with other agents"
        );

        // Creator shares → 200 exact shape.
        let (status, body) = call_put_shared_agents(
            &state,
            session_board(connector, vec![cid]),
            conn,
            &grant_id,
            json!({"agentIds": [shared.to_string()]}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(
            body,
            json!({"grantId": grant_id, "agentIds": [shared.to_string()]})
        );

        // Admin clears → 200 empty.
        let (status, body) = call_put_shared_agents(
            &state,
            session_board(admin, vec![cid]),
            conn,
            &grant_id,
            json!({"agentIds": []}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["agentIds"], json!([]));

        // Over-limit body → 400.
        let many: Vec<Value> = (0..1001)
            .map(|_| json!(Uuid::now_v7().to_string()))
            .collect();
        let (status, body) = call_put_shared_agents(
            &state,
            session_board(connector, vec![cid]),
            conn,
            &grant_id,
            json!({"agentIds": many}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST, "{body}");

        // Non-agent grant → 404 Dedicated account not found.
        let user_grant = seed_grant_full(
            &state,
            cid,
            conn,
            "user",
            Some(connector),
            None,
            "active",
            Some(connector),
            false,
        )
        .await;
        let (status, body) = call_put_shared_agents(
            &state,
            session_board(connector, vec![cid]),
            conn,
            &user_grant,
            json!({"agentIds": []}),
        )
        .await;
        assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Dedicated account not found");
    }

    #[tokio::test]
    async fn grants_list_delegations_and_dedicated_ids() {
        let state = local_state().await;
        let cid = seed_company(&state, "W302F").await;
        let connector = member_with_role(&state, cid, "member", "ConnectorW302F").await;
        let operator = member_with_role(&state, cid, "operator", "OperatorW302F").await;
        let conn =
            seed_github_connection_p(&state, cid, Some("github"), "oauth", "per_agent", "{}").await;
        let subject = seed_agent_in(&state, cid, "SubjectF").await;
        let shared = seed_agent_in(&state, cid, "SharedF").await;
        let grant_id = seed_grant_full(
            &state,
            cid,
            conn,
            "agent",
            None,
            Some(subject),
            "active",
            Some(connector),
            false,
        )
        .await;
        sqlx::query(
            "INSERT INTO connection_grant_delegations \
             (id, company_id, grant_id, agent_id, created_by_user_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(&grant_id)
        .bind(shared.to_string())
        .bind(connector.to_string())
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("delegation seed");

        // Creator (admin-visible agent grant): dedicated sets.
        let (status, body) =
            call_list_grants_w302(&state, session_board(connector, vec![cid]), conn).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let mut dedicated: Vec<&str> = body["dedicatedAgentIds"]
            .as_array()
            .expect("dedicated array")
            .iter()
            .map(|v| v.as_str().expect("id"))
            .collect();
        dedicated.sort_unstable();
        let mut want = [subject.to_string(), shared.to_string()];
        want.sort();
        assert_eq!(
            dedicated,
            want.iter().map(String::as_str).collect::<Vec<_>>()
        );
        assert_eq!(body["canShareDedicatedIdentity"], true);

        // Operator member: agent grants are admin-visible only,
        // but dedicated ids are computed from the unfiltered list
        // (TS parity); the share flag stays false for him.
        let (status, body) =
            call_list_grants_w302(&state, session_board(operator, vec![cid]), conn).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        let mut op_ids: Vec<&str> = body["dedicatedAgentIds"]
            .as_array()
            .expect("dedicated array")
            .iter()
            .map(|v| v.as_str().expect("id"))
            .collect();
        op_ids.sort_unstable();
        assert_eq!(op_ids, want.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(body["canShareDedicatedIdentity"], false);
    }
}
