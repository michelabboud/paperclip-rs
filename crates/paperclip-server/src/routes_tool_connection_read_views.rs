//! Tool connection read views (W3-24a): company examples +
//! tool icons over the 0054/0057/0077/0079 substrate.
//!
//! Review-counts + usage landed in W3-24b over the W3-22 tables
//! plus the minimal 0089 `connection_token_issuances` substrate
//! (full token-broker columns land with W3-10). Icon references
//! are returned as stored metadata only — this module never
//! fetches a URL or reads a file path.
//!
//! Visibility (plan-frozen hardening over TS): drafts are visible
//! to creator or `tools:manage_connections` managers; `per_user`
//! credential-policy connections require the creator or the
//! caller's own active personal grant — managers and instance
//! administrators cannot borrow another person's grant.

use base64::Engine as _;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use axum::Json;
use axum::extract::rejection::QueryRejection;
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::routing::get;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::effective_grant_keys;
use crate::routes_issues::board_user_id;
use paperclip_db::{ToolConnectionReadTarget, ToolIconRow};

const EXAMPLE_APPLICATION_KEY: &str = "paperclip.examples.safe-read-only-todo-kv";
const EXAMPLE_CONNECTION_NAME: &str = "Paperclip example: Safe read-only Todo / KV";
const EXAMPLE_PROFILE_KEY: &str = "paperclip.examples.safe-read-only-todo-kv.profile";
const EXAMPLE_BLOCKER: &str =
    "Local stdio examples require a trusted MCP runtime host in authenticated public deployments.";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/tools/examples", get(list_examples))
        .route("/api/companies/{cid}/tool-icons", get(list_tool_icons))
        .route(
            "/api/tool-connections/{connection_id}/review-counts",
            get(review_counts),
        )
        .route(
            "/api/tool-connections/{connection_id}/usage",
            get(connection_usage),
        )
}

/// Draft + per-user visibility for read views (plan rules).
async fn can_read_connection(
    state: &AppState,
    actor: &Actor,
    row: &ToolConnectionReadTarget,
) -> Result<bool, ApiError> {
    let viewer = board_user_id(actor);
    let is_creator = row.created_by_user_id.as_deref() == Some(viewer.as_str());
    if row.status == "draft" && !is_creator {
        let keys = effective_grant_keys(state, actor, row.company_id).await?;
        if !keys.contains("tools:manage_connections") {
            return Ok(false);
        }
    }
    if row.credential_policy == "per_user" {
        return Ok(is_creator
            || state
                .store
                .has_active_personal_tool_grant(row.company_id, row.id, &viewer)
                .await?);
    }
    Ok(true)
}

async fn company_gate(state: &AppState, actor: &Actor, raw_cid: &str) -> Result<Uuid, ApiError> {
    let cid = Uuid::parse_str(raw_cid).map_err(|_| ApiError::not_found("company not found"))?;
    actor.require_company(cid)?;
    actor.require_board()?;
    match state.store.get_company(cid).await {
        Ok(_) => Ok(cid),
        Err(paperclip_db::StoreError::NotFound(_)) => {
            Err(ApiError::not_found("resource not found"))
        }
        Err(other) => Err(other.into()),
    }
}

fn example_tools() -> Vec<Value> {
    [
        ("list_items", "List synthetic todo items.", "read", true),
        (
            "create_item",
            "Create a synthetic todo item.",
            "write",
            false,
        ),
        (
            "mark_done",
            "Mark a synthetic todo item done.",
            "write",
            false,
        ),
        (
            "delete_item",
            "Delete a synthetic todo item.",
            "destructive",
            false,
        ),
        ("get_value", "Read a synthetic KV value.", "read", true),
        ("set_value", "Write a synthetic KV value.", "write", false),
    ]
    .iter()
    .map(|(name, description, risk_level, read_only)| {
        json!({
            "name": name,
            "description": description,
            "riskLevel": risk_level,
            "readOnly": read_only,
        })
    })
    .collect()
}

