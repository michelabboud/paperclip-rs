//! Public MCP assistant OAuth service (W3-28 S1/S2, personal
//! mode): TS `services/public-mcp/oauth.ts` personal branch.
//!
//! Deferred loudly (plan D1): Dot/Muse agent modes, CIMD
//! client-metadata resolution + admission quotas + client
//! mirror/cloud cutover/revocation-index sync, MCP executor
//! capabilities/events/file transfers (endpoint shell lives in
//! routes_public_mcp), grants activity-log entity shape parity
//! is kept. Advisory-lock serialization collapses to the
//! single-writer SQLite store.

use std::collections::HashMap;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::{
    McpOAuthGrantRow, NewMcpOAuthClient, NewMcpOAuthDeviceRequest, NewMcpOAuthGrant,
    NewMcpOAuthRequest, NewMcpOAuthToken, Store,
};
use paperclip_domain::CompanyStatus;
use serde_json::{Value, json};
use sha2::Digest;
use uuid::Uuid;

pub const PERSONAL_SCOPES: [&str; 4] = [
    "paperclip:read",
    "paperclip:write",
    "paperclip:configure",
    "offline_access",
];
pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const DEVICE_ERROR_MESSAGE: &str = "Device authorization is pending, denied, expired, or polling too quickly. Follow the returned OAuth error.";
const ACCESS_TTL_SECS: i64 = 900;
const REFRESH_TTL_SECS: i64 = 30 * 24 * 3600;
const REQUEST_TTL_SECS: i64 = 600;
const CODE_TTL_SECS: i64 = 60;
const DEVICE_TTL_SECS: i64 = 600;

#[derive(Debug, Clone)]
pub struct PublicMcpConfig {
    pub origin: String,
    pub authorization_origin: Option<String>,
    pub resource: String,
}

impl PublicMcpConfig {
    pub fn authorization_origin(&self) -> &str {
        self.authorization_origin.as_deref().unwrap_or(&self.origin)
    }
}

fn validate_public_origin(raw: &str) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return None;
    }
    let authority = rest.trim_end_matches('/');
    if authority.is_empty() || authority.contains('/') {
        return None;
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        stripped.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    let loopback = matches!(host, "localhost" | "127.0.0.1" | "::1");
    if scheme == "http" && !loopback {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

/// TS publicMcpConfig (oauth.ts:39-57): HTTPS origin required
/// (HTTP loopback dev only), pathname must be `/`. Inputs are
/// the raw `Config` env-chain values (paperclip-server config.rs),
/// never request data.
pub fn public_mcp_config_from(
    origin_raw: Option<&str>,
    authorization_raw: Option<&str>,
) -> Option<PublicMcpConfig> {
    let origin = validate_public_origin(origin_raw?.trim())?;
    let authorization_origin = authorization_raw.and_then(|raw| validate_public_origin(raw.trim()));
    Some(PublicMcpConfig {
        resource: format!("{origin}/mcp/paperclip"),
        origin,
        authorization_origin,
    })
}

#[derive(Debug, Clone)]
pub struct McpOAuthError {
    pub code: String,
    pub message: String,
    pub status: u16,
}

impl McpOAuthError {
    pub fn new(code: &str, message: &str) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            status: 400,
        }
    }

    pub fn with_status(code: &str, message: &str, status: u16) -> Self {
        Self {
            code: code.to_owned(),
            message: message.to_owned(),
            status,
        }
    }
}

impl From<paperclip_db::StoreError> for McpOAuthError {
    fn from(_err: paperclip_db::StoreError) -> Self {
        Self::with_status(
            "server_error",
            "Paperclip could not complete the connection request.",
            500,
        )
    }
}

pub type OAuthResult<T> = Result<T, McpOAuthError>;

pub fn invalid_grant() -> McpOAuthError {
    McpOAuthError::new(
        "invalid_grant",
        "Authorization is expired, revoked, or invalid.",
    )
}

fn invalid_request(message: &str) -> McpOAuthError {
    McpOAuthError::new("invalid_request", message)
}

pub fn hash_secret(value: &str) -> String {
    crate::auth::sha256_hex(value)
}

pub fn mint_secret(prefix: &str) -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("getrandom");
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes))
}

pub fn now_epoch_seconds() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

pub fn now_rfc3339() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

