//! Public MCP assistant OAuth surfaces (W3-28, personal mode).
//!
//! Ingress (unauthenticated, mounted outside `require_auth` like
//! W3-27): OAuth discovery, DCR, device authorization, authorize
//! redirect, token, revoke, the `/mcp/paperclip` endpoint shell,
//! and the public setup page. Management (`/api/mcp/*`, inside
//! the layered router): realUser + sameOrigin guarded setup,
//! device/request consent, connections list/revoke.
//!
//! Deferred loudly (plan D1): Dot/Muse modes, CIMD resolution,
//! MCP executor capabilities/events/file transfers (endpoint
//! authenticates then defers tools/call), warm-standby and
//! private-hostname gates. TS owners:
//! `routes/public-mcp.ts`, `services/public-mcp/oauth.ts`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;

use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::public_mcp_oauth as svc;

const ENDPOINT_PATH: &str = "/mcp/paperclip";
const PERSONAL_SCOPE_CLAIM: &str = "paperclip:read paperclip:write paperclip:configure";

/// Ingress surface: unprefixed paths, mounted outside
/// `require_auth` (lib.rs app()).
pub fn public_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/.well-known/oauth-protected-resource",
            get(protected_resource_document),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp/paperclip",
            get(protected_resource_document),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(authorization_server_document),
        )
        .route("/mcp/setup", get(setup_page_handler))
        .route("/mcp/setup.md", get(setup_page_markdown_handler))
        .route("/mcp/oauth/register", post(register_handler))
        .route(
            "/mcp/oauth/device_authorization",
            post(device_authorization_handler),
        )
        .route("/mcp/oauth/authorize", get(authorize_handler))
        .route("/mcp/oauth/token", post(token_handler))
        .route("/mcp/oauth/revoke", post(revoke_handler))
        .route(ENDPOINT_PATH, post(mcp_endpoint_handler))
}

/// Management surface under the layered (authenticated) router.
pub fn management_routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/mcp/setup", get(setup_json_handler))
        .route("/api/mcp/device", get(device_describe_handler))
        .route("/api/mcp/device/consent", post(device_consent_handler))
        .route("/api/mcp/requests/{id}", get(request_describe_handler))
        .route(
            "/api/mcp/requests/{id}/consent",
            post(request_consent_handler),
        )
        .route("/api/mcp/connections", get(connections_list_handler))
        .route(
            "/api/mcp/connections/{id}",
            delete(connection_delete_handler),
        )
}

fn config_required(state: &AppState) -> Result<svc::PublicMcpConfig, ApiError> {
    svc::public_mcp_config_from(
        state.config.public_mcp_origin.as_deref(),
        state.config.public_mcp_authorization_origin.as_deref(),
    )
    .ok_or_else(ApiError::resource_not_found)
}

fn header_text_raw(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    response
}

fn oauth_envelope(error: &svc::McpOAuthError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::BAD_REQUEST);
    let mut response = json_response(
        status,
        json!({ "error": error.code, "error_description": error.message }),
    );
    response = no_store(response);
    response
}

fn oauth_result_json(result: Result<Value, svc::McpOAuthError>, status: StatusCode) -> Response {
    match result {
        Ok(value) => no_store(json_response(status, value)),
        Err(error) => oauth_envelope(&error),
    }
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, axum::Json(value)).into_response()
}

// ----------------------------------------------------------------
// Rate limiting (TS authRateLimit: fixed window 60/60s per key,
// 10000-key cap; per-router-instance budgets kept as two statics)
// ----------------------------------------------------------------

struct RateLimiter {
    windows: Mutex<HashMap<String, (i64, u32)>>,
}

static OAUTH_LIMITER: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();
static MANAGEMENT_LIMITER: std::sync::OnceLock<RateLimiter> = std::sync::OnceLock::new();

fn oauth_limiter() -> &'static RateLimiter {
    OAUTH_LIMITER.get_or_init(|| RateLimiter {
        windows: Mutex::new(HashMap::new()),
    })
}

fn management_limiter() -> &'static RateLimiter {
    MANAGEMENT_LIMITER.get_or_init(|| RateLimiter {
        windows: Mutex::new(HashMap::new()),
    })
}

enum RateLimited {
    CountExceeded,
    Capacity,
}

impl RateLimiter {
    fn check(&self, key: &str) -> Result<(), RateLimited> {
        let now = svc::now_epoch_seconds();
        let mut windows = self.windows.lock().expect("rate limiter lock");
        if windows.len() > 1000 {
            windows.retain(|_, (until, _)| *until > now);
        }
        match windows.get_mut(key) {
            Some(entry) if entry.0 > now => {
                entry.1 += 1;
                if entry.1 > 60 {
                    return Err(RateLimited::CountExceeded);
                }
                Ok(())
            }
            Some(entry) => {
                *entry = (now + 60, 1);
                Ok(())
            }
            None => {
                if windows.len() >= 10_000 {
                    return Err(RateLimited::Capacity);
                }
                windows.insert(key.to_owned(), (now + 60, 1));
                Ok(())
            }
        }
    }
}

fn rate_limit_response(limited: RateLimited) -> Response {
    // TS emits a bare {error} body (no description) here.
    let mut response = json_response(
        StatusCode::TOO_MANY_REQUESTS,
        json!({ "error": "temporarily_unavailable" }),
    );
    if matches!(limited, RateLimited::CountExceeded) {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, header::HeaderValue::from_static("60"));
    }
    no_store(response)
}

fn peer_source(peer: &SocketAddr) -> String {
    peer.ip().to_string()
}

