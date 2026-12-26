//! Composio apps sync and account setup routes (W3-16):
//! `GET /api/tool-connections/{connectionId}/composio/apps`,
//! `POST .../composio/apps/sync`,
//! `POST .../composio/apps/refresh`,
//! `POST .../composio/apps/{toolkit}/accounts`, and
//! `POST .../composio/apps/{toolkit}/setup` over the 0095
//! snapshot/sync substrate (no migration). Plan:
//! `docs/plans/parity/w3-16-composio-apps-sync-setup.md`.
//!
//! The generic `/aggregator/*` composio branches are deferred
//! to W3-16b; this module serves only the legacy composio
//! surface. Live MCP call-through goes through the injectable
//! [`ComposioMcpHttp`] slot on `AppState`; tests inject a fake,
//! so no test touches the network. Telemetry emissions
//! (`app_linked` / app-requested) have no client in this crate
//! and are not emitted (D6); DB audit + activity writes are.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};
use uuid::Uuid;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{
    ConnectionGrantRow, NewToolAccessAuditEvent, ToolConnectionAppSyncRow, ToolConnectionRow,
};

use crate::AppState;
use crate::auth::{Actor, BoardSource, UNKNOWN_RESPONSIBLE_USER};
use crate::error::ApiError;
use crate::routes_access::manages_connections;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/tool-connections/{connectionId}/composio/apps",
            get(list_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/composio/apps/sync",
            post(sync_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/composio/apps/refresh",
            post(refresh_apps),
        )
        .route(
            "/api/tool-connections/{connectionId}/composio/apps/{toolkit}/accounts",
            post(manage_account),
        )
        .route(
            "/api/tool-connections/{connectionId}/composio/apps/{toolkit}/setup",
            post(setup_app),
        )
}

/// One MCP HTTP POST outcome from [`ComposioMcpHttp`]. `body` is
/// the parsed JSON-RPC envelope (last SSE data payload when the
/// upstream streams), or Null when unparseable. Transport-level
/// failure (DNS/connect) is `Err(())`; HTTP status is otherwise
/// carried verbatim for the caller's retry/error mapping.
#[derive(Debug, Clone)]
pub struct McpTransportOutcome {
    pub status: u16,
    pub session_id: Option<String>,
    pub body: Value,
}

type McpFuture = Pin<Box<dyn Future<Output = Result<McpTransportOutcome, ()>> + Send>>;

/// Injectable Composio MCP transport (house injection-slot
/// pattern, cf. arcade `ArcadeHttp`). Production uses
/// [`SsrfComposioMcpHttp`]; tests assign a fake.
pub trait ComposioMcpHttp: Send + Sync {
    fn post_jsonrpc(
        self: Arc<Self>,
        url: String,
        headers: Vec<(String, String)>,
        body: Value,
    ) -> McpFuture;
}

fn parse_mcp_body(raw: &[u8]) -> Value {
    if let Ok(value) = serde_json::from_slice::<Value>(raw) {
        return value;
    }
    let text = String::from_utf8_lossy(raw);
    let mut last: Option<Value> = None;
    for line in text.lines() {
        if let Some(data) = line.strip_prefix("data:") {
            let data = data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            if let Ok(value) = serde_json::from_str::<Value>(data) {
                last = Some(value);
            }
        }
    }
    last.unwrap_or(Value::Null)
}

/// Production transport: ssrf-guarded POST (W3-12 shape).
pub struct SsrfComposioMcpHttp {
    allow_private: bool,
}

impl SsrfComposioMcpHttp {
    pub fn new(allow_private: bool) -> Self {
        Self { allow_private }
    }
}

impl ComposioMcpHttp for SsrfComposioMcpHttp {
    fn post_jsonrpc(
        self: Arc<Self>,
        url: String,
        headers: Vec<(String, String)>,
        body: Value,
    ) -> McpFuture {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let guarded = crate::ssrf::guard_remote_endpoint(&url, allow_private)
                .await
                .map_err(|_| ())?;
            let client = crate::ssrf::pinned_client(&guarded).map_err(|_| ())?;
            let mut wire_headers: Vec<(reqwest::header::HeaderName, reqwest::header::HeaderValue)> =
                Vec::new();
            let mut push = |name: &'static str, value: &str| {
                if let (Ok(name), Ok(value)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    reqwest::header::HeaderValue::from_str(value),
                ) {
                    wire_headers.push((name, value));
                }
            };
            push("content-type", "application/json");
            push("accept", "application/json, text/event-stream");
            push("mcp-method", "tools/call");
            push("mcp-name", "COMPOSIO_MANAGE_CONNECTIONS");
            for (name, value) in &headers {
                if let (Ok(name), Ok(value)) = (
                    reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                    reqwest::header::HeaderValue::from_str(value),
                ) {
                    wire_headers.push((name, value));
                }
            }
            let payload = body.to_string();
            let (status, response_headers, raw) = crate::ssrf::guarded_request(
                &client,
                reqwest::Method::POST,
                &guarded.url.clone(),
                &wire_headers,
                Some(payload),
                4 * 1024 * 1024,
            )
            .await
            .map_err(|_| ())?;
            let session_id = response_headers
                .get("mcp-session-id")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok(McpTransportOutcome {
                status,
                session_id,
                body: parse_mcp_body(&raw),
            })
        })
    }
}

// ---------- upstream error mapping (OD-8/OD-9) ----------

/// Parser failures (TS unprocessable 422 texts). Internal only;
/// mapped to ApiError at the handler/job boundary. Upstream
/// bodies are never carried here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParserError {
    CouldNotConfigure,
    IncompleteList,
    CouldNotCheck,
}

impl ParserError {
    pub fn message(self) -> &'static str {
        match self {
            ParserError::CouldNotConfigure => {
                "Composio could not configure this app. Check the app in Composio and try again."
            }
            ParserError::IncompleteList => {
                "Composio did not return a complete account list. Refresh the accounts before trying again."
            }
            ParserError::CouldNotCheck => {
                "Composio could not check this app. Refresh its accounts before trying again."
            }
        }
    }
}

/// MCP manage() transport failures. `list` selects the 502 text
/// (OD-8); the upstream status/body never reaches the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManageError {
    Http { list: bool },
    Parser(ParserError),
}

impl ManageError {
    pub fn status(self) -> u16 {
        match self {
            ManageError::Http { .. } => 502,
            ManageError::Parser(_) => 422,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            ManageError::Http { list: true } => {
                "Composio could not check this app. Reconnect the gateway if its sign-in expired."
            }
            ManageError::Http { list: false } => {
                "Composio has not confirmed this change. Refresh the accounts before trying again."
            }
            ManageError::Parser(err) => err.message(),
        }
    }
}

fn is_truthy_error(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// TS payloadsFrom (composio-app-setup.ts:10-25): result /
/// structuredContent / parsed content text blocks; protocol or
/// provider error surfaces -> CouldNotConfigure.
fn payloads_from(response: &Value) -> Result<Vec<Value>, ParserError> {
    let root = response.as_object();
    let result: Value = root
        .and_then(|map| map.get("result"))
        .and_then(|r| r.as_object())
        .map(|_| response["result"].clone())
        .unwrap_or_else(|| response.clone());
    let mut payloads: Vec<Value> = vec![result.clone()];
    if let Some(map) = result.as_object() {
        if let Some(structured) = map.get("structuredContent") {
            payloads.push(structured.clone());
        }
        if let Some(content) = map.get("content").and_then(Value::as_array) {
            for item in content {
                let Some(block) = item.as_object() else {
                    continue;
                };
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(parsed) = serde_json::from_str::<Value>(text) {
                    payloads.push(parsed);
                }
            }
        }
        let bad = |p: &Value| {
            p.as_object().is_some_and(|obj| {
                obj.get("successful") == Some(&Value::Bool(false))
                    || obj.get("success") == Some(&Value::Bool(false))
                    || obj.get("error").is_some_and(is_truthy_error)
            })
        };
        let root_error = root.is_some_and(|map| map.get("error").is_some_and(is_truthy_error));
        let is_error = map.get("isError") == Some(&Value::Bool(true));
        if root_error || is_error || payloads.iter().any(bad) {
            return Err(ParserError::CouldNotConfigure);
        }
    }
    Ok(payloads)
}

/// TS checkOAuthEndpointUrl (default options): https only, host
/// present, no embedded credentials, no fragment. Returns the
/// normalized URL string on success.
fn check_oauth_endpoint_url(value: &Value) -> Option<String> {
    let raw = value.as_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = reqwest::Url::parse(raw).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if parsed.host_str().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.fragment().is_some() {
        return None;
    }
    Some(parsed.to_string())
}

fn is_composio_link(value: &Value) -> Option<String> {
    let url = check_oauth_endpoint_url(value)?;
    let parsed = reqwest::Url::parse(&url).ok()?;
    if parsed.host_str() == Some("connect.composio.dev")
        && parsed.port().is_none()
        && parsed.path().starts_with("/link/")
    {
        Some(url)
    } else {
        None
    }
}

/// First trusted redirect_url in the response (TS
/// extractRemoteMcpPending composio leg): payloads walked
/// depth<=10, visited<=500, first 100 content blocks, text
/// blocks capped at 512k chars.
fn trusted_composio_link(response: &Value) -> Option<String> {
    let root = response.as_object()?;
    let result: Value = root
        .get("result")
        .filter(|r| r.is_object())
        .cloned()
        .unwrap_or_else(|| response.clone());
    let mut payloads: Vec<Value> = vec![result.clone()];
    if let Some(map) = result.as_object() {
        if let Some(structured) = map.get("structuredContent").filter(|v| v.is_object()) {
            payloads.push(structured.clone());
        }
        if let Some(content) = map.get("content").and_then(Value::as_array) {
            for item in content.iter().take(100) {
                let Some(block) = item.as_object() else {
                    continue;
                };
                if block.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    continue;
                };
                if text.chars().count() > 512_000 {
                    continue;
                }
                if let Ok(parsed) = serde_json::from_str::<Value>(text)
                    && parsed.is_object()
                {
                    payloads.push(parsed);
                }
            }
        }
    }
    fn visit(value: &Value, depth: usize, visited: &mut usize, found: &mut Option<String>) {
        if found.is_some() || *visited > 500 || depth > 10 {
            return;
        }
        *visited += 1;
        if let Some(map) = value.as_object() {
            if let Some(url) = map.get("redirect_url").and_then(is_composio_link) {
                *found = Some(url);
                return;
            }
            for child in map.values().take(100) {
                visit(child, depth + 1, visited, found);
                if found.is_some() {
                    return;
                }
            }
        } else if let Some(items) = value.as_array() {
            for child in items.iter().take(100) {
                visit(child, depth + 1, visited, found);
                if found.is_some() {
                    return;
                }
            }
        }
    }
    for payload in &payloads {
        let mut visited = 0usize;
        let mut found = None;
        visit(payload, 0, &mut visited, &mut found);
        if found.is_some() {
            return found;
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq)]
pub struct ComposioAccount {
    pub id: String,
    pub alias: Option<String>,
    pub status: String,
    pub is_default: bool,
}

impl ComposioAccount {
    pub fn to_json(&self) -> Value {
        serde_json::json!({
            "id": self.id,
            "alias": self.alias,
            "status": self.status,
            "isDefault": self.is_default,
        })
    }
}

struct WalkState {
    visited: usize,
    incomplete: bool,
    observed: bool,
    accounts: std::collections::HashMap<String, ComposioAccount>,
    order: Vec<String>,
}

fn named_toolkit(entry: &serde_json::Map<String, Value>, include_name: bool) -> Option<Value> {
    ["toolkit", "toolkit_name", "toolkit_slug"]
        .iter()
        .filter_map(|key| entry.get(*key))
        .next()
        .or_else(|| {
            if include_name {
                entry.get("name")
            } else {
                None
            }
        })
        .cloned()
}

fn is_selected(
    entry: &serde_json::Map<String, Value>,
    matched: bool,
    toolkit: &str,
    include_name: bool,
) -> bool {
    if matched {
        return true;
    }
    if let Some(named) = named_toolkit(entry, include_name) {
        if named.as_str() == Some(toolkit) {
            return true;
        }
        if named
            .as_object()
            .and_then(|obj| obj.get("slug"))
            .and_then(Value::as_str)
            == Some(toolkit)
        {
            return true;
        }
    }
    false
}

fn entry_has_error(entry: &serde_json::Map<String, Value>) -> bool {
    entry.get("error").is_some_and(is_truthy_error)
        || entry.get("success") == Some(&Value::Bool(false))
        || entry.get("successful") == Some(&Value::Bool(false))
}

/// TS composioAppAccounts: recursive, depth<=12, visited<=20000.
/// Ok(None) = incomplete/unobserved (caller maps to 422).
fn composio_app_accounts(
    response: &Value,
    toolkit: &str,
) -> Result<Option<Vec<ComposioAccount>>, ParserError> {
    let payloads = payloads_from(response)?;
    let mut state = WalkState {
        visited: 0,
        incomplete: false,
        observed: false,
        accounts: std::collections::HashMap::new(),
        order: Vec::new(),
    };
    fn visit(
        value: &Value,
        matched: bool,
        depth: usize,
        toolkit: &str,
        state: &mut WalkState,
    ) -> Result<(), ParserError> {
        state.visited += 1;
        if state.visited > 20_000 || depth > 12 {
            state.incomplete = true;
            return Ok(());
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, matched, depth + 1, toolkit, state)?;
                }
                Ok(())
            }
            Value::Object(entry) => {
                let selected = is_selected(entry, matched, toolkit, false);
                if selected && entry_has_error(entry) {
                    return Err(ParserError::CouldNotCheck);
                }
                if selected
                    && let Some(raw_accounts) = entry.get("accounts").and_then(Value::as_array)
                {
                    state.observed = true;
                    for item in raw_accounts {
                        let Some(account) = item.as_object() else {
                            state.incomplete = true;
                            continue;
                        };
                        let id = ["id", "account_id", "connected_account_id"]
                            .iter()
                            .filter_map(|key| account.get(*key))
                            .next();
                        let Some(id) = id.and_then(Value::as_str) else {
                            state.incomplete = true;
                            continue;
                        };
                        if id.is_empty() || id.chars().count() > 200 {
                            state.incomplete = true;
                            continue;
                        }
                        let alias = account
                            .get("alias")
                            .and_then(Value::as_str)
                            .map(|a| a.chars().take(100).collect::<String>());
                        let status = account
                            .get("status")
                            .and_then(Value::as_str)
                            .map(|s| s.to_uppercase().chars().take(40).collect::<String>())
                            .unwrap_or_else(|| "UNKNOWN".to_string());
                        let is_default = account.get("is_default") == Some(&Value::Bool(true))
                            || account.get("isDefault") == Some(&Value::Bool(true));
                        if !state.accounts.contains_key(id) {
                            state.order.push(id.to_string());
                        }
                        state.accounts.insert(
                            id.to_string(),
                            ComposioAccount {
                                id: id.to_string(),
                                alias,
                                status,
                                is_default,
                            },
                        );
                    }
                }
                for (key, child) in entry {
                    visit(child, selected || key == toolkit, depth + 1, toolkit, state)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
    for payload in &payloads {
        visit(payload, false, 0, toolkit, &mut state)?;
    }
    if !state.observed || state.incomplete {
        return Ok(None);
    }
    Ok(Some(
        state
            .order
            .iter()
            .filter_map(|id| state.accounts.get(id).cloned())
            .collect(),
    ))
}

#[derive(Debug, Clone, PartialEq)]
pub enum SetupResult {
    Connected,
    AuthorizationRequired(String),
    NotConnected,
}

/// TS composioAppSetupResult (selection includes entry.name).
fn composio_app_setup_result(response: &Value, toolkit: &str) -> Result<SetupResult, ParserError> {
    let payloads = payloads_from(response)?;
    let mut visited = 0usize;
    let mut connected = false;
    fn visit(
        value: &Value,
        matched: bool,
        depth: usize,
        toolkit: &str,
        visited: &mut usize,
        connected: &mut bool,
    ) {
        *visited += 1;
        if *visited > 20_000 || depth > 12 {
            return;
        }
        match value {
            Value::Array(items) => {
                for item in items {
                    visit(item, matched, depth + 1, toolkit, visited, connected);
                }
            }
            Value::Object(entry) => {
                let selected = is_selected(entry, matched, toolkit, true);
                if selected {
                    let status_active = entry
                        .get("status")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.eq_ignore_ascii_case("ACTIVE"));
                    if status_active || entry.get("connected") == Some(&Value::Bool(true)) {
                        *connected = true;
                    }
                }
                for (key, child) in entry {
                    visit(
                        child,
                        selected || key == toolkit,
                        depth + 1,
                        toolkit,
                        visited,
                        connected,
                    );
                }
            }
            _ => {}
        }
    }
    for payload in &payloads {
        visit(payload, false, 0, toolkit, &mut visited, &mut connected);
    }
    if connected {
        return Ok(SetupResult::Connected);
    }
    match trusted_composio_link(response) {
        Some(url) => Ok(SetupResult::AuthorizationRequired(url)),
        None => Ok(SetupResult::NotConnected),
    }
}

/// TS composioAddAccountLink: payloadsFrom first (throws on
/// protocol/provider error), then first trusted link.
fn composio_add_account_link(response: &Value) -> Result<Option<String>, ParserError> {
    payloads_from(response)?;
    Ok(trusted_composio_link(response))
}

// ---------- MCP manage client (OD-7/OD-8) ----------

fn manage_call_body(id: &str, toolkits: Value) -> Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "tools/call",
        "params": {
            "name": "COMPOSIO_MANAGE_CONNECTIONS",
            "arguments": { "toolkits": toolkits },
        },
    })
}