async fn list_examples(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid).await?;
    let rows = state
        .store
        .get_tool_example_install_ids(
            cid,
            EXAMPLE_APPLICATION_KEY,
            EXAMPLE_CONNECTION_NAME,
            EXAMPLE_PROFILE_KEY,
        )
        .await?;
    let (mut application_id, mut connection_id, mut profile_id, mut binding_id) = (
        rows.application_id,
        rows.connection.as_ref().map(|c| c.id),
        rows.profile_id,
        rows.profile_binding_id,
    );
    let mut installed = application_id.is_some()
        && connection_id.is_some()
        && profile_id.is_some()
        && binding_id.is_some();
    if let Some(connection) = &rows.connection {
        if !can_read_connection(&state, &actor, connection).await? {
            application_id = None;
            connection_id = None;
            profile_id = None;
            binding_id = None;
            installed = false;
        } else if connection.status == "archived" || rows.profile_archived {
            installed = false;
        }
    } else {
        installed = false;
    }
    let blocker =
        if !state.config.is_local_trusted() && state.config.deployment_exposure == "public" {
            EXAMPLE_BLOCKER
        } else {
            ""
        };
    let can_install = blocker.is_empty();
    Ok(Json(json!({
        "examples": [{
            "id": "safe-read-only-todo-kv",
            "title": "Safe read-only Todo / KV fixture",
            "description": "Installs a deterministic local MCP fixture and grants only its read-only catalog entries.",
            "fixture": {
                "transport": "local_stdio",
                "templateId": "paperclip.synthetic-todo-kv",
                "available": true,
                "tools": example_tools(),
            },
            "safeDefaultProfile": {
                "profileKey": EXAMPLE_PROFILE_KEY,
                "name": "Example safe read-only tools",
                "defaultAction": "deny",
                "allowedToolNames": ["list_items", "get_value"],
            },
            "install": {
                "installed": installed,
                "canInstall": can_install,
                "reason": if can_install { Value::Null } else { json!(blocker) },
                "applicationId": application_id,
                "connectionId": connection_id,
                "profileId": profile_id,
                "profileBindingId": binding_id,
            },
        }],
    }))
    .into_response())
}

// -- icons ---------------------------------------------------------------------

fn slug_segment(value: &str, fallback: &str) -> String {
    let mut out = String::new();
    let mut last_dash = true; // suppresses leading dashes (trim + run-collapse)
    for ch in value.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    let sliced: String = out.chars().take(64).collect();
    let sliced = sliced.trim_end_matches('-');
    if sliced.is_empty() {
        fallback.to_owned()
    } else {
        sliced.to_owned()
    }
}