// ----------------------------------------------------------------
// Body parsing (JSON or 16kb urlencoded form, TS parser stack)
// ----------------------------------------------------------------

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                match u8::from_str_radix(hex, 16) {
                    Ok(byte) => {
                        out.push(byte);
                        i += 3;
                    }
                    Err(_) => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_fields(bytes: &[u8]) -> HashMap<String, String> {
    if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(bytes) {
        return map
            .into_iter()
            .map(|(key, value)| {
                let text = match &value {
                    Value::String(text) => text.clone(),
                    other => other.to_string(),
                };
                (key, text)
            })
            .collect();
    }
    let mut out = HashMap::new();
    if bytes.len() > 16_384 {
        return out;
    }
    let text = String::from_utf8_lossy(bytes);
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = match pair.split_once('=') {
            Some((k, v)) => (k, v),
            None => (pair, ""),
        };
        out.insert(percent_decode(key), percent_decode(value));
    }
    out
}

fn parse_json_body(bytes: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        return value;
    }
    let fields = parse_fields(bytes);
    Value::Object(
        fields
            .into_iter()
            .map(|(k, v)| (k, Value::String(v)))
            .collect(),
    )
}

// ----------------------------------------------------------------
// Discovery documents
// ----------------------------------------------------------------

async fn protected_resource_document(State(state): State<AppState>) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let scopes: Vec<&str> = svc::PERSONAL_SCOPES
        .iter()
        .filter(|scope| **scope != "offline_access")
        .copied()
        .collect();
    Ok(no_store(json_response(
        StatusCode::OK,
        json!({
            "resource": config.resource,
            "authorization_servers": [config.origin],
            "scopes_supported": scopes,
            "bearer_methods_supported": ["header"],
        }),
    )))
}

async fn authorization_server_document(
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    Ok(no_store(json_response(
        StatusCode::OK,
        json!({
            "issuer": config.origin,
            "authorization_endpoint": format!("{}/mcp/oauth/authorize", config.origin),
            "token_endpoint": format!("{}/mcp/oauth/token", config.origin),
            "registration_endpoint": format!("{}/mcp/oauth/register", config.origin),
            "revocation_endpoint": format!("{}/mcp/oauth/revoke", config.origin),
            "device_authorization_endpoint": format!("{}/mcp/oauth/device_authorization", config.origin),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token", svc::DEVICE_GRANT],
            "token_endpoint_auth_methods_supported": ["none"],
            "code_challenge_methods_supported": ["S256"],
            "scopes_supported": svc::PERSONAL_SCOPES,
        }),
    )))
}

// ----------------------------------------------------------------
// Ingress OAuth handlers
// ----------------------------------------------------------------

async fn register_handler(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = oauth_limiter().check(&peer_source(&peer)) {
        return Ok(rate_limit_response(limited));
    }
    let input = parse_json_body(&body);
    let result = svc::register_client(&state.store, &config, &peer_source(&peer), &input).await;
    Ok(oauth_result_json(result, StatusCode::CREATED))
}

async fn device_authorization_handler(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = oauth_limiter().check(&peer_source(&peer)) {
        return Ok(rate_limit_response(limited));
    }
    let fields = parse_fields(&body);
    let result = svc::device_authorize(&state.store, &config, &peer_source(&peer), &fields).await;
    Ok(oauth_result_json(result, StatusCode::OK))
}

async fn authorize_handler(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = oauth_limiter().check(&peer_source(&peer)) {
        return Ok(rate_limit_response(limited));
    }
    match svc::authorize_request(&state.store, &config, &params).await {
        Ok(location) => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::SEE_OTHER;
            response.headers_mut().insert(
                header::LOCATION,
                header::HeaderValue::from_str(&location)
                    .unwrap_or_else(|_| header::HeaderValue::from_static("/")),
            );
            Ok(no_store(response))
        }
        Err(error) => Ok(oauth_envelope(&error)),
    }
}

async fn token_handler(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = oauth_limiter().check(&peer_source(&peer)) {
        return Ok(rate_limit_response(limited));
    }
    let fields = parse_fields(&body);
    let result = svc::token_endpoint(&state.store, &config, &fields).await;
    Ok(oauth_result_json(result, StatusCode::OK))
}

async fn revoke_handler(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = oauth_limiter().check(&peer_source(&peer)) {
        return Ok(rate_limit_response(limited));
    }
    let fields = parse_fields(&body);
    let token = fields.get("token").cloned().unwrap_or_default();
    let client_id = fields.get("client_id").cloned().unwrap_or_default();
    if token.is_empty() || client_id.is_empty() {
        return Ok(oauth_envelope(&svc::McpOAuthError::new(
            "invalid_request",
            "A token and client_id are required.",
        )));
    }
    match svc::revoke_token(&state.store, &config, &token, &client_id).await {
        Ok(()) => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::OK;
            Ok(no_store(response))
        }
        Err(error) => Ok(oauth_envelope(&error)),
    }
}

// ----------------------------------------------------------------
// MCP endpoint shell (Bearer authentication; executor deferred)
// ----------------------------------------------------------------

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = header_text_raw(headers, "authorization")?;
    let (scheme, token) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() || token.chars().any(|c| c.is_whitespace()) {
        return None;
    }
    Some(token.to_owned())
}