/// One COMPOSIO_MANAGE_CONNECTIONS tools/call. List batches
/// retry once on HTTP 400/404 after a legacy session initialize
/// (OD-8); mutations never retry. Returns the raw JSON-RPC
/// envelope for the parsers.
async fn mcp_manage(
    transport: Arc<dyn ComposioMcpHttp>,
    endpoint: &str,
    headers: &[(String, String)],
    toolkits: Value,
    is_list_batch: bool,
) -> Result<Value, ManageError> {
    let id = format!("paperclip-app-setup-{}", Uuid::now_v7());
    let body = manage_call_body(&id, toolkits);
    let outcome = transport
        .clone()
        .post_jsonrpc(endpoint.to_string(), headers.to_vec(), body.clone())
        .await
        .map_err(|()| ManageError::Http {
            list: is_list_batch,
        })?;
    if (outcome.status == 400 || outcome.status == 404) && is_list_batch {
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": format!("{id}-initialize"),
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "paperclip", "version": "1" },
            },
        });
        if let Ok(init) = transport
            .clone()
            .post_jsonrpc(endpoint.to_string(), headers.to_vec(), init_body)
            .await
        {
            let mut retry_headers = headers.to_vec();
            if let Some(session_id) = init.session_id {
                retry_headers.push(("Mcp-Session-Id".to_string(), session_id));
            }
            let notified = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "notifications/initialized",
            });
            let _ = transport
                .clone()
                .post_jsonrpc(endpoint.to_string(), retry_headers.clone(), notified)
                .await;
            let retry = transport
                .post_jsonrpc(endpoint.to_string(), retry_headers, body)
                .await
                .map_err(|()| ManageError::Http { list: true })?;
            if !(200..300).contains(&retry.status) {
                return Err(ManageError::Http { list: true });
            }
            return Ok(retry.body);
        }
        return Err(ManageError::Http { list: true });
    }
    if !(200..300).contains(&outcome.status) {
        return Err(ManageError::Http {
            list: is_list_batch,
        });
    }
    Ok(outcome.body)
}

// ---------- credential resolution (OD-8/OD-10) ----------

fn row_config(row: &ToolConnectionRow) -> Value {
    serde_json::from_str(&row.config).unwrap_or(Value::Null)
}

pub(crate) fn endpoint_chain(row: &ToolConnectionRow) -> Option<String> {
    let config = row_config(row);
    for key in ["url", "endpoint", "remoteUrl"] {
        if let Some(value) = config.get(key).and_then(Value::as_str)
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

pub(crate) fn refs_array(raw: &str) -> Vec<Value> {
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

/// TS vaultGrantForConnection selection (credential-access.ts):
/// per_agent -> the actor agent's sole active agent grant (or the
/// sole active agent grant for non-agent actors); otherwise the
/// actor's personal user grant (must be active), else the default
/// active organization grant, else None. Errors are the TS 422
/// texts (setup/reconnect URLs dropped, D2-class).
async fn effective_grant(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
) -> Result<Option<ConnectionGrantRow>, ApiError> {
    let grants = state
        .store
        .list_tool_connection_grants(row.company_id, row.id)
        .await?;
    let take = |grants: &mut Vec<ConnectionGrantRow>, idx: usize| -> ConnectionGrantRow {
        grants.remove(idx)
    };
    if row.credential_policy == "per_agent" {
        let agent_id = match actor {
            Actor::Agent { agent_id, .. } => Some(agent_id.to_string()),
            _ => None,
        };
        let active_idx: Vec<usize> = grants
            .iter()
            .enumerate()
            .filter(|(_, g)| {
                g.kind == "agent"
                    && g.status == "active"
                    && agent_id
                        .as_deref()
                        .is_none_or(|aid| g.subject_agent_id.as_deref() == Some(aid))
            })
            .map(|(idx, _)| idx)
            .collect();
        if active_idx.len() != 1 {
            return Err(ApiError::validation(if active_idx.len() > 1 {
                "This connection has multiple agent accounts. Use a separate connection for each agent."
            } else {
                "This connection needs the agent's authorization"
            }));
        }
        let mut grants = grants;
        return Ok(Some(take(&mut grants, active_idx[0])));
    }
    if let Some(idx) = grants
        .iter()
        .position(|g| g.kind == "user" && g.subject_user_id.as_deref() == Some(responsible))
    {
        if grants[idx].status != "active" {
            return Err(ApiError::validation(
                "OAuth authorization must be reconnected",
            ));
        }
        let mut grants = grants;
        return Ok(Some(take(&mut grants, idx)));
    }
    if row.credential_policy == "per_user" {
        let active_idx: Vec<usize> = grants
            .iter()
            .enumerate()
            .filter(|(_, g)| g.kind == "user" && g.status == "active")
            .map(|(idx, _)| idx)
            .collect();
        if active_idx.len() == 1 {
            let mut grants = grants;
            return Ok(Some(take(&mut grants, active_idx[0])));
        }
        return Err(ApiError::validation(
            "This connection needs the current user's authorization",
        ));
    }
    if let Some(idx) = grants
        .iter()
        .position(|g| g.kind == "organization" && g.is_default && g.status == "active")
    {
        let mut grants = grants;
        return Ok(Some(take(&mut grants, idx)));
    }
    Ok(None)
}

fn effective_refs(row: &ToolConnectionRow, grant: Option<&ConnectionGrantRow>) -> Vec<Value> {
    match grant {
        Some(grant) => refs_array(&grant.credential_secret_refs),
        None => refs_array(&row.credential_secret_refs),
    }
}

async fn vault_read_by_id(
    state: &AppState,
    company_id: Uuid,
    secret_id: Uuid,
) -> Result<Option<String>, ApiError> {
    let Some(secret) = state.store.get_secret(secret_id).await? else {
        return Ok(None);
    };
    if secret.company_id != company_id || secret.deleted_at.is_some() {
        return Ok(None);
    }
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    let plain = provider
        .decrypt(&company_id.to_string(), &secret.ciphertext)
        .map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(Some(plain))
}

async fn resolve_ref_secret(state: &AppState, company_id: Uuid, entry: &Value) -> Option<String> {
    let secret_id = entry
        .get("secretId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())?;
    vault_read_by_id(state, company_id, secret_id)
        .await
        .ok()
        .flatten()
}

fn is_sensitive_url_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if matches!(lower.as_str(), "code" | "state" | "nonce" | "key" | "auth") {
        return true;
    }
    let normalized: String = lower.chars().filter(|c| *c != '-' && *c != '_').collect();
    [
        "apikey",
        "accesstoken",
        "authtoken",
        "token",
        "authorization",
        "bearer",
        "secret",
        "passwd",
        "password",
        "credential",
        "jwt",
        "privatekey",
        "cookie",
        "connectionstring",
    ]
    .iter()
    .any(|needle| normalized.contains(needle))
}

/// TS splitRemoteUrlCredential publicUrl (remote-url-credentials.ts):
/// strip userinfo and sensitive query parameters.
pub(crate) fn public_url_of(value: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(value.trim()).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| !is_sensitive_url_param(name))
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    url.set_query(None);
    {
        let mut pairs = url.query_pairs_mut();
        pairs.clear();
        for (name, value) in &kept {
            pairs.append_pair(name, value);
        }
    }
    if kept.is_empty() {
        url.set_query(None);
    }
    Some(url.to_string())
}

/// TS remoteUrlCredentialMatchesPublicUrl.
pub(crate) fn remote_url_matches(public: &str, secret_url: &str) -> bool {
    let Some(secret_public) = public_url_of(secret_url) else {
        return false;
    };
    let Some(public_normalized) = reqwest::Url::parse(public).ok().map(|u| u.to_string()) else {
        return false;
    };
    secret_public == public_normalized
}

/// TS resolvedRemoteEndpoint (simplified grant-ref matching, D11):
/// public chain URL, optionally substituted by the remote.url
/// secret when it matches the public URL modulo credentials.
async fn resolved_endpoint(
    state: &AppState,
    row: &ToolConnectionRow,
    grant: Option<&ConnectionGrantRow>,
) -> Result<String, ApiError> {
    let public = endpoint_chain(row)
        .ok_or_else(|| ApiError::validation("Connect your Composio gateway first"))?;
    let url_ref = refs_array(&row.credential_refs)
        .iter()
        .find(|entry| entry.get("placement").and_then(Value::as_str) == Some("url"))
        .cloned();
    let Some(url_ref) = url_ref else {
        return Ok(public);
    };
    let _ = url_ref;
    let refs = effective_refs(row, grant);
    let entry = refs
        .iter()
        .find(|entry| ref_config_path(entry).is_some_and(|p| p.eq_ignore_ascii_case("remote.url")))
        .cloned();
    let Some(entry) = entry else {
        return Err(ApiError::validation(
            "Your MCP URL credential could not be resolved. Reconnect this connection.",
        ));
    };
    let value = resolve_ref_secret(state, row.company_id, &entry)
        .await
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            ApiError::validation(
                "Your MCP URL credential could not be resolved. Reconnect this connection.",
            )
        })?;
    if !remote_url_matches(&public, &value) {
        return Err(ApiError::validation("mcp_remote_url_credential_mismatch"));
    }
    let parsed =
        reqwest::Url::parse(value.trim()).map_err(|_| ApiError::bad_request("Validation error"))?;
    Ok(parsed.to_string())
}

/// TS resolveCredentialHeaders (header-placement refs + oauth
/// bearer fallback). Projected tenant headers are empty for the
/// composio template and intentionally not synthesized.
async fn resolved_headers(
    state: &AppState,
    row: &ToolConnectionRow,
    grant: Option<&ConnectionGrantRow>,
) -> Result<Vec<(String, String)>, ApiError> {
    let refs = effective_refs(row, grant);
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut oauth_token: Option<String> = None;
    for entry in &refs {
        let Some(path) = ref_config_path(entry) else {
            continue;
        };
        let placement = entry.get("placement").and_then(Value::as_str);
        let is_header_path = path.to_ascii_lowercase().starts_with("headers.");
        if placement == Some("header") || (placement.is_none() && is_header_path) {
            let name = entry
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    path.strip_prefix("headers.")
                        .or_else(|| path.strip_prefix("Headers."))
                        .map(|suffix| suffix.to_string())
                });
            if let Some(name) = name
                && let Some(mut value) = resolve_ref_secret(state, row.company_id, entry).await
            {
                if let Some(prefix) = entry.get("prefix").and_then(Value::as_str) {
                    value = format!("{prefix}{value}");
                }
                headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
                headers.push((name, value));
            }
            continue;
        }
        if path.eq_ignore_ascii_case("oauth.access_token") {
            oauth_token = resolve_ref_secret(state, row.company_id, entry).await;
        }
    }
    if row.auth_kind == "oauth"
        && !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        && let Some(token) = oauth_token
        && !token.trim().is_empty()
    {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    Ok(headers)
}

