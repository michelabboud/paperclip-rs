//! Aggregator (Arcade) apps sync and discovery routes (W3-15):
//! `GET /api/tool-connections/{connectionId}/aggregator/apps`,
//! `POST .../aggregator/apps/sync`,
//! `POST .../aggregator/apps/refresh`, and
//! `PUT .../aggregator/discovery` over the 0095 snapshot/sync
//! substrate. Plan: `docs/plans/parity/w3-15-aggregator-apps-sync-discovery.md`.
//!
//! Endpoint parity ships here; two TS behaviors are deferred by
//! name: the MCP tools/list precondition and gateway-tool
//! filtering (W3-15b — sync currently keeps every inventoried
//! tool), and the `connection.app_linked` telemetry emission
//! (no telemetry client exists in this crate; the transition is
//! computed but not emitted). Live Arcade REST calls go through
//! the injectable [`ArcadeHttp`] slot on `AppState`; tests inject
//! a fake, so no test touches the network. Composio and Executor
//! provider branches land in W3-16 / later lanes.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use paperclip_db::{Store, ToolConnectionAppSyncRow, ToolConnectionRow};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, UNKNOWN_RESPONSIBLE_USER};
use crate::error::ApiError;
use crate::routes_tool_gallery::{Membership, is_manager_quiet};

type HandlerResult = Result<Response, ApiError>;

const GUARD_NOT_FOUND: &str = "Connection management resource not found";
const RESPONSIBLE_REQUIRED: &str = "Connection management requires a responsible user";
const MANAGER_ONLY: &str = "Only a connection manager can configure apps and grant agent access";
const AGGREGATOR_NOT_FOUND: &str = "Aggregator gateway not found";
const ARCADE_NOT_FOUND: &str = "Arcade gateway not found";
const VALIDATION_ERROR: &str = "Validation error";
const GENERIC_SYNC_ERROR: &str =
    "Couldn\u{2019}t finish checking Arcade apps. Refresh to try again.";
const ARCADE_HOST_ORIGIN: &str = "https://api.arcade.dev";
const MANAGEMENT_URL: &str = "https://app.arcade.dev/";
const PAGE_LIMIT: usize = 100;
const MAX_PAGES: usize = 100;
const LEASE_MINUTES: i64 = 4;
const TTL_MINUTES: i64 = 5;
const DISCOVERY_CONFIG_PATH: &str = "aggregatorDiscovery.apiKey";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/tool-connections/{connectionId}/aggregator/apps",
            get(list_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/aggregator/apps/sync",
            post(sync_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/aggregator/apps/refresh",
            post(refresh_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/aggregator/discovery",
            put(put_discovery),
        )
}

fn stamp_now() -> String {
    paperclip_domain::now()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn parse_stamp(text: &str) -> Option<time::OffsetDateTime> {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::parse(text, &fmt).ok()
}

fn stamp_minus_minutes(text: &str, minutes: i64) -> Option<String> {
    let parsed = parse_stamp(text)?;
    let shifted = parsed - time::Duration::minutes(minutes);
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    shifted.to_offset(time::UtcOffset::UTC).format(&fmt).ok()
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn config_of(row: &ToolConnectionRow) -> Value {
    serde_json::from_str(&row.config).unwrap_or(Value::Null)
}

fn is_arcade(row: &ToolConnectionRow) -> bool {
    config_of(row)
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        == Some("arcade")
        && row.transport == "mcp_remote"
}

/// Resolved gateway endpoint string (config `url ?? endpoint ??
/// remoteUrl`, first non-empty), TS remoteEndpoint parity.
fn endpoint_of(row: &ToolConnectionRow) -> Option<String> {
    let config = config_of(row);
    for key in ["url", "endpoint", "remoteUrl"] {
        if let Some(value) = config.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// Origin (`scheme://host[:port]`) of an absolute endpoint URL.
fn origin_of(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    let host = url.host_str()?;
    let mut origin = format!("{}://{host}", url.scheme());
    if let Some(port) = url.port() {
        origin.push_str(&format!(":{port}"));
    }
    Some(origin)
}

/// Upstream failure classes inside the async sync job (OD-11).
/// Every variant surfaces to clients only as the generic sync
/// error on a later GET; the texts here are never sent on the
/// wire and must never carry upstream bodies or tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobFailure {
    WrongHost,
    MissingSetup,
    SecretUnavailable,
    UpstreamGeneric,
    IncompleteInventory,
    DiscoveryLimit,
    MalformedAccount,
    GatewayChanged,
}

impl JobFailure {
    fn internal_text(self) -> &'static str {
        match self {
            JobFailure::WrongHost => "Account sync requires an Arcade Cloud gateway",
            JobFailure::MissingSetup => "Set up Arcade account sync first",
            JobFailure::SecretUnavailable => "Your Arcade discovery credential is unavailable",
            JobFailure::UpstreamGeneric => {
                "Arcade could not list your accounts. Check the project API key and Arcade user ID."
            }
            JobFailure::IncompleteInventory => "Incomplete provider inventory",
            JobFailure::DiscoveryLimit => "Provider inventory exceeded the discovery limit",
            JobFailure::MalformedAccount => "Malformed Arcade account",
            JobFailure::GatewayChanged => "The gateway changed during account discovery",
        }
    }
}

type TransportFuture = Pin<Box<dyn Future<Output = Result<Value, JobFailure>> + Send>>;

/// Injectable Arcade REST transport (house injection-slot
/// pattern, cf. skill_scan). Production uses [`SsrfArcadeHttp`];
/// tests assign a fake on `AppState` after construction.
pub trait ArcadeHttp: Send + Sync {
    fn get_json(self: Arc<Self>, url: String, bearer: String) -> TransportFuture;
}

/// Production transport: ssrf-guarded GET with bearer auth
/// (W3-12 vercel_mint shape). Any non-2xx or transport failure
/// collapses to the generic upstream failure; the response body
/// of a non-ok reply is never read or propagated.
pub struct SsrfArcadeHttp {
    allow_private: bool,
}

impl SsrfArcadeHttp {
    pub fn new(allow_private: bool) -> Self {
        Self { allow_private }
    }
}

impl ArcadeHttp for SsrfArcadeHttp {
    fn get_json(self: Arc<Self>, url: String, bearer: String) -> TransportFuture {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let guarded = crate::ssrf::guard_remote_endpoint(&url, allow_private)
                .await
                .map_err(|_| JobFailure::UpstreamGeneric)?;
            let client =
                crate::ssrf::pinned_client(&guarded).map_err(|_| JobFailure::UpstreamGeneric)?;
            let header_value = reqwest::header::HeaderValue::from_str(&format!("Bearer {bearer}"))
                .map_err(|_| JobFailure::UpstreamGeneric)?;
            let (status, _, raw) = crate::ssrf::guarded_request(
                &client,
                reqwest::Method::GET,
                &guarded.url.clone(),
                &[
                    (
                        reqwest::header::HeaderName::from_static("authorization"),
                        header_value,
                    ),
                    (
                        reqwest::header::HeaderName::from_static("accept"),
                        reqwest::header::HeaderValue::from_static("application/json"),
                    ),
                ],
                None,
                2 * 1024 * 1024,
            )
            .await
            .map_err(|_| JobFailure::UpstreamGeneric)?;
            if !(200..300).contains(&status) {
                return Err(JobFailure::UpstreamGeneric);
            }
            serde_json::from_slice(&raw).map_err(|_| JobFailure::IncompleteInventory)
        })
    }
}

/// One discovered app: toolkit + mapped account JSON objects.
#[derive(Debug, Clone)]
struct DiscoveredApp {
    toolkit: String,
    accounts: Vec<Value>,
}

fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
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

/// TS pages() (aggregator-app-discovery.ts:31-55): collect items
/// across offset pages with total/offset discipline. `base_url`
/// must already carry `limit=`; `&offset=N` is appended per page.
async fn fetch_pages(
    transport: Arc<dyn ArcadeHttp>,
    base_url: &str,
    bearer: &str,
) -> Result<Vec<Value>, JobFailure> {
    let mut collected: Vec<Value> = Vec::new();
    let mut offset: usize = 0;
    for _ in 0..MAX_PAGES {
        let url = format!("{base_url}&offset={offset}");
        let page = transport.clone().get_json(url, bearer.to_string()).await?;
        let items = page
            .get("items")
            .and_then(Value::as_array)
            .ok_or(JobFailure::IncompleteInventory)?;
        if items.iter().any(|item| !item.is_object()) {
            return Err(JobFailure::IncompleteInventory);
        }
        let total = page
            .get("total_count")
            .or_else(|| page.get("total"))
            .and_then(Value::as_u64)
            .map(|n| n as usize);
        collected.extend(items.iter().cloned());
        if let Some(total) = total
            && collected.len() >= total
        {
            return Ok(collected);
        }
        if let Some(next) = page.get("offset").and_then(Value::as_u64) {
            let next = next as usize;
            if next == 0 && total.is_none() {
                return Ok(collected);
            }
            if next <= offset || items.is_empty() {
                return Err(JobFailure::IncompleteInventory);
            }
            offset = next;
            continue;
        }
        if items.len() < PAGE_LIMIT {
            if total.is_some() {
                return Err(JobFailure::IncompleteInventory);
            }
            return Ok(collected);
        }
        offset += PAGE_LIMIT;
    }
    Err(JobFailure::DiscoveryLimit)
}

fn account_status(
    connection_status: &str,
    requirements_met: bool,
    token_status: &str,
) -> &'static str {
    if matches!(connection_status, "active" | "connected")
        && requirements_met
        && token_status == "completed"
    {
        return "ACTIVE";
    }
    match connection_status {
        "pending" => "INITIATED",
        "failed" => "EXPIRED",
        _ => "UNVERIFIED",
    }
}