async fn mcp_endpoint_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Some(origin) = header_text_raw(&headers, "origin")
        && origin != config.origin
    {
        return Ok(no_store(json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "Invalid origin" }),
        )));
    }
    let authenticated = match bearer_token(&headers) {
        Some(token) => svc::authenticate_access_token(&state.store, &config, &token).await,
        None => Err(svc::invalid_grant()),
    };
    if authenticated.is_err() {
        let resource_metadata = format!(
            "{}/.well-known/oauth-protected-resource/mcp/paperclip",
            config.origin
        );
        let mut response = json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "invalid_token" }),
        );
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_str(&format!(
                "Bearer resource_metadata=\"{resource_metadata}\", scope=\"{PERSONAL_SCOPE_CLAIM}\", error=\"invalid_token\""
            ))
            .unwrap_or_else(|_| header::HeaderValue::from_static("Bearer")),
        );
        return Ok(no_store(response));
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let rpc = |result: Value| {
        no_store(json_response(
            StatusCode::OK,
            json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        ))
    };
    let rpc_error = |code: i64, message: &str| {
        no_store(json_response(
            StatusCode::OK,
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": code, "message": message },
            }),
        ))
    };
    match method {
        "initialize" => Ok(rpc(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "paperclip", "version": "0.1.0" },
        }))),
        "ping" => Ok(rpc(json!({}))),
        "tools/list" => Ok(rpc(json!({ "tools": [] }))),
        "tools/call" => Ok(rpc_error(
            -32603,
            "Public MCP tool execution is deferred to W3-28b.",
        )),
        _ if method.starts_with("notifications/") => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::ACCEPTED;
            Ok(no_store(response))
        }
        _ => Ok(rpc_error(-32601, "Method not found.")),
    }
}

// ----------------------------------------------------------------
// Management guards
// ----------------------------------------------------------------

fn real_user(actor: &Actor) -> Result<String, svc::McpOAuthError> {
    match actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            ..
        } => Ok(user_id.to_string()),
        _ => Err(svc::McpOAuthError::with_status(
            "access_denied",
            "Sign in to manage assistant connections.",
            401,
        )),
    }
}

fn actor_session(actor: &Actor) -> Option<(String, Vec<Uuid>)> {
    match actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            memberships,
            ..
        } => Some((user_id.to_string(), memberships.clone())),
        _ => None,
    }
}

fn same_origin(
    headers: &HeaderMap,
    config: &svc::PublicMcpConfig,
) -> Result<(), svc::McpOAuthError> {
    let origin = match header_text_raw(headers, "origin") {
        Some(value) => value,
        None => header_text_raw(headers, "referer")
            .and_then(|referer| svc::origin_of_url(&referer))
            .unwrap_or_default(),
    };
    if origin == config.origin
        || config
            .authorization_origin
            .as_deref()
            .is_some_and(|allowed| allowed == origin)
    {
        Ok(())
    } else {
        Err(svc::McpOAuthError::with_status(
            "access_denied",
            "Connection changes require the Paperclip browser origin.",
            403,
        ))
    }
}

fn management_no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn management_result(result: Result<Value, svc::McpOAuthError>, status: StatusCode) -> Response {
    match result {
        Ok(value) => management_no_store(json_response(status, value)),
        Err(error) => management_no_store(oauth_envelope(&error)),
    }
}

fn consent_schema_error(message: &str) -> svc::McpOAuthError {
    svc::McpOAuthError::new("invalid_request", message)
}

/// TS mcpConsentSchema (+userCode for device): strict shape.
fn parse_consent_body(
    body: &Value,
    device: bool,
) -> Result<(svc::ConsentDecision, Option<String>), svc::McpOAuthError> {
    let fail = || {
        consent_schema_error(if device {
            "Enter your code and choose the requested access."
        } else {
            "Choose a company and the requested access."
        })
    };
    let map = body.as_object().ok_or_else(&fail)?;
    let allowed: &[&str] = if device {
        &[
            "decision",
            "companyId",
            "allowWrites",
            "allowConfiguration",
            "userCode",
        ]
    } else {
        &["decision", "companyId", "allowWrites", "allowConfiguration"]
    };
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(fail());
    }
    let approve = match map.get("decision").and_then(Value::as_str) {
        Some("approve") => true,
        Some("deny") => false,
        _ => return Err(fail()),
    };
    let company_id = match map.get("companyId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(Uuid::parse_str(text).map_err(|_| fail())?),
        Some(_) => return Err(fail()),
    };
    let bool_or_default = |key: &str| -> Result<bool, svc::McpOAuthError> {
        match map.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(v)) => Ok(*v),
            Some(_) => Err(fail()),
        }
    };
    let user_code = if device {
        let text = map
            .get("userCode")
            .and_then(Value::as_str)
            .filter(|text| {
                text.chars().count() >= 8
                    && text.chars().count() <= 12
                    && text
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-')
            })
            .ok_or_else(&fail)?;
        Some(text.to_owned())
    } else {
        None
    };
    Ok((
        svc::ConsentDecision {
            approve,
            company_id,
            allow_writes: bool_or_default("allowWrites")?,
            allow_configuration: bool_or_default("allowConfiguration")?,
        },
        user_code,
    ))
}

fn setup_url_env(state: &AppState) -> Option<String> {
    let raw = state.config.cloud_api_origin.as_deref()?;
    let origin = svc::origin_of_url(raw.trim())?;
    if origin.starts_with("https://") {
        Some(format!("{origin}/orgs/new"))
    } else {
        None
    }
}

async fn setup_json_handler(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let result = real_user(&actor).map(|_user| {
        let invitation_url = format!("{}/mcp/setup", config.origin);
        json!({
            "enabled": true,
            "serverUrl": config.resource,
            "invitationUrl": invitation_url,
            "invitation": format!(
                "Connect to my Paperclip organization using the instructions at {invitation_url}. Start authorization, give me the approval link, and verify the connection after I approve."
            ),
        })
    });
    Ok(management_result(result, StatusCode::OK))
}