/// OD-10 composio credential fingerprint: grant id + effective
/// refs + secret versions + discovery record + endpoint +
/// policy + oauth.connectedAt (opaque; equality is what matters).
async fn credential_key(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
) -> Result<String, ApiError> {
    let grant = effective_grant(state, row, actor, responsible).await?;
    let refs = effective_refs(row, grant.as_ref());
    let config = row_config(row);
    let discovery = config
        .get("aggregatorDiscovery")
        .and_then(|d| d.get(responsible))
        .cloned()
        .unwrap_or(Value::Null);
    let mut ids: Vec<String> = refs
        .iter()
        .filter_map(|entry| {
            entry
                .get("secretId")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect();
    if let Some(secret_id) = discovery.get("secretId").and_then(Value::as_str) {
        ids.push(secret_id.to_string());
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
    let mut input = json!({
        "grant": grant.as_ref().map_or(Value::Null, |g| json!(g.id)),
        "refs": refs,
        "versions": versions,
        "endpoint": endpoint_chain(row),
        "policy": row.credential_policy,
        "connectedAt": config.pointer("/oauth/connectedAt").cloned().unwrap_or(Value::Null),
    });
    if discovery.is_object() && discovery.as_object().is_some_and(|obj| !obj.is_empty()) {
        input["discovery"] = discovery;
    }
    Ok(sha256_hex(&input.to_string()))
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------- gate (OD-3) ----------

const GUARD_NOT_FOUND: &str = "Connection management resource not found";
const RESPONSIBLE_REQUIRED: &str = "Connection management requires a responsible user";
const MANAGER_ONLY: &str = "Only a connection manager can configure apps and grant agent access";
const VALIDATION_ERROR: &str = "Validation error";
const SYNC_INTERRUPTED_ERROR: &str = "App checks were interrupted. Refresh to try again.";
const SYNC_GENERIC_ERROR: &str =
    "Couldn\u{2019}t finish checking Composio apps. Refresh to try again.";
const GATEWAY_FIRST: &str = "Connect your Composio gateway first";
const CATALOG_REFRESH_FIRST: &str =
    "Refresh your Composio gateway's actions before configuring this app";
const CATALOG_404: &str = "This Composio app is not in the catalog";
const FINISH_CONNECTING_409: &str = "Finish connecting this app in Composio, then check again";
const GATEWAY_INACTIVE_409: &str =
    "The gateway is no longer active. Restore it before connecting this app.";
const SIGN_IN_LINK_MISSING: &str = "Composio did not return a sign-in link for this app. Manage it in Composio to check its setup requirements.";
const ADD_NO_LINK_422: &str = "Composio did not return a sign-in link. Check the app in Composio.";
const ACCOUNT_GONE_404: &str = "This account is no longer available in the selected Composio app";
const UNCONFIRMED_409: &str =
    "Composio has not confirmed this change. Refresh the accounts before trying again.";
const CREDENTIAL_DRIFT_409: &str =
    "The Composio account changed while checking apps. Refresh to check the current account.";

type HandlerResult = Result<Response, ApiError>;

fn stamp_now() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::now_utc()
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn parse_stamp(text: &str) -> Option<time::OffsetDateTime> {
    // Canonical db stamps are RFC3339-shaped; the custom
    // subsecond format_description does not round-trip parses.
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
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

/// Pre-validation actor checks (OD-3 steps 1 and 3): returns the
/// responsible user id string.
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

/// Load + company bind + STRICT manager (OD-3 steps 4-5). Strict
/// means the `tools:manage_connections` grant itself, with no
/// owner/admin role shortcut and no creator bypass.
async fn load_and_authorize(
    state: &AppState,
    actor: &Actor,
    raw_connection_id: &str,
    responsible: &str,
) -> Result<ToolConnectionRow, ApiError> {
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
    if !is_unrestricted(actor) {
        let role = state
            .store
            .find_membership(row.company_id, "user", responsible)
            .await?
            .and_then(|value| {
                value
                    .get("membershipRole")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            });
        let role = role.as_deref();
        if !manages_connections(&state.store, row.company_id, responsible, role).await? {
            return Err(ApiError::forbidden(MANAGER_ONLY));
        }
    }
    Ok(row)
}

fn catalog_member(toolkit: &str) -> bool {
    crate::composio_catalog_data::COMPOSIO_CATALOG_MEMBERS
        .binary_search(&toolkit)
        .is_ok()
}

fn require_catalog(toolkit: &str) -> Result<(), ApiError> {
    if catalog_member(toolkit) {
        Ok(())
    } else {
        Err(ApiError::not_found(CATALOG_404))
    }
}

fn is_composio(row: &ToolConnectionRow) -> bool {
    row_config(row)
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        == Some("composio")
}

/// (actor_type, actor_id) for audit/activity writes (TS audit
/// actor: board user id / agent id).
fn audit_actor(actor: &Actor, responsible: &str) -> (String, String) {
    match actor {
        Actor::Board { user_id, .. } => {
            if user_id.is_nil() {
                ("user".to_string(), responsible.to_string())
            } else {
                ("user".to_string(), user_id.to_string())
            }
        }
        Actor::Agent { agent_id, .. } => ("agent".to_string(), agent_id.to_string()),
        Actor::None => ("user".to_string(), responsible.to_string()),
    }
}

// ---------- gateway open (OD-4) ----------

struct Gateway {
    endpoint: String,
    headers: Vec<(String, String)>,
    key: String,
}

async fn open_gateway(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
) -> Result<Gateway, ApiError> {
    if !is_composio(row) || row.transport != "mcp_remote" || row.status != "active" || !row.enabled
    {
        return Err(ApiError::validation(GATEWAY_FIRST));
    }
    let catalog = state
        .store
        .list_company_catalog_entries(row.company_id)
        .await?;
    let has_manage = catalog.iter().any(|entry| {
        entry.connection_id == row.id
            && entry.tool_name == "COMPOSIO_MANAGE_CONNECTIONS"
            && entry.status == "active"
    });
    if !has_manage {
        return Err(ApiError::validation(CATALOG_REFRESH_FIRST));
    }
    let grant = effective_grant(state, row, actor, responsible).await?;
    let (tenant, person) = grant.as_ref().map_or(("{}", None), |grant| {
        (&*grant.provider_tenant, grant.subject_user_id.as_deref())
    });
    crate::services::tool_servers::check_way(state, row, tenant, person)
        .await
        .map_err(ApiError::from)?;
    let endpoint = resolved_endpoint(state, row, grant.as_ref()).await?;
    let headers = resolved_headers(state, row, grant.as_ref()).await?;
    let key = credential_key(state, row, actor, responsible).await?;
    Ok(Gateway {
        endpoint,
        headers,
        key,
    })
}

// ---------- manage execution (OD-7/OD-8/OD-9) ----------

#[derive(Debug, Clone)]
struct ManageToolkit {
    name: String,
    action: String,
    account_id: Option<String>,
    alias: Option<String>,
}

impl ManageToolkit {
    fn list(name: &str) -> Self {
        Self {
            name: name.to_string(),
            action: "list".to_string(),
            account_id: None,
            alias: None,
        }
    }
    fn to_arg(&self) -> Value {
        let mut arg = json!({ "name": self.name, "action": self.action });
        if let Some(account_id) = &self.account_id {
            arg["account_id"] = json!(account_id);
        }
        if let Some(alias) = &self.alias {
            arg["alias"] = json!(alias);
        }
        arg
    }
}

#[derive(Debug)]
enum ManageFailure {
    Manage(ManageError),
    Conflict,
}

impl ManageFailure {
    fn into_api(self) -> ApiError {
        match self {
            ManageFailure::Manage(err) => match err.status() {
                502 => ApiError::internal(err.message()),
                _ => ApiError::validation(err.message()),
            },
            ManageFailure::Conflict => ApiError::conflict(CREDENTIAL_DRIFT_409),
        }
    }
}

struct ManageOutcome {
    body: Value,
    failed_toolkits: Vec<String>,
}

/// TS manage(): one tools/call, drift check, per-list-toolkit
/// parse+persist (snapshot upsert), tolerate semantics, and
/// markFailed stamping on any outer error. checked_at is this
/// call's stamp (TS `new Date()` at manage entry).
async fn manage_call(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
    gateway: &Gateway,
    toolkits: &[ManageToolkit],
    tolerate: bool,
) -> Result<ManageOutcome, ManageFailure> {
    let checked_at = stamp_now();
    let is_list_batch = toolkits.iter().all(|t| t.action == "list");
    let args: Vec<Value> = toolkits.iter().map(ManageToolkit::to_arg).collect();
    let run = async {
        let body = mcp_manage(
            state.composio_http.clone(),
            &gateway.endpoint,
            &gateway.headers,
            Value::Array(args),
            is_list_batch,
        )
        .await
        .map_err(ManageFailure::Manage)?;
        let fresh = state
            .store
            .get_tool_connection_by_id(row.id)
            .await
            .map_err(|_| ManageFailure::Conflict)?
            .ok_or(ManageFailure::Conflict)?;
        if credential_key(state, &fresh, actor, responsible)
            .await
            .map_err(|_| ManageFailure::Conflict)?
            != gateway.key
        {
            return Err(ManageFailure::Conflict);
        }
        let mut failed_toolkits: Vec<String> = Vec::new();
        for tool in toolkits.iter().filter(|t| t.action == "list") {
            let parsed: Result<Vec<ComposioAccount>, ManageFailure> = (|| {
                composio_app_setup_result(&body, &tool.name)
                    .map_err(|e| ManageFailure::Manage(ManageError::Parser(e)))?;
                match composio_app_accounts(&body, &tool.name)
                    .map_err(|e| ManageFailure::Manage(ManageError::Parser(e)))?
                {
                    Some(accounts) => Ok(accounts),
                    None => Err(ManageFailure::Manage(ManageError::Parser(
                        ParserError::IncompleteList,
                    ))),
                }
            })();
            match parsed {
                Ok(accounts) => {
                    let status = if accounts.iter().any(|a| a.status == "ACTIVE") {
                        "connected"
                    } else {
                        "not_connected"
                    };
                    let accounts_json: Vec<Value> =
                        accounts.iter().map(ComposioAccount::to_json).collect();
                    state
                        .store
                        .upsert_app_snapshot(
                            row.company_id,
                            row.id,
                            responsible,
                            &gateway.key,
                            &tool.name,
                            status,
                            &serde_json::to_string(&accounts_json)
                                .unwrap_or_else(|_| "[]".to_string()),
                            &checked_at,
                        )
                        .await
                        .map_err(|_| ManageFailure::Conflict)?;
                }
                Err(err) => {
                    let _ = state
                        .store
                        .stamp_app_snapshot_error(
                            row.company_id,
                            row.id,
                            responsible,
                            &gateway.key,
                            &tool.name,
                            &checked_at,
                            &checked_at,
                        )
                        .await;
                    if !tolerate {
                        return Err(err);
                    }
                    failed_toolkits.push(tool.name.clone());
                }
            }
        }
        Ok(ManageOutcome {
            body,
            failed_toolkits,
        })
    };
    match run.await {
        Ok(outcome) => Ok(outcome),
        Err(err) => {
            // markFailed: stamp every listed toolkit's snapshot.
            for tool in toolkits.iter().filter(|t| t.action == "list") {
                let _ = state
                    .store
                    .stamp_app_snapshot_error(
                        row.company_id,
                        row.id,
                        responsible,
                        &gateway.key,
                        &tool.name,
                        &checked_at,
                        &checked_at,
                    )
                    .await;
            }
            Err(err)
        }
    }
}

// ---------- cached response (OD-11) ----------

fn snapshot_accounts_json(raw: &str) -> Value {
    let parsed: Value = serde_json::from_str(raw).unwrap_or(json!([]));
    let Some(items) = parsed.as_array() else {
        return json!([]);
    };
    let mapped: Vec<Value> = items
        .iter()
        .filter_map(|item| item.as_object())
        .map(|obj| {
            json!({
                "id": obj.get("id").cloned().unwrap_or(Value::Null),
                "alias": obj.get("alias").cloned().unwrap_or(Value::Null),
                "status": obj.get("status").cloned().unwrap_or(Value::Null),
                "isDefault": obj.get("isDefault").cloned().unwrap_or(json!(false)),
            })
        })
        .collect();
    Value::Array(mapped)
}

async fn cached_apps(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
) -> Result<Vec<Value>, ApiError> {
    let key = credential_key(state, row, actor, responsible).await?;
    let snapshots = state
        .store
        .list_app_snapshots(row.company_id, row.id, responsible, &key)
        .await?;
    Ok(snapshots
        .iter()
        .map(|snap| {
            json!({
                "connectionId": snap.connection_id.to_string(),
                "toolkit": snap.toolkit,
                "status": snap.status,
                "accounts": snapshot_accounts_json(&snap.accounts),
                "checkedAt": snap.checked_at,
                "errorAt": snap.error_at,
            })
        })
        .collect())
}

async fn composio_response(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
) -> Result<Value, ApiError> {
    let key = credential_key(state, row, actor, responsible).await?;
    let sync_row = state
        .store
        .get_app_sync(row.company_id, row.id, responsible, &key)
        .await?;
    let (status, error): (&str, Option<&str>) = match &sync_row {
        None => ("idle", None),
        Some(sync) => {
            let lease_cutoff = stamp_minus_minutes(&stamp_now(), 4).unwrap_or_default();
            let interrupted = sync.status == "syncing" && sync.updated_at < lease_cutoff;
            if interrupted {
                ("error", Some(SYNC_INTERRUPTED_ERROR))
            } else if sync.status == "error" || sync.status == "unsupported" {
                ("error", Some(SYNC_GENERIC_ERROR))
            } else if sync.status == "syncing" {
                ("syncing", None)
            } else if sync.status == "ready" {
                ("ready", None)
            } else {
                ("error", Some(SYNC_GENERIC_ERROR))
            }
        }
    };
    let sync_json = json!({
        "status": status,
        "coverage": "supported_catalog",
        "checked": sync_row.as_ref().map_or(0, |s| s.checked),
        "total": sync_row.as_ref().map_or(0, |s| s.total),
        "failed": sync_row.as_ref().map_or(0, |s| s.failed),
        "lastCompletedAt": sync_row.as_ref().and_then(|s| s.last_completed_at.clone()),
        "error": error,
    });
    Ok(json!({
        "apps": cached_apps(state, row, actor, responsible).await?,
        "sync": sync_json,
    }))
}

// ---------- sync job (OD-12) ----------

#[allow(clippy::too_many_arguments)]
async fn run_sync_job(
    state: AppState,
    connection_id: Uuid,
    actor: Actor,
    responsible: String,
    key: String,
    lease: ToolConnectionAppSyncRow,
    toolkits: Vec<String>,
    started_at: String,
) {
    let store = &state.store;
    let mut failed: i64 = 0;
    let mut checked: i64 = 0;
    let total = toolkits.len() as i64;
    let mut job_error = false;
    let mut index = 0usize;
    while index < toolkits.len() {
        let past_deadline = parse_stamp(&stamp_now()).is_some_and(|now| {
            parse_stamp(&started_at).is_some_and(|start| (now - start).whole_seconds() > 240)
        });
        if past_deadline {
            job_error = true;
            break;
        }
        let _ = store
            .update_app_sync_progress(
                lease.id,
                lease.lease_id,
                checked,
                total,
                failed,
                &stamp_now(),
            )
            .await;
        let row = match store.get_tool_connection_by_id(connection_id).await {
            Ok(Some(row)) => row,
            _ => {
                job_error = true;
                break;
            }
        };
        let gateway = match open_gateway(&state, &row, &actor, &responsible).await {
            Ok(gateway) => gateway,
            Err(_) => {
                job_error = true;
                break;
            }
        };
        if gateway.key != key {
            job_error = true;
            break;
        }
        let batch: Vec<ManageToolkit> = toolkits[index..(index + 32).min(toolkits.len())]
            .iter()
            .map(|name| ManageToolkit::list(name))
            .collect();
        match manage_call(&state, &row, &actor, &responsible, &gateway, &batch, true).await {
            Ok(outcome) => {
                failed += outcome.failed_toolkits.len() as i64;
            }
            Err(_) => {
                job_error = true;
                break;
            }
        }
        checked += batch.len() as i64;
        let _ = store
            .update_app_sync_progress(
                lease.id,
                lease.lease_id,
                checked,
                total,
                failed,
                &stamp_now(),
            )
            .await;
        index += 32;
    }
    let now = stamp_now();
    if job_error {
        if let Ok(Some(current)) = store
            .get_app_sync(lease.company_id, connection_id, &responsible, &key)
            .await
            && current.id == lease.id
            && current.lease_id == lease.lease_id
        {
            let _ = store
                .stamp_app_snapshot_errors_bounded(
                    lease.company_id,
                    connection_id,
                    &responsible,
                    &key,
                    &now,
                    &started_at,
                )
                .await;
            let _ = store
                .finish_app_sync(
                    lease.id,
                    lease.lease_id,
                    "error",
                    current.checked,
                    current.total,
                    failed,
                    None,
                    &now,
                )
                .await;
        }
        return;
    }
    let status = if failed > 0 { "error" } else { "ready" };
    let _ = store
        .finish_app_sync(
            lease.id,
            lease.lease_id,
            status,
            checked,
            total,
            failed,
            Some(&now),
            &now,
        )
        .await;
}

/// POST sync core (OD-12): open gateway synchronously (422s are
/// HTTP errors), compute toolkit set, acquire lease, spawn.
async fn start_sync(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
    force: bool,
) -> Result<Value, ApiError> {
    let gateway = open_gateway(state, row, actor, responsible).await?;
    let key = gateway.key.clone();
    let existing = cached_apps(state, row, actor, responsible).await?;
    let mut toolkits: Vec<String> = Vec::new();
    for app in &existing {
        let has_accounts = app
            .get("accounts")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty());
        if has_accounts
            && let Some(toolkit) = app.get("toolkit").and_then(Value::as_str)
            && !toolkits.iter().any(|t| t == toolkit)
        {
            toolkits.push(toolkit.to_string());
        }
    }
    for toolkit in crate::composio_catalog_data::COMPOSIO_APP_TOOLKITS {
        if !toolkits.iter().any(|t| t == toolkit) {
            toolkits.push((*toolkit).to_string());
        }
    }
    let started_at = stamp_now();
    let lease_id = Uuid::now_v7();
    let acquired = state
        .store
        .acquire_app_sync_lease(
            row.company_id,
            row.id,
            responsible,
            &key,
            lease_id,
            &started_at,
            force,
        )
        .await?;
    if let Some(lease) = acquired {
        let total = toolkits.len() as i64;
        let _ = state
            .store
            .update_app_sync_progress(lease.id, lease.lease_id, 0, total, 0, &stamp_now())
            .await;
        let job_state = state.clone();
        let job_actor = actor.clone();
        let job_responsible = responsible.to_string();
        let job_key = key.clone();
        let connection_id = row.id;
        tokio::spawn(async move {
            run_sync_job(
                job_state,
                connection_id,
                job_actor,
                job_responsible,
                job_key,
                lease,
                toolkits,
                started_at,
            )
            .await;
        });
    }
    composio_response(state, row, actor, responsible).await
}

// ---------- body validation (OD-5) ----------

fn body_map(body: &Option<Json<Value>>) -> Result<serde_json::Map<String, Value>, ApiError> {
    match body {
        None => Ok(serde_json::Map::new()),
        Some(Json(Value::Null)) => Ok(serde_json::Map::new()),
        Some(Json(Value::Object(map))) => Ok(map.clone()),
        Some(Json(_)) => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

fn strict_keys(map: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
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

fn parse_refresh_body(body: &Option<Json<Value>>) -> Result<Vec<String>, ApiError> {
    let map = body_map(body)?;
    strict_keys(&map, &["toolkits"])?;
    match map.get("toolkits") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            if items.len() > 64 {
                return Err(ApiError::bad_request(VALIDATION_ERROR));
            }
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(ApiError::bad_request(VALIDATION_ERROR));
                };
                let len = text.chars().count();
                if !(1..=200).contains(&len) {
                    return Err(ApiError::bad_request(VALIDATION_ERROR));
                }
                out.push(text.to_string());
            }
            Ok(out)
        }
        Some(_) => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

#[derive(Debug, Clone)]
enum AccountInput {
    Add,
    Rename { account_id: String, alias: String },
    Remove { account_id: String },
}

fn parse_account_body(body: &Option<Json<Value>>) -> Result<AccountInput, ApiError> {
    let map = body_map(body)?;
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request(VALIDATION_ERROR))?;
    let read_bounded = |key: &str, max: usize, trim: bool| -> Result<String, ApiError> {
        let text = map
            .get(key)
            .and_then(Value::as_str)
            .ok_or_else(|| ApiError::bad_request(VALIDATION_ERROR))?;
        let value = if trim { text.trim() } else { text };
        let len = value.chars().count();
        if len == 0 || len > max {
            return Err(ApiError::bad_request(VALIDATION_ERROR));
        }
        Ok(value.to_string())
    };
    match action {
        "add" => {
            strict_keys(&map, &["action"])?;
            Ok(AccountInput::Add)
        }
        "rename" => {
            strict_keys(&map, &["action", "accountId", "alias"])?;
            Ok(AccountInput::Rename {
                account_id: read_bounded("accountId", 200, false)?,
                alias: read_bounded("alias", 100, true)?,
            })
        }
        "remove" => {
            strict_keys(&map, &["action", "accountId"])?;
            Ok(AccountInput::Remove {
                account_id: read_bounded("accountId", 200, false)?,
            })
        }
        _ => Err(ApiError::bad_request(VALIDATION_ERROR)),
    }
}

fn parse_setup_body(body: &Option<Json<Value>>) -> Result<String, ApiError> {
    let map = body_map(body)?;
    strict_keys(&map, &["action"])?;
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request(VALIDATION_ERROR))?;
    if matches!(action, "start" | "status" | "complete") {
        Ok(action.to_string())
    } else {
        Err(ApiError::bad_request(VALIDATION_ERROR))
    }
}

// ---------- handlers ----------

async fn list_apps(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> HandlerResult {
    let responsible = responsible_of(&actor)?;
    let row = load_and_authorize(&state, &actor, &connection_id, &responsible).await?;
    if !is_composio(&row) {
        return Err(ApiError::not_found("Composio gateway not found"));
    }
    let body = composio_response(&state, &row, &actor, &responsible).await?;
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
    let responsible = responsible_of(&actor)?;
    let force = parse_sync_body(&body)?;
    let row = load_and_authorize(&state, &actor, &connection_id, &responsible).await?;
    let response = start_sync(&state, &row, &actor, &responsible, force).await?;
    Ok(json_response(StatusCode::OK, response))
}

async fn refresh_apps(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let responsible = responsible_of(&actor)?;
    let requested = parse_refresh_body(&body)?;
    let row = load_and_authorize(&state, &actor, &connection_id, &responsible).await?;
    for toolkit in &requested {
        require_catalog(toolkit)?;
    }
    let gateway = open_gateway(&state, &row, &actor, &responsible).await?;
    let existing = cached_apps(&state, &row, &actor, &responsible).await?;
    let (_, actor_id) = audit_actor(&actor, &responsible);
    let history = state
        .store
        .list_app_setup_audit_toolkits(row.company_id, row.id, &actor_id, 128)
        .await
        .unwrap_or_default();
    let mut toolkits: Vec<String> = Vec::new();
    let push = |toolkit: &str, list: &mut Vec<String>| {
        if !list.iter().any(|t| t == toolkit) {
            list.push(toolkit.to_string());
        }
    };
    for toolkit in &requested {
        push(toolkit, &mut toolkits);
    }
    for app in &existing {
        let has_accounts = app
            .get("accounts")
            .and_then(Value::as_array)
            .is_some_and(|items| !items.is_empty());
        if has_accounts && let Some(toolkit) = app.get("toolkit").and_then(Value::as_str) {
            push(toolkit, &mut toolkits);
        }
    }
    for toolkit in &history {
        if catalog_member(toolkit) {
            push(toolkit, &mut toolkits);
        }
    }
    for batch in toolkits.chunks(32) {
        let args: Vec<ManageToolkit> = batch.iter().map(|name| ManageToolkit::list(name)).collect();
        manage_call(&state, &row, &actor, &responsible, &gateway, &args, false)
            .await
            .map_err(ManageFailure::into_api)?;
    }
    let response = composio_response(&state, &row, &actor, &responsible).await?;
    Ok(json_response(StatusCode::OK, response))
}

fn setup_result_json(result: &SetupResult) -> Value {
    match result {
        SetupResult::Connected => json!({ "status": "connected" }),
        SetupResult::AuthorizationRequired(url) => {
            json!({ "status": "authorization_required", "authorizationUrl": url })
        }
        SetupResult::NotConnected => json!({ "status": "not_connected" }),
    }
}

async fn audit_setup(
    state: &AppState,
    row: &ToolConnectionRow,
    actor: &Actor,
    responsible: &str,
    toolkit: &str,
    action: &str,
    status: &str,
) {
    let (actor_type, actor_id) = audit_actor(actor, responsible);
    let _ = state
        .store
        .insert_audit_event(
            row.company_id,
            &NewToolAccessAuditEvent {
                gateway_id: None,
                gateway_token_id: None,
                gateway_public_id: None,
                client_name: None,
                correlation_id: None,
                connection_id: Some(row.id),
                catalog_entry_id: None,
                actor_type,
                actor_id: Some(actor_id),
                action: "tool_connection.upstream_app_setup".to_string(),
                outcome: "success".to_string(),
                reason_code: None,
                details: json!({ "toolkit": toolkit, "action": action, "status": status }),
            },
        )
        .await;
}

async fn setup_app(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, toolkit)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let responsible = responsible_of(&actor)?;
    let action = parse_setup_body(&body)?;
    let row = load_and_authorize(&state, &actor, &connection_id, &responsible).await?;
    require_catalog(&toolkit)?;
    let gateway = open_gateway(&state, &row, &actor, &responsible).await?;
    let list_args = vec![ManageToolkit::list(&toolkit)];
    let listed = manage_call(
        &state,
        &row,
        &actor,
        &responsible,
        &gateway,
        &list_args,
        false,
    )
    .await
    .map_err(ManageFailure::into_api)?;
    let mut result = composio_app_setup_result(&listed.body, &toolkit)
        .map_err(|e| ApiError::validation(e.message()))?;
    if action == "start" && result != SetupResult::Connected {
        let add_args = vec![ManageToolkit {
            name: toolkit.clone(),
            action: "add".to_string(),
            account_id: None,
            alias: None,
        }];
        let added = manage_call(
            &state,
            &row,
            &actor,
            &responsible,
            &gateway,
            &add_args,
            false,
        )
        .await
        .map_err(ManageFailure::into_api)?;
        result = composio_app_setup_result(&added.body, &toolkit)
            .map_err(|e| ApiError::validation(e.message()))?;
        if result == SetupResult::NotConnected {
            return Err(ApiError::validation(SIGN_IN_LINK_MISSING));
        }
    }
    if action == "complete" {
        if result != SetupResult::Connected {
            return Err(ApiError::conflict(FINISH_CONNECTING_409));
        }
        let fresh = state
            .store
            .get_tool_connection_by_id(row.id)
            .await?
            .ok_or_else(|| ApiError::not_found(GUARD_NOT_FOUND))?;
        if fresh.status != "active" || !fresh.enabled {
            return Err(ApiError::conflict(GATEWAY_INACTIVE_409));
        }
    }
    let status_str = match &result {
        SetupResult::Connected => "connected",
        SetupResult::AuthorizationRequired(_) => "authorization_required",
        SetupResult::NotConnected => "not_connected",
    };
    audit_setup(
        &state,
        &row,
        &actor,
        &responsible,
        &toolkit,
        &action,
        status_str,
    )
    .await;
    Ok(json_response(StatusCode::OK, setup_result_json(&result)))
}

async fn manage_account(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, toolkit)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> HandlerResult {
    let responsible = responsible_of(&actor)?;
    let input = parse_account_body(&body)?;
    let row = load_and_authorize(&state, &actor, &connection_id, &responsible).await?;
    require_catalog(&toolkit)?;
    let gateway = open_gateway(&state, &row, &actor, &responsible).await?;
    let (action_name, account_id, alias) = match &input {
        AccountInput::Add => ("add", None, None),
        AccountInput::Rename { account_id, alias } => {
            ("rename", Some(account_id.clone()), Some(alias.clone()))
        }
        AccountInput::Remove { account_id } => ("remove", Some(account_id.clone()), None),
    };
    if action_name != "add" {
        let list_args = vec![ManageToolkit::list(&toolkit)];
        let listed = manage_call(
            &state,
            &row,
            &actor,
            &responsible,
            &gateway,
            &list_args,
            false,
        )
        .await
        .map_err(ManageFailure::into_api)?;
        let before = composio_app_accounts(&listed.body, &toolkit)
            .map_err(|e| ApiError::validation(e.message()))?;
        let found = before
            .as_ref()
            .is_some_and(|accounts| accounts.iter().any(|a| Some(&a.id) == account_id.as_ref()));
        if !found {
            return Err(ApiError::not_found(ACCOUNT_GONE_404));
        }
    }
    let (act_type, act_id) = audit_actor(&actor, &responsible);
    let mut details = json!({ "toolkit": toolkit });
    if let Some(account_id) = &account_id {
        details["accountId"] = json!(account_id);
    }
    let _ = state
        .store
        .log_activity(
            row.company_id,
            &act_type,
            &act_id,
            &format!("tool_connection.upstream_account_{action_name}_requested"),
            "tool_connection",
            &row.id.to_string(),
            None,
            actor.run_id(),
            &details,
        )
        .await;
    let mutation = vec![ManageToolkit {
        name: toolkit.clone(),
        action: action_name.to_string(),
        account_id: account_id.clone(),
        alias: alias.clone(),
    }];
    let outcome = manage_call(
        &state,
        &row,
        &actor,
        &responsible,
        &gateway,
        &mutation,
        false,
    )
    .await;
    let payload = match outcome {
        Ok(outcome) => outcome.body,
        Err(err) => {
            // provider_unconfirmed audit only on manage() throw.
            let (atype, aid) = audit_actor(&actor, &responsible);
            let _ = state
                .store
                .insert_audit_event(
                    row.company_id,
                    &NewToolAccessAuditEvent {
                        gateway_id: None,
                        gateway_token_id: None,
                        gateway_public_id: None,
                        client_name: None,
                        correlation_id: None,
                        connection_id: Some(row.id),
                        catalog_entry_id: None,
                        actor_type: atype,
                        actor_id: Some(aid),
                        action: format!("tool_connection.upstream_account_{action_name}"),
                        outcome: "failure".to_string(),
                        reason_code: Some("provider_unconfirmed".to_string()),
                        details: details.clone(),
                    },
                )
                .await;
            return Err(err.into_api());
        }
    };
    let result = if action_name == "add" {
        match composio_add_account_link(&payload).map_err(|e| ApiError::validation(e.message()))? {
            Some(url) => SetupResult::AuthorizationRequired(url),
            None => return Err(ApiError::validation(ADD_NO_LINK_422)),
        }
    } else {
        composio_app_setup_result(&payload, &toolkit)
            .map_err(|e| ApiError::validation(e.message()))?
    };
    if action_name != "add" {
        let list_args = vec![ManageToolkit::list(&toolkit)];
        let listed = manage_call(
            &state,
            &row,
            &actor,
            &responsible,
            &gateway,
            &list_args,
            false,
        )
        .await
        .map_err(ManageFailure::into_api)?;
        let after = composio_app_accounts(&listed.body, &toolkit)
            .map_err(|e| ApiError::validation(e.message()))?;
        let confirmed = match (action_name, &after) {
            ("remove", Some(accounts)) => {
                !accounts.iter().any(|a| Some(&a.id) == account_id.as_ref())
            }
            (_, Some(accounts)) => accounts
                .iter()
                .any(|a| Some(&a.id) == account_id.as_ref() && a.alias.as_ref() == alias.as_ref()),
            _ => false,
        };
        if !confirmed {
            return Err(ApiError::conflict(UNCONFIRMED_409));
        }
    }
    let _ = state
        .store
        .log_activity(
            row.company_id,
            &act_type,
            &act_id,
            &format!("tool_connection.upstream_account_{action_name}"),
            "tool_connection",
            &row.id.to_string(),
            None,
            actor.run_id(),
            &details,
        )
        .await;
    let mut response = setup_result_json(&result);
    response["apps"] = json!(cached_apps(&state, &row, &actor, &responsible).await?);
    Ok(json_response(StatusCode::OK, response))
}

#[cfg(test)]
mod catalog_tests {
    use crate::composio_catalog_data::{COMPOSIO_APP_TOOLKITS, COMPOSIO_CATALOG_MEMBERS};

    #[test]
    fn composio_catalog_membership_alias_and_route_toolkit() {
        assert!(
            COMPOSIO_APP_TOOLKITS.len() > 1500,
            "toolkit list: {}",
            COMPOSIO_APP_TOOLKITS.len()
        );
        let member = |s: &str| COMPOSIO_CATALOG_MEMBERS.binary_search(&s).is_ok();
        // Route toolkit itself is a member.
        assert!(member("notion"), "notion toolkit member");
        // Every catalog toolkit is a member (route toolkit union).
        for tk in COMPOSIO_APP_TOOLKITS.iter().take(50) {
            assert!(member(tk), "toolkit {tk} in members");
        }
        // Slug alias form (toolkit with - instead of _) of the
        // 1password entry: entry aliases include slug after merges
        // only when identity collided; at minimum the toolkit and
        // display name forms are present.
        assert!(member("_1password") || member("1password"));
    }
}

#[cfg(test)]
mod s1_tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex as StdMutex;

    type RecordedCall = (String, Vec<(String, String)>, Value);

    struct FakeMcp {
        outcomes: StdMutex<VecDeque<Result<McpTransportOutcome, ()>>>,
        calls: StdMutex<Vec<RecordedCall>>,
    }

    impl FakeMcp {
        fn new(outcomes: Vec<Result<McpTransportOutcome, ()>>) -> Self {
            Self {
                outcomes: StdMutex::new(outcomes.into_iter().collect()),
                calls: StdMutex::new(Vec::new()),
            }
        }
        fn call_count(&self) -> usize {
            self.calls.lock().expect("calls").len()
        }
    }

    impl ComposioMcpHttp for FakeMcp {
        fn post_jsonrpc(
            self: Arc<Self>,
            url: String,
            headers: Vec<(String, String)>,
            body: Value,
        ) -> McpFuture {
            Box::pin(async move {
                self.calls.lock().expect("calls").push((url, headers, body));
                self.outcomes
                    .lock()
                    .expect("outcomes")
                    .pop_front()
                    .unwrap_or(Ok(McpTransportOutcome {
                        status: 200,
                        session_id: None,
                        body: json!({}),
                    }))
            })
        }
    }

    fn ok_structured(value: Value) -> Result<McpTransportOutcome, ()> {
        Ok(McpTransportOutcome {
            status: 200,
            session_id: None,
            body: json!({ "jsonrpc": "2.0", "id": "x", "result": { "structuredContent": value } }),
        })
    }

    #[test]
    fn composio_parser_nested_structured_and_text_shapes() {
        let structured = json!({
            "jsonrpc": "2.0",
            "result": { "structuredContent": { "data": { "results": {
                "notion": { "accounts": [{ "id": "a1", "alias": "Me", "status": "active", "is_default": true }] }
            } } } },
        });
        let accounts = composio_app_accounts(&structured, "notion")
            .expect("parse")
            .expect("observed");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].id, "a1");
        assert_eq!(accounts[0].status, "ACTIVE");
        assert!(accounts[0].is_default);

        let text_payload = json!({
            "notion": { "accounts": [{ "account_id": "a2", "status": "ACTIVE" }] }
        })
        .to_string();
        let text_shape = json!({
            "jsonrpc": "2.0",
            "result": { "content": [{ "type": "text", "text": text_payload }] },
        });
        let accounts = composio_app_accounts(&text_shape, "notion")
            .expect("parse")
            .expect("observed");
        assert_eq!(accounts[0].id, "a2");
        assert_eq!(accounts[0].alias, None);
    }

    #[test]
    fn composio_parser_incomplete_account_id_is_422() {
        let long_id = "x".repeat(201);
        let response = json!({
            "result": { "structuredContent": { "notion": { "accounts": [{ "id": long_id, "status": "ACTIVE" }] } } }
        });
        assert_eq!(
            composio_app_accounts(&response, "notion").expect("parse"),
            None,
            "oversize id makes the whole result incomplete"
        );
        let missing_id = json!({
            "result": { "structuredContent": { "notion": { "accounts": [{ "status": "ACTIVE" }] } } }
        });
        assert_eq!(
            composio_app_accounts(&missing_id, "notion").expect("parse"),
            None
        );
    }

    #[test]
    fn composio_parser_truncates_alias_status_drops_oversize() {
        let response = json!({
            "result": { "structuredContent": { "notion": { "accounts": [{
                "id": "a1",
                "alias": "y".repeat(150),
                "status": "z".repeat(50),
            }] } } }
        });
        let accounts = composio_app_accounts(&response, "notion")
            .expect("parse")
            .expect("observed");
        assert_eq!(
            accounts[0].alias.as_ref().expect("alias").chars().count(),
            100
        );
        assert_eq!(accounts[0].status.chars().count(), 40);
        assert_eq!(accounts[0].status, "Z".repeat(40));
    }

    #[test]
    fn composio_parser_connected_true_unselected_does_not_count() {
        let response = json!({
            "result": { "structuredContent": { "slack": { "connected": true, "status": "ACTIVE" } } }
        });
        assert_eq!(
            composio_app_setup_result(&response, "notion").expect("parse"),
            SetupResult::NotConnected
        );
        let selected = json!({
            "result": { "structuredContent": { "notion": { "connected": true } } }
        });
        assert_eq!(
            composio_app_setup_result(&selected, "notion").expect("parse"),
            SetupResult::Connected
        );
    }

    #[test]
    fn composio_parser_entry_name_only_in_setup_result() {
        let response = json!({
            "result": { "structuredContent": { "name": "notion", "status": "ACTIVE",
                "accounts": [{ "id": "a1", "status": "ACTIVE" }] } }
        });
        assert_eq!(
            composio_app_accounts(&response, "notion").expect("parse"),
            None,
            "accounts selection excludes entry.name"
        );
        assert_eq!(
            composio_app_setup_result(&response, "notion").expect("parse"),
            SetupResult::Connected,
            "setup-result selection includes entry.name"
        );
    }

    #[test]
    fn composio_link_trusted_host_only_untrusted_rejected() {
        let wrap = |url: &str| json!({ "result": { "structuredContent": { "notion": { "redirect_url": url } } } });
        assert_eq!(
            composio_add_account_link(&wrap("https://connect.composio.dev/link/abc"))
                .expect("link"),
            Some("https://connect.composio.dev/link/abc".to_string())
        );
        for bad in [
            "https://evil.example/link/abc",
            "https://connect.composio.dev.evil.example/link/abc",
            "http://connect.composio.dev/link/abc",
            "https://connect.composio.dev@evil.example/link/abc",
            "https://connect.composio.dev/link/abc#frag",
            "https://connect.composio.dev/other/abc",
            "https://connect.composio.dev:8443/link/abc",
        ] {
            assert_eq!(
                composio_add_account_link(&wrap(bad)).expect("link"),
                None,
                "rejected: {bad}"
            );
        }
    }

    #[test]
    fn composio_link_iserror_throws_could_not_configure() {
        let response = json!({
            "jsonrpc": "2.0",
            "result": { "isError": true, "content": [{ "type": "text", "text": "{}" }] },
        });
        assert_eq!(
            composio_add_account_link(&response),
            Err(ParserError::CouldNotConfigure)
        );
        let successful_false = json!({
            "result": { "structuredContent": { "notion": { "successful": false } } }
        });
        assert_eq!(
            composio_app_accounts(&successful_false, "notion"),
            Err(ParserError::CouldNotCheck),
            "per-toolkit successful:false surfaces from the accounts walker (TS)"
        );
    }

    #[tokio::test]
    async fn composio_client_list_400_retries_once_mutation_never() {
        let fake = Arc::new(FakeMcp::new(vec![
            Ok(McpTransportOutcome {
                status: 400,
                session_id: None,
                body: json!({}),
            }),
            Ok(McpTransportOutcome {
                status: 200,
                session_id: Some("sess-1".to_string()),
                body: json!({ "result": { "protocolVersion": "2025-03-26" } }),
            }),
            Ok(McpTransportOutcome {
                status: 202,
                session_id: None,
                body: json!({}),
            }),
            ok_structured(json!({ "notion": { "accounts": [] } })),
        ]));
        let toolkits = json!([{ "name": "notion", "action": "list" }]);
        let body = mcp_manage(
            fake.clone(),
            "https://connect.composio.dev/mcp",
            &[],
            toolkits,
            true,
        )
        .await
        .expect("retry succeeds");
        assert_eq!(fake.call_count(), 4);
        let calls: Vec<RecordedCall> = fake.calls.lock().expect("calls").clone();
        assert_eq!(calls[0].2["method"], "tools/call");
        assert_eq!(calls[1].2["method"], "initialize");
        assert_eq!(calls[2].2["method"], "notifications/initialized");
        assert_eq!(
            calls[3].2["id"], calls[0].2["id"],
            "retry reuses the same id"
        );
        assert!(
            calls[3]
                .1
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("Mcp-Session-Id") && v == "sess-1"),
            "session header on retry"
        );
        assert!(body.is_object());

        let fake2 = Arc::new(FakeMcp::new(vec![Ok(McpTransportOutcome {
            status: 400,
            session_id: None,
            body: json!({}),
        })]));
        let err = mcp_manage(
            fake2.clone(),
            "https://connect.composio.dev/mcp",
            &[],
            json!([{ "name": "notion", "action": "add" }]),
            false,
        )
        .await
        .unwrap_err();
        assert_eq!(err, ManageError::Http { list: false });
        assert_eq!(fake2.call_count(), 1, "mutations never retry");
    }

    #[tokio::test]
    async fn composio_client_non_ok_is_502_no_body_leak() {
        let fake = Arc::new(FakeMcp::new(vec![Ok(McpTransportOutcome {
            status: 500,
            session_id: None,
            body: json!({ "error": "SECRET-TOKEN-LEAK" }),
        })]));
        let err = mcp_manage(
            fake,
            "https://connect.composio.dev/mcp",
            &[],
            json!([{ "name": "notion", "action": "list" }]),
            true,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), 502);
        assert!(!err.message().contains("SECRET-TOKEN-LEAK"));
        assert_eq!(
            err.message(),
            "Composio could not check this app. Reconnect the gateway if its sign-in expired."
        );
    }
}