pub fn rfc3339_plus_seconds(seconds: i64) -> String {
    (time::OffsetDateTime::now_utc() + time::Duration::seconds(seconds))
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

pub fn parse_scopes(scopes_json: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(scopes_json)
        .unwrap_or_default()
        .into_iter()
        .filter(|scope| !scope.is_empty())
        .collect()
}

fn scopes_json(scopes: &[String]) -> String {
    serde_json::to_string(scopes).unwrap_or_else(|_| "[]".to_owned())
}

fn dedup_scopes(raw: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for scope in raw.split_whitespace() {
        if !out.iter().any(|seen| seen == scope) {
            out.push(scope.to_owned());
        }
    }
    out
}

/// TS validMcpRedirect (client-metadata.ts:4-11).
pub fn valid_mcp_redirect(value: &str) -> bool {
    if let Some((_, fragment)) = value.split_once('#')
        && !fragment.is_empty()
    {
        return false;
    }
    let Some((scheme, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return false;
    }
    let host = if let Some(stripped) = authority.strip_prefix('[') {
        match stripped.split(']').next() {
            Some(host) => host,
            None => return false,
        }
    } else {
        authority.split(':').next().unwrap_or_default()
    };
    scheme == "https" || (scheme == "http" && matches!(host, "localhost" | "127.0.0.1" | "::1"))
}

fn loopback_prefix(value: &str) -> Option<&'static str> {
    for prefix in ["http://127.0.0.1", "http://[::1]", "http://localhost"] {
        if let Some(rest) = value.strip_prefix(prefix)
            && (rest.is_empty() || rest.starts_with(':') || rest.starts_with('/'))
        {
            return Some(prefix);
        }
    }
    None
}

/// TS mcpRedirectMatches (client-metadata.ts:13-19); native is
/// always false for DCR-registered clients in this slice.
pub fn mcp_redirect_matches(registered: &[String], requested: &str, native: bool) -> bool {
    if registered.iter().any(|uri| uri == requested) {
        return true;
    }
    if !native || !valid_mcp_redirect(requested) {
        return false;
    }
    let Some(requested_prefix) = loopback_prefix(requested) else {
        return false;
    };
    let strip_port = |value: &str, prefix: &str| -> String {
        let rest = value.strip_prefix(prefix).unwrap_or_default();
        match rest.strip_prefix(':') {
            Some(after_port) => match after_port.find('/') {
                Some(pos) => after_port[pos..].to_owned(),
                None => String::new(),
            },
            None => rest.to_owned(),
        }
    };
    let requested_stripped = strip_port(requested, requested_prefix);
    registered.iter().any(|uri| {
        valid_mcp_redirect(uri)
            && loopback_prefix(uri) == Some(requested_prefix)
            && strip_port(uri, requested_prefix) == requested_stripped
    })
}

pub fn origin_of_url(value: &str) -> Option<String> {
    let (scheme, rest) = value.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{authority}"))
}

pub fn append_query_params(base: &str, params: &[(&str, &str)]) -> String {
    let mut out = base.to_owned();
    for (key, value) in params {
        let separator = if out.contains('?') { '&' } else { '?' };
        out.push(separator);
        out.push_str(&percent_encode(key));
        out.push('=');
        out.push_str(&percent_encode(value));
    }
    out
}

fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// TS actorForGrant personal branch (oauth.ts:128-160): grant
/// live + resource match + personal purpose + active membership
/// and company not archived. Returns nothing: the executor (S2b)
/// builds the synthetic board actor from the principal.
pub async fn actor_for_grant(
    store: &Store,
    config: &PublicMcpConfig,
    grant: &McpOAuthGrantRow,
) -> OAuthResult<()> {
    if grant.revoked_at.is_some() || grant.resource != config.resource {
        return Err(invalid_grant());
    }
    if grant.purpose != "personal" {
        return Err(invalid_grant());
    }
    let company = store.get_company(grant.company_id).await?;
    if company.status == CompanyStatus::Archived {
        return Err(invalid_grant());
    }
    let membership = store
        .find_membership(grant.company_id, "user", &grant.user_id)
        .await?;
    let active = membership
        .is_some_and(|value| value.get("status").and_then(Value::as_str) == Some("active"));
    if !active {
        return Err(invalid_grant());
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct McpPrincipal {
    pub grant_id: Uuid,
    pub user_id: String,
    pub company_id: Uuid,
    pub client_id: String,
    pub scopes: Vec<String>,
}

/// TS issueTokens (oauth.ts:162-179): bump revision, insert
/// hashed access (15m) and refresh (30d, offline_access only).
pub async fn issue_tokens(store: &Store, grant: &McpOAuthGrantRow) -> OAuthResult<Value> {
    let revision = store
        .bump_mcp_oauth_grant_revocation(grant.id)
        .await?
        .ok_or_else(invalid_grant)?;
    let scopes = parse_scopes(&grant.scopes);
    let now = now_rfc3339();
    let access_token = mint_secret("pcmcp_at_");
    store
        .insert_mcp_oauth_token(&NewMcpOAuthToken {
            grant_id: grant.id,
            token_hash: hash_secret(&access_token),
            kind: "access".to_owned(),
            revocation_revision: revision,
            expires_at: Some(rfc3339_plus_seconds(ACCESS_TTL_SECS)),
            created_at: now.clone(),
        })
        .await?;
    let mut response = json!({
        "access_token": access_token,
        "token_type": "Bearer",
        "expires_in": ACCESS_TTL_SECS,
        "scope": scopes.join(" "),
    });
    if scopes.iter().any(|scope| scope == "offline_access") {
        let refresh_token = mint_secret("pcmcp_rt_");
        store
            .insert_mcp_oauth_token(&NewMcpOAuthToken {
                grant_id: grant.id,
                token_hash: hash_secret(&refresh_token),
                kind: "refresh".to_owned(),
                revocation_revision: revision,
                expires_at: Some(rfc3339_plus_seconds(REFRESH_TTL_SECS)),
                created_at: now,
            })
            .await?;
        response["refresh_token"] = json!(refresh_token);
    }
    Ok(response)
}

async fn log_grant_activity(
    store: &Store,
    grant: &McpOAuthGrantRow,
    actor_type: &str,
    actor_id: &str,
    action: &str,
    details: Value,
) {
    let _ = store
        .log_activity(
            grant.company_id,
            actor_type,
            actor_id,
            action,
            "mcp_connection",
            &grant.id.to_string(),
            None,
            None,
            &details,
        )
        .await;
}

fn invalid_client_metadata() -> McpOAuthError {
    McpOAuthError::new(
        "invalid_client_metadata",
        "Supply a client name, valid redirect URIs, and public-client PKCE authentication.",
    )
}

/// TS register (oauth.ts:490-506): DCR for public PKCE clients.
pub async fn register_client(
    store: &Store,
    config: &PublicMcpConfig,
    source_ip: &str,
    input: &Value,
) -> OAuthResult<Value> {
    let object = input.as_object().ok_or_else(invalid_client_metadata)?;
    let client_name = object
        .get("client_name")
        .and_then(Value::as_str)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty() && text.chars().count() <= 100)
        .ok_or_else(invalid_client_metadata)?;
    let mut redirect_uris: Vec<String> = Vec::new();
    if let Some(raw) = object.get("redirect_uris") {
        let array = raw.as_array().ok_or_else(invalid_client_metadata)?;
        if array.len() > 10 {
            return Err(invalid_client_metadata());
        }
        for entry in array {
            let uri = entry
                .as_str()
                .filter(|text| text.chars().count() <= 2048 && valid_mcp_redirect(text))
                .ok_or_else(invalid_client_metadata)?;
            redirect_uris.push(uri.to_owned());
        }
    }
    if let Some(method) = object.get("token_endpoint_auth_method")
        && method.as_str() != Some("none")
    {
        return Err(invalid_client_metadata());
    }
    let mut grant_types: Vec<String> =
        vec!["authorization_code".to_owned(), "refresh_token".to_owned()];
    if let Some(raw) = object.get("grant_types") {
        let array = raw.as_array().ok_or_else(invalid_client_metadata)?;
        grant_types = Vec::new();
        for entry in array {
            let grant = entry
                .as_str()
                .filter(|text| {
                    *text == "authorization_code"
                        || *text == "refresh_token"
                        || *text == DEVICE_GRANT
                })
                .ok_or_else(invalid_client_metadata)?;
            grant_types.push(grant.to_owned());
        }
    }
    let mut response_types: Vec<String> = vec!["code".to_owned()];
    if let Some(raw) = object.get("response_types") {
        let array = raw.as_array().ok_or_else(invalid_client_metadata)?;
        response_types = Vec::new();
        for entry in array {
            if entry.as_str() != Some("code") {
                return Err(invalid_client_metadata());
            }
            response_types.push("code".to_owned());
        }
    }
    if grant_types
        .iter()
        .any(|grant| grant == "authorization_code")
        && redirect_uris.is_empty()
    {
        return Err(McpOAuthError::new(
            "invalid_client_metadata",
            "Authorization code clients need a redirect URI.",
        ));
    }
    let source_hash = hash_secret(&format!("{}:{}", config.resource, source_ip));
    let now = now_rfc3339();
    store.prune_expired_mcp_oauth_requests(&now).await?;
    store.prune_expired_mcp_oauth_device_requests(&now).await?;
    store
        .prune_mcp_oauth_clients(&rfc3339_plus_seconds(-3600))
        .await?;
    let total = store.count_grantless_mcp_oauth_clients().await?;
    let recent = store
        .count_recent_mcp_oauth_clients(&rfc3339_plus_seconds(-60))
        .await?;
    let source_total = store
        .count_mcp_oauth_clients_for_source(&source_hash)
        .await?;
    let source_recent = store
        .count_recent_mcp_oauth_clients_for_source(&source_hash, &rfc3339_plus_seconds(-60))
        .await?;
    if total >= 10_000 || recent >= 60 || source_total >= 30 || source_recent >= 6 {
        return Err(McpOAuthError::with_status(
            "temporarily_unavailable",
            "Registration capacity reached. Retry later.",
            429,
        ));
    }
    let client_id = mint_secret("pcmcp_client_");
    store
        .insert_mcp_oauth_client(&NewMcpOAuthClient {
            id: client_id.clone(),
            name: client_name.clone(),
            registration_source_hash: Some(source_hash),
            redirect_uris: scopes_json(&redirect_uris),
            grant_types: scopes_json(&grant_types),
            created_at: now,
        })
        .await?;
    let issued_at = time::OffsetDateTime::now_utc().unix_timestamp();
    Ok(json!({
        "client_name": client_name,
        "redirect_uris": redirect_uris,
        "token_endpoint_auth_method": "none",
        "grant_types": grant_types,
        "response_types": response_types,
        "client_id": client_id,
        "client_id_issued_at": issued_at,
    }))
}

fn fields_string<'a>(fields: &'a HashMap<String, String>, key: &str) -> Option<&'a str> {
    fields.get(key).map(|value| value.as_str())
}