async fn device_describe_handler(
    State(state): State<AppState>,
    actor: Actor,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    if let Err(limited) = management_limiter().check(&peer_source(&peer)) {
        return Ok(management_no_store(rate_limit_response(limited)));
    }
    let code = params.get("user_code").cloned().unwrap_or_default();
    let valid = code.chars().count() >= 8
        && code.chars().count() <= 12
        && code
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == ' ' || c == '-');
    if !valid {
        return Ok(management_no_store(oauth_envelope(
            &svc::McpOAuthError::new("invalid_request", "Enter the code shown by your assistant."),
        )));
    }
    let (user, companies) = match actor_session(&actor) {
        Some((user, companies)) => (Some(user), companies),
        None => (None, Vec::new()),
    };
    let result =
        svc::describe_device(&state.store, &config, user.as_deref(), &companies, &code).await;
    Ok(management_result(result, StatusCode::OK))
}

async fn device_consent_handler(
    State(state): State<AppState>,
    actor: Actor,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let user_id = match real_user(&actor) {
        Ok(user) => user,
        Err(error) => return Ok(management_no_store(oauth_envelope(&error))),
    };
    if let Err(error) = same_origin(&headers, &config) {
        return Ok(management_no_store(oauth_envelope(&error)));
    }
    if let Err(limited) = management_limiter().check(&peer_source(&peer)) {
        return Ok(management_no_store(rate_limit_response(limited)));
    }
    let body_value = parse_json_body(&body);
    let parsed = parse_consent_body(&body_value, true);
    let result = match parsed {
        Ok((decision, Some(user_code))) => {
            svc::consent_device(&state.store, &config, &user_id, &user_code, &decision).await
        }
        Ok(_) => Err(consent_schema_error(
            "Enter your code and choose the requested access.",
        )),
        Err(error) => Err(error),
    };
    Ok(management_result(result, StatusCode::OK))
}

async fn request_describe_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let (user, companies) = match actor_session(&actor) {
        Some((user, companies)) => (Some(user), companies),
        None => (None, Vec::new()),
    };
    let result = svc::describe_request(
        &state.store,
        &config,
        user.as_deref(),
        &companies,
        &id,
        setup_url_env(&state),
    )
    .await;
    Ok(management_result(result, StatusCode::OK))
}

async fn request_consent_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let user_id = match real_user(&actor) {
        Ok(user) => user,
        Err(error) => return Ok(management_no_store(oauth_envelope(&error))),
    };
    if let Err(error) = same_origin(&headers, &config) {
        return Ok(management_no_store(oauth_envelope(&error)));
    }
    let body_value = parse_json_body(&body);
    let result = match parse_consent_body(&body_value, false) {
        Ok((decision, _)) => {
            svc::consent_request(&state.store, &config, &user_id, &id, &decision).await
        }
        Err(error) => Err(error),
    };
    Ok(management_result(result, StatusCode::OK))
}

async fn connections_list_handler(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<Response, ApiError> {
    let _config = config_required(&state)?;
    let result = match real_user(&actor) {
        Ok(user_id) => svc::list_connections(&state.store, &user_id).await,
        Err(error) => Err(error),
    };
    Ok(management_result(result, StatusCode::OK))
}

async fn connection_delete_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let config = config_required(&state)?;
    let user_id = match real_user(&actor) {
        Ok(user) => user,
        Err(error) => return Ok(management_no_store(oauth_envelope(&error))),
    };
    if let Err(error) = same_origin(&headers, &config) {
        return Ok(management_no_store(oauth_envelope(&error)));
    }
    let grant_id = match Uuid::parse_str(&id) {
        Ok(parsed) => parsed,
        Err(_) => {
            return Ok(management_no_store(oauth_envelope(
                &svc::McpOAuthError::new("invalid_request", "Invalid connection ID."),
            )));
        }
    };
    match svc::revoke_connection(&state.store, grant_id, &user_id).await {
        Ok(()) => {
            let mut response = Response::new(axum::body::Body::empty());
            *response.status_mut() = StatusCode::NO_CONTENT;
            Ok(management_no_store(response))
        }
        Err(error) => Ok(management_no_store(oauth_envelope(&error))),
    }
}

// ----------------------------------------------------------------
// Setup page (shared mcp-setup.ts text builders, verbatim)
// ----------------------------------------------------------------

const ASSISTANT_CLIENTS: [(&str, &str); 6] = [
    ("codex", "Codex"),
    ("claude", "Claude Code"),
    ("opencode", "OpenCode"),
    ("browser", "ChatGPT / Claude web"),
    ("headless", "Headless"),
    ("other", "Other"),
];

const HANDOFF_INSTRUCTIONS: &str = "Authorization commands wait for human approval. When using an assistant shell tool, keep the command running in a persistent terminal or background process, capture its output privately, and share the approval URL immediately while it is still running. Client callback deadlines still apply. If the command timed out or stopped, start a fresh authorization request before sharing a link. If the host cannot keep the command alive across turns, ask the user to run it in their own terminal.";