fn assigned_name_part(value: &str) -> String {
    let mut out = String::new();
    let mut last_underscore = true;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch);
            last_underscore = false;
        } else if !last_underscore {
            out.push('_');
            last_underscore = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

fn tool_icon_names(row: &ToolIconRow) -> (String, String) {
    let prefix = if row.transport == "rest_api" || row.transport == "plugin" {
        "app"
    } else {
        "mcp"
    };
    let peer_namespace = serde_json::from_str::<Value>(&row.config)
        .ok()
        .and_then(|config| {
            config
                .get("paperclipPeerToolNamespace")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(ToOwned::to_owned)
        });
    let source = peer_namespace
        .or_else(|| row.application_key.clone())
        .unwrap_or_else(|| row.connection_name.clone());
    let source = if source.is_empty() {
        row.application_name.clone()
    } else {
        source
    };
    let id8: String = row
        .connection_id
        .simple()
        .to_string()
        .chars()
        .take(8)
        .collect();
    let gateway = format!(
        "{prefix}.{}-{id8}:{}",
        slug_segment(&source, "mcp"),
        slug_segment(&row.tool_name, "tool")
    );
    let (left_raw, right_raw) = match gateway.rfind(':') {
        Some(index) => (&gateway[..index], &gateway[index + 1..]),
        None => (gateway.as_str(), ""),
    };
    let left_sanitized = assigned_name_part(left_raw);
    let left: String = left_sanitized.chars().take(20).collect();
    let left = if left.is_empty() {
        "tool"
    } else {
        left.as_str()
    };
    let right_sanitized = assigned_name_part(right_raw);
    let right_chars: Vec<char> = right_sanitized.chars().collect();
    let right: String = if right_chars.is_empty() {
        "action".to_owned()
    } else {
        let skip = right_chars.len().saturating_sub(26);
        right_chars[skip..].iter().collect()
    };
    let digest: String = Sha256::digest(gateway.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>()
        .chars()
        .take(12)
        .collect();
    let native = format!("app_{left}_{right}_{digest}");
    (gateway, native)
}

const RASTER_MIME_TYPES: [&str; 6] = [
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/x-icon",
    "image/vnd.microsoft.icon",
];

fn sanitize_icon_src(src: &str, mime_type: Option<&str>) -> Option<String> {
    let trimmed = src.trim();
    if trimmed.len() > 32768 && trimmed.to_lowercase().starts_with("data:") {
        return None;
    }
    if let Some(rest) = trimmed.to_lowercase().strip_prefix("data:") {
        let _ = rest;
        let comma = trimmed.find(',')?;
        let header = &trimmed[..comma];
        let mut parts = header.split(';');
        let media = parts.next()?.to_lowercase();
        let media = media.strip_prefix("data:")?;
        if !RASTER_MIME_TYPES.contains(&media) {
            return None;
        }
        if let Some(declared) = mime_type
            && declared != media
        {
            return None;
        }
        let payload = &trimmed[comma + 1..];
        if payload.is_empty() {
            return None;
        }
        base64::engine::general_purpose::STANDARD
            .decode(payload)
            .ok()?;
        return Some(trimmed.to_owned());
    }
    if trimmed.len() > 2048 {
        return None;
    }
    let url = reqwest::Url::parse(trimmed).ok()?;
    if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    if url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let path = url.path().to_lowercase();
    if path.ends_with(".svg") || path.ends_with(".svgz") {
        return None;
    }
    Some(trimmed.to_owned())
}

fn size_valid(size: &str) -> bool {
    if size.eq_ignore_ascii_case("any") {
        return true;
    }
    let Some((width, height)) = size.split_once(['x', 'X']) else {
        return false;
    };
    let digits =
        |part: &str| (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_digit());
    digits(width) && digits(height)
}

fn safe_tool_icons(raw: &str) -> Vec<Value> {
    let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in &items {
        if out.len() >= 4 {
            break;
        }
        let Some(object) = item.as_object() else {
            continue;
        };
        let mime_type = match object.get("mimeType") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => {
                let normalized = text.trim().to_lowercase();
                if normalized.is_empty() {
                    None
                } else if RASTER_MIME_TYPES.contains(&normalized.as_str()) {
                    Some(normalized)
                } else {
                    continue;
                }
            }
            Some(_) => continue,
        };
        let Some(src_raw) = object.get("src").and_then(Value::as_str) else {
            continue;
        };
        let Some(src) = sanitize_icon_src(src_raw, mime_type.as_deref()) else {
            continue;
        };
        let sizes: Vec<Value> = match object.get("sizes") {
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(|v| v.as_str())
                .filter(|text| size_valid(text))
                .take(8)
                .map(|text| json!(text))
                .collect(),
            _ => Vec::new(),
        };
        let theme = match object.get("theme").and_then(Value::as_str) {
            Some("light") => json!("light"),
            Some("dark") => json!("dark"),
            _ => Value::Null,
        };
        out.push(json!({
            "src": src,
            "mimeType": mime_type,
            "sizes": if sizes.is_empty() { Value::Null } else { Value::Array(sizes) },
            "theme": theme,
        }));
    }
    out
}

async fn list_tool_icons(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid).await?;
    let targets = state.store.list_tool_connection_read_targets(cid).await?;
    let mut visible_ids = Vec::new();
    for target in &targets {
        if can_read_connection(&state, &actor, target).await? {
            visible_ids.push(target.id);
        }
    }
    let rows = state.store.list_tool_icon_rows(cid, &visible_ids).await?;
    let mut icons = Vec::new();
    for row in &rows {
        let safe = safe_tool_icons(&row.icons);
        if safe.is_empty() {
            continue;
        }
        let (gateway, native) = tool_icon_names(row);
        icons.push(json!({
            "gatewayToolName": gateway,
            "nativeToolName": native,
            "icons": safe,
        }));
    }
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::header::HeaderValue::from_static("private, max-age=300"),
    );
    Ok((headers, Json(json!({ "icons": icons }))).into_response())
}