/// Full Arcade enumeration (OD-6/OD-7): tools + user_connections
/// pages, mapped to discovered apps. Runs entirely through the
/// injected transport; no MCP call (OD-8, deferred W3-15b).
async fn discover_arcade_apps(
    transport: Arc<dyn ArcadeHttp>,
    origin: &str,
    connection_id: Uuid,
    user_id: &str,
    bearer: &str,
) -> Result<Vec<DiscoveredApp>, JobFailure> {
    let tools_base = format!(
        "{origin}/v1/tools?user_id={}&limit={PAGE_LIMIT}",
        percent_encode(user_id)
    );
    let conns_base = format!(
        "{origin}/v1/admin/user_connections?user%5Bid%5D={}&limit={PAGE_LIMIT}",
        percent_encode(user_id)
    );
    let (tools, connections) = tokio::join!(
        fetch_pages(transport.clone(), &tools_base, bearer),
        fetch_pages(transport, &conns_base, bearer),
    );
    let tools = tools?;
    let connections = connections?;

    let mut apps: Vec<DiscoveredApp> = Vec::new();
    let mut by_toolkit: HashMap<String, usize> = HashMap::new();
    for tool in &tools {
        let qualified = tool
            .get("qualified_name")
            .or_else(|| tool.get("name"))
            .or_else(|| tool.get("fully_qualified_name"))
            .and_then(Value::as_str);
        let Some(qualified) = qualified else {
            continue;
        };
        let toolkit = tool
            .get("toolkit")
            .and_then(|t| t.get("name"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| {
                qualified
                    .split(['.', '_'])
                    .next()
                    .map(str::to_string)
                    .filter(|s| !s.is_empty())
            });
        let requirements = tool.get("requirements");
        let provider_id = requirements
            .and_then(|r| r.get("authorization"))
            .and_then(|a| a.get("provider_id"))
            .and_then(Value::as_str);
        let (Some(toolkit), Some(provider_id)) = (toolkit, provider_id) else {
            continue;
        };
        let requirements_met = requirements
            .and_then(|r| r.get("met"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let token_status = requirements
            .and_then(|r| r.get("authorization"))
            .and_then(|a| a.get("token_status"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut accounts: Vec<Value> = Vec::new();
        for account in &connections {
            if account.get("user_id").and_then(Value::as_str) != Some(user_id)
                || account.get("provider_id").and_then(Value::as_str) != Some(provider_id)
            {
                continue;
            }
            let id = account
                .get("id")
                .or_else(|| account.get("connection_id"))
                .and_then(Value::as_str)
                .ok_or(JobFailure::MalformedAccount)?;
            let connection_status = account
                .get("connection_status")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let status = account_status(connection_status, requirements_met, token_status);
            let alias = account.get("provider_user_info").and_then(|info| {
                info.get("email")
                    .or_else(|| info.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
            accounts.push(json!({
                "id": id,
                "alias": alias,
                "status": status,
                "isDefault": false,
                "appSlug": format!("arcade:{connection_id}:{toolkit}"),
                "appName": toolkit,
                "managementUrl": MANAGEMENT_URL,
            }));
        }
        // Dedupe (toolkit,id) preferring ACTIVE.
        accounts.sort_by_key(|a| a.get("status").and_then(Value::as_str) != Some("ACTIVE"));
        accounts.dedup_by(|a, b| a.get("id") == b.get("id"));
        if let Some(&idx) = by_toolkit.get(&toolkit) {
            // Same toolkit from another tool row: merge accounts.
            let existing = &mut apps[idx].accounts;
            for account in accounts {
                if !existing.iter().any(|e| e.get("id") == account.get("id")) {
                    existing.push(account);
                }
            }
        } else {
            by_toolkit.insert(toolkit.clone(), apps.len());
            apps.push(DiscoveredApp { toolkit, accounts });
        }
    }
    Ok(apps)
}

// ---------- credential resolution ----------

fn refs_array(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

fn ref_config_path(entry: &Value) -> Option<String> {
    entry
        .get("configPath")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn find_ref<'a>(refs: &'a [Value], config_path: &str) -> Option<&'a Value> {
    refs.iter()
        .find(|entry| ref_config_path(entry).is_some_and(|p| p.eq_ignore_ascii_case(config_path)))
}

async fn vault_read_by_id(
    state: &AppState,
    company_id: Uuid,
    secret_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let Some(row) = state
        .store
        .get_secret(secret_id)
        .await
        .map_err(ApiError::from)?
    else {
        return Ok(None);
    };
    if row.company_id != company_id || row.deleted_at.is_some() {
        return Ok(None);
    }
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let plain = provider
        .decrypt(&company_id.to_string(), &row.ciphertext)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Some(plain))
}

async fn resolved_secret_ref(
    state: &AppState,
    row: &ToolConnectionRow,
    config_path: &str,
) -> Option<String> {
    let refs = refs_array(&row.credential_secret_refs);
    let entry = find_ref(&refs, config_path)?;
    let secret_id = entry
        .get("secretId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())?;
    vault_read_by_id(state, row.company_id, secret_id)
        .await
        .ok()
        .flatten()
}

fn plain_ref_value(row: &ToolConnectionRow, config_path: &str) -> Option<String> {
    let refs = refs_array(&row.credential_refs);
    let entry = find_ref(&refs, config_path)?;
    entry
        .get("value")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|v| !v.is_empty())
}

fn has_header_ref(row: &ToolConnectionRow, config_path: &str) -> bool {
    find_ref(&refs_array(&row.credential_secret_refs), config_path).is_some()
        || plain_ref_value(row, config_path).is_some()
}

async fn resolved_header(
    state: &AppState,
    row: &ToolConnectionRow,
    header_name: &str,
) -> Option<String> {
    let config_path = format!("headers.{header_name}");
    resolved_secret_ref(state, row, &config_path)
        .await
        .or_else(|| plain_ref_value(row, &config_path))
}

/// Stored discovery pair for the responsible user:
/// `(arcadeUserId, secretId)` from
/// `config.aggregatorDiscovery[<responsible>]`.
fn discovery_pair(row: &ToolConnectionRow, responsible: &str) -> Option<(String, String)> {
    let config = config_of(row);
    let pair = config.get("aggregatorDiscovery")?.get(responsible)?;
    let user_id = pair.get("userId").and_then(Value::as_str)?;
    let secret_id = pair.get("secretId").and_then(Value::as_str)?;
    if user_id.trim().is_empty() || secret_id.trim().is_empty() {
        return None;
    }
    Some((user_id.to_string(), secret_id.to_string()))
}

/// Resolve the Arcade REST `(apiKey, arcadeUserId)` pair (OD-6).
async fn resolve_discovery_credentials(
    state: &AppState,
    row: &ToolConnectionRow,
    responsible: &str,
) -> Result<(String, String), JobFailure> {
    if let Some((arcade_user, secret_id_raw)) = discovery_pair(row, responsible) {
        let secret_id =
            Uuid::parse_str(&secret_id_raw).map_err(|_| JobFailure::SecretUnavailable)?;
        let secret = state
            .store
            .get_secret(secret_id)
            .await
            .map_err(|_| JobFailure::SecretUnavailable)?
            .filter(|s| s.company_id == row.company_id && s.deleted_at.is_none());
        let Some(secret) = secret else {
            return Err(JobFailure::SecretUnavailable);
        };
        // House vault rows record the writer in
        // created_by_user_id (owner_user_id stays null on this
        // path); accept either as the responsible-user owner.
        let owned = secret.owner_user_id.as_deref() == Some(responsible)
            || secret.created_by_user_id.as_deref() == Some(responsible);
        if !owned {
            return Err(JobFailure::SecretUnavailable);
        }
        let plain = vault_read_by_id(state, row.company_id, secret_id)
            .await
            .ok()
            .flatten()
            .filter(|v| !v.is_empty())
            .ok_or(JobFailure::SecretUnavailable)?;
        return Ok((plain, arcade_user));
    }
    if row.auth_kind == "api_key" {
        let user_id = resolved_header(state, row, "arcade-user-id")
            .await
            .filter(|v| !v.trim().is_empty());
        let authorization = resolved_header(state, row, "authorization").await;
        let key = authorization.and_then(|value| {
            let value = value.trim();
            let stripped = value
                .strip_prefix("Bearer ")
                .or_else(|| value.strip_prefix("bearer "))
                .unwrap_or(value);
            (!stripped.trim().is_empty()).then(|| stripped.trim().to_string())
        });
        if let (Some(key), Some(user_id)) = (key, user_id) {
            return Ok((key, user_id));
        }
    }
    Err(JobFailure::MissingSetup)
}

/// OD-12 credential fingerprint (simplified TS
/// composioCredentialKey, divergence D6): refs + secret
/// versions + discovery pair + endpoint + policy +
/// connectedAt + resolved-header fingerprint.
async fn credential_key(state: &AppState, row: &ToolConnectionRow, responsible: &str) -> String {
    let refs = refs_array(&row.credential_secret_refs);
    let mut ids: Vec<String> = refs
        .iter()
        .filter_map(|entry| {
            entry
                .get("secretId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    let pair = discovery_pair(row, responsible);
    if let Some((_, secret_id)) = &pair {
        ids.push(secret_id.clone());
    }
    ids.sort();
    ids.dedup();
    let mut versions: Vec<Value> = Vec::new();
    for id in &ids {
        if let Ok(Some(secret)) = state
            .store
            .get_secret(Uuid::parse_str(id).unwrap_or_else(|_| Uuid::nil()))
            .await
            && secret.company_id == row.company_id
        {
            versions.push(json!([secret.id.to_string(), secret.version]));
        }
    }
    let mut header_parts: Vec<String> = Vec::new();
    for name in ["authorization", "arcade-user-id"] {
        if let Some(value) = resolved_header(state, row, name).await {
            header_parts.push(format!("{name}={value}"));
        }
    }
    let config = config_of(row);
    let mut input = json!({
        "refs": refs,
        "versions": versions,
        "endpoint": endpoint_of(row),
        "policy": row.credential_policy,
        "connectedAt": config.pointer("/oauth/connectedAt").cloned().unwrap_or(Value::Null),
        "managementUrl": config.get("managementUrl").cloned().unwrap_or(Value::Null),
    });
    if let Some((user_id, secret_id)) = &pair {
        input["discovery"] = json!({ "userId": user_id, "secretId": secret_id });
    }
    if !header_parts.is_empty() {
        input["headers"] = json!(sha256_hex(&header_parts.join(";")));
    }
    sha256_hex(&input.to_string())
}

/// OD-13 discovery state (computed, never stored).
fn discovery_state(
    row: &ToolConnectionRow,
    responsible: &str,
) -> (&'static str, Option<&'static str>) {
    if row.status != "active" || !row.enabled {
        return (
            "disabled",
            Some("Restore this gateway to check its accounts."),
        );
    }
    let pair_complete = discovery_pair(row, responsible).is_some();
    let header_fallback =
        row.auth_kind == "api_key" && has_header_ref(row, "headers.arcade-user-id");
    if !pair_complete && !header_fallback {
        return (
            "setup_required",
            Some("Set up account sync to see your Arcade apps here."),
        );
    }
    ("available", None)
}

// ---------- gate (OD-3) ----------

struct GateContext {
    row: ToolConnectionRow,
    responsible: String,
}

fn responsible_of(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board { user_id, .. } => {
            if user_id.is_nil() {
                Ok("local-board".to_string())
            } else {
                Ok(user_id.to_string())
            }
        }
        Actor::Agent {
            responsible_user_id,
            ..
        } => {
            let trimmed = responsible_user_id.trim();
            if trimmed.is_empty() || trimmed == UNKNOWN_RESPONSIBLE_USER {
                Err(ApiError::forbidden(RESPONSIBLE_REQUIRED))
            } else {
                Ok(trimmed.to_string())
            }
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

async fn gate(
    state: &AppState,
    actor: &Actor,
    raw_connection_id: &str,
) -> Result<GateContext, ApiError> {
    let responsible = responsible_of(actor)?;
    let connection_id =
        Uuid::parse_str(raw_connection_id).map_err(|_| ApiError::not_found(GUARD_NOT_FOUND))?;
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(GUARD_NOT_FOUND))?;
    actor
        .require_company(row.company_id)
        .map_err(|err| match err {
            ApiError::NotFound(_) => ApiError::not_found(GUARD_NOT_FOUND),
            other => other,
        })?;
    let membership = match state
        .store
        .find_membership(row.company_id, "user", &responsible)
        .await?
    {
        Some(value) => Membership {
            status: value
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            role: value
                .get("membershipRole")
                .and_then(Value::as_str)
                .map(str::to_string),
            user_id: responsible.clone(),
        },
        None => Membership {
            status: String::new(),
            role: None,
            user_id: responsible.clone(),
        },
    };
    let can_manage = is_manager_quiet(state, actor, row.company_id, &membership)
        .await
        .unwrap_or(false);
    if !can_manage {
        return Err(ApiError::forbidden(MANAGER_ONLY));
    }
    Ok(GateContext { row, responsible })
}

fn require_arcade(row: &ToolConnectionRow) -> Result<(), ApiError> {
    if is_arcade(row) {
        Ok(())
    } else {
        Err(ApiError::not_found(AGGREGATOR_NOT_FOUND))
    }
}

// ---------- response (OD-14) ----------

fn wire_sync(row: &ToolConnectionAppSyncRow) -> (Value, bool) {
    let now = stamp_now();
    let lease_cutoff = stamp_minus_minutes(&now, LEASE_MINUTES).unwrap_or_default();
    let interrupted = row.status == "syncing" && row.updated_at < lease_cutoff;
    let status = if interrupted {
        "error"
    } else {
        match row.status.as_str() {
            "syncing" => "syncing",
            "ready" => "ready",
            _ => "error",
        }
    };
    let error = if status == "error" {
        json!(GENERIC_SYNC_ERROR)
    } else {
        Value::Null
    };
    (
        json!({
            "status": status,
            "coverage": "gateway_tools",
            "checked": row.checked,
            "total": row.total,
            "failed": row.failed,
            "lastCompletedAt": row.last_completed_at,
            "error": error,
        }),
        status == "error",
    )
}

async fn build_response(
    state: &AppState,
    row: &ToolConnectionRow,
    responsible: &str,
) -> Result<Value, ApiError> {
    let key = credential_key(state, row, responsible).await;
    let snapshots = state
        .store
        .list_app_snapshots(row.company_id, row.id, responsible, &key)
        .await?;
    let sync_row = state
        .store
        .get_app_sync(row.company_id, row.id, responsible, &key)
        .await?;
    let (availability, message) = discovery_state(row, responsible);
    let (sync_json, sync_error) = match &sync_row {
        Some(sync) => wire_sync(sync),
        None => (
            json!({
                "status": "idle",
                "coverage": "gateway_tools",
                "checked": 0,
                "total": 0,
                "failed": 0,
                "lastCompletedAt": Value::Null,
                "error": Value::Null,
            }),
            false,
        ),
    };
    let now = stamp_now();
    let ttl_cutoff = stamp_minus_minutes(&now, TTL_MINUTES).unwrap_or_default();
    let mut apps: Vec<Value> = Vec::with_capacity(snapshots.len());
    for snap in &snapshots {
        let stale = availability != "available"
            || snap.error_at.is_some()
            || sync_error
            || row.status != "active"
            || !row.enabled
            || snap.checked_at < ttl_cutoff;
        let accounts: Value = serde_json::from_str(&snap.accounts).unwrap_or(json!([]));
        apps.push(json!({
            "connectionId": snap.connection_id.to_string(),
            "toolkit": snap.toolkit,
            "status": snap.status,
            "accounts": accounts,
            "checkedAt": snap.checked_at,
            "errorAt": snap.error_at,
            "provider": "arcade",
            "appSlug": format!("arcade:{}:{}", snap.connection_id, snap.toolkit),
            "appName": snap.toolkit,
            "freshness": if stale { "stale" } else { "fresh" },
        }));
    }
    Ok(json!({
        "provider": "arcade",
        "apps": apps,
        "discovery": { "availability": availability, "message": message },
        "sync": sync_json,
    }))
}

// ---------- async sync job (OD-9..OD-11) ----------

fn lease_is_current(
    current: Option<&ToolConnectionAppSyncRow>,
    lease: &ToolConnectionAppSyncRow,
) -> bool {
    current.is_some_and(|row| {
        row.id == lease.id && row.lease_id == lease.lease_id && row.status == "syncing"
    })
}

async fn fail_sync(
    state: &AppState,
    lease: &ToolConnectionAppSyncRow,
    responsible: &str,
    failure: JobFailure,
) {
    tracing::warn!(
        failure = failure.internal_text(),
        connection_id = %lease.connection_id,
        "arcade sync job failed"
    );
    let now = stamp_now();
    let current = state
        .store
        .get_app_sync(
            lease.company_id,
            lease.connection_id,
            responsible,
            &lease.credential_key,
        )
        .await
        .ok()
        .flatten();
    if !lease_is_current(current.as_ref(), lease) {
        return;
    }
    let current = current.expect("checked current");
    let _ = state
        .store
        .stamp_app_snapshot_errors(
            lease.company_id,
            lease.connection_id,
            responsible,
            &lease.credential_key,
            &now,
        )
        .await;
    let _ = state
        .store
        .finish_app_sync(
            lease.id,
            lease.lease_id,
            "error",
            current.checked,
            current.total,
            1,
            None,
            &now,
        )
        .await;
}

async fn run_sync_job_inner(
    state: &AppState,
    connection_id: Uuid,
    responsible: &str,
    key: &str,
    lease: &ToolConnectionAppSyncRow,
) -> Result<(), JobFailure> {
    let row = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(|_| JobFailure::GatewayChanged)?
        .ok_or(JobFailure::GatewayChanged)?;
    let origin = endpoint_of(&row)
        .and_then(|endpoint| origin_of(&endpoint))
        .filter(|origin| origin == ARCADE_HOST_ORIGIN)
        .ok_or(JobFailure::WrongHost)?;
    let (api_key, arcade_user) = resolve_discovery_credentials(state, &row, responsible).await?;
    let apps = discover_arcade_apps(
        state.arcade_http.clone(),
        &origin,
        connection_id,
        &arcade_user,
        &api_key,
    )
    .await?;

    // Lease still current? (TS verifies inside the tx.)
    let current = state
        .store
        .get_app_sync(row.company_id, connection_id, responsible, key)
        .await
        .map_err(|_| JobFailure::GatewayChanged)?;
    if !lease_is_current(current.as_ref(), lease) {
        return Err(JobFailure::GatewayChanged);
    }
    let fresh = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(|_| JobFailure::GatewayChanged)?
        .ok_or(JobFailure::GatewayChanged)?;
    if fresh.status != "active" || !fresh.enabled {
        return Err(JobFailure::GatewayChanged);
    }
    let started_cutoff = stamp_minus_minutes(&stamp_now(), LEASE_MINUTES).unwrap_or_default();
    if lease.updated_at < started_cutoff {
        return Err(JobFailure::GatewayChanged);
    }
    if credential_key(state, &fresh, responsible).await != key {
        return Err(JobFailure::GatewayChanged);
    }
    let now = stamp_now();
    let store: &Store = &state.store;
    store
        .prune_app_snapshots(row.company_id, connection_id, responsible, key, &now)
        .await
        .map_err(|_| JobFailure::GatewayChanged)?;
    for app in &apps {
        let connected = app
            .accounts
            .iter()
            .any(|a| a.get("status").and_then(Value::as_str) == Some("ACTIVE"));
        store
            .upsert_app_snapshot(
                row.company_id,
                connection_id,
                responsible,
                key,
                &app.toolkit,
                if connected {
                    "connected"
                } else {
                    "not_connected"
                },
                &serde_json::to_string(&app.accounts).unwrap_or_else(|_| "[]".to_string()),
                &now,
            )
            .await
            .map_err(|_| JobFailure::GatewayChanged)?;
    }
    let total = apps.len() as i64;
    let finished = store
        .finish_app_sync(
            lease.id,
            lease.lease_id,
            "ready",
            total,
            total,
            0,
            Some(&now),
            &now,
        )
        .await
        .map_err(|_| JobFailure::GatewayChanged)?;
    if !finished {
        return Err(JobFailure::GatewayChanged);
    }
    Ok(())
}

async fn run_sync_job(
    state: AppState,
    connection_id: Uuid,
    responsible: String,
    key: String,
    lease: ToolConnectionAppSyncRow,
) {
    match run_sync_job_inner(&state, connection_id, &responsible, &key, &lease).await {
        Ok(()) => {}
        Err(JobFailure::GatewayChanged) => {
            // Lease superseded or connection changed mid-flight:
            // TS stamps the error only while the lease is still
            // current (fail_sync checks), so a superseded lease
            // lands here as a silent no-op.
            fail_sync(&state, &lease, &responsible, JobFailure::GatewayChanged).await;
        }
        Err(failure) => fail_sync(&state, &lease, &responsible, failure).await,
    }
}

/// Acquire lease + spawn (or no-op when discovery unavailable /
/// lease denied), then return the current response (OD-9).
async fn start_sync(
    state: &AppState,
    row: &ToolConnectionRow,
    responsible: &str,
    force: bool,
) -> Result<Value, ApiError> {
    let (availability, _) = discovery_state(row, responsible);
    if availability != "available" {
        return build_response(state, row, responsible).await;
    }
    let key = credential_key(state, row, responsible).await;
    let lease_id = Uuid::now_v7();
    let acquired = state
        .store
        .acquire_app_sync_lease(
            row.company_id,
            row.id,
            responsible,
            &key,
            lease_id,
            &stamp_now(),
            force,
        )
        .await?;
    if let Some(lease) = acquired {
        let job_state = state.clone();
        let job_key = key.clone();
        let job_responsible = responsible.to_string();
        let connection_id = row.id;
        tokio::spawn(async move {
            run_sync_job(job_state, connection_id, job_responsible, job_key, lease).await;
        });
    }
    build_response(state, row, responsible).await
}

// ---------- body validation (OD-5) ----------

fn body_map(body: &Option<Json<Value>>) -> Result<Map<String, Value>, ApiError> {
    match body {
        None => Ok(Map::new()),
        Some(Json(Value::Null)) => Ok(Map::new()),
        Some(Json(Value::Object(map))) => Ok(map.clone()),
        Some(Json(_)) => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

fn strict_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    if map.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(ApiError::bad_request(VALIDATION_ERROR));
    }
    Ok(())
}

fn parse_sync_body(body: &Option<Json<Value>>) -> Result<bool, ApiError> {
    let map = body_map(body)?;
    strict_keys(&map, &["force"])?;
    match map.get("force") {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(force)) => Ok(*force),
        Some(_) => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

fn parse_refresh_body(body: &Option<Json<Value>>) -> Result<(), ApiError> {
    let map = body_map(body)?;
    strict_keys(&map, &["toolkits"])?;
    match map.get("toolkits") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(ApiError::bad_request(VALIDATION_ERROR));
            }
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ApiError::bad_request(VALIDATION_ERROR));
                };
                let len = text.chars().count();
                if !(1..=200).contains(&len) {
                    return Err(ApiError::bad_request(VALIDATION_ERROR));
                }
            }
            Ok(())
        }
        Some(_) => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

fn parse_discovery_body(body: &Option<Json<Value>>) -> Result<(String, String), ApiError> {
    let map = body_map(body)?;
    strict_keys(&map, &["apiKey", "userId"])?;
    let read = |key: &str, max: usize| -> Result<String, ApiError> {
        let Some(text) = map.get(key).and_then(Value::as_str) else {
            return Err(ApiError::bad_request(VALIDATION_ERROR));
        };
        let trimmed = text.trim();
        let len = trimmed.chars().count();
        if len == 0 || len > max {
            return Err(ApiError::bad_request(VALIDATION_ERROR));
        }
        Ok(trimmed.to_string())
    };
    Ok((read("apiKey", 8192)?, read("userId", 500)?))
}

// ---------- handlers ----------

async fn list_apps(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> HandlerResult {
    let ctx = gate(&state, &actor, &connection_id).await?;
    require_arcade(&ctx.row)?;
    let body = build_response(&state, &ctx.row, &ctx.responsible).await?;
    let mut response = json_response(StatusCode::OK, body);
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

async fn sync_apps(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let ctx = gate(&state, &actor, &connection_id).await?;
    require_arcade(&ctx.row)?;
    let force = parse_sync_body(&body)?;
    let response = start_sync(&state, &ctx.row, &ctx.responsible, force).await?;
    Ok(json_response(StatusCode::OK, response))
}

async fn refresh_apps(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let ctx = gate(&state, &actor, &connection_id).await?;
    require_arcade(&ctx.row)?;
    parse_refresh_body(&body)?;
    let response = start_sync(&state, &ctx.row, &ctx.responsible, true).await?;
    Ok(json_response(StatusCode::OK, response))
}

async fn put_discovery(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let ctx = gate(&state, &actor, &connection_id).await?;
    let (api_key, arcade_user_id) = parse_discovery_body(&body)?;
    if !is_arcade(&ctx.row) || ctx.row.status == "archived" {
        return Err(ApiError::not_found(ARCADE_NOT_FOUND));
    }
    let secret_id = crate::routes_tool_machine_signin::vault_write(
        &state,
        ctx.row.company_id,
        ctx.row.id,
        DISCOVERY_CONFIG_PATH,
        &api_key,
        &ctx.responsible,
    )
    .await?;
    // Merge config.aggregatorDiscovery[<responsible>] = {userId, secretId}.
    let mut config = config_of(&ctx.row);
    let config_obj = config
        .as_object_mut()
        .ok_or_else(|| ApiError::internal("connection config is not an object"))?;
    let discovery = config_obj
        .entry("aggregatorDiscovery".to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    if !discovery.is_object() {
        *discovery = Value::Object(Map::new());
    }
    discovery[ctx.responsible.as_str()] = json!({
        "userId": arcade_user_id,
        "secretId": secret_id.to_string(),
    });
    let patch = paperclip_db::ToolConnectionPatch {
        config: Some(config.to_string()),
        ..Default::default()
    };
    state
        .store
        .update_tool_connection(ctx.row.company_id, ctx.row.id, &patch)
        .await?;
    let (actor_type, actor_id) = match &actor {
        Actor::Agent { agent_id, .. } => ("agent".to_string(), agent_id.to_string()),
        Actor::Board { user_id, .. } => ("user".to_string(), user_id.to_string()),
        Actor::None => (
            "system".to_string(),
            "tool-connection-content-deletion".to_string(),
        ),
    };
    let _ = state
        .store
        .log_activity(
            ctx.row.company_id,
            &actor_type,
            &actor_id,
            "tool_connection.account_sync_configured",
            "tool_connection",
            &ctx.row.id.to_string(),
            None,
            actor.run_id(),
            &json!({ "provider": "arcade" }),
        )
        .await;
    let fresh = state
        .store
        .get_tool_connection_by_id(ctx.row.id)
        .await?
        .ok_or_else(|| ApiError::not_found(ARCADE_NOT_FOUND))?;
    let response = start_sync(&state, &fresh, &ctx.responsible, true).await?;
    Ok(json_response(StatusCode::OK, response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection};
    use std::sync::Mutex as StdMutex;

    struct FakeHttp {
        tools: StdMutex<Vec<Value>>,
        conns: StdMutex<Vec<Value>>,
        fail: StdMutex<bool>,
        calls: StdMutex<Vec<(String, String)>>,
    }

    impl FakeHttp {
        fn new(tools: Vec<Value>, conns: Vec<Value>) -> Self {
            Self {
                tools: StdMutex::new(tools),
                conns: StdMutex::new(conns),
                fail: StdMutex::new(false),
                calls: StdMutex::new(Vec::new()),
            }
        }
        fn total_calls(&self) -> usize {
            self.calls.lock().expect("calls").len()
        }
        fn bearers(&self) -> Vec<String> {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .map(|(_, bearer)| bearer.clone())
                .collect()
        }
    }

    impl ArcadeHttp for FakeHttp {
        fn get_json(self: Arc<Self>, url: String, bearer: String) -> TransportFuture {
            Box::pin(async move {
                let idx = {
                    let mut calls = self.calls.lock().expect("calls");
                    let needle = if url.contains("/v1/tools?") {
                        "/v1/tools?"
                    } else {
                        "/v1/admin/user_connections"
                    };
                    let idx = calls.iter().filter(|(u, _)| u.contains(needle)).count();
                    calls.push((url.clone(), bearer));
                    idx
                };
                if *self.fail.lock().expect("fail") {
                    return Err(JobFailure::UpstreamGeneric);
                }
                let page = {
                    let guard = if url.contains("/v1/tools?") {
                        self.tools.lock().expect("tools")
                    } else {
                        self.conns.lock().expect("conns")
                    };
                    guard
                        .get(idx)
                        .or_else(|| guard.last())
                        .cloned()
                        .unwrap_or(json!({ "items": [], "total_count": 0 }))
                };
                Ok(page)
            })
        }
    }

    fn tool_json(qualified: &str, toolkit: &str, provider: &str) -> Value {
        json!({
            "qualified_name": qualified,
            "toolkit": { "name": toolkit },
            "requirements": {
                "met": true,
                "authorization": { "provider_id": provider, "token_status": "completed" },
            },
        })
    }

    fn conn_json(id: &str, user: &str, provider: &str, status: &str) -> Value {
        json!({
            "id": id,
            "user_id": user,
            "provider_id": provider,
            "connection_status": status,
            "provider_user_info": { "email": format!("{id}@example.com"), "name": id },
            "access_token": "do-not-store-or-leak",
        })
    }

    fn notion_fake() -> FakeHttp {
        FakeHttp::new(
            vec![
                json!({ "items": [tool_json("Notion.ListPages", "notion", "notion-provider")], "total_count": 1 }),
            ],
            vec![
                json!({ "items": [conn_json("acc-1", "arcade-user", "notion-provider", "active")], "total_count": 1 }),
            ],
        )
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-arcade-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state(fake: Arc<FakeHttp>) -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        let mut state = AppState::new(store, local_config());
        state.arcade_http = fake;
        state
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn member(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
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

    fn board_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn seed_arcade_connection(state: &AppState, cid: Uuid, config: Value) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-arc-{}", Uuid::now_v7())),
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
        let config_s = config.to_string();
        state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: conn_id,
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {}", Uuid::now_v7()),
                    uid: format!("conn-arc-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_string(),
                    connection_purpose: "tool".to_string(),
                    ownership: "customer".to_string(),
                    transport: "mcp_remote".to_string(),
                    auth_kind: "api_key".to_string(),
                    credential_policy: "shared".to_string(),
                    status: "active".to_string(),
                    enabled: true,
                    agent_instructions: None,
                    config: config_s.clone(),
                    transport_config: config_s,
                    credential_refs: "[]".to_string(),
                    credential_secret_refs: "[]".to_string(),
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("connection");
        conn_id
    }

    fn arcade_config() -> Value {
        json!({
            "sourceTemplateKey": "arcade",
            "url": "https://api.arcade.dev/mcp",
        })
    }

    /// Seed a stored discovery pair exactly as PUT discovery
    /// would (vault write + config merge), without the handler.
    async fn configure_pair(
        state: &AppState,
        cid: Uuid,
        conn_id: Uuid,
        responsible: &str,
        api_key: &str,
        arcade_user: &str,
    ) {
        let secret_id = crate::routes_tool_machine_signin::vault_write(
            state,
            cid,
            conn_id,
            DISCOVERY_CONFIG_PATH,
            api_key,
            responsible,
        )
        .await
        .expect("vault write");
        let row = state
            .store
            .get_tool_connection_by_id(conn_id)
            .await
            .expect("load")
            .expect("row");
        let mut config = config_of(&row);
        config["aggregatorDiscovery"][responsible] = json!({
            "userId": arcade_user,
            "secretId": secret_id.to_string(),
        });
        state
            .store
            .update_tool_connection(
                cid,
                conn_id,
                &paperclip_db::ToolConnectionPatch {
                    config: Some(config.to_string()),
                    ..Default::default()
                },
            )
            .await
            .expect("patch config");
    }

    async fn respond(
        result: Result<Response, ApiError>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        match result {
            Ok(response) => {
                let (parts, body) = response.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX)
                    .await
                    .expect("body bytes");
                (
                    parts.status,
                    parts.headers,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }
            Err(err) => {
                let response = err.into_response();
                let status = response.status();
                let (parts, body) = response.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX)
                    .await
                    .expect("error body bytes");
                (
                    status,
                    parts.headers,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }
        }
    }

    async fn get_apps(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(list_apps(State(state.clone()), actor, Path(conn.to_string())).await).await
    }

    async fn poll_settled(state: &AppState, actor: Actor, conn: Uuid) -> Value {
        for _ in 0..200 {
            let (_, _, body) = get_apps(state, actor.clone(), conn).await;
            if body["sync"]["status"] != "syncing" {
                return body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("sync job did not settle");
    }

    // ---- S2 client tests ----

    #[tokio::test]
    async fn arcade_client_paginates_101_and_strips_token() {
        let page1: Vec<Value> = (0..100)
            .map(|i| tool_json(&format!("Tk{i}.Do"), &format!("tk{i}"), "prov"))
            .collect();
        let fake = Arc::new(FakeHttp::new(
            vec![
                json!({ "items": page1 }),
                json!({ "items": [tool_json("Tk100.Do", "tk100", "prov")] }),
            ],
            vec![
                json!({ "items": [conn_json("acc-1", "u1", "prov", "active")], "total_count": 1 }),
            ],
        ));
        let apps = discover_arcade_apps(
            fake.clone(),
            "https://api.arcade.dev",
            Uuid::nil(),
            "u1",
            "key",
        )
        .await
        .expect("discover");
        assert_eq!(apps.len(), 101);
        let serialized = serde_json::to_string(&apps[0].accounts).expect("ser");
        assert!(!serialized.contains("do-not-store-or-leak"), "{serialized}");
        assert!(!serialized.contains("access_token"), "{serialized}");
    }

    #[tokio::test]
    async fn arcade_client_incomplete_pages_rejected() {
        let fake = Arc::new(FakeHttp::new(
            vec![json!({ "items": [tool_json("A.B", "a", "prov")], "total_count": 10 })],
            vec![json!({ "items": [], "total_count": 0 })],
        ));
        let err =
            discover_arcade_apps(fake, "https://api.arcade.dev", Uuid::nil(), "u1", "key").await;
        assert_eq!(err.unwrap_err(), JobFailure::IncompleteInventory);
    }

    #[tokio::test]
    async fn arcade_client_non_ok_is_generic_502() {
        let fake = Arc::new(notion_fake());
        *fake.fail.lock().expect("fail") = true;
        let err = discover_arcade_apps(
            fake,
            "https://api.arcade.dev",
            Uuid::nil(),
            "arcade-user",
            "key",
        )
        .await;
        assert_eq!(err.unwrap_err(), JobFailure::UpstreamGeneric);
        assert_eq!(
            JobFailure::UpstreamGeneric.internal_text(),
            "Arcade could not list your accounts. Check the project API key and Arcade user ID."
        );
    }

    #[tokio::test]
    async fn arcade_client_filters_foreign_user_and_tool() {
        let fake = Arc::new(FakeHttp::new(
            vec![json!({
                "items": [
                    tool_json("Notion.ListPages", "notion", "notion-provider"),
                    json!({ "qualified_name": "NoProv.Do", "toolkit": { "name": "noprov" } }),
                ],
                "total_count": 2,
            })],
            vec![json!({
                "items": [
                    conn_json("acc-foreign", "someone-else", "notion-provider", "active"),
                    conn_json("acc-mine", "arcade-user", "other-provider", "active"),
                ],
                "total_count": 2,
            })],
        ));
        let apps = discover_arcade_apps(
            fake,
            "https://api.arcade.dev",
            Uuid::nil(),
            "arcade-user",
            "key",
        )
        .await
        .expect("discover");
        assert_eq!(apps.len(), 1, "providerless tool skipped");
        assert!(apps[0].accounts.is_empty(), "foreign accounts filtered");
    }

    #[tokio::test]
    async fn arcade_client_status_derivation() {
        assert_eq!(account_status("active", true, "completed"), "ACTIVE");
        assert_eq!(account_status("connected", true, "completed"), "ACTIVE");
        assert_eq!(account_status("active", false, "completed"), "UNVERIFIED");
        assert_eq!(account_status("pending", true, "completed"), "INITIATED");
        assert_eq!(account_status("failed", true, "completed"), "EXPIRED");
        assert_eq!(account_status("weird", true, "completed"), "UNVERIFIED");
    }
    // ---- S3 GET apps ----

    #[tokio::test]
    async fn arcade_apps_get_requires_manager() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GA").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let plain_member = member(&state, cid, "member", "GMember").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;

        let (status, _, body) = get_apps(&state, board_actor(plain_member, cid), conn).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only a connection manager can configure apps and grant agent access"
        );

        let (status, _, body) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["provider"], "arcade");
        assert_eq!(body["discovery"]["availability"], "setup_required");
        assert_eq!(body["sync"]["status"], "idle");
        assert_eq!(body["apps"], json!([]));
    }

    #[tokio::test]
    async fn arcade_apps_get_cross_company_404_masked() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid_a = seed_company(&state, "GB").await;
        let cid_b = seed_company(&state, "GC").await;
        let owner_a = member(&state, cid_a, "owner", "GOwnerA").await;
        let conn_b = seed_arcade_connection(&state, cid_b, arcade_config()).await;

        let (status, _, body) = get_apps(&state, board_actor(owner_a, cid_a), conn_b).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection management resource not found");

        let (status, _, body) = get_apps(&state, board_actor(owner_a, cid_a), Uuid::new_v4()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection management resource not found");
    }

    #[tokio::test]
    async fn arcade_apps_get_other_user_empty() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GD").await;
        let owner1 = member(&state, cid, "owner", "GOwner1").await;
        let owner2 = member(&state, cid, "owner", "GOwner2").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner1.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor1 = board_actor(owner1, cid);
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor1.clone(),
                Path(conn.to_string()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor1, conn).await;
        assert_eq!(body["apps"].as_array().expect("apps").len(), 1);

        let (status, _, body2) = get_apps(&state, board_actor(owner2, cid), conn).await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(body2["apps"], json!([]), "other user's apps scoped out");
    }

    #[tokio::test]
    async fn arcade_apps_get_cache_control_private() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GE").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let (status, headers, _) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
    }

    #[tokio::test]
    async fn arcade_apps_get_non_arcade_404() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GF").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_arcade_connection(
            &state,
            cid,
            json!({ "sourceTemplateKey": "composio", "url": "https://example.com/mcp" }),
        )
        .await;
        let (status, _, body) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Aggregator gateway not found");
    }

    // ---- S4 sync ----

    #[tokio::test]
    async fn arcade_sync_success_prunes_absent_toolkits_and_upserts() {
        let fake = Arc::new(FakeHttp::new(
            vec![json!({
                "items": [
                    tool_json("Notion.ListPages", "notion", "notion-provider"),
                    tool_json("Slack.List", "slack", "slack-provider"),
                ],
                "total_count": 2,
            })],
            vec![json!({
                "items": [
                    conn_json("acc-n", "arcade-user", "notion-provider", "active"),
                    conn_json("acc-s", "arcade-user", "slack-provider", "active"),
                ],
                "total_count": 2,
            })],
        ));
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SA").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor = board_actor(owner, cid);

        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(body["sync"]["status"], "ready", "{body}");
        assert_eq!(body["sync"]["checked"], 2);
        assert_eq!(body["apps"].as_array().expect("apps").len(), 2);
        assert!(
            fake.bearers().iter().all(|b| b == "key-1"),
            "discovery key only on Arcade REST: {:?}",
            fake.bearers()
        );

        // Second sync discovers only notion: slack pruned to an
        // empty not_connected row (retained, never deleted).
        {
            let mut tools = fake.tools.lock().expect("tools lock");
            tools[0] = json!({
                "items": [tool_json("Notion.ListPages", "notion", "notion-provider")],
                "total_count": 1,
            });
        }
        let (status, _, _) = respond(
            refresh_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "ready", "{body}");
        let apps = body["apps"].as_array().expect("apps");
        assert_eq!(apps.len(), 2, "slack row retained as empty");
        let slack = apps
            .iter()
            .find(|a| a["toolkit"] == "slack")
            .expect("slack");
        assert_eq!(slack["status"], "not_connected");
        assert_eq!(slack["accounts"], json!([]));
    }

    #[tokio::test]
    async fn arcade_sync_failure_retains_stale_stamps_error_at_no_token_leak() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SB").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let ok_body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(ok_body["sync"]["status"], "ready");

        *fake.fail.lock().expect("fail") = true;
        let (status, _, _) = respond(
            refresh_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "error", "{body}");
        assert_eq!(
            body["sync"]["error"],
            "Couldn\u{2019}t finish checking Arcade apps. Refresh to try again."
        );
        let apps = body["apps"].as_array().expect("apps");
        assert_eq!(apps.len(), 1);
        assert!(apps[0]["errorAt"].as_str().is_some(), "error stamped");
        assert_eq!(apps[0]["freshness"], "stale");
        assert_eq!(
            apps[0]["accounts"].as_array().expect("accounts").len(),
            1,
            "stale accounts retained"
        );
        let serialized = body.to_string();
        assert!(!serialized.contains("do-not-store-or-leak"), "{serialized}");
        assert!(
            !serialized.contains("key-1"),
            "no discovery key on the wire"
        );
    }

    #[tokio::test]
    async fn arcade_sync_wrong_host_async_error() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SC").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_arcade_connection(
            &state,
            cid,
            json!({ "sourceTemplateKey": "arcade", "url": "https://example.com/mcp" }),
        )
        .await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "error", "{body}");
        assert_eq!(fake.total_calls(), 0, "host gate fires before any call");
    }

    #[tokio::test]
    async fn arcade_sync_repeated_nonforce_dedupes() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SD").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(body["sync"]["status"], "ready");
        let calls_after_ready = fake.total_calls();
        assert!(calls_after_ready > 0);

        let (status, _, body) =
            respond(sync_apps(State(state.clone()), actor, Path(conn.to_string()), None).await)
                .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sync"]["status"], "ready");
        assert_eq!(
            fake.total_calls(),
            calls_after_ready,
            "non-force within TTL no-ops"
        );
    }

    #[tokio::test]
    async fn arcade_sync_discovery_unavailable_no_job() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SE").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let actor = board_actor(owner, cid);
        let (status, _, body) = respond(
            sync_apps(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["discovery"]["availability"], "setup_required");
        assert_eq!(
            fake.total_calls(),
            0,
            "forced sync still no-ops without discovery"
        );
    }

    // ---- S5 refresh ----

    #[tokio::test]
    async fn arcade_refresh_forces_ready_sync_and_ignores_toolkits() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "FA").await;
        let owner = member(&state, cid, "owner", "FOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        configure_pair(
            &state,
            cid,
            conn,
            &owner.to_string(),
            "key-1",
            "arcade-user",
        )
        .await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "force": true }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(body["sync"]["status"], "ready");
        let calls = fake.total_calls();

        let (status, _, _) = respond(
            refresh_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "toolkits": ["notion"] }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "ready");
        assert!(
            fake.total_calls() > calls,
            "refresh forced a new enumeration"
        );
    }

    #[tokio::test]
    async fn arcade_refresh_validation_bounds() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "FB").await;
        let owner = member(&state, cid, "owner", "FOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let actor = board_actor(owner, cid);

        let too_many = json!({ "toolkits": vec!["x"; 65] });
        let (status, _, body) = respond(
            refresh_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(too_many)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");

        let long_item = json!({ "toolkits": ["x".repeat(201)] });
        let (status, _, body) = respond(
            refresh_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(long_item)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

        let extra = json!({ "toolkits": [], "bogus": true });
        let (status, _, body) = respond(
            refresh_apps(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(extra)),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
    }

    // ---- S6 discovery PUT ----

    #[tokio::test]
    async fn arcade_discovery_put_vaults_key_never_plaintext() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "DA").await;
        let owner = member(&state, cid, "owner", "DOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let actor = board_actor(owner, cid);
        let (status, _, body) = respond(
            put_discovery(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(
                    json!({ "apiKey": "super-secret-key", "userId": "arcade-user" }),
                )),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        assert!(
            !row.config.contains("super-secret-key"),
            "plaintext never in config"
        );
        assert!(
            !row.credential_secret_refs.contains("super-secret-key"),
            "plaintext never in refs"
        );
        let config: Value = serde_json::from_str(&row.config).expect("config json");
        let pair = &config["aggregatorDiscovery"][owner.to_string()];
        assert_eq!(pair["userId"], "arcade-user");
        assert!(pair["secretId"].as_str().is_some_and(|s| !s.is_empty()));

        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'tool_connection.account_sync_configured'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("activity count");
        assert_eq!(activity, 1);

        // Forced sync after PUT settles ready with notion.
        let body = poll_settled(&state, board_actor(owner, cid), conn).await;
        assert_eq!(body["sync"]["status"], "ready", "{body}");
        assert_eq!(body["apps"][0]["toolkit"], "notion");
    }

    #[tokio::test]
    async fn arcade_discovery_put_refused_non_manager_and_agent_without_responsible() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "DB").await;
        let _owner = member(&state, cid, "owner", "DOwner").await;
        let plain = member(&state, cid, "member", "DMember").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;

        let (status, _, body) = respond(
            put_discovery(
                State(state.clone()),
                board_actor(plain, cid),
                Path(conn.to_string()),
                Some(Json(json!({ "apiKey": "k", "userId": "arcade-user" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only a connection manager can configure apps and grant agent access"
        );

        let agent_actor = Actor::Agent {
            agent_id: Uuid::now_v7(),
            company_id: cid,
            responsible_user_id: UNKNOWN_RESPONSIBLE_USER.to_string(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let (status, _, body) = respond(
            put_discovery(
                State(state.clone()),
                agent_actor,
                Path(conn.to_string()),
                Some(Json(json!({ "apiKey": "k", "userId": "arcade-user" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Connection management requires a responsible user"
        );

        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        assert!(
            config_of(&row).get("aggregatorDiscovery").is_none(),
            "refused PUTs wrote nothing"
        );
    }

    #[tokio::test]
    async fn arcade_discovery_validation_empty_oversize_extra_key() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "DC").await;
        let owner = member(&state, cid, "owner", "DOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let actor = board_actor(owner, cid);
        for bad in [
            json!({ "apiKey": "   ", "userId": "arcade-user" }),
            json!({ "apiKey": "x".repeat(8193), "userId": "arcade-user" }),
            json!({ "apiKey": "k", "userId": "y".repeat(501) }),
            json!({ "apiKey": "k", "userId": "arcade-user", "extra": 1 }),
            json!({ "apiKey": "k" }),
        ] {
            let (status, _, body) = respond(
                put_discovery(
                    State(state.clone()),
                    actor.clone(),
                    Path(conn.to_string()),
                    Some(Json(bad)),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], "Validation error");
        }
    }

    #[tokio::test]
    async fn arcade_discovery_put_non_arcade_404() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "DD").await;
        let owner = member(&state, cid, "owner", "DOwner").await;
        let conn = seed_arcade_connection(
            &state,
            cid,
            json!({ "sourceTemplateKey": "composio", "url": "https://example.com/mcp" }),
        )
        .await;
        let (status, _, body) = respond(
            put_discovery(
                State(state.clone()),
                board_actor(owner, cid),
                Path(conn.to_string()),
                Some(Json(json!({ "apiKey": "k", "userId": "arcade-user" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Arcade gateway not found");
    }

    #[tokio::test]
    async fn arcade_discovery_rotation_hides_then_resyncs() {
        let fake = Arc::new(notion_fake());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "DE").await;
        let owner = member(&state, cid, "owner", "DOwner").await;
        let conn = seed_arcade_connection(&state, cid, arcade_config()).await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = respond(
            put_discovery(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "apiKey": "key-v1", "userId": "arcade-user" }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(body["apps"].as_array().expect("apps").len(), 1);

        // External rotation (vault write outside PUT): the
        // credential key changes, filtered reads go empty, the
        // snapshot row is retained underneath.
        crate::routes_tool_machine_signin::vault_write(
            &state,
            cid,
            conn,
            DISCOVERY_CONFIG_PATH,
            "key-v2-rotated",
            &owner.to_string(),
        )
        .await
        .expect("rotate");
        let (_, _, body) = get_apps(&state, actor.clone(), conn).await;
        assert_eq!(body["apps"], json!([]), "rotation hides apps: {body}");
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_connection_app_snapshots WHERE connection_id = ?",
        )
        .bind(conn.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("retained count");
        assert_eq!(retained, 1, "snapshot row retained across rotation");

        // Resync under the new key brings the app back.
        let (status, _, _) = respond(
            sync_apps(
                State(state.clone()),
                actor.clone(),
                Path(conn.to_string()),
                None,
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["apps"].as_array().expect("apps").len(), 1, "{body}");
        assert_eq!(body["apps"][0]["toolkit"], "notion");
    }
}