/// TS deviceAuthorize (oauth.ts:436-465).
pub async fn device_authorize(
    store: &Store,
    config: &PublicMcpConfig,
    source_ip: &str,
    fields: &HashMap<String, String>,
) -> OAuthResult<Value> {
    let client_id = fields_string(fields, "client_id")
        .filter(|text| !text.is_empty() && text.chars().count() <= 2048)
        .ok_or_else(|| {
            invalid_request("Supply a registered client and the exact Paperclip resource.")
        })?;
    let resource = fields_string(fields, "resource").unwrap_or_default();
    if resource != config.resource {
        return Err(invalid_request(
            "Supply a registered client and the exact Paperclip resource.",
        ));
    }
    let scope_raw = fields_string(fields, "scope").unwrap_or("paperclip:read");
    if scope_raw.chars().count() > 200 {
        return Err(invalid_request(
            "Supply a registered client and the exact Paperclip resource.",
        ));
    }
    let scopes = dedup_scopes(scope_raw);
    if !scopes.iter().any(|scope| scope == "paperclip:read")
        || scopes
            .iter()
            .any(|scope| !PERSONAL_SCOPES.contains(&scope.as_str()))
    {
        return Err(McpOAuthError::new(
            "invalid_scope",
            "Unsupported Paperclip scope.",
        ));
    }
    let requested_company_id = match fields_string(fields, "company_id") {
        Some(text) => Some(Uuid::parse_str(text).map_err(|_| {
            invalid_request("Supply a registered client and the exact Paperclip resource.")
        })?),
        None => None,
    };
    let client = store
        .get_mcp_oauth_client(client_id)
        .await?
        .ok_or_else(|| {
            McpOAuthError::new(
                "unauthorized_client",
                "Register a device authorization client.",
            )
        })?;
    if !parse_scopes(&client.grant_types)
        .iter()
        .any(|grant| grant == DEVICE_GRANT)
    {
        return Err(McpOAuthError::new(
            "unauthorized_client",
            "Register a device authorization client.",
        ));
    }
    let source_hash = hash_secret(&format!("{}:{}", config.resource, source_ip));
    let now = now_rfc3339();
    store.prune_expired_mcp_oauth_device_requests(&now).await?;
    let total = store.count_pending_mcp_oauth_device_requests(&now).await?;
    let source_total = store
        .count_pending_mcp_oauth_device_requests_for_source(&source_hash, &now)
        .await?;
    if total >= 1000 || source_total >= 10 {
        return Err(McpOAuthError::with_status(
            "temporarily_unavailable",
            "Too many device connection attempts. Try again later.",
            429,
        ));
    }
    let device_code = mint_secret("pcmcp_device_");
    let alphabet = b"BCDFGHJKLMNPQRSTVWXYZ23456789";
    let mut random = [0u8; 8];
    getrandom::fill(&mut random).expect("getrandom");
    let chars: String = random
        .iter()
        .map(|byte| alphabet[usize::from(*byte) % alphabet.len()] as char)
        .collect();
    let user_code = format!("{}-{}", &chars[..4], &chars[4..]);
    store
        .insert_mcp_oauth_device_request(&NewMcpOAuthDeviceRequest {
            client_id: client.id.clone(),
            device_code_hash: hash_secret(&device_code),
            user_code_hash: device_hash(&user_code),
            resource: config.resource.clone(),
            scopes: scopes_json(&scopes),
            requested_company_id,
            source_hash,
            next_poll_at: now.clone(),
            expires_at: rfc3339_plus_seconds(DEVICE_TTL_SECS),
            created_at: now,
        })
        .await?;
    let origin = config.authorization_origin().to_owned();
    Ok(json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": format!("{origin}/mcp-device"),
        "verification_uri_complete": format!("{origin}/mcp-device?user_code={user_code}"),
        "expires_in": DEVICE_TTL_SECS,
        "interval": 5,
    }))
}