/// Single-connection admission (W3-24b): parse, load, masked
/// company fence, board gate, then draft/personal visibility.
/// Every miss answers the same 404 body.
async fn connection_gate(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<ToolConnectionReadTarget, ApiError> {
    let not_found = || ApiError::not_found("Tool connection not found");
    let id = Uuid::parse_str(raw_id).map_err(|_| not_found())?;
    let target = state
        .store
        .get_tool_connection_read_target(id)
        .await?
        .ok_or_else(&not_found)?;
    if actor.require_company(target.company_id).is_err() {
        return Err(not_found());
    }
    actor.require_board()?;
    if !can_read_connection(state, actor, &target).await? {
        return Err(not_found());
    }
    Ok(target)
}

async fn review_counts(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> Result<Response, ApiError> {
    let target = connection_gate(&state, &actor, &connection_id).await?;
    match state
        .store
        .tool_connection_review_counts(
            target.company_id,
            target.id,
            &crate::services::authorization::require_read_scope(&actor)?,
        )
        .await
    {
        Ok((pending, quarantined)) => Ok(Json(json!({
            "pendingActionRequestCount": pending,
            "quarantinedCatalogEntryCount": quarantined,
        }))
        .into_response()),
        Err(paperclip_db::StoreError::NotFound(_)) => {
            Err(ApiError::not_found("Tool connection not found"))
        }
        Err(error) => Err(error.into()),
    }
}

const USAGE_RANGES: [(i64, &str); 2] = [(7, "7d"), (30, "30d")];
const ISSUANCE_OUTCOMES: [&str; 6] = [
    "success",
    "denied",
    "rate_limited",
    "use_env_lease",
    "upstream_error",
    "failure",
];
const ISSUANCE_PATHS: [&str; 3] = ["exchange", "oauth_access", "static"];
const RISK_LEVELS: [&str; 7] = [
    "low",
    "medium",
    "high",
    "critical",
    "read",
    "write",
    "destructive",
];

fn usage_label<'a>(value: Option<&'a str>, allowed: &[&str]) -> &'a str {
    match value {
        Some(text) if allowed.contains(&text) => text,
        _ => "unknown",
    }
}