fn shell_quoted(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn setup_steps(server_url: &str, client: &str) -> Vec<(&'static str, Option<String>)> {
    let quoted = shell_quoted(server_url);
    let scopes = svc::PERSONAL_SCOPES.join(" ");
    match client {
        "codex" => vec![
            ("Check for an existing Paperclip server first. Reuse it only if its URL matches this instance. Add the remote server with the Codex CLI.", Some(format!("codex mcp add paperclip --url {quoted}"))),
            ("Start browser authorization and give the user the approval link.", Some("codex mcp login paperclip --scopes paperclip:read,paperclip:write,paperclip:configure,offline_access".to_owned())),
            ("If the current conversation does not reload its MCP tools, start a new conversation or restart the client. Verify the connection with paperclip_connection before claiming success.", None),
        ],
        "claude" => vec![
            ("Check existing servers and reuse a matching instance. Add the remote server using Claude Code.", Some(format!("claude mcp add --transport http paperclip {quoted}"))),
            ("In Claude Code, run /mcp, select paperclip, and choose Authenticate. Versions that offer `claude mcp login --help` can also start authorization with `claude mcp login paperclip`. Give the user the approval link.", None),
            ("Reconnect through /mcp, or start a new session if needed. Verify the account and organization with paperclip_connection.", None),
        ],
        "opencode" => {
            let config_json = serde_json::to_string_pretty(&json!({
                "mcp": { "paperclip": { "type": "remote", "url": server_url, "enabled": true, "oauth": { "scope": scopes } } }
            }))
            .unwrap_or_default();
            vec![
                ("Check `opencode --version` and existing configuration. For OpenCode 1.x, merge this entry into opencode.json without replacing other settings. OpenCode 2.x uses mcp.servers; use that version's documented format instead.", Some(config_json)),
                ("Run from the same project directory. OpenCode opens Paperclip's sign-in and consent page; give the user the approval link.", Some("opencode mcp auth paperclip".to_owned())),
                ("If OpenCode was already running, restart it to load the connection. For the browser app, use this command. Verify the tools with paperclip_connection.", Some("opencode web".to_owned())),
            ]
        }
        "browser" => vec![
            ("Open your assistant's Apps / Connectors settings and add a custom remote MCP connection using this URL. Availability depends on the account and workspace policy. Reading this page in chat does not install a connector.", Some(server_url.to_owned())),
            ("Choose OAuth / browser sign-in. Approve the connection in Paperclip, then select the connector in your conversation. If custom connectors are unavailable, use a supported local client. Verify the connected account and organization before doing work.", None),
        ],
        "headless" => vec![
            ("Use a Paperclip CLI version with `mcp login --device` support. This needs no callback listener; it prints a verification URL and user code, then waits for human approval.", Some(format!("paperclipai mcp login --device --url {quoted}"))),
            ("After approval, configure a local stdio MCP server running the command below. Credentials stay in the CLI's private credential store. Do not copy tokens or device codes into chat or project configuration.", Some(format!("paperclipai mcp proxy --url {quoted}"))),
            ("The user code is for the human to verify the request. The private device code remains inside the CLI. After connecting, call paperclip_connection to verify the account and organization.", None),
        ],
        _ => vec![
            ("Add a remote HTTP MCP server at this URL, then choose OAuth / browser sign-in.", Some(server_url.to_owned())),
            ("If the client cannot install MCP servers from chat, use its connection settings. If it cannot receive a browser callback, use the Headless instructions. After approval, verify the account and organization with paperclip_connection.", None),
        ],
    }
}

fn mcp_setup_markdown(server_url: &str, company_id: Option<&str>) -> String {
    let mut lines: Vec<String> = vec![
        "# Connect your assistant to Paperclip".to_owned(),
        String::new(),
        "These are setup instructions, not an access credential. Ask the human to approve the identified client in Paperclip. Never approve on their behalf or reuse browser cookies as MCP credentials.".to_owned(),
        String::new(),
        format!("MCP server: {server_url}"),
    ];
    if let Some(company) = company_id {
        lines.push(format!(
            "Requested organization ID: {company} (a hint, not authority)."
        ));
    }
    lines.push(String::new());
    lines.push("Keep existing client settings. If the name paperclip already points elsewhere, use a distinct server name and the same name in the login command. Stop and explain if the host cannot configure MCP. A restart or new conversation may be required; do not claim tools are available until a real call succeeds.".to_owned());
    lines.push(String::new());
    lines.push(HANDOFF_INSTRUCTIONS.to_owned());
    lines.push(String::new());
    for (client, name) in ASSISTANT_CLIENTS {
        lines.push(format!("## {name}"));
        lines.push(String::new());
        for (text, code) in setup_steps(server_url, client) {
            lines.push(text.to_owned());
            if let Some(code) = code {
                lines.push(String::new());
                lines.push("```".to_owned());
                lines.push(code);
                lines.push("```".to_owned());
            }
            lines.push(String::new());
        }
    }
    lines.push("## After approval".to_owned());
    lines.push(String::new());
    lines.push("Call paperclip_connection, verify the human and organization, then summarize agents and open tasks. If the approved organization differs from the requested one, stop and reconnect. Do not create tasks or comments merely to test a connection. Creating tasks or comments can start paid agent work; do that only when requested. Access is governed by the consenting human's permissions, not a selected agent's identity.".to_owned());
    lines.push(String::new());
    lines.join("\n")
}

fn escape_html(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

fn render_setup_html(server_url: &str, company_id: Option<&str>) -> String {
    let markdown_url = match company_id {
        Some(company) => format!(
            "{}/mcp/setup.md?company={company}",
            svc::origin_of_url(server_url).unwrap_or_default()
        ),
        None => format!(
            "{}/mcp/setup.md",
            svc::origin_of_url(server_url).unwrap_or_default()
        ),
    };
    let company_line = match company_id {
        Some(company) => format!(
            "<p>Requested organization ID: <code>{}</code>. Verify this organization after approval.</p>",
            escape_html(company)
        ),
        None => String::new(),
    };
    let sections: Vec<String> = ASSISTANT_CLIENTS
        .iter()
        .map(|(client, name)| {
            let steps: Vec<String> = setup_steps(server_url, client)
                .iter()
                .map(|(text, code)| match code {
                    Some(code) => format!(
                        "<li><p>{}</p><pre><code>{}</code></pre></li>",
                        escape_html(text),
                        escape_html(code)
                    ),
                    None => format!("<li><p>{}</p></li>", escape_html(text)),
                })
                .collect();
            format!(
                "<section><h2>{}</h2><ol>{}</ol></section>",
                escape_html(name),
                steps.join("")
            )
        })
        .collect();
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\"><title>Connect your assistant to Paperclip</title></head><body><main>\n<h1>Connect your assistant to Paperclip</h1>\n<p>Follow the setup instructions for your assistant, then approve its access in Paperclip.</p>\n<p>This link gives instructions, not access. Your assistant connects as you, not as a Paperclip agent.</p>\n<p><a href=\"{}\">Instructions for assistants (Markdown)</a></p>\n<p>{}</p>\n<p>MCP server: <code>{}</code></p>\n{}\n{}\n<p>Keep existing client configuration. If a Paperclip entry points to a different instance, use a distinct server name. Verify the connected person and organization before doing work.</p>\n</main></body></html>",
        escape_html(&markdown_url),
        escape_html(HANDOFF_INSTRUCTIONS),
        escape_html(server_url),
        company_line,
        sections.join("")
    )
}

async fn setup_page_inner(
    state: &AppState,
    headers: &HeaderMap,
    params: &HashMap<String, String>,
    markdown_path: bool,
) -> Result<Response, ApiError> {
    let config = config_required(state)?;
    let company_id: Option<Uuid> = match params.get("company") {
        Some(text) => match Uuid::parse_str(text) {
            Ok(parsed) => Some(parsed),
            Err(_) => {
                return Ok(oauth_envelope(&svc::McpOAuthError::new(
                    "invalid_request",
                    "Invalid organization hint.",
                )));
            }
        },
        None => None,
    };
    let accept = header_text_raw(headers, "accept").unwrap_or_default();
    let wants_markdown =
        markdown_path || (accept.contains("text/markdown") && !accept.contains("text/html"));
    let (content_type, body) = if wants_markdown {
        (
            "text/markdown; charset=utf-8",
            mcp_setup_markdown(
                &config.resource,
                company_id.map(|id| id.to_string()).as_deref(),
            ),
        )
    } else {
        (
            "text/html; charset=utf-8",
            render_setup_html(
                &config.resource,
                company_id.map(|id| id.to_string()).as_deref(),
            ),
        )
    };
    let mut response = Response::new(axum::body::Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_str(content_type)
            .unwrap_or_else(|_| header::HeaderValue::from_static("text/html")),
    );
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("referrer-policy"),
        header::HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        header::HeaderValue::from_static("nosniff"),
    );
    response.headers_mut().insert(
        header::HeaderName::from_static("content-security-policy"),
        header::HeaderValue::from_static(
            "default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action 'none'",
        ),
    );
    response
        .headers_mut()
        .insert(header::VARY, header::HeaderValue::from_static("Accept"));
    Ok(response)
}