#[cfg(test)]
mod s2_tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-composio-route-test-{}-{}",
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
        AppState::new(
            Store::connect_memory().await.expect("memory store"),
            local_config(),
        )
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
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

    struct SeedArgs {
        config: Value,
        auth_kind: String,
        policy: String,
        secret_refs: String,
        plain_refs: String,
    }

    async fn seed_connection(state: &AppState, cid: Uuid, args: SeedArgs) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-cmp-{}", Uuid::now_v7())),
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
        let config_s = args.config.to_string();
        state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: conn_id,
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {}", Uuid::now_v7()),
                    uid: format!("conn-cmp-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_string(),
                    connection_purpose: "tool".to_string(),
                    ownership: "customer".to_string(),
                    transport: "mcp_remote".to_string(),
                    auth_kind: args.auth_kind,
                    credential_policy: args.policy,
                    status: "active".to_string(),
                    enabled: true,
                    agent_instructions: None,
                    config: config_s.clone(),
                    transport_config: config_s,
                    credential_refs: args.plain_refs,
                    credential_secret_refs: args.secret_refs,
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("connection");
        conn_id
    }

    fn base_config() -> Value {
        json!({
            "sourceTemplateKey": "composio",
            "url": "https://connect.composio.dev/mcp",
        })
    }

    async fn load(state: &AppState, conn: Uuid) -> ToolConnectionRow {
        state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row")
    }

    async fn write_secret(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        path: &str,
        value: &str,
        user: &str,
    ) -> Uuid {
        crate::routes_tool_machine_signin::vault_write(state, cid, conn, path, value, user)
            .await
            .expect("vault write")
    }

    #[tokio::test]
    async fn composio_key_rotates_on_secret_version_endpoint_and_grant_swap() {
        let state = local_state().await;
        let cid = seed_company(&state, "KA").await;
        let user = state
            .store
            .create_user("ka", &format!("ka-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        let responsible = user.id.to_string();
        let conn = seed_connection(
            &state,
            cid,
            SeedArgs {
                config: base_config(),
                auth_kind: "api_key".to_string(),
                policy: "shared".to_string(),
                secret_refs: "[]".to_string(),
                plain_refs: "[]".to_string(),
            },
        )
        .await;
        let secret_a = write_secret(
            &state,
            cid,
            conn,
            "headers.x-api-key",
            "secret-a",
            &responsible,
        )
        .await;
        let refs = json!([{ "secretId": secret_a.to_string(), "configPath": "headers.x-api-key" }])
            .to_string();
        state
            .store
            .update_tool_connection(
                cid,
                conn,
                &paperclip_db::ToolConnectionPatch {
                    credential_secret_refs: Some(refs.clone()),
                    ..Default::default()
                },
            )
            .await
            .expect("patch refs");
        let actor = board_actor(user.id, cid);
        let row = load(&state, conn).await;
        let key1 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key1");

        // Secret version rotation changes the key.
        write_secret(
            &state,
            cid,
            conn,
            "headers.x-api-key",
            "secret-a-rotated",
            &responsible,
        )
        .await;
        let row = load(&state, conn).await;
        let key2 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key2");
        assert_ne!(key1, key2, "version rotation must rotate the key");

        // Endpoint change changes the key.
        state
            .store
            .update_tool_connection(
                cid,
                conn,
                &paperclip_db::ToolConnectionPatch {
                    config: Some(
                        json!({
                            "sourceTemplateKey": "composio",
                            "url": "https://connect.composio.dev/other",
                        })
                        .to_string(),
                    ),
                    ..Default::default()
                },
            )
            .await
            .expect("patch config");
        let row = load(&state, conn).await;
        let key3 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key3");
        assert_ne!(key2, key3, "endpoint change must rotate the key");

        // Grant swap changes the key (grant id + grant refs).
        let secret_b = write_secret(
            &state,
            cid,
            conn,
            "headers.x-api-key",
            "secret-b",
            &responsible,
        )
        .await;
        let grant_refs =
            json!([{ "secretId": secret_b.to_string(), "configPath": "headers.x-api-key" }])
                .to_string();
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
             credential_secret_refs, status, is_default, created_at, updated_at) \
             VALUES (?, ?, ?, 'organization', ?, 'active', 1, \
                     '2026-06-01T00:00:00.000Z', '2026-06-01T00:00:00.000Z')",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(grant_refs)
        .execute(state.store.pool())
        .await
        .expect("seed grant");
        let row = load(&state, conn).await;
        let key4 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key4");
        assert_ne!(key3, key4, "grant swap must rotate the key");
    }

    #[tokio::test]
    async fn composio_key_excludes_projected_headers_and_management_url() {
        let state = local_state().await;
        let cid = seed_company(&state, "KB").await;
        let user = state
            .store
            .create_user("kb", &format!("kb-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        let responsible = user.id.to_string();
        let conn = seed_connection(
            &state,
            cid,
            SeedArgs {
                config: base_config(),
                auth_kind: "api_key".to_string(),
                policy: "shared".to_string(),
                secret_refs: "[]".to_string(),
                plain_refs: "[]".to_string(),
            },
        )
        .await;
        let actor = board_actor(user.id, cid);
        let row = load(&state, conn).await;
        let key1 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key1");
        state
            .store
            .update_tool_connection(
                cid,
                conn,
                &paperclip_db::ToolConnectionPatch {
                    config: Some(
                        json!({
                            "sourceTemplateKey": "composio",
                            "url": "https://connect.composio.dev/mcp",
                            "managementUrl": "https://example.com/manage",
                        })
                        .to_string(),
                    ),
                    ..Default::default()
                },
            )
            .await
            .expect("patch config");
        let row = load(&state, conn).await;
        let key2 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key2");
        assert_eq!(
            key1, key2,
            "managementUrl/projected headers excluded for composio"
        );
    }

    #[tokio::test]
    async fn composio_rotation_hides_snapshots_rows_persist() {
        let state = local_state().await;
        let cid = seed_company(&state, "KC").await;
        let user = state
            .store
            .create_user("kc", &format!("kc-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        let responsible = user.id.to_string();
        let conn = seed_connection(
            &state,
            cid,
            SeedArgs {
                config: base_config(),
                auth_kind: "api_key".to_string(),
                policy: "shared".to_string(),
                secret_refs: "[]".to_string(),
                plain_refs: "[]".to_string(),
            },
        )
        .await;
        let secret = write_secret(&state, cid, conn, "headers.x-api-key", "v1", &responsible).await;
        let refs = json!([{ "secretId": secret.to_string(), "configPath": "headers.x-api-key" }])
            .to_string();
        state
            .store
            .update_tool_connection(
                cid,
                conn,
                &paperclip_db::ToolConnectionPatch {
                    credential_secret_refs: Some(refs),
                    ..Default::default()
                },
            )
            .await
            .expect("patch refs");
        let actor = board_actor(user.id, cid);
        let row = load(&state, conn).await;
        let key1 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key1");
        state
            .store
            .upsert_app_snapshot(
                cid,
                conn,
                &responsible,
                &key1,
                "notion",
                "connected",
                "[]",
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("snapshot");
        write_secret(&state, cid, conn, "headers.x-api-key", "v2", &responsible).await;
        let row = load(&state, conn).await;
        let key2 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key2");
        assert_ne!(key1, key2);
        let visible = state
            .store
            .list_app_snapshots(cid, conn, &responsible, &key2)
            .await
            .expect("list new key");
        assert!(visible.is_empty(), "rotation hides old snapshots");
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_connection_app_snapshots WHERE connection_id = ?",
        )
        .bind(conn.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count");
        assert_eq!(retained, 1, "snapshot row persists under the old key");
    }

    #[tokio::test]
    async fn composio_url_credential_mismatch_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "KD").await;
        let user = state
            .store
            .create_user("kd", &format!("kd-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        let responsible = user.id.to_string();
        // Matching secret URL: public part identical modulo the
        // sensitive api_key query parameter.
        let secret_ok = write_secret(
            &state,
            cid,
            Uuid::nil(),
            "remote.url",
            "https://connect.composio.dev/mcp?api_key=sekrit",
            &responsible,
        )
        .await;
        let conn_ok = seed_connection(&state, cid, SeedArgs {
            config: base_config(),
            auth_kind: "none".to_string(),
            policy: "shared".to_string(),
            secret_refs: json!([{ "secretId": secret_ok.to_string(), "configPath": "remote.url" }]).to_string(),
            plain_refs: json!([{ "secretId": secret_ok.to_string(), "placement": "url", "configPath": "remote.url" }]).to_string(),
        })
        .await;
        let row = load(&state, conn_ok).await;
        let resolved = resolved_endpoint(&state, &row, None)
            .await
            .expect("matching resolves");
        assert!(resolved.contains("api_key=sekrit"), "{resolved}");

        let secret_bad = write_secret(
            &state,
            cid,
            Uuid::nil(),
            "remote.url",
            "https://connect.composio.dev/other?api_key=sekrit",
            &responsible,
        )
        .await;
        let conn_bad = seed_connection(&state, cid, SeedArgs {
            config: base_config(),
            auth_kind: "none".to_string(),
            policy: "shared".to_string(),
            secret_refs: json!([{ "secretId": secret_bad.to_string(), "configPath": "remote.url" }]).to_string(),
            plain_refs: json!([{ "secretId": secret_bad.to_string(), "placement": "url", "configPath": "remote.url" }]).to_string(),
        })
        .await;
        let row = load(&state, conn_bad).await;
        let err = resolved_endpoint(&state, &row, None)
            .await
            .expect_err("mismatch");
        assert_eq!(err.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            err.to_string(),
            "validation failed: mcp_remote_url_credential_mismatch"
        );
    }

    #[tokio::test]
    async fn composio_oauth_bearer_only_when_unset() {
        let state = local_state().await;
        let cid = seed_company(&state, "KE").await;
        let user = state
            .store
            .create_user("ke", &format!("ke-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        let responsible = user.id.to_string();
        let token_secret = write_secret(
            &state,
            cid,
            Uuid::nil(),
            "oauth.access_token",
            "tok-123",
            &responsible,
        )
        .await;
        let auth_secret = write_secret(
            &state,
            cid,
            Uuid::nil(),
            "headers.authorization",
            "Custom abc",
            &responsible,
        )
        .await;

        let conn_explicit = seed_connection(
            &state,
            cid,
            SeedArgs {
                config: base_config(),
                auth_kind: "oauth".to_string(),
                policy: "shared".to_string(),
                secret_refs: json!([
                    { "secretId": token_secret.to_string(), "configPath": "oauth.access_token" },
                    { "secretId": auth_secret.to_string(), "configPath": "headers.authorization" },
                ])
                .to_string(),
                plain_refs: "[]".to_string(),
            },
        )
        .await;
        let row = load(&state, conn_explicit).await;
        let headers = resolved_headers(&state, &row, None).await.expect("headers");
        assert!(
            headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case("authorization") && v == "Custom abc"),
            "explicit authorization wins: {headers:?}"
        );
        assert!(
            !headers.iter().any(|(_, v)| v.contains("tok-123")),
            "oauth token not substituted: {headers:?}"
        );

        let conn_bearer = seed_connection(
            &state,
            cid,
            SeedArgs {
                config: base_config(),
                auth_kind: "oauth".to_string(),
                policy: "shared".to_string(),
                secret_refs: json!([
                    { "secretId": token_secret.to_string(), "configPath": "oauth.access_token" },
                ])
                .to_string(),
                plain_refs: "[]".to_string(),
            },
        )
        .await;
        let row = load(&state, conn_bearer).await;
        let headers = resolved_headers(&state, &row, None).await.expect("headers");
        assert!(
            headers
                .iter()
                .any(|(n, v)| n.eq_ignore_ascii_case("authorization") && v == "Bearer tok-123"),
            "bearer synthesized when unset: {headers:?}"
        );
    }
}

#[cfg(test)]
mod s3_tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};
    use std::collections::HashMap;
    use std::sync::Mutex as StdMutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    pub(super) type HookFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
    pub(super) type HookFn = Arc<dyn Fn() -> HookFuture + Send + Sync>;

    pub(super) struct FakeMcp {
        pub(super) calls: StdMutex<Vec<Vec<Value>>>,
        pub(super) list_accounts: StdMutex<HashMap<String, Vec<Value>>>,
        pub(super) add_body: StdMutex<Value>,
        pub(super) mutate_body: StdMutex<Value>,
        pub(super) http_fail_next: StdMutex<Option<u16>>,
        pub(super) hook: StdMutex<Option<HookFn>>,
        pub(super) fail_toolkit: StdMutex<Option<String>>,
        call_seq: AtomicUsize,
    }

    impl FakeMcp {
        pub(super) fn new() -> Self {
            Self {
                calls: StdMutex::new(Vec::new()),
                list_accounts: StdMutex::new(HashMap::new()),
                add_body: StdMutex::new(json!({})),
                mutate_body: StdMutex::new(json!({})),
                http_fail_next: StdMutex::new(None),
                hook: StdMutex::new(None),
                fail_toolkit: StdMutex::new(None),
                call_seq: AtomicUsize::new(0),
            }
        }
        pub(super) fn set_accounts(&self, toolkit: &str, accounts: Vec<Value>) {
            self.list_accounts
                .lock()
                .expect("accounts")
                .insert(toolkit.to_string(), accounts);
        }
        pub(super) fn action_sequence(&self) -> Vec<String> {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .flat_map(|args| {
                    args.iter().filter_map(|arg| {
                        arg.get("action")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    })
                })
                .collect()
        }
        pub(super) fn toolkit_sequence(&self) -> Vec<String> {
            self.calls
                .lock()
                .expect("calls")
                .iter()
                .flat_map(|args| {
                    args.iter().filter_map(|arg| {
                        arg.get("name").and_then(Value::as_str).map(str::to_string)
                    })
                })
                .collect()
        }
        pub(super) fn call_count(&self) -> usize {
            self.calls.lock().expect("calls").len()
        }
    }

    impl ComposioMcpHttp for FakeMcp {
        fn post_jsonrpc(
            self: Arc<Self>,
            _url: String,
            _headers: Vec<(String, String)>,
            body: Value,
        ) -> McpFuture {
            Box::pin(async move {
                let seq = self.call_seq.fetch_add(1, Ordering::SeqCst);
                if seq == 0 {
                    let hook = self.hook.lock().expect("hook").take();
                    if let Some(hook) = hook {
                        hook().await;
                    }
                }
                if let Some(status) = self.http_fail_next.lock().expect("fail").take() {
                    // Record the failed call too (mutation-retry evidence).
                    let args = body
                        .pointer("/params/arguments/toolkits")
                        .cloned()
                        .unwrap_or(json!([]));
                    self.calls
                        .lock()
                        .expect("calls")
                        .push(args.as_array().cloned().unwrap_or_default());
                    return Ok(McpTransportOutcome {
                        status,
                        session_id: None,
                        body: json!({ "error": "upstream-secret-body" }),
                    });
                }
                let args: Vec<Value> = body
                    .pointer("/params/arguments/toolkits")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                self.calls.lock().expect("calls").push(args.clone());
                let fail_toolkit = self.fail_toolkit.lock().expect("failtk").clone();
                let mut structured = serde_json::Map::new();
                let mut use_add = false;
                let mut use_mutate = false;
                for arg in &args {
                    let name = arg.get("name").and_then(Value::as_str).unwrap_or_default();
                    let action = arg
                        .get("action")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if action == "add" {
                        use_add = true;
                    } else if action != "list" {
                        use_mutate = true;
                    }
                    if fail_toolkit.as_deref() == Some(name) {
                        structured.insert(name.to_string(), json!({ "successful": false }));
                        continue;
                    }
                    if action == "list" {
                        let accounts = self
                            .list_accounts
                            .lock()
                            .expect("accounts")
                            .get(name)
                            .cloned()
                            .unwrap_or_default();
                        structured.insert(name.to_string(), json!({ "accounts": accounts }));
                    }
                }
                let content = if use_add {
                    self.add_body.lock().expect("add").clone()
                } else if use_mutate {
                    self.mutate_body.lock().expect("mutate").clone()
                } else {
                    Value::Object(structured)
                };
                Ok(McpTransportOutcome {
                    status: 200,
                    session_id: None,
                    body: json!({
                        "jsonrpc": "2.0",
                        "id": body.get("id").cloned().unwrap_or(Value::Null),
                        "result": { "structuredContent": content },
                    }),
                })
            })
        }
    }

    pub(super) fn active_account(id: &str) -> Value {
        json!({ "id": id, "alias": "Me", "status": "ACTIVE", "is_default": true })
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-composio-s3-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    pub(super) async fn local_state(fake: Arc<FakeMcp>) -> AppState {
        let mut state = AppState::new(
            Store::connect_memory().await.expect("memory store"),
            local_config(),
        );
        state.composio_http = fake;
        state
    }

    pub(super) async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    pub(super) async fn member(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(tag, &format!("{tag}-{}@x.io", Uuid::now_v7()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    pub(super) fn board_actor(user_id: Uuid, cid: Uuid) -> Actor {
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

    pub(super) async fn seed_connection(state: &AppState, cid: Uuid, config: Value) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-cmp-{}", Uuid::now_v7())),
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
                    uid: format!("conn-cmp-{}", Uuid::now_v7()),
                    connection_kind: "managed".to_string(),
                    connection_purpose: "tool".to_string(),
                    ownership: "customer".to_string(),
                    transport: "mcp_remote".to_string(),
                    auth_kind: "none".to_string(),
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

    pub(super) fn composio_config() -> Value {
        json!({
            "sourceTemplateKey": "composio",
            "url": "https://connect.composio.dev/mcp",
        })
    }

    pub(super) async fn seed_catalog_entry(state: &AppState, cid: Uuid, conn: Uuid) {
        let stamp = stamp_now();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, connection_id, name, \
             tool_name, status, version_hash, first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'Manage connections', 'COMPOSIO_MANAGE_CONNECTIONS', 'active', 'vh', ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
    }

    pub(super) async fn respond(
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
                    .expect("error body");
                (
                    status,
                    parts.headers,
                    serde_json::from_slice(&bytes).unwrap_or(Value::Null),
                )
            }
        }
    }

    pub(super) async fn get_apps(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(list_apps(State(state.clone()), actor, Path(conn.to_string())).await).await
    }

    pub(super) async fn poll_settled(state: &AppState, actor: Actor, conn: Uuid) -> Value {
        for _ in 0..300 {
            let (_, _, body) = get_apps(state, actor.clone(), conn).await;
            if body["sync"]["status"] != "syncing" {
                return body;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("sync job did not settle");
    }

    #[tokio::test]
    async fn composio_get_requires_strict_manager() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GA").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let plain = member(&state, cid, "member", "GMember").await;
        let conn = seed_connection(&state, cid, composio_config()).await;

        let (status, _, body) = get_apps(&state, board_actor(plain, cid), conn).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only a connection manager can configure apps and grant agent access"
        );

        let (status, _, body) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sync"]["coverage"], "supported_catalog");
        assert_eq!(body["sync"]["status"], "idle");
        assert_eq!(body["apps"], json!([]));
        assert!(
            body.get("provider").is_none(),
            "legacy envelope has no provider"
        );
    }

    #[tokio::test]
    async fn composio_get_cross_company_masked_404() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid_a = seed_company(&state, "GB").await;
        let cid_b = seed_company(&state, "GC").await;
        let owner_a = member(&state, cid_a, "owner", "GOwnerA").await;
        let conn_b = seed_connection(&state, cid_b, composio_config()).await;
        let (status, _, body) = get_apps(&state, board_actor(owner_a, cid_a), conn_b).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection management resource not found");
    }

    #[tokio::test]
    async fn composio_get_other_person_empty() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GD").await;
        let owner1 = member(&state, cid, "owner", "GOwner1").await;
        let owner2 = member(&state, cid, "owner", "GOwner2").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor1 = board_actor(owner1, cid);
        let (status, _, _) = respond(
            refresh_apps(
                State(state.clone()),
                actor1.clone(),
                Path(conn.to_string()),
                Some(Json(json!({ "toolkits": ["notion"] }))),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, body) = get_apps(&state, board_actor(owner2, cid), conn).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["apps"], json!([]), "other person's apps scoped out");
    }

    #[tokio::test]
    async fn composio_get_non_composio_404_composio_gateway_not_found() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GF").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_connection(
            &state,
            cid,
            json!({ "sourceTemplateKey": "arcade", "url": "https://api.arcade.dev/mcp" }),
        )
        .await;
        let (status, _, body) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Composio gateway not found");
    }

    #[tokio::test]
    async fn composio_get_read_only_no_upstream_no_writes() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "GG").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = get_apps(&state, actor.clone(), conn).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(fake.call_count(), 0, "GET never calls upstream");
        let syncs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_connection_app_syncs WHERE connection_id = ?",
        )
        .bind(conn.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count");
        assert_eq!(syncs, 0, "GET writes nothing");
    }

    #[tokio::test]
    async fn composio_get_interrupted_and_stored_error_texts() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GH").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        let lease = Uuid::now_v7();
        let acquired = state
            .store
            .acquire_app_sync_lease(
                cid,
                conn,
                &responsible,
                &key,
                lease,
                "2026-06-01T12:00:00.000Z",
                false,
            )
            .await
            .expect("acquire")
            .expect("lease");
        // Backdate the lease so it reads interrupted.
        sqlx::query("UPDATE tool_connection_app_syncs SET updated_at = '2026-06-01T12:00:00.000Z' WHERE id = ?")
            .bind(acquired.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("backdate");
        let (_, _, body) = get_apps(&state, actor.clone(), conn).await;
        assert_eq!(body["sync"]["status"], "error", "{body}");
        assert_eq!(
            body["sync"]["error"],
            "App checks were interrupted. Refresh to try again."
        );
        // Stored error text differs.
        sqlx::query(
            "UPDATE tool_connection_app_syncs SET status = 'error', updated_at = ? WHERE id = ?",
        )
        .bind(stamp_now())
        .bind(acquired.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("mark error");
        let (_, _, body) = get_apps(&state, actor, conn).await;
        assert_eq!(
            body["sync"]["error"],
            "Couldn\u{2019}t finish checking Composio apps. Refresh to try again."
        );
    }

    #[tokio::test]
    async fn composio_get_cache_control_private_no_store() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "GI").await;
        let owner = member(&state, cid, "owner", "GOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        let (status, headers, _) = get_apps(&state, board_actor(owner, cid), conn).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
    }
}

#[cfg(test)]
mod s4_tests {
    use super::s3_tests::*;
    use super::*;

    async fn post_sync(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        body: Option<Json<Value>>,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(sync_apps(State(state.clone()), actor, Path(conn.to_string()), body).await).await
    }

    async fn refresh(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(
            refresh_apps(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn composio_sync_success_batches_of_32_upserts_connected() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SA").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = post_sync(
            &state,
            actor.clone(),
            conn,
            Some(Json(json!({ "force": true }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "ready", "{body}");
        let total = body["sync"]["total"].as_i64().expect("total");
        assert!(total > 1500, "full catalog sync total={total}");
        assert_eq!(body["sync"]["checked"], total);
        assert_eq!(body["sync"]["failed"], 0);
        assert_eq!(
            fake.call_count(),
            ((total + 31) / 32) as usize,
            "batches of 32"
        );
        let apps = body["apps"].as_array().expect("apps");
        let notion = apps
            .iter()
            .find(|app| app["toolkit"] == "notion")
            .expect("notion app");
        assert_eq!(notion["status"], "connected");
        assert_eq!(notion["accounts"][0]["id"], "a1");
    }

    #[tokio::test]
    async fn composio_sync_partial_failure_retains_stale_counts_failed() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SB").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        state
            .store
            .upsert_app_snapshot(
                cid,
                conn,
                &responsible,
                &key,
                "notion",
                "connected",
                r#"[{"id":"a1","alias":"Me","status":"ACTIVE","isDefault":true}]"#,
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("seed snapshot");
        *fake.fail_toolkit.lock().expect("failtk") = Some("notion".to_string());
        let (status, _, _) = post_sync(
            &state,
            actor.clone(),
            conn,
            Some(Json(json!({ "force": true }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "error", "{body}");
        assert!(body["sync"]["failed"].as_i64().expect("failed") >= 1);
        let apps = body["apps"].as_array().expect("apps");
        let notion = apps
            .iter()
            .find(|app| app["toolkit"] == "notion")
            .expect("notion retained");
        assert_eq!(notion["accounts"][0]["id"], "a1", "stale accounts retained");
        assert!(notion["errorAt"].as_str().is_some(), "error stamped");
    }

    #[tokio::test]
    async fn composio_sync_catch_stamps_only_cutoff_rows() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SC").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        state
            .store
            .upsert_app_snapshot(
                cid,
                conn,
                &responsible,
                &key,
                "notion",
                "connected",
                r#"[{"id":"a1"}]"#,
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("seed old");
        state
            .store
            .upsert_app_snapshot(
                cid,
                conn,
                &responsible,
                &key,
                "slack",
                "connected",
                r#"[{"id":"a2"}]"#,
                "2999-01-01T00:00:00.000Z",
            )
            .await
            .expect("seed future");
        *fake.http_fail_next.lock().expect("fail") = Some(500);
        let (status, _, _) = post_sync(
            &state,
            actor.clone(),
            conn,
            Some(Json(json!({ "force": true }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "error", "{body}");
        let apps = body["apps"].as_array().expect("apps");
        let notion = apps
            .iter()
            .find(|a| a["toolkit"] == "notion")
            .expect("notion");
        assert!(notion["errorAt"].as_str().is_some(), "old row stamped");
        let slack = apps
            .iter()
            .find(|a| a["toolkit"] == "slack")
            .expect("slack");
        assert_eq!(slack["errorAt"], Value::Null, "future row untouched");
    }

    #[tokio::test]
    async fn composio_sync_disconnect_empties_accounts_not_connected_never_prunes() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SD").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, body) = refresh(
            &state,
            actor.clone(),
            conn,
            json!({ "toolkits": ["notion"] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        fake.set_accounts("notion", vec![]);
        let (status, _, body) =
            refresh(&state, actor, conn, json!({ "toolkits": ["notion"] })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let apps = body["apps"].as_array().expect("apps");
        let notion = apps
            .iter()
            .find(|a| a["toolkit"] == "notion")
            .expect("row retained");
        assert_eq!(notion["status"], "not_connected");
        assert_eq!(notion["accounts"], json!([]));
    }

    #[tokio::test]
    async fn composio_sync_repeated_force_does_not_steal_fresh_lease() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SE").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        state
            .store
            .acquire_app_sync_lease(
                cid,
                conn,
                &responsible,
                &key,
                Uuid::now_v7(),
                &stamp_now(),
                false,
            )
            .await
            .expect("acquire")
            .expect("lease");
        let (status, _, body) =
            post_sync(&state, actor, conn, Some(Json(json!({ "force": true })))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sync"]["status"], "syncing");
        assert_eq!(fake.call_count(), 0, "force does not steal a fresh lease");
    }

    #[tokio::test]
    async fn composio_sync_ttl_skip_and_expired_lease_reclaim() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SF").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = post_sync(
            &state,
            actor.clone(),
            conn,
            Some(Json(json!({ "force": true }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor.clone(), conn).await;
        assert_eq!(body["sync"]["status"], "ready");
        let calls = fake.call_count();
        let (status, _, body) = post_sync(&state, actor.clone(), conn, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sync"]["status"], "ready");
        assert_eq!(fake.call_count(), calls, "within TTL no new enumeration");
        sqlx::query(
            "UPDATE tool_connection_app_syncs SET last_completed_at = '2000-01-01T00:00:00.000Z' WHERE connection_id = ?",
        )
        .bind(conn.to_string())
        .execute(state.store.pool())
        .await
        .expect("backdate completion");
        let (status, _, _) = post_sync(&state, actor.clone(), conn, None).await;
        assert_eq!(status, StatusCode::OK);
        let body = poll_settled(&state, actor, conn).await;
        assert_eq!(body["sync"]["status"], "ready");
        assert!(fake.call_count() > calls, "expired TTL re-enumerates");
    }

    #[tokio::test]
    async fn composio_sync_deadline_exceeded_finishes_error() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SG").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        let started_at = stamp_minus_minutes(&stamp_now(), 5).expect("started_at");
        let lease = state
            .store
            .acquire_app_sync_lease(
                cid,
                conn,
                &responsible,
                &key,
                Uuid::now_v7(),
                &started_at,
                false,
            )
            .await
            .expect("acquire")
            .expect("lease");
        run_sync_job(
            state.clone(),
            conn,
            actor,
            responsible.clone(),
            key.clone(),
            lease,
            vec!["notion".to_string()],
            started_at,
        )
        .await;
        let sync = state
            .store
            .get_app_sync(cid, conn, &responsible, &key)
            .await
            .expect("get sync")
            .expect("row");
        assert_eq!(sync.status, "error");
        assert_eq!(
            fake.call_count(),
            0,
            "deadline fires before the first batch"
        );
    }

    #[tokio::test]
    async fn composio_sync_gateway_gates_422_first_connect_and_refresh_actions() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "SH").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        let actor = board_actor(owner, cid);
        // No catalog entry yet.
        let (status, _, body) = post_sync(&state, actor.clone(), conn, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Refresh your Composio gateway's actions before configuring this app"
        );
        seed_catalog_entry(&state, cid, conn).await;
        sqlx::query("UPDATE tool_connections SET enabled = 0 WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("disable");
        let (status, _, body) = post_sync(&state, actor, conn, None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "Connect your Composio gateway first");
    }

    #[tokio::test]
    async fn composio_sync_other_user_isolated_no_grants_created() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake).await;
        let cid = seed_company(&state, "SI").await;
        let owner1 = member(&state, cid, "owner", "SOwner1").await;
        let owner2 = member(&state, cid, "owner", "SOwner2").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = refresh(
            &state,
            board_actor(owner1, cid),
            conn,
            json!({ "toolkits": ["notion"] }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (_, _, body) = get_apps(&state, board_actor(owner2, cid), conn).await;
        assert_eq!(body["apps"], json!([]));
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connection_grants")
            .fetch_one(state.store.pool())
            .await
            .expect("grants");
        assert_eq!(grants, 0, "sync creates no grants");
        let connections: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_connections")
            .fetch_one(state.store.pool())
            .await
            .expect("connections");
        assert_eq!(connections, 1, "sync creates no connections");
    }

    #[tokio::test]
    async fn composio_sync_credential_drift_aborts() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "SJ").await;
        let owner = member(&state, cid, "owner", "SOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let secret_id = crate::routes_tool_machine_signin::vault_write(
            &state,
            cid,
            conn,
            "headers.x-api-key",
            "v1",
            &responsible,
        )
        .await
        .expect("secret");
        state
            .store
            .update_tool_connection(
                cid,
                conn,
                &paperclip_db::ToolConnectionPatch {
                    credential_secret_refs: Some(
                        json!([{ "secretId": secret_id.to_string(), "configPath": "headers.x-api-key" }])
                            .to_string(),
                    ),
                    ..Default::default()
                },
            )
            .await
            .expect("patch refs");
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key_v1 = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key v1");
        let lease = state
            .store
            .acquire_app_sync_lease(
                cid,
                conn,
                &responsible,
                &key_v1,
                Uuid::now_v7(),
                &stamp_now(),
                false,
            )
            .await
            .expect("acquire")
            .expect("lease");
        // Rotate the secret: the gateway key drifts from the
        // lease key before any batch runs.
        crate::routes_tool_machine_signin::vault_write(
            &state,
            cid,
            conn,
            "headers.x-api-key",
            "v2-rotated",
            &responsible,
        )
        .await
        .expect("rotate");
        run_sync_job(
            state.clone(),
            conn,
            actor,
            responsible.clone(),
            key_v1.clone(),
            lease,
            vec!["notion".to_string()],
            stamp_now(),
        )
        .await;
        let sync = state
            .store
            .get_app_sync(cid, conn, &responsible, &key_v1)
            .await
            .expect("get sync")
            .expect("row");
        assert_eq!(sync.status, "error", "drift aborts the job");
        assert_eq!(fake.call_count(), 0, "no batch ran after drift");
    }
}

#[cfg(test)]
mod s5s6_tests {
    use super::s3_tests::*;
    use super::*;
    use paperclip_db::NewToolAccessAuditEvent;

    async fn refresh(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(
            refresh_apps(
                State(state.clone()),
                actor,
                Path(conn.to_string()),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn setup(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        toolkit: &str,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(
            setup_app(
                State(state.clone()),
                actor,
                Path((conn.to_string(), toolkit.to_string())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn accounts(
        state: &AppState,
        actor: Actor,
        conn: Uuid,
        toolkit: &str,
        body: Value,
    ) -> (StatusCode, axum::http::HeaderMap, Value) {
        respond(
            manage_account(
                State(state.clone()),
                actor,
                Path((conn.to_string(), toolkit.to_string())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn seed_cached_snapshot(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        actor: &Actor,
        responsible: &str,
        toolkit: &str,
    ) {
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(state, &row, actor, responsible)
            .await
            .expect("key");
        state
            .store
            .upsert_app_snapshot(
                cid,
                conn,
                responsible,
                &key,
                toolkit,
                "connected",
                r#"[{"id":"a1","alias":"Me","status":"ACTIVE","isDefault":true}]"#,
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("seed snapshot");
    }

    async fn seed_setup_audit(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        actor_id: &str,
        toolkit: &str,
    ) {
        state
            .store
            .insert_audit_event(
                cid,
                &NewToolAccessAuditEvent {
                    gateway_id: None,
                    gateway_token_id: None,
                    gateway_public_id: None,
                    client_name: None,
                    correlation_id: None,
                    connection_id: Some(conn),
                    catalog_entry_id: None,
                    actor_type: "user".to_string(),
                    actor_id: Some(actor_id.to_string()),
                    action: "tool_connection.upstream_app_setup".to_string(),
                    outcome: "success".to_string(),
                    reason_code: None,
                    details: json!({ "toolkit": toolkit, "action": "start", "status": "connected" }),
                },
            )
            .await
            .expect("audit seed");
    }

    #[tokio::test]
    async fn composio_refresh_requested_union_cached_union_audit128() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "RA").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        seed_cached_snapshot(&state, cid, conn, &actor, &owner.to_string(), "slack").await;
        seed_setup_audit(&state, cid, conn, &owner.to_string(), "gmail").await;
        let (status, _, body) =
            refresh(&state, actor, conn, json!({ "toolkits": ["notion"] })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut names = fake.toolkit_sequence();
        names.sort();
        assert_eq!(names, vec!["gmail", "notion", "slack"]);
    }

    #[tokio::test]
    async fn composio_refresh_empty_uses_known_set_not_full_catalog() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "RB").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        seed_cached_snapshot(&state, cid, conn, &actor, &owner.to_string(), "notion").await;
        let (status, _, body) = refresh(&state, actor, conn, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(fake.toolkit_sequence(), vec!["notion"], "known set only");
    }

    #[tokio::test]
    async fn composio_refresh_bad_toolkit_404_before_gateway_422() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "RC").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        // Deliberately NO catalog entry: catalog 404 must win over 422.
        let (status, _, body) = refresh(
            &state,
            board_actor(owner, cid),
            conn,
            json!({ "toolkits": ["nope-tk-xyz"] }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "This Composio app is not in the catalog");
    }

    #[tokio::test]
    async fn composio_refresh_first_failure_aborts_prior_batches_persisted() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        *fake.fail_toolkit.lock().expect("failtk") = Some("github".to_string());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "RD").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, body) = refresh(
            &state,
            actor.clone(),
            conn,
            json!({ "toolkits": ["notion", "github"] }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (_, _, body) = get_apps(&state, actor, conn).await;
        let apps = body["apps"].as_array().expect("apps");
        let notion = apps
            .iter()
            .find(|a| a["toolkit"] == "notion")
            .expect("notion persisted");
        assert_eq!(notion["status"], "connected");
    }

    #[tokio::test]
    async fn composio_refresh_touches_no_lease() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "RE").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let responsible = owner.to_string();
        let row = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let key = credential_key(&state, &row, &actor, &responsible)
            .await
            .expect("key");
        let lease = state
            .store
            .acquire_app_sync_lease(
                cid,
                conn,
                &responsible,
                &key,
                Uuid::now_v7(),
                "2026-06-01T12:00:00.000Z",
                false,
            )
            .await
            .expect("acquire")
            .expect("lease");
        state
            .store
            .finish_app_sync(
                lease.id,
                lease.lease_id,
                "ready",
                1,
                1,
                0,
                Some("2026-06-01T12:00:00.000Z"),
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("finish");
        let before = state
            .store
            .get_app_sync(cid, conn, &responsible, &key)
            .await
            .expect("get")
            .expect("row");
        let (status, _, body) =
            refresh(&state, actor, conn, json!({ "toolkits": ["notion"] })).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let after = state
            .store
            .get_app_sync(cid, conn, &responsible, &key)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(after.updated_at, before.updated_at, "lease row untouched");
        assert_eq!(after.status, "ready");
    }

    #[tokio::test]
    async fn composio_refresh_validation_bounds_extra_key_oversize_toolkit() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "RF").await;
        let owner = member(&state, cid, "owner", "ROwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        for bad in [
            json!({ "toolkits": vec!["x"; 65] }),
            json!({ "toolkits": ["x".repeat(201)] }),
            json!({ "toolkits": [], "bogus": true }),
        ] {
            let (status, _, body) = refresh(&state, actor.clone(), conn, bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
    }

    #[tokio::test]
    async fn composio_setup_start_list_then_add_returns_trusted_link() {
        let fake = Arc::new(FakeMcp::new());
        *fake.add_body.lock().expect("add") = json!({
            "notion": { "redirect_url": "https://connect.composio.dev/link/xyz" }
        });
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TA").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "start" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "authorization_required");
        assert_eq!(
            body["authorizationUrl"],
            "https://connect.composio.dev/link/xyz"
        );
        assert_eq!(fake.action_sequence(), vec!["list", "add"]);
        let audits: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE action = 'tool_connection.upstream_app_setup'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("audits");
        assert_eq!(audits, 1);
    }

    #[tokio::test]
    async fn composio_setup_start_missing_link_422_code_composio_sign_in_link_missing() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "TB").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "start" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Composio did not return a sign-in link for this app. Manage it in Composio to check its setup requirements."
        );
    }

    #[tokio::test]
    async fn composio_setup_start_connected_idempotent_no_second_add() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TC").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "start" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "connected");
        assert_eq!(
            fake.action_sequence(),
            vec!["list"],
            "no add when already connected"
        );
    }

    #[tokio::test]
    async fn composio_setup_status_list_only() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TD").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "status" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "not_connected");
        assert_eq!(fake.action_sequence(), vec!["list"]);
    }

    #[tokio::test]
    async fn composio_setup_complete_not_connected_409() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "TE").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "complete" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Finish connecting this app in Composio, then check again"
        );
    }

    #[tokio::test]
    async fn composio_setup_complete_gateway_inactive_409() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TF").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let pool = state.store.pool().clone();
        let hook_conn = conn;
        *fake.hook.lock().expect("hook") = Some(Arc::new(move || {
            let pool2 = pool.clone();
            Box::pin(async move {
                let _ = sqlx::query("UPDATE tool_connections SET enabled = 0 WHERE id = ?")
                    .bind(hook_conn.to_string())
                    .execute(&pool2)
                    .await;
            })
        }));
        let (status, _, body) = setup(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "complete" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "The gateway is no longer active. Restore it before connecting this app."
        );
    }

    #[tokio::test]
    async fn composio_accounts_add_active_still_returns_link() {
        let fake = Arc::new(FakeMcp::new());
        *fake.add_body.lock().expect("add") = json!({
            "notion": {
                "status": "ACTIVE",
                "redirect_url": "https://connect.composio.dev/link/still",
            }
        });
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TG").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = accounts(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "add" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "authorization_required");
        assert_eq!(
            body["authorizationUrl"],
            "https://connect.composio.dev/link/still"
        );
        assert_eq!(fake.action_sequence(), vec!["add"], "add has no pre-list");
    }

    #[tokio::test]
    async fn composio_accounts_add_missing_or_untrusted_link_422_no_audit() {
        let fake = Arc::new(FakeMcp::new());
        *fake.add_body.lock().expect("add") = json!({
            "notion": { "redirect_url": "https://evil.example/link/x" }
        });
        let state = local_state(fake).await;
        let cid = seed_company(&state, "TH").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = accounts(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "add" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Composio did not return a sign-in link. Check the app in Composio."
        );
        let failures: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE action = 'tool_connection.upstream_account_add' AND outcome = 'failure'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("failures");
        assert_eq!(failures, 0, "link-missing writes no audit");
    }

    #[tokio::test]
    async fn composio_accounts_rename_remove_prelist_404() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TI").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = accounts(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "rename", "accountId": "gone", "alias": "New" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["error"],
            "This account is no longer available in the selected Composio app"
        );
        assert_eq!(
            fake.action_sequence(),
            vec!["list"],
            "no mutation after pre-list 404"
        );
    }

    #[tokio::test]
    async fn composio_accounts_rename_remove_postlist_unconfirmed_409() {
        let fake = Arc::new(FakeMcp::new());
        fake.set_accounts("notion", vec![active_account("a1")]);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TJ").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = accounts(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "rename", "accountId": "a1", "alias": "Renamed" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Composio has not confirmed this change. Refresh the accounts before trying again."
        );
        assert_eq!(fake.action_sequence(), vec!["list", "rename", "list"]);
    }

    #[tokio::test]
    async fn composio_accounts_mutation_never_retried_on_400() {
        let fake = Arc::new(FakeMcp::new());
        *fake.http_fail_next.lock().expect("fail") = Some(400);
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TK").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let (status, _, body) = accounts(
            &state,
            board_actor(owner, cid),
            conn,
            "notion",
            json!({ "action": "add" }),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        assert_eq!(fake.call_count(), 1, "mutation never retried");
        let failures: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE action = 'tool_connection.upstream_account_add' AND outcome = 'failure' AND reason_code = 'provider_unconfirmed'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("failures");
        assert_eq!(
            failures, 1,
            "manage() throw writes provider_unconfirmed audit"
        );
    }

    #[tokio::test]
    async fn composio_setup_accounts_bad_input_strict_and_catalog_404() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid = seed_company(&state, "TL").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        let (status, _, _) = setup(
            &state,
            actor.clone(),
            conn,
            "notion",
            json!({ "action": "bogus" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, body) = setup(
            &state,
            actor.clone(),
            conn,
            "nope-tk-xyz",
            json!({ "action": "status" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "This Composio app is not in the catalog");
        let (status, _, _) = accounts(
            &state,
            actor,
            conn,
            "notion",
            json!({ "action": "add", "extra": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn composio_setup_accounts_other_company_masked_and_other_person_refused() {
        let fake = Arc::new(FakeMcp::new());
        let state = local_state(fake).await;
        let cid_a = seed_company(&state, "TM").await;
        let cid_b = seed_company(&state, "TN").await;
        let owner_a = member(&state, cid_a, "owner", "TOwnerA").await;
        let plain_b = member(&state, cid_b, "member", "TPlainB").await;
        let conn_b = seed_connection(&state, cid_b, composio_config()).await;
        seed_catalog_entry(&state, cid_b, conn_b).await;
        let (status, _, body) = setup(
            &state,
            board_actor(owner_a, cid_a),
            conn_b,
            "notion",
            json!({ "action": "status" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection management resource not found");
        let (status, _, body) = accounts(
            &state,
            board_actor(plain_b, cid_b),
            conn_b,
            "notion",
            json!({ "action": "add" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only a connection manager can configure apps and grant agent access"
        );
    }

    #[tokio::test]
    async fn composio_accounts_repeated_add_calls_upstream_each_time_not_idempotent() {
        let fake = Arc::new(FakeMcp::new());
        *fake.add_body.lock().expect("add") = json!({
            "notion": { "redirect_url": "https://connect.composio.dev/link/again" }
        });
        let state = local_state(fake.clone()).await;
        let cid = seed_company(&state, "TO").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let actor = board_actor(owner, cid);
        for _ in 0..2 {
            let (status, _, body) = accounts(
                &state,
                actor.clone(),
                conn,
                "notion",
                json!({ "action": "add" }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
        }
        assert_eq!(fake.action_sequence(), vec!["add", "add"]);
    }

    #[tokio::test]
    async fn composio_setup_accounts_create_no_grants_or_config_writes() {
        let fake = Arc::new(FakeMcp::new());
        *fake.add_body.lock().expect("add") = json!({
            "notion": { "redirect_url": "https://connect.composio.dev/link/xyz" }
        });
        let state = local_state(fake).await;
        let cid = seed_company(&state, "TP").await;
        let owner = member(&state, cid, "owner", "TOwner").await;
        let conn = seed_connection(&state, cid, composio_config()).await;
        seed_catalog_entry(&state, cid, conn).await;
        let before = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        let actor = board_actor(owner, cid);
        let (status, _, _) = setup(
            &state,
            actor.clone(),
            conn,
            "notion",
            json!({ "action": "start" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) =
            accounts(&state, actor, conn, "notion", json!({ "action": "add" })).await;
        assert_eq!(status, StatusCode::OK);
        let grants: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM connection_grants")
            .fetch_one(state.store.pool())
            .await
            .expect("grants");
        assert_eq!(grants, 0);
        let after = state
            .store
            .get_tool_connection_by_id(conn)
            .await
            .expect("load")
            .expect("row");
        assert_eq!(after.config, before.config, "no config writes");
        assert_eq!(after.credential_secret_refs, before.credential_secret_refs);
    }
}