fn parse_usage_range(
    query: &Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<(i64, &'static str), ApiError> {
    let bad = || ApiError::bad_request("Usage range must be 7d or 30d");
    let Ok(Query(pairs)) = query else {
        return Err(bad());
    };
    let values: Vec<&String> = pairs
        .iter()
        .filter_map(|(key, value)| (key == "range").then_some(value))
        .collect();
    match values.as_slice() {
        [] => Ok((7, "7d")),
        [value] => USAGE_RANGES
            .iter()
            .find(|(_, label)| *label == value.as_str())
            .map(|(days, label)| (*days, *label))
            .ok_or_else(bad),
        _ => Err(bad()),
    }
}

async fn connection_usage(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    query: Result<Query<Vec<(String, String)>>, QueryRejection>,
) -> Result<Response, ApiError> {
    let target = connection_gate(&state, &actor, &connection_id).await?;
    let (days, range_label) = parse_usage_range(&query)?;
    let today = time::OffsetDateTime::now_utc().date();
    let first_day = today - time::Duration::days(days - 1);
    let next_day = today + time::Duration::days(1);
    let date_text = |date: time::Date| {
        date.format(&time::macros::format_description!("[year]-[month]-[day]"))
            .unwrap_or_default()
    };
    let first_text = date_text(first_day);
    let next_text = date_text(next_day);
    let groups = state
        .store
        .tool_connection_usage_groups(target.company_id, target.id, &first_text, &next_text)
        .await?;

    let mut buckets = Vec::with_capacity(days as usize);
    for offset in 0..days {
        let date = first_day + time::Duration::days(offset);
        let date_key = date_text(date);
        let mut issuance_total: i64 = 0;
        let mut by_outcome: std::collections::BTreeMap<String, i64> = Default::default();
        let mut by_path: std::collections::BTreeMap<String, i64> = Default::default();
        for (day, outcome, path, count) in &groups.issuances {
            if *day == date_key {
                issuance_total += count;
                *by_outcome
                    .entry(usage_label(Some(outcome), &ISSUANCE_OUTCOMES).to_owned())
                    .or_default() += count;
                *by_path
                    .entry(usage_label(Some(path), &ISSUANCE_PATHS).to_owned())
                    .or_default() += count;
            }
        }
        let mut invocation_total: i64 = 0;
        let mut by_risk: std::collections::BTreeMap<String, i64> = Default::default();
        for (day, risk, count) in &groups.invocations {
            if *day == date_key {
                invocation_total += count;
                *by_risk
                    .entry(usage_label(risk.as_deref(), &RISK_LEVELS).to_owned())
                    .or_default() += count;
            }
        }
        buckets.push(json!({
            "date": date_key,
            "issuances": {
                "total": issuance_total,
                "byOutcome": by_outcome,
                "byPath": by_path,
            },
            "invocations": {
                "total": invocation_total,
                "byRiskLevel": by_risk,
            },
            "deliveries": { "received": 0, "forwarded": 0 },
        }));
    }
    Ok(Json(json!({
        "connection": { "id": target.id.to_string(), "uid": target.uid },
        "range": range_label,
        "buckets": buckets,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewToolProfile, Store};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-read-views-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new().merge(routes()).with_state(state.clone());
        (router, state)
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn request(method: Method, uri: &str, board: bool) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        if board {
            req.extensions_mut().insert(ConnectInfo(peer(1)));
        }
        req
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        app_key: Option<&str>,
        name: &str,
        status: &str,
        credential_policy: &str,
        created_by: Option<&str>,
        transport: &str,
        config: &str,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: app_key.map(ToOwned::to_owned),
                    name: "App".to_owned(),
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
            .expect("app");
        let conn_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections \
             (id, company_id, application_id, name, uid, transport, status, \
              credential_policy, created_by_user_id, config, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(name)
        .bind(format!("conn/{conn_id}"))
        .bind(transport)
        .bind(status)
        .bind(credential_policy)
        .bind(created_by)
        .bind(config)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        (app.id, conn_id)
    }

    async fn seed_catalog(
        state: &AppState,
        cid: Uuid,
        app: Option<Uuid>,
        conn: Uuid,
        name: &str,
        status: &str,
        icons: Option<&str>,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries \
             (id, company_id, application_id, connection_id, name, tool_name, \
              icons, status, version_hash, first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'vh', ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(app.map(|u| u.to_string()))
        .bind(conn.to_string())
        .bind(name)
        .bind(name)
        .bind(icons)
        .bind(status)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed catalog");
        id
    }

    #[tokio::test]
    async fn examples_static_empty_then_installed_then_archived() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "VA").await;
        let uri = format!("/api/companies/{cid}/tools/examples");
        let (status, _, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let example = &body["examples"][0];
        assert_eq!(example["id"], json!("safe-read-only-todo-kv"));
        assert_eq!(
            example["fixture"]["templateId"],
            json!("paperclip.synthetic-todo-kv")
        );
        assert_eq!(example["fixture"]["available"], json!(true));
        assert_eq!(
            example["fixture"]["tools"].as_array().expect("tools").len(),
            6
        );
        assert_eq!(
            example["safeDefaultProfile"]["allowedToolNames"],
            json!(["list_items", "get_value"])
        );
        assert_eq!(example["install"]["installed"], json!(false));
        assert_eq!(example["install"]["applicationId"], Value::Null);

        // Seed all four install rows.
        let (app_id, conn_id) = seed_connection(
            &state,
            cid,
            Some(EXAMPLE_APPLICATION_KEY),
            EXAMPLE_CONNECTION_NAME,
            "active",
            "shared",
            None,
            "local_stdio",
            "{}",
        )
        .await;
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: EXAMPLE_PROFILE_KEY.to_owned(),
                    name: "Example safe read-only tools".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("profile");
        sqlx::query(
            "INSERT INTO tool_profile_bindings \
             (id, company_id, profile_id, target_type, target_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(profile.id.to_string())
        .bind(cid.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("binding");
        let (status, _, body) = send(router.clone(), request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let install = &body["examples"][0]["install"];
        assert_eq!(install["installed"], json!(true), "{install}");
        assert_eq!(install["applicationId"], json!(app_id.to_string()));
        assert_eq!(install["connectionId"], json!(conn_id.to_string()));
        assert_eq!(install["profileId"], json!(profile.id.to_string()));
        assert!(install["profileBindingId"].is_string());

        // Archive the profile: installed flips false, ids remain.
        sqlx::query("UPDATE tool_profiles SET status = 'archived' WHERE id = ?")
            .bind(profile.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive profile");
        let (status, _, body) = send(router, request(Method::GET, &uri, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let install = &body["examples"][0]["install"];
        assert_eq!(install["installed"], json!(false));
        assert_eq!(install["profileId"], json!(profile.id.to_string()));
    }

    #[tokio::test]
    async fn icons_sanitized_names_and_cache_header() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "VB").await;
        let (app, conn) = seed_connection(
            &state,
            cid,
            Some("example-app"),
            "Example Conn",
            "active",
            "shared",
            None,
            "mcp_remote",
            "{}",
        )
        .await;
        seed_catalog(
            &state, cid, Some(app), conn, "list-items", "active",
            Some(r#"[{"src":"https://icons.example.com/list.png","mimeType":"image/png","sizes":["any","32x32"],"theme":"dark"}]"#),
        )
        .await;
        // SVG path + query-string URL + data raster entries on other tools.
        seed_catalog(
            &state,
            cid,
            Some(app),
            conn,
            "svg-tool",
            "active",
            Some(r#"[{"src":"https://icons.example.com/x.svg"}]"#),
        )
        .await;
        seed_catalog(
            &state,
            cid,
            Some(app),
            conn,
            "query-tool",
            "active",
            Some(r#"[{"src":"https://icons.example.com/x.png?v=1"}]"#),
        )
        .await;
        seed_catalog(
            &state,
            cid,
            Some(app),
            conn,
            "data-tool",
            "active",
            Some(r#"[{"src":"data:image/png;base64,iVBORw0KGgo="}]"#),
        )
        .await;
        // Quarantined entry never surfaces.
        seed_catalog(
            &state,
            cid,
            Some(app),
            conn,
            "quarantined-tool",
            "quarantined",
            Some(r#"[{"src":"https://icons.example.com/q.png"}]"#),
        )
        .await;

        let (status, headers, body) = send(
            router,
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tool-icons"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, max-age=300")
        );
        let icons = body["icons"].as_array().expect("icons array");
        let names: Vec<&str> = icons
            .iter()
            .filter_map(|entry| entry["gatewayToolName"].as_str())
            .collect();
        assert_eq!(
            names.len(),
            2,
            "only list-items + data-tool survive: {names:?}"
        );
        let list_item = icons
            .iter()
            .find(|entry| {
                entry["gatewayToolName"]
                    .as_str()
                    .is_some_and(|n| n.ends_with(":list-items"))
            })
            .expect("list-items icon");
        let id8: String = conn.simple().to_string().chars().take(8).collect();
        assert_eq!(
            list_item["gatewayToolName"],
            json!(format!("mcp.example-app-{id8}:list-items"))
        );
        assert!(
            list_item["nativeToolName"]
                .as_str()
                .is_some_and(|n| n.starts_with("app_")),
            "{list_item}"
        );
        assert_eq!(
            list_item["icons"][0]["src"],
            json!("https://icons.example.com/list.png")
        );
        assert_eq!(list_item["icons"][0]["mimeType"], json!("image/png"));
        assert_eq!(list_item["icons"][0]["sizes"], json!(["any", "32x32"]));
        assert_eq!(list_item["icons"][0]["theme"], json!("dark"));
    }

    #[tokio::test]
    async fn admission_anonymous_and_agent() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "VC").await;
        // Anonymous → 401 on both routes.
        for path in [
            format!("/api/companies/{cid}/tools/examples"),
            format!("/api/companies/{cid}/tool-icons"),
        ] {
            let (status, _, _) = send(router.clone(), request(Method::GET, &path, false)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
        // Bad company UUID → 404 company not found.
        let (status, _, body) = send(
            router,
            request(Method::GET, "/api/companies/nope/tools/examples", true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("company not found"));
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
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

    #[tokio::test]
    async fn per_user_and_draft_visibility_direct() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "VD").await;
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let teammate = member_with_role(&state, cid, "viewer", "Teammate").await;
        let (app, conn) = seed_connection(
            &state,
            cid,
            Some("personal-app"),
            "Personal Conn",
            "active",
            "per_user",
            Some(&owner.to_string()),
            "mcp_remote",
            "{}",
        )
        .await;
        seed_catalog(
            &state,
            cid,
            Some(app),
            conn,
            "secret-tool",
            "active",
            Some(r#"[{"src":"https://icons.example.com/s.png"}]"#),
        )
        .await;
        let uri = cid.to_string();

        // Owner (creator) sees it.
        let result = list_tool_icons(
            State(state.clone()),
            session_board(owner, vec![cid]),
            Path(uri.clone()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["icons"].as_array().expect("icons").len(), 1);

        // Teammate without a grant: hidden even though owner is a manager role elsewhere.
        let result = list_tool_icons(
            State(state.clone()),
            session_board(teammate, vec![cid]),
            Path(uri.clone()),
        )
        .await;
        let (_, body) = finish(result).await;
        assert_eq!(body["icons"].as_array().expect("icons").len(), 0);

        // Grant the teammate personally, then revoke.
        let grant_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO connection_grants \
             (id, company_id, connection_id, kind, subject_user_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'user', ?, 'active', ?, ?)",
        )
        .bind(grant_id.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(teammate.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed grant");
        let result = list_tool_icons(
            State(state.clone()),
            session_board(teammate, vec![cid]),
            Path(uri.clone()),
        )
        .await;
        let (_, body) = finish(result).await;
        assert_eq!(
            body["icons"].as_array().expect("icons").len(),
            1,
            "grant active: {body}"
        );
        sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE id = ?")
            .bind(grant_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("revoke grant");
        let result =
            list_tool_icons(State(state), session_board(teammate, vec![cid]), Path(uri)).await;
        let (_, body) = finish(result).await;
        assert_eq!(
            body["icons"].as_array().expect("icons").len(),
            0,
            "grant revoked: {body}"
        );
    }

    async fn seed_invocation(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        risk: Option<&str>,
        created_at: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_invocations (id, company_id, connection_id, tool_name, risk_level, created_at, updated_at) VALUES (?, ?, ?, 'lookup', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(risk)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("seed invocation");
        id
    }

    async fn seed_action_request(
        state: &AppState,
        cid: Uuid,
        invocation: Uuid,
        status: &str,
        signed: bool,
    ) {
        sqlx::query(
            "INSERT INTO tool_action_requests (id, company_id, invocation_id, status, canonical_arguments_hash, canonical_arguments_summary, signed_arguments, created_at, updated_at) VALUES (?, ?, ?, ?, 'h', '{}', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(invocation.to_string())
        .bind(status)
        .bind(signed.then_some("{}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed action request");
    }

    #[tokio::test]
    async fn review_counts_ignore_unsigned_and_archived() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W24B").await;
        let (_app, conn) = seed_connection(
            &state,
            cid,
            Some("app.rc"),
            "Conn",
            "active",
            "shared",
            None,
            "mcp_remote",
            "{}",
        )
        .await;
        let signed_inv = seed_invocation(&state, cid, conn, Some("write"), AT).await;
        let unsigned_inv = seed_invocation(&state, cid, conn, Some("write"), AT).await;
        let done_inv = seed_invocation(&state, cid, conn, Some("read"), AT).await;
        seed_action_request(&state, cid, signed_inv, "pending", true).await;
        seed_action_request(&state, cid, unsigned_inv, "pending", false).await;
        seed_action_request(&state, cid, done_inv, "executed", true).await;
        seed_catalog(&state, cid, None, conn, "t1", "quarantined", None).await;
        seed_catalog(&state, cid, None, conn, "t2", "quarantined", None).await;
        seed_catalog(&state, cid, None, conn, "t3", "active", None).await;
        let (status, _, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/review-counts"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pendingActionRequestCount"], 1);
        assert_eq!(body["quarantinedCatalogEntryCount"], 2);
        // Archived connection reports zeros.
        sqlx::query("UPDATE tool_connections SET status = 'archived' WHERE id = ?")
            .bind(conn.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive");
        let (status, _, body) = send(
            router,
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/review-counts"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["pendingActionRequestCount"], 0);
        assert_eq!(body["quarantinedCatalogEntryCount"], 0);
    }

    fn day_text(date: time::Date) -> String {
        date.format(&time::macros::format_description!("[year]-[month]-[day]"))
            .unwrap_or_default()
    }

    async fn seed_issuance(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        created_at: &str,
        outcome: &str,
        path: &str,
    ) {
        sqlx::query(
            "INSERT INTO connection_token_issuances (id, company_id, connection_id, created_at, outcome, path) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(created_at)
        .bind(outcome)
        .bind(path)
        .execute(state.store.pool())
        .await
        .expect("seed issuance");
    }

    #[tokio::test]
    async fn usage_fills_utc_buckets() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W24U").await;
        let (app_id, conn) = seed_connection(
            &state,
            cid,
            Some("app.usage"),
            "Conn",
            "active",
            "shared",
            None,
            "mcp_remote",
            "{}",
        )
        .await;
        // Second connection on the same app (helper app names are
        // unique per company).
        let other = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, credential_policy, config, created_at, updated_at) VALUES (?, ?, ?, 'Other', ?, 'mcp_remote', 'active', 'shared', '{}', ?, ?)",
        )
        .bind(other.to_string())
        .bind(cid.to_string())
        .bind(app_id.to_string())
        .bind(format!("conn/{other}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("second connection");
        let today = time::OffsetDateTime::now_utc().date();
        let first = today - time::Duration::days(6);
        let before = first - time::Duration::days(1);
        let tomorrow = today + time::Duration::days(1);
        let at = |date: time::Date| format!("{}T10:00:00.000Z", day_text(date));
        seed_issuance(&state, cid, conn, &at(today), "success", "exchange").await;
        seed_issuance(&state, cid, conn, &at(today), "success", "exchange").await;
        seed_issuance(&state, cid, conn, &at(today), "denied", "oauth_access").await;
        seed_issuance(&state, cid, conn, &at(first), "weird", "static").await;
        seed_issuance(&state, cid, conn, &at(before), "success", "exchange").await;
        seed_issuance(&state, cid, conn, &at(tomorrow), "success", "exchange").await;
        seed_issuance(&state, cid, other, &at(today), "success", "exchange").await;
        seed_invocation(&state, cid, conn, Some("read"), &at(today)).await;
        seed_invocation(&state, cid, conn, Some("write"), &at(today)).await;
        seed_invocation(&state, cid, conn, None, &at(first)).await;

        let (status, _, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/usage"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["range"], "7d");
        assert_eq!(body["connection"]["id"], conn.to_string());
        let buckets = body["buckets"].as_array().expect("buckets");
        assert_eq!(buckets.len(), 7);
        assert_eq!(buckets[0]["date"], day_text(first));
        assert_eq!(buckets[6]["date"], day_text(today));
        // First bucket: weird outcome grouped as unknown, null risk unknown.
        assert_eq!(buckets[0]["issuances"]["total"], 1);
        assert_eq!(buckets[0]["issuances"]["byOutcome"]["unknown"], 1);
        assert_eq!(buckets[0]["issuances"]["byPath"]["static"], 1);
        assert_eq!(buckets[0]["invocations"]["byRiskLevel"]["unknown"], 1);
        // Today: 3 issuances (other connection excluded), 2 invocations.
        assert_eq!(buckets[6]["issuances"]["total"], 3);
        assert_eq!(buckets[6]["issuances"]["byOutcome"]["success"], 2);
        assert_eq!(buckets[6]["issuances"]["byPath"]["exchange"], 2);
        assert_eq!(buckets[6]["invocations"]["total"], 2);
        assert_eq!(buckets[6]["invocations"]["byRiskLevel"]["read"], 1);
        assert_eq!(buckets[6]["deliveries"]["received"], 0);
        // Middle empty day explicit.
        assert_eq!(buckets[3]["issuances"]["total"], 0);
        // 30d range.
        let (status, _, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/usage?range=30d"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["buckets"].as_array().expect("buckets").len(), 30);
        // Bad ranges after connection access.
        for suffix in ["?range=", "?range=90d", "?range=7d&range=30d"] {
            let (status, _, body) = send(
                router.clone(),
                request(
                    Method::GET,
                    &format!("/api/tool-connections/{conn}/usage{suffix}"),
                    true,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}: {body}");
            assert_eq!(body["error"], "Usage range must be 7d or 30d");
        }
        // Bad connection id -> masked 404 before range validation.
        let (status, _, body) = send(
            router,
            request(
                Method::GET,
                "/api/tool-connections/not-a-uuid/usage?range=90d",
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Tool connection not found");
    }

    #[tokio::test]
    async fn usage_and_counts_hide_another_persons_account() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W24P").await;
        let (_app, conn) = seed_connection(
            &state,
            cid,
            Some("app.personal"),
            "Personal",
            "active",
            "per_user",
            Some("someone-else"),
            "mcp_remote",
            "{}",
        )
        .await;
        for path in ["review-counts", "usage"] {
            let (status, _, body) = send(
                router.clone(),
                request(
                    Method::GET,
                    &format!("/api/tool-connections/{conn}/{path}"),
                    true,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {body}");
            assert_eq!(body["error"], "Tool connection not found");
        }
        // Caller's own active personal grant admits both routes.
        sqlx::query(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, subject_user_id, status, created_at, updated_at) VALUES (?, ?, ?, 'user', 'local-board', 'active', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("grant");
        let (status, _, _) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/review-counts"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(
            router,
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/usage"),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }
}