async fn setup_page_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    setup_page_inner(&state, &headers, &params, false).await
}

async fn setup_page_markdown_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    setup_page_inner(&state, &headers, &params, true).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use sha2::Digest;

    const ORIGIN: &str = "https://paperclip.example";

    fn test_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w328-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            "PAPERCLIP_PUBLIC_URL" => Some(ORIGIN.to_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, test_config())
    }

    struct Seed {
        company: Uuid,
        user: Uuid,
    }

    async fn seed(state: &AppState) -> Seed {
        let company = state
            .store
            .create_company("Co", "CO")
            .await
            .expect("company")
            .id;
        let user = state
            .store
            .create_user("owner", &format!("owner-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(company, "user", &user.id.to_string(), Some("owner"))
            .await
            .expect("membership");
        Seed {
            company,
            user: user.id,
        }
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

    fn peer(octet: u8) -> ConnectInfo<SocketAddr> {
        ConnectInfo(SocketAddr::from(([10, 0, 9, octet], 4000)))
    }

    async fn respond(result: Result<Response, ApiError>) -> (StatusCode, HeaderMap, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn form(pairs: &[(&str, &str)]) -> Bytes {
        let text = pairs
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        Bytes::from(text)
    }

    fn origin_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, header::HeaderValue::from_static(ORIGIN));
        headers
    }

    #[tokio::test]
    async fn discovery_documents() {
        let state = local_state().await;
        let (status, headers, body) =
            respond(protected_resource_document(State(state.clone())).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["resource"], format!("{ORIGIN}/mcp/paperclip"));
        assert_eq!(body["authorization_servers"], json!([ORIGIN]));
        assert_eq!(
            body["scopes_supported"],
            json!(["paperclip:read", "paperclip:write", "paperclip:configure"])
        );
        assert_eq!(headers.get(header::CACHE_CONTROL).unwrap(), "no-store");
        let (status, _h, body) =
            respond(authorization_server_document(State(state.clone())).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["issuer"], ORIGIN);
        assert_eq!(
            body["token_endpoint_auth_methods_supported"],
            json!(["none"])
        );
        assert_eq!(body["code_challenge_methods_supported"], json!(["S256"]));
        assert!(
            body["grant_types_supported"]
                .as_array()
                .is_some_and(|grants| grants.iter().any(|g| g == svc::DEVICE_GRANT))
        );
    }

    #[tokio::test]
    async fn register_validation_and_device_authorize_gate() {
        let state = local_state().await;
        let (status, _h, body) = respond(
            register_handler(
                State(state.clone()),
                peer(1),
                Bytes::from_static(br#"{"client_name":""}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_client_metadata");
        // Authorization-code client without redirect URIs.
        let (status, _h, body) = respond(
            register_handler(
                State(state.clone()),
                peer(2),
                Bytes::from_static(br#"{"client_name":"Codex"}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error_description"]
                .as_str()
                .is_some_and(|text| text.contains("redirect URI"))
        );
        // Device client registers; device_authorization requires device grant type.
        let (status, _h, body) = respond(
            register_handler(
                State(state.clone()),
                peer(3),
                Bytes::from_static(
                    br#"{"client_name":"Dev","grant_types":["urn:ietf:params:oauth:grant-type:device_code"]}"#,
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let client_id = body["client_id"].as_str().expect("client id").to_owned();
        assert!(client_id.starts_with("pcmcp_client_"));
        let resource = format!("{ORIGIN}/mcp/paperclip");
        let (status, _h, body) = respond(
            device_authorization_handler(
                State(state.clone()),
                peer(4),
                form(&[
                    ("client_id", &client_id),
                    ("resource", &resource),
                    ("scope", "paperclip:read paperclip:write offline_access"),
                ]),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body["user_code"]
                .as_str()
                .is_some_and(|code| code.contains('-'))
        );
        assert_eq!(body["expires_in"], 600);
        assert_eq!(body["interval"], 5);
    }

    #[tokio::test]
    async fn browser_flow_authorize_consent_token_refresh_replay() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let resource = format!("{ORIGIN}/mcp/paperclip");
        // Register an authorization_code client.
        let (status, _h, body) = respond(
            register_handler(
                State(state.clone()),
                peer(10),
                Bytes::from_static(
                    br#"{"client_name":"Codex","redirect_uris":["https://client.example/callback"]}"#,
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let client_id = body["client_id"].as_str().expect("client").to_owned();
        let verifier = "v".repeat(50);
        let challenge = {
            let digest = sha2::Sha256::digest(verifier.as_bytes());
            base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, digest)
        };
        let mut params: HashMap<String, String> = HashMap::new();
        params.insert("client_id".into(), client_id.clone());
        params.insert(
            "redirect_uri".into(),
            "https://client.example/callback".into(),
        );
        params.insert("response_type".into(), "code".into());
        params.insert("resource".into(), resource.clone());
        params.insert(
            "scope".into(),
            "paperclip:read paperclip:write offline_access".into(),
        );
        params.insert("state".into(), "xyz".into());
        params.insert("code_challenge".into(), challenge);
        params.insert("code_challenge_method".into(), "S256".into());
        params.insert("company_id".into(), seed.company.to_string());
        let (status, headers, _body) =
            respond(authorize_handler(State(state.clone()), peer(11), Query(params)).await).await;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let location = headers
            .get(header::LOCATION)
            .expect("location")
            .to_str()
            .expect("location text")
            .to_owned();
        let request_id = location.rsplit('/').next().expect("request id").to_owned();
        assert!(request_id.starts_with("pcmcp_request_"), "{location}");
        // Describe unauthenticated: requiresSignIn, no companies.
        let (status, _h, body) = respond(
            request_describe_handler(State(state.clone()), Actor::None, Path(request_id.clone()))
                .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["requiresSignIn"], true);
        assert_eq!(body["companies"], json!([]));
        assert_eq!(body["requestedWrite"], true);
        // Consent without Origin header: 403 same-origin.
        let actor = session_board(seed.user, vec![seed.company]);
        let (status, _h, body) = respond(
            request_consent_handler(
                State(state.clone()),
                actor.clone(),
                Path(request_id.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"decision":"approve","allowWrites":true}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "access_denied");
        // Consent approve with Origin.
        let (status, _h, body) = respond(
            request_consent_handler(
                State(state.clone()),
                actor,
                Path(request_id.clone()),
                origin_headers(),
                Bytes::from(
                    format!(
                        r#"{{"decision":"approve","companyId":"{}","allowWrites":true}}"#,
                        seed.company
                    )
                    .into_bytes(),
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let redirect_url = body["redirectUrl"].as_str().expect("redirect").to_owned();
        assert!(redirect_url.contains("code=pcmcp_code_"), "{redirect_url}");
        assert!(redirect_url.contains("state=xyz"), "{redirect_url}");
        // TS URLSearchParams percent-encodes the issuer value.
        assert!(
            redirect_url.contains("iss=https%3A%2F%2Fpaperclip.example"),
            "{redirect_url}"
        );
        let code = redirect_url
            .split("code=")
            .nth(1)
            .expect("code")
            .split('&')
            .next()
            .expect("code value")
            .to_owned();
        // Token exchange (wrong verifier first, then correct).
        let token_fields = |verifier: &str| {
            form(&[
                ("grant_type", "authorization_code"),
                ("client_id", &client_id),
                ("resource", &resource),
                ("code", &code),
                ("redirect_uri", "https://client.example/callback"),
                ("code_verifier", verifier),
            ])
        };
        let wrong_verifier = "w".repeat(50);
        let (status, _h, body) = respond(
            token_handler(
                State(state.clone()),
                peer(12),
                token_fields(&wrong_verifier),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_grant");
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(13), token_fields(&verifier)).await)
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let access = body["access_token"].as_str().expect("access").to_owned();
        let refresh = body["refresh_token"].as_str().expect("refresh").to_owned();
        assert!(access.starts_with("pcmcp_at_"));
        assert!(refresh.starts_with("pcmcp_rt_"));
        assert_eq!(body["expires_in"], 900);
        // Endpoint: bearer works for tools/list; no bearer → 401.
        let mut authed = HeaderMap::new();
        authed.insert(
            header::AUTHORIZATION,
            header::HeaderValue::from_str(&format!("Bearer {access}")).expect("bearer"),
        );
        let (status, _h, body) = respond(
            mcp_endpoint_handler(
                State(state.clone()),
                authed.clone(),
                Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["tools"], json!([]));
        let (status, headers, body) = respond(
            mcp_endpoint_handler(
                State(state.clone()),
                HeaderMap::new(),
                Bytes::from_static(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "invalid_token");
        assert!(
            headers
                .get(header::WWW_AUTHENTICATE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|text| text.contains("paperclip:configure"))
        );
        // Refresh rotation, then replay revokes the grant.
        let refresh_fields = |token: &str| {
            form(&[
                ("grant_type", "refresh_token"),
                ("client_id", &client_id),
                ("resource", &resource),
                ("refresh_token", token),
            ])
        };
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(14), refresh_fields(&refresh)).await)
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let refresh2 = body["refresh_token"].as_str().expect("refresh2").to_owned();
        assert_ne!(refresh2, refresh);
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(15), refresh_fields(&refresh)).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_grant");
        // Grant revoked: rotated refresh no longer works either.
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(16), refresh_fields(&refresh2)).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_grant");
    }

    #[tokio::test]
    async fn device_flow_pending_then_approved_single_use() {
        let state = local_state().await;
        let seed = seed(&state).await;
        let resource = format!("{ORIGIN}/mcp/paperclip");
        let (status, _h, body) = respond(
            register_handler(
                State(state.clone()),
                peer(20),
                Bytes::from_static(
                    br#"{"client_name":"Dev","grant_types":["urn:ietf:params:oauth:grant-type:device_code"]}"#,
                ),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let client_id = body["client_id"].as_str().expect("client").to_owned();
        let (status, _h, body) = respond(
            device_authorization_handler(
                State(state.clone()),
                peer(21),
                form(&[
                    ("client_id", &client_id),
                    ("resource", &resource),
                    ("scope", "paperclip:read offline_access"),
                ]),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let device_code = body["device_code"].as_str().expect("device").to_owned();
        let user_code = body["user_code"].as_str().expect("user code").to_owned();
        let poll_fields = form(&[
            ("grant_type", svc::DEVICE_GRANT),
            ("client_id", &client_id),
            ("resource", &resource),
            ("device_code", &device_code),
        ]);
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(22), poll_fields.clone()).await).await;
        assert_eq!(body["error"], "authorization_pending", "{status} {body}");
        // Describe with session actor shows the client; consent approves.
        let actor = session_board(seed.user, vec![seed.company]);
        let mut describe_params: HashMap<String, String> = HashMap::new();
        describe_params.insert("user_code".into(), user_code.clone());
        let (status, _h, body) = respond(
            device_describe_handler(
                State(state.clone()),
                actor.clone(),
                peer(23),
                Query(describe_params),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["clientName"], "Dev");
        assert_eq!(body["requiresSignIn"], false);
        let consent_body = Bytes::from(
            format!(
                r#"{{"decision":"approve","userCode":"{user_code}","companyId":"{}"}}"#,
                seed.company
            )
            .into_bytes(),
        );
        let (status, _h, body) = respond(
            device_consent_handler(
                State(state.clone()),
                actor,
                peer(24),
                origin_headers(),
                consent_body,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "approved");
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(25), poll_fields.clone()).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["access_token"].as_str().is_some());
        // Single use: second poll is invalid_grant.
        let (status, _h, body) =
            respond(token_handler(State(state.clone()), peer(26), poll_fields).await).await;
        assert_eq!(body["error"], "invalid_grant", "{status} {body}");
    }

    #[tokio::test]
    async fn management_guards_and_connections() {
        let state = local_state().await;
        let seed = seed(&state).await;
        // Setup JSON requires a session board actor.
        let (status, _h, body) =
            respond(setup_json_handler(State(state.clone()), Actor::None).await).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "access_denied");
        let actor = session_board(seed.user, vec![seed.company]);
        let (status, _h, body) =
            respond(setup_json_handler(State(state.clone()), actor.clone()).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], true);
        assert_eq!(body["serverUrl"], format!("{ORIGIN}/mcp/paperclip"));
        // Connections list empty; delete unknown uuid is silent 204;
        // malformed id is 400.
        let (status, _h, body) =
            respond(connections_list_handler(State(state.clone()), actor.clone()).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
        let (status, _h, _body) = respond(
            connection_delete_handler(
                State(state.clone()),
                actor.clone(),
                Path(Uuid::new_v4().to_string()),
                origin_headers(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (status, _h, body) = respond(
            connection_delete_handler(
                State(state.clone()),
                actor,
                Path("not-a-uuid".to_owned()),
                origin_headers(),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "invalid_request");
    }

    #[tokio::test]
    async fn setup_page_html_markdown_and_bad_company() {
        let state = local_state().await;
        let (status, headers, body) = respond(
            setup_page_handler(
                State(state.clone()),
                HeaderMap::new(),
                Query(HashMap::new()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("text/html"))
        );
        let text = body.to_string();
        let _ = text;
        // Body is HTML, not JSON: re-read via raw handler response.
        let params: HashMap<String, String> = HashMap::new();
        let response = setup_page_handler(State(state.clone()), HeaderMap::new(), Query(params))
            .await
            .expect("ok");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let html = String::from_utf8_lossy(&bytes).into_owned();
        assert!(html.contains("Connect your assistant to Paperclip"));
        assert!(html.contains("codex mcp add paperclip"));
        let response = setup_page_markdown_handler(
            State(state.clone()),
            HeaderMap::new(),
            Query(HashMap::new()),
        )
        .await
        .expect("ok");
        assert!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|ct| ct.contains("text/markdown"))
        );
        assert!(
            response
                .headers()
                .get(header::HeaderName::from_static("content-security-policy"))
                .is_some()
        );
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let markdown = String::from_utf8_lossy(&bytes).into_owned();
        assert!(markdown.contains("# Connect your assistant to Paperclip"));
        assert!(markdown.contains("MCP server: https://paperclip.example/mcp/paperclip"));
        assert!(markdown.contains("paperclipai mcp login --device"));
        let mut bad: HashMap<String, String> = HashMap::new();
        bad.insert("company".into(), "nope".into());
        let (status, _h, body) =
            respond(setup_page_handler(State(state.clone()), HeaderMap::new(), Query(bad)).await)
                .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error_description"], "Invalid organization hint.");
    }
}