/// TS deviceHash (oauth.ts:289): normalize case/hyphens/spaces.
pub fn device_hash(code: &str) -> String {
    let normalized: String = code
        .to_uppercase()
        .chars()
        .filter(|c| *c != '-' && *c != ' ')
        .collect();
    hash_secret(&normalized)
}

/// TS authorize (oauth.ts:508-568, personal branch): validate,
/// insert pending request, return the /mcp-connect/<id> redirect.
pub async fn authorize_request(
    store: &Store,
    config: &PublicMcpConfig,
    params: &HashMap<String, String>,
) -> OAuthResult<String> {
    let schema_fail = || {
        invalid_request(
            "A registered client, exact redirect URI, resource, and S256 PKCE challenge are required.",
        )
    };
    let client_id = params
        .get("client_id")
        .filter(|text| !text.is_empty() && text.chars().count() <= 2048)
        .ok_or_else(&schema_fail)?;
    let redirect_uri = params
        .get("redirect_uri")
        .filter(|text| text.chars().count() <= 2048)
        .ok_or_else(&schema_fail)?;
    let resource = params
        .get("resource")
        .filter(|text| text.chars().count() <= 2048)
        .ok_or_else(&schema_fail)?;
    if params.get("response_type").map(|text| text.as_str()) != Some("code") {
        return Err(schema_fail());
    }
    let scope_raw = params
        .get("scope")
        .map(|text| text.as_str())
        .unwrap_or("paperclip:read");
    if scope_raw.chars().count() > 200 {
        return Err(schema_fail());
    }
    let state = params.get("state").cloned();
    if state
        .as_ref()
        .is_some_and(|text| text.chars().count() > 2048)
    {
        return Err(schema_fail());
    }
    let challenge = params
        .get("code_challenge")
        .filter(|text| {
            text.len() == 43
                && text
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
        .ok_or_else(&schema_fail)?;
    if params
        .get("code_challenge_method")
        .map(|text| text.as_str())
        != Some("S256")
    {
        return Err(schema_fail());
    }
    let requested_company_id = match params.get("company_id") {
        Some(text) => Some(Uuid::parse_str(text).map_err(|_| schema_fail())?),
        None => None,
    };
    if resource != &config.resource {
        return Err(McpOAuthError::new(
            "invalid_target",
            "Resource does not match this Paperclip MCP endpoint.",
        ));
    }
    let scopes = dedup_scopes(scope_raw);
    if !scopes.iter().any(|scope| scope == "paperclip:read")
        || scopes
            .iter()
            .any(|scope| !PERSONAL_SCOPES.contains(&scope.as_str()))
    {
        return Err(McpOAuthError::new(
            "invalid_scope",
            "Unsupported Paperclip scope.",
        ));
    }
    let client = store
        .get_mcp_oauth_client(client_id)
        .await?
        .ok_or_else(|| invalid_request("Unknown client or redirect URI."))?;
    let registered = parse_scopes(&client.redirect_uris);
    if !parse_scopes(&client.grant_types)
        .iter()
        .any(|grant| grant == "authorization_code")
        || !mcp_redirect_matches(&registered, redirect_uri, false)
    {
        return Err(invalid_request("Unknown client or redirect URI."));
    }
    let now = now_rfc3339();
    store.prune_expired_mcp_oauth_requests(&now).await?;
    let total = store.count_pending_mcp_oauth_requests(&now).await?;
    let client_total = store
        .count_pending_mcp_oauth_requests_for_client(&client.id, &now)
        .await?;
    if total >= 1000 || client_total >= 10 {
        return Err(McpOAuthError::with_status(
            "temporarily_unavailable",
            "Too many pending connection requests. Retry later.",
            429,
        ));
    }
    let id = mint_secret("pcmcp_request_");
    store
        .insert_mcp_oauth_request(&NewMcpOAuthRequest {
            id: id.clone(),
            client_id: client.id.clone(),
            redirect_uri: redirect_uri.clone(),
            resource: resource.clone(),
            scopes: scopes_json(&scopes),
            state,
            challenge: challenge.clone(),
            requested_company_id,
            expires_at: rfc3339_plus_seconds(REQUEST_TTL_SECS),
            created_at: now,
        })
        .await?;
    Ok(format!(
        "{}/mcp-connect/{}",
        config.authorization_origin(),
        id
    ))
}

fn verifier_matches(verifier: &str, challenge: &str) -> bool {
    if verifier.len() < 43 || verifier.len() > 128 {
        return false;
    }
    if !verifier
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~'))
    {
        return false;
    }
    let digest = sha2::Sha256::digest(verifier.as_bytes());
    URL_SAFE_NO_PAD.encode(digest) == challenge
}

async fn exchange_authorization_code(
    store: &Store,
    config: &PublicMcpConfig,
    client_id: &str,
    fields: &HashMap<String, String>,
) -> OAuthResult<Value> {
    let code = fields_string(fields, "code").unwrap_or_default();
    let verifier = fields_string(fields, "code_verifier").unwrap_or_default();
    let row = store
        .get_mcp_oauth_request_by_code_hash(&hash_secret(code))
        .await?
        .ok_or_else(invalid_grant)?;
    let redirect_uri = fields_string(fields, "redirect_uri").unwrap_or_default();
    if row.client_id != client_id
        || row.redirect_uri != redirect_uri
        || row.resource != config.resource
        || !verifier_matches(verifier, &row.challenge)
        || row.consumed_at.is_some()
        || row.expires_at <= now_rfc3339()
    {
        return Err(invalid_grant());
    }
    let Some(grant_id) = row.grant_id else {
        return Err(invalid_grant());
    };
    let grant = store
        .get_mcp_oauth_grant(grant_id)
        .await?
        .ok_or_else(invalid_grant)?;
    actor_for_grant(store, config, &grant).await?;
    if !store
        .consume_mcp_oauth_request(&row.id, &now_rfc3339())
        .await?
    {
        return Err(invalid_grant());
    }
    issue_tokens(store, &grant).await
}

fn device_error(code: &str) -> McpOAuthError {
    McpOAuthError::new(code, DEVICE_ERROR_MESSAGE)
}

async fn device_grant_token(
    store: &Store,
    config: &PublicMcpConfig,
    client_id: &str,
    fields: &HashMap<String, String>,
) -> OAuthResult<Value> {
    let device_code = fields_string(fields, "device_code").unwrap_or_default();
    let row = store
        .get_mcp_oauth_device_request_by_device_code_hash(&hash_secret(device_code))
        .await?
        .ok_or_else(|| device_error("invalid_grant"))?;
    if row.client_id != client_id || row.resource != config.resource || row.status == "consumed" {
        return Err(device_error("invalid_grant"));
    }
    let now = now_rfc3339();
    if row.expires_at <= now {
        return Err(device_error("expired_token"));
    }
    match row.status.as_str() {
        "denied" => Err(device_error("access_denied")),
        "pending" => {
            if row.next_poll_at > now {
                let interval = row.interval_seconds + 5;
                store
                    .bump_mcp_oauth_device_poll(row.id, interval, &rfc3339_plus_seconds(interval))
                    .await?;
                Err(device_error("slow_down"))
            } else {
                store
                    .bump_mcp_oauth_device_poll(
                        row.id,
                        row.interval_seconds,
                        &rfc3339_plus_seconds(row.interval_seconds),
                    )
                    .await?;
                Err(device_error("authorization_pending"))
            }
        }
        "approved" => {
            let Some(grant_id) = row.grant_id else {
                return Err(device_error("authorization_pending"));
            };
            let grant = store
                .get_mcp_oauth_grant(grant_id)
                .await?
                .ok_or_else(|| device_error("invalid_grant"))?;
            actor_for_grant(store, config, &grant).await?;
            store
                .bump_mcp_oauth_device_poll(
                    row.id,
                    row.interval_seconds,
                    &rfc3339_plus_seconds(row.interval_seconds),
                )
                .await?;
            if !store.consume_mcp_oauth_device_request(row.id).await? {
                return Err(device_error("invalid_grant"));
            }
            issue_tokens(store, &grant).await
        }
        _ => Err(device_error("invalid_grant")),
    }
}

async fn refresh_grant_token(
    store: &Store,
    config: &PublicMcpConfig,
    client_id: &str,
    fields: &HashMap<String, String>,
) -> OAuthResult<Value> {
    let refresh_token = fields_string(fields, "refresh_token").unwrap_or_default();
    let row = store
        .get_mcp_oauth_token_by_hash(&hash_secret(refresh_token))
        .await?
        .ok_or_else(invalid_grant)?;
    if row.kind != "refresh" {
        return Err(invalid_grant());
    }
    let grant = store
        .get_mcp_oauth_grant(row.grant_id)
        .await?
        .ok_or_else(invalid_grant)?;
    if grant.client_id != client_id || grant.resource != config.resource {
        return Err(invalid_grant());
    }
    if row.used_at.is_some() {
        // Replay of a rotated refresh token revokes the grant.
        if store
            .revoke_mcp_oauth_grant(grant.id, &now_rfc3339())
            .await?
        {
            log_grant_activity(
                store,
                &grant,
                "system",
                "mcp_oauth",
                "mcp.connection_revoked",
                json!({ "clientId": grant.client_id, "reason": "refresh_token_replay" }),
            )
            .await;
        }
        return Err(invalid_grant());
    }
    let Some(expires_at) = row.expires_at.as_deref() else {
        return Err(invalid_grant());
    };
    if expires_at <= now_rfc3339().as_str() {
        return Err(invalid_grant());
    }
    actor_for_grant(store, config, &grant).await?;
    let grant_scopes = parse_scopes(&grant.scopes);
    if let Some(scope) = fields_string(fields, "scope")
        && scope != grant_scopes.join(" ")
    {
        return Err(McpOAuthError::new(
            "invalid_scope",
            "Refresh cannot change the consented scopes; reconnect instead.",
        ));
    }
    if !store
        .mark_mcp_oauth_token_used(row.id, &now_rfc3339())
        .await?
    {
        return Err(invalid_grant());
    }
    issue_tokens(store, &grant).await
}

/// TS token endpoint dispatch (oauth.ts:713-737).
pub async fn token_endpoint(
    store: &Store,
    config: &PublicMcpConfig,
    fields: &HashMap<String, String>,
) -> OAuthResult<Value> {
    let client_id = fields_string(fields, "client_id").unwrap_or_default();
    let resource = fields_string(fields, "resource").unwrap_or_default();
    if client_id.is_empty() || resource != config.resource {
        return Err(McpOAuthError::new(
            "invalid_target",
            "Client and matching resource are required.",
        ));
    }
    match fields_string(fields, "grant_type").unwrap_or_default() {
        DEVICE_GRANT => device_grant_token(store, config, client_id, fields).await,
        "authorization_code" => exchange_authorization_code(store, config, client_id, fields).await,
        "refresh_token" => refresh_grant_token(store, config, client_id, fields).await,
        _ => Err(McpOAuthError::new(
            "unsupported_grant_type",
            "Unsupported authorization grant.",
        )),
    }
}

/// TS revokeToken (oauth.ts:739-754): hash+client+resource bound;
/// unknown tokens resolve silently.
pub async fn revoke_token(
    store: &Store,
    config: &PublicMcpConfig,
    token: &str,
    client_id: &str,
) -> OAuthResult<()> {
    let Some(row) = store
        .get_mcp_oauth_token_by_hash(&hash_secret(token))
        .await?
    else {
        return Ok(());
    };
    let Some(grant) = store.get_mcp_oauth_grant(row.grant_id).await? else {
        return Ok(());
    };
    if grant.client_id != client_id || grant.resource != config.resource {
        return Ok(());
    }
    if store
        .revoke_mcp_oauth_grant(grant.id, &now_rfc3339())
        .await?
    {
        log_grant_activity(
            store,
            &grant,
            "user",
            &grant.user_id,
            "mcp.connection_revoked",
            json!({ "clientId": client_id, "reason": "oauth_revocation" }),
        )
        .await;
    }
    Ok(())
}

/// TS authenticateToken personal branch: hashed lookup + live
/// grant + actorForGrant recheck.
pub async fn authenticate_access_token(
    store: &Store,
    config: &PublicMcpConfig,
    raw_token: &str,
) -> OAuthResult<McpPrincipal> {
    let row = store
        .get_mcp_oauth_token_by_hash(&hash_secret(raw_token))
        .await?
        .ok_or_else(invalid_grant)?;
    if row.kind != "access" {
        return Err(invalid_grant());
    }
    let Some(expires_at) = row.expires_at.as_deref() else {
        return Err(invalid_grant());
    };
    if expires_at <= now_rfc3339().as_str() {
        return Err(invalid_grant());
    }
    let grant = store
        .get_mcp_oauth_grant(row.grant_id)
        .await?
        .ok_or_else(invalid_grant)?;
    actor_for_grant(store, config, &grant).await?;
    Ok(McpPrincipal {
        grant_id: grant.id,
        user_id: grant.user_id.clone(),
        company_id: grant.company_id,
        client_id: grant.client_id.clone(),
        scopes: parse_scopes(&grant.scopes),
    })
}

/// Consent decision shared by browser + device flows.
#[derive(Debug, Clone)]
pub struct ConsentDecision {
    pub approve: bool,
    pub company_id: Option<Uuid>,
    pub allow_writes: bool,
    pub allow_configuration: bool,
}

/// TS approveGrant (oauth.ts:268-287) personal branch. The board
/// actor checks (session/cloud_tenant source) are enforced by the
/// route's realUser guard before this runs; membership, archived,
/// resource, viewer, and scope filtering live here.
#[allow(clippy::too_many_arguments)]
pub async fn approve_grant(
    store: &Store,
    config: &PublicMcpConfig,
    actor_user_id: &str,
    client_id: &str,
    resource: &str,
    requested_company_id: Option<Uuid>,
    requested_scopes: &[String],
    decision: &ConsentDecision,
) -> OAuthResult<McpOAuthGrantRow> {
    let access_denied = |message: &str| McpOAuthError::with_status("access_denied", message, 403);
    let membership = match decision.company_id {
        Some(company_id) => {
            store
                .find_membership(company_id, "user", actor_user_id)
                .await?
        }
        None => None,
    };
    let membership_active = membership
        .as_ref()
        .is_some_and(|value| value.get("status").and_then(Value::as_str) == Some("active"));
    if !membership_active
        || requested_company_id.is_some_and(|requested| decision.company_id != Some(requested))
    {
        return Err(access_denied(
            "Choose an available organization for this request.",
        ));
    }
    let company_id = decision.company_id.expect("membership implies company");
    let company = store
        .get_company(company_id)
        .await
        .map_err(|_| access_denied("This organization is no longer available."))?;
    if company.status == CompanyStatus::Archived {
        return Err(access_denied("This organization is no longer available."));
    }
    if resource != config.resource {
        return Err(invalid_grant());
    }
    let role = membership
        .as_ref()
        .and_then(|value| {
            value
                .get("membershipRole")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if (decision.allow_writes || decision.allow_configuration) && role == "viewer" {
        return Err(access_denied("Viewer access is read-only."));
    }
    let scopes: Vec<String> = requested_scopes
        .iter()
        .filter(|scope| {
            (*scope != "paperclip:write" || decision.allow_writes)
                && (*scope != "paperclip:configure" || decision.allow_configuration)
        })
        .cloned()
        .collect();
    let grant = store
        .insert_mcp_oauth_grant(&NewMcpOAuthGrant {
            company_id,
            user_id: actor_user_id.to_owned(),
            client_id: client_id.to_owned(),
            resource: resource.to_owned(),
            purpose: "personal".to_owned(),
            agent_id: None,
            scopes: scopes_json(&scopes),
            created_at: now_rfc3339(),
        })
        .await?;
    log_grant_activity(
        store,
        &grant,
        "user",
        actor_user_id,
        "mcp.connection_authorized",
        json!({ "clientId": client_id, "scopes": scopes }),
    )
    .await;
    Ok(grant)
}

/// TS consentContext (oauth.ts:242-266): actor's active,
/// non-archived companies (requested filter), viewer canWrite.
/// actor_company_ids comes from the board actor's memberships;
/// None (unauthenticated describe) yields requiresSignIn.
pub async fn consent_context(
    store: &Store,
    actor_user_id: Option<&str>,
    actor_company_ids: &[Uuid],
    requested_company_id: Option<Uuid>,
) -> OAuthResult<Value> {
    let (requires_sign_in, mut company_ids): (bool, Vec<Uuid>) = match actor_user_id {
        Some(_) => (false, actor_company_ids.to_vec()),
        None => (true, Vec::new()),
    };
    if let Some(requested) = requested_company_id {
        company_ids.retain(|id| *id == requested);
    }
    let mut companies: Vec<Value> = Vec::new();
    if let Some(user_id) = actor_user_id {
        for company_id in company_ids {
            let membership = store.find_membership(company_id, "user", user_id).await?;
            let Some(membership) = membership else {
                continue;
            };
            if membership.get("status").and_then(Value::as_str) != Some("active") {
                continue;
            }
            let Ok(company) = store.get_company(company_id).await else {
                continue;
            };
            if company.status == CompanyStatus::Archived {
                continue;
            }
            let role = membership
                .get("membershipRole")
                .and_then(Value::as_str)
                .unwrap_or_default();
            companies.push(json!({
                "id": company.id.to_string(),
                "name": company.name,
                "canWrite": role != "viewer",
                "logoUrl": Value::Null,
            }));
        }
    }
    Ok(json!({
        "requiresSignIn": requires_sign_in,
        "companies": companies,
    }))
}

#[allow(clippy::too_many_arguments)]
fn connection_request_view(
    id: Value,
    client_name: &str,
    client_id: &str,
    redirect_origin: Option<String>,
    scopes: &[String],
    requested_company_id: Option<Uuid>,
    setup_url: Value,
    agent_connection: bool,
) -> Value {
    let client_origin = if client_id.starts_with("https://") {
        origin_of_url(client_id)
    } else {
        None
    };
    json!({
        "id": id,
        "clientName": client_name,
        "redirectOrigin": redirect_origin,
        "clientOrigin": client_origin,
        "agentConnection": agent_connection,
        "requestedWrite": scopes.iter().any(|s| s == "paperclip:write"),
        "requestedConfigure": scopes.iter().any(|s| s == "paperclip:configure"),
        "offlineAccess": scopes.iter().any(|s| s == "offline_access"),
        "requestedCompanyId": requested_company_id.map(|id| id.to_string()),
        "setupUrl": setup_url,
    })
}

/// TS describeDevice (oauth.ts:467-475).
pub async fn describe_device(
    store: &Store,
    config: &PublicMcpConfig,
    actor_user_id: Option<&str>,
    actor_company_ids: &[Uuid],
    user_code: &str,
) -> OAuthResult<Value> {
    let not_found = || {
        McpOAuthError::with_status(
            "invalid_request",
            "This code is expired, already decided, or invalid. Start a new connection from your assistant.",
            404,
        )
    };
    let row = store
        .get_mcp_oauth_device_request_by_user_code_hash(&device_hash(user_code))
        .await?
        .ok_or_else(&not_found)?;
    if row.status != "pending" || row.expires_at <= now_rfc3339() {
        return Err(not_found());
    }
    let client = store
        .get_mcp_oauth_client(&row.client_id)
        .await?
        .ok_or_else(&not_found)?;
    let scopes = parse_scopes(&row.scopes);
    let mut view = connection_request_view(
        json!(row.id.to_string()),
        &client.name,
        &client.id,
        Some(String::new()),
        &scopes,
        row.requested_company_id,
        Value::Null,
        false,
    );
    let context = consent_context(
        store,
        actor_user_id,
        actor_company_ids,
        row.requested_company_id,
    )
    .await?;
    view["requiresSignIn"] = context["requiresSignIn"].clone();
    view["companies"] = context["companies"].clone();
    let _ = config;
    Ok(view)
}

/// TS describeRequest (oauth.ts:570-582).
pub async fn describe_request(
    store: &Store,
    config: &PublicMcpConfig,
    actor_user_id: Option<&str>,
    actor_company_ids: &[Uuid],
    request_id: &str,
    setup_url: Option<String>,
) -> OAuthResult<Value> {
    let row = store
        .get_mcp_oauth_request(request_id)
        .await?
        .ok_or_else(|| {
            McpOAuthError::with_status(
                "invalid_request",
                "Connection request is expired or already decided.",
                404,
            )
        })?;
    if row.decided_at.is_some()
        || row.expires_at <= now_rfc3339()
        || row.resource != config.resource
    {
        return Err(McpOAuthError::with_status(
            "invalid_request",
            "Connection request is expired or already decided.",
            404,
        ));
    }
    let client = store
        .get_mcp_oauth_client(&row.client_id)
        .await?
        .ok_or_else(|| {
            McpOAuthError::with_status(
                "invalid_request",
                "Connection request is expired or already decided.",
                404,
            )
        })?;
    let scopes = parse_scopes(&row.scopes);
    let mut view = connection_request_view(
        json!(row.id),
        &client.name,
        &client.id,
        origin_of_url(&row.redirect_uri),
        &scopes,
        row.requested_company_id,
        setup_url.map(Value::String).unwrap_or(Value::Null),
        false,
    );
    let context = consent_context(
        store,
        actor_user_id,
        actor_company_ids,
        row.requested_company_id,
    )
    .await?;
    view["requiresSignIn"] = context["requiresSignIn"].clone();
    view["companies"] = context["companies"].clone();
    Ok(view)
}

/// TS consent (oauth.ts:583-618): approve → grant + code redirect;
/// deny → decided + error redirect.
pub async fn consent_request(
    store: &Store,
    config: &PublicMcpConfig,
    actor_user_id: &str,
    request_id: &str,
    decision: &ConsentDecision,
) -> OAuthResult<Value> {
    if decision.approve {
        let membership = match decision.company_id {
            Some(company_id) => {
                store
                    .find_membership(company_id, "user", actor_user_id)
                    .await?
            }
            None => None,
        };
        let active = membership
            .is_some_and(|value| value.get("status").and_then(Value::as_str) == Some("active"));
        if !active {
            return Err(McpOAuthError::with_status(
                "access_denied",
                "Choose a company you belong to.",
                403,
            ));
        }
    }
    let row = store
        .get_mcp_oauth_request(request_id)
        .await?
        .ok_or_else(invalid_grant)?;
    if row.resource != config.resource
        || row.decided_at.is_some()
        || row.expires_at <= now_rfc3339()
    {
        return Err(invalid_grant());
    }
    let mut redirect_params: Vec<(String, String)> =
        vec![("iss".to_owned(), config.origin.clone())];
    if let Some(state) = row.state.clone() {
        redirect_params.push(("state".to_owned(), state));
    }
    if !decision.approve {
        if !store
            .decide_mcp_oauth_request(&row.id, None, None, &now_rfc3339(), &row.expires_at)
            .await?
        {
            return Err(invalid_grant());
        }
        redirect_params.push(("error".to_owned(), "access_denied".to_owned()));
        let refs: Vec<(&str, &str)> = redirect_params
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        return Ok(json!({
            "redirectUrl": append_query_params(&row.redirect_uri, &refs),
        }));
    }
    if row
        .requested_company_id
        .is_some_and(|requested| decision.company_id != Some(requested))
    {
        return Err(McpOAuthError::with_status(
            "access_denied",
            "This request is for a different organization. Start a new connection to change organizations.",
            403,
        ));
    }
    let scopes = parse_scopes(&row.scopes);
    let grant = approve_grant(
        store,
        config,
        actor_user_id,
        &row.client_id,
        &row.resource,
        row.requested_company_id,
        &scopes,
        decision,
    )
    .await?;
    let code = mint_secret("pcmcp_code_");
    if !store
        .decide_mcp_oauth_request(
            &row.id,
            Some(grant.id),
            Some(&hash_secret(&code)),
            &now_rfc3339(),
            &rfc3339_plus_seconds(CODE_TTL_SECS),
        )
        .await?
    {
        return Err(invalid_grant());
    }
    redirect_params.push(("code".to_owned(), code));
    let refs: Vec<(&str, &str)> = redirect_params
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    Ok(json!({
        "redirectUrl": append_query_params(&row.redirect_uri, &refs),
    }))
}

/// TS consentDevice (oauth.ts:477-488).
pub async fn consent_device(
    store: &Store,
    config: &PublicMcpConfig,
    actor_user_id: &str,
    user_code: &str,
    decision: &ConsentDecision,
) -> OAuthResult<Value> {
    let row = store
        .get_mcp_oauth_device_request_by_user_code_hash(&device_hash(user_code))
        .await?
        .ok_or_else(invalid_grant)?;
    if row.status != "pending" || row.expires_at <= now_rfc3339() || row.resource != config.resource
    {
        return Err(invalid_grant());
    }
    if !decision.approve {
        if !store
            .decide_mcp_oauth_device_request(row.id, false, None)
            .await?
        {
            return Err(invalid_grant());
        }
        return Ok(json!({ "status": "denied" }));
    }
    let scopes = parse_scopes(&row.scopes);
    let grant = approve_grant(
        store,
        config,
        actor_user_id,
        &row.client_id,
        &row.resource,
        row.requested_company_id,
        &scopes,
        decision,
    )
    .await?;
    if !store
        .decide_mcp_oauth_device_request(row.id, true, Some(grant.id))
        .await?
    {
        return Err(invalid_grant());
    }
    Ok(json!({ "status": "approved" }))
}

/// TS listConnections (oauth.ts:756-768): user's grants joined
/// with client/company/user names (agent field always null in
/// personal mode).
pub async fn list_connections(store: &Store, user_id: &str) -> OAuthResult<Value> {
    let grants = store.list_mcp_oauth_grants_for_user(user_id).await?;
    let mut out: Vec<Value> = Vec::new();
    for grant in &grants {
        let client_name = store
            .get_mcp_oauth_client(&grant.client_id)
            .await?
            .map(|client| client.name)
            .unwrap_or_default();
        let (company_name, company_prefix) = match store.get_company(grant.company_id).await {
            Ok(company) => (company.name, company.issue_prefix),
            Err(_) => (String::new(), String::new()),
        };
        let user_row = match Uuid::parse_str(&grant.user_id) {
            Ok(id) => store.get_user(id).await.ok(),
            Err(_) => None,
        };
        let (user_name, user_image) = match user_row {
            Some(user) => (Some(user.name), user.image),
            None => (None, None),
        };
        out.push(json!({
            "id": grant.id.to_string(),
            "companyId": grant.company_id.to_string(),
            "clientName": client_name,
            "companyName": company_name,
            "companyPrefix": company_prefix,
            "agent": Value::Null,
            "user": user_name.map(|name| json!({ "name": name, "image": user_image })),
            "scopes": parse_scopes(&grant.scopes),
            "createdAt": grant.created_at,
            "revokedAt": grant.revoked_at,
        }));
    }
    Ok(Value::Array(out))
}

/// TS revokeConnection (oauth.ts:769-778): owner-scoped revoke;
/// unknown/already-revoked ids resolve silently.
pub async fn revoke_connection(store: &Store, grant_id: Uuid, user_id: &str) -> OAuthResult<()> {
    let Some(grant) = store.get_mcp_oauth_grant(grant_id).await? else {
        return Ok(());
    };
    if grant.user_id != user_id {
        return Ok(());
    }
    if store
        .revoke_mcp_oauth_grant(grant.id, &now_rfc3339())
        .await?
    {
        log_grant_activity(
            store,
            &grant,
            "user",
            user_id,
            "mcp.connection_revoked",
            json!({ "clientId": grant.client_id }),
        )
        .await;
    }
    Ok(())
}
