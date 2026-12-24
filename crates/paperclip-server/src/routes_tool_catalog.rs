//! Tool catalog + connection health (W3-09 Phase A):
//! `GET /api/tool-connections/{id}/catalog`,
//! `POST /api/tool-connections/{id}/catalog/refresh`, and
//! `POST /api/tool-connections/{id}/health-check` over the
//! 0077 substrate.
//!
//! Phase A runs no outbound I/O: discovery and probes sit
//! behind seams (`discover_tools`/`probe_connection`) whose
//! built-in implementations answer the sanitized
//! unsupported-integration failure — health is persisted as
//! `error` and the route answers the classifier-mapped 422,
//! never a fabricated `ok`. The offline publication core
//! (risk classification, stable hashing, change/quarantine
//! cascade, plugin-transport removal sweep) is complete and
//! tested against injected descriptors.
//!
//! Gates are the house masked board gate (load-first, 404
//! `Tool connection not found`, no oracle), a documented
//! divergence from upstream `connections:read`/`configure`
//! management guard (any-active-member reads, creator/manager
//! and per_user splits, provider scope stay deferred with the
//! evaluator). `:connectionId` accepts UUIDs only (upstream
//! also accepts uid — house divergence). Error envelopes omit
//! TS `details.setupUrl`/`reconnectUrl`/`runtimeSlot` until
//! Phase B probes exist.
//!
//! Deferred (Phase B): SSRF-guarded fetch + MCP `tools/list`
//! client, per-transport probes + credential resolution,
//! lazy refresh-on-read (15-min TTL, single-flight),
//! connector-specific risk branches and provider blocking,
//! Paperclip-defined-tool release/title-only-change handling,
//! runtime-slot mirror, notifications, skills reconcile,
//! TS audit-table parity.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{ToolCatalogEntryRow, ToolConnectionRow};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_tool_connections::connection_json;

type HandlerResult = Result<Response, ApiError>;

const NOT_FOUND: &str = "Tool connection not found";
const UNSUPPORTED_CODE: &str = "tool_connection_transport_unsupported";
const UNSUPPORTED_MSG: &str = "This connection has no supported tool integration. \
    Add a supported account or MCP connection from Connectors.";
const CATALOG_CHUNK: usize = 500;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/tool-connections/{id}/catalog", get(list_catalog))
        .route(
            "/api/tool-connections/{id}/catalog/refresh",
            post(refresh_catalog),
        )
        .route(
            "/api/tool-connections/{id}/health-check",
            post(health_check),
        )
}

fn stamp_now() -> String {
    paperclip_domain::now()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn require_company_board_masked(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id).map_err(|err| match err {
        ApiError::NotFound(_) => ApiError::not_found(NOT_FOUND),
        other => other,
    })?;
    actor.require_board()
}

async fn load_connection(state: &AppState, raw_id: &str) -> Result<ToolConnectionRow, ApiError> {
    let connection_id = Uuid::parse_str(raw_id).map_err(|_| ApiError::not_found(NOT_FOUND))?;
    state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn log_catalog_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    connection_id: Uuid,
    details: Value,
) {
    let (actor_type, actor_id) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { user_id, .. } if !user_id.is_nil() => ("user", user_id.to_string()),
        Actor::Board { .. } | Actor::None => ("user", "board".to_owned()),
    };
    let _ = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "tool_connection",
            &connection_id.to_string(),
            None,
            actor.run_id(),
            &details,
        )
        .await;
}

// -- descriptors, risk classification, hashing --------------------------------

/// One discovered tool descriptor (Phase B discovery produces
/// these; publication consumes them offline).
#[derive(Debug, Clone)]
pub struct ToolDescriptor {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub input_schema: Value,
    pub annotations: Value,
    pub ui: Option<Value>,
    pub icons: Option<Value>,
}

/// Upstream `verbMatches` (descriptors.ts:36-44): camel-split
/// on `[a-z0-9][A-Z]`, lowercase, verb must sit at a word edge
/// or next to one of `[:._-]`.
fn verb_matches(name: &str, verbs: &[&str]) -> bool {
    let mut spaced = String::with_capacity(name.len() + 4);
    let mut prev: Option<char> = None;
    for ch in name.chars() {
        if ch.is_ascii_uppercase()
            && prev.is_some_and(|p| p.is_ascii_alphanumeric() && !p.is_ascii_uppercase())
        {
            spaced.push('_');
        }
        spaced.push(ch);
        prev = Some(ch);
    }
    let lowered = spaced.to_lowercase();
    let delim = |c: char| matches!(c, ':' | '.' | '_' | '-');
    verbs.iter().any(|verb| {
        lowered.match_indices(verb).any(|(start, _)| {
            let before_ok = start == 0 || lowered[..start].chars().next_back().is_some_and(delim);
            let after_ok = lowered[start + verb.len()..]
                .chars()
                .next()
                .is_none_or(delim);
            before_ok && after_ok
        })
    })
}

/// Generic-core risk classification (descriptors.ts:114-201
/// minus connector-registry branches, deferred to Phase B):
/// destructive hints, write hints, then verb classes.
fn classify_risk(descriptor: &ToolDescriptor) -> &'static str {
    let annotations = descriptor.annotations.as_object();
    let hint = |key: &str| {
        annotations
            .and_then(|map| map.get(key))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    if hint("destructiveHint") || hint("destructive") {
        return "destructive";
    }
    let read_only_hint_false =
        annotations.is_some_and(|map| map.get("readOnlyHint") == Some(&Value::Bool(false)));
    if read_only_hint_false || hint("writeHint") {
        return "write";
    }
    if verb_matches(
        &descriptor.name,
        &["delete", "remove", "destroy", "unpublish"],
    ) {
        return "destructive";
    }
    if verb_matches(
        &descriptor.name,
        &[
            "create", "update", "write", "set", "send", "publish", "post", "mutate", "mark",
            "archive",
        ],
    ) {
        return "write";
    }
    "read"
}

fn stable_stringify(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(flag) => out.push_str(if *flag { "true" } else { "false" }),
        Value::Number(number) => out.push_str(&number.to_string()),
        Value::String(text) => out.push_str(&serde_json::to_string(text).unwrap_or_default()),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                stable_stringify(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push('{');
            for (index, key) in keys.iter().enumerate() {
                if index > 0 {
                    out.push(',');
                }
                out.push_str(&serde_json::to_string(key).unwrap_or_default());
                out.push(':');
                stable_stringify(map.get(*key).expect("listed key"), out);
            }
            out.push('}');
        }
    }
}

/// Recursive key-sorted compact JSON → sha256 hex. Byte-parity
/// with TS `JSON.stringify` can differ on exotic numbers;
/// hashes are only compared within this port's refreshes.
fn stable_hash(value: &Value) -> String {
    let mut text = String::new();
    stable_stringify(value, &mut text);
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn descriptor_hash(descriptor: &ToolDescriptor, risk: &str) -> String {
    let payload = json!({
        "name": descriptor.name,
        "title": descriptor.title,
        "description": descriptor.description,
        "inputSchema": descriptor.input_schema,
        "annotations": descriptor.annotations,
        "riskLevel": risk,
    });
    stable_hash(&payload)
}

// -- publication (offline core) ------------------------------------------------

fn config_flag(connection: &ToolConnectionRow, key: &str) -> bool {
    serde_json::from_str::<Value>(&connection.config)
        .ok()
        .and_then(|value| value.get(key).and_then(Value::as_bool))
        .unwrap_or(false)
}

/// Publish one discovery batch (TS `publication.ts` core):
/// dedupe last-wins, change/quarantine cascade, plugin-only
/// removal sweep, 500-row chunks (partial-commit parity).
/// Returns `(discovered_count, quarantined_count)`.
pub(crate) async fn publish_catalog(
    state: &AppState,
    connection: &ToolConnectionRow,
    descriptors: Vec<ToolDescriptor>,
    refreshed_at: &str,
) -> Result<(usize, usize), ApiError> {
    let mut deduped: Vec<ToolDescriptor> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for descriptor in descriptors {
        match positions.get(&descriptor.name) {
            Some(&index) => deduped[index] = descriptor,
            None => {
                positions.insert(descriptor.name.clone(), deduped.len());
                deduped.push(descriptor);
            }
        }
    }
    let discovered_count = deduped.len();

    let existing_rows = state
        .store
        .list_tool_catalog_entries(connection.company_id, connection.id)
        .await?;
    let mut existing_by_tool: HashMap<String, &ToolCatalogEntryRow> = HashMap::new();
    for row in &existing_rows {
        existing_by_tool.insert(row.tool_name.clone(), row);
    }

    if connection.transport == "plugin" {
        let discovered: std::collections::HashSet<&str> =
            deduped.iter().map(|d| d.name.as_str()).collect();
        let removed_ids: Vec<Uuid> = existing_rows
            .iter()
            .filter(|row| row.status != "removed" && !discovered.contains(row.tool_name.as_str()))
            .map(|row| row.id)
            .collect();
        if !removed_ids.is_empty() {
            state
                .store
                .mark_catalog_entries_removed(
                    connection.company_id,
                    connection.id,
                    &removed_ids,
                    "removed",
                    "provider_tool_removed",
                    refreshed_at,
                )
                .await?;
        }
    }

    let quarantine_on_refresh =
        config_flag(connection, "quarantineNewEntries") && connection.status == "active";
    let safe_default = config_flag(connection, "safeDefault");

    let mut prepared: Vec<ToolCatalogEntryRow> = Vec::with_capacity(deduped.len());
    let mut quarantined_count = 0usize;
    for descriptor in &deduped {
        let existing = existing_by_tool.get(&descriptor.name).copied();
        let risk = classify_risk(descriptor);
        let version_hash = descriptor_hash(descriptor, risk);
        let schema_hash = stable_hash(&descriptor.input_schema);
        let changed = existing.is_some_and(|row| {
            row.version_hash != version_hash
                || row.schema_hash.as_deref() != Some(schema_hash.as_str())
        });
        let should_quarantine = quarantine_on_refresh
            && existing.is_none_or(|_| changed)
            && existing.is_none_or(|row| row.status != "disabled")
            && (!safe_default || risk != "read");
        if should_quarantine {
            quarantined_count += 1;
        }
        let (status, quarantined_at, quarantine_reason) = if should_quarantine {
            (
                "quarantined".to_owned(),
                Some(refreshed_at.to_owned()),
                Some("pending_review".to_owned()),
            )
        } else if let Some(row) = existing
            && row.status == "disabled"
            && row.quarantine_reason.as_deref() != Some("mcp_tool_removed")
        {
            (
                "disabled".to_owned(),
                row.quarantined_at.clone(),
                row.quarantine_reason.clone(),
            )
        } else if quarantine_on_refresh && existing.is_some_and(|row| row.status == "quarantined") {
            let row = existing.expect("quarantined existing");
            (
                "quarantined".to_owned(),
                row.quarantined_at.clone(),
                row.quarantine_reason.clone(),
            )
        } else {
            ("active".to_owned(), None, None)
        };

        prepared.push(ToolCatalogEntryRow {
            id: existing.map_or_else(Uuid::now_v7, |row| row.id),
            company_id: connection.company_id,
            application_id: Some(connection.application_id),
            connection_id: connection.id,
            entry_kind: "tool".to_owned(),
            name: existing.map_or_else(|| descriptor.name.clone(), |row| row.name.clone()),
            tool_name: descriptor.name.clone(),
            title: descriptor.title.clone(),
            description: descriptor.description.clone(),
            input_schema: descriptor.input_schema.to_string(),
            output_schema: None,
            annotations: descriptor.annotations.to_string(),
            ui_meta: descriptor.ui.as_ref().map(Value::to_string),
            icons: descriptor.icons.as_ref().map(Value::to_string),
            risk_level: risk.to_owned(),
            is_read_only: risk == "read",
            is_write: risk == "write",
            is_destructive: risk == "destructive",
            status,
            version: None,
            version_hash,
            schema_hash: Some(schema_hash),
            first_seen_at: existing
                .map_or_else(|| refreshed_at.to_owned(), |row| row.first_seen_at.clone()),
            last_seen_at: refreshed_at.to_owned(),
            reviewed_at: existing.and_then(|row| row.reviewed_at.clone()),
            reviewed_by_agent_id: existing.and_then(|row| row.reviewed_by_agent_id),
            reviewed_by_user_id: existing.and_then(|row| row.reviewed_by_user_id.clone()),
            quarantined_at,
            quarantine_reason,
            created_at: existing
                .map_or_else(|| refreshed_at.to_owned(), |row| row.created_at.clone()),
            updated_at: refreshed_at.to_owned(),
        });
    }

    for chunk in prepared.chunks(CATALOG_CHUNK) {
        state.store.apply_catalog_chunk(chunk).await?;
    }
    // W3-26 publication slot leg: ensure-then-stamp ok.
    crate::routes_tool_runtime_slots::stamp_slot_on_publication(state, connection, refreshed_at)
        .await?;
    Ok((discovered_count, quarantined_count))
}

// -- failure classifier ---------------------------------------------------------

pub(crate) fn failure_http_status(code: &str) -> u16 {
    const CODES_422: &[&str] = &[
        "oauth_challenge",
        "oauth_refresh_missing",
        "oauth_reauthorization_required",
        "oauth_insufficient_scope",
        "slack_mcp_access_disabled",
        "user_authorization_required",
        "agent_authorization_required",
        "agent_authorization_ambiguous",
        "github_installation_required",
        "oauth_client_not_configured",
        "composio_broker_retired",
        "tool_connection_transport_unsupported",
        "cognee_access_unverified",
        "memory_api_key_rejected",
        "missing_secret",
    ];
    if CODES_422.contains(&code)
        || code.ends_with("_endpoint_rejected")
        || (code.starts_with("aws_") && code != "aws_unavailable")
    {
        422
    } else {
        502
    }
}

pub(crate) fn sanitize_failure_message(code: &str, raw: &str) -> String {
    match code {
        "oauth_challenge" => "This app needs you to sign in.".to_owned(),
        "oauth_refresh_missing" => {
            "OAuth credentials have expired and need to be reconnected.".to_owned()
        }
        "oauth_reauthorization_required" => {
            "Access to this app ended. Reconnect to continue.".to_owned()
        }
        UNSUPPORTED_CODE => UNSUPPORTED_MSG.to_owned(),
        "missing_secret" => "A configured credential secret could not be resolved.".to_owned(),
        _ => raw.chars().take(240).collect(),
    }
}

/// Phase B seam: tool discovery. No outbound substrate yet —
/// always the sanitized unsupported failure (never fabricated
/// descriptors).
fn discover_tools(
    _connection: &ToolConnectionRow,
) -> Result<Vec<ToolDescriptor>, (String, String)> {
    Err((UNSUPPORTED_CODE.to_owned(), UNSUPPORTED_MSG.to_owned()))
}

/// Phase B seam: connectivity probe. Same unsupported failure.
fn probe_connection(_connection: &ToolConnectionRow) -> Result<(), (String, String)> {
    Err((UNSUPPORTED_CODE.to_owned(), UNSUPPORTED_MSG.to_owned()))
}

async fn health_failure(
    state: &AppState,
    actor: &Actor,
    connection: &ToolConnectionRow,
    code: &str,
    raw_message: &str,
    action: &str,
    failure_details: Value,
) -> HandlerResult {
    let at = stamp_now();
    let message = sanitize_failure_message(code, raw_message);
    let saved = state
        .store
        .record_connection_health(connection.company_id, connection.id, "error", &message, &at)
        .await?;
    log_catalog_activity(
        state,
        actor,
        connection.company_id,
        action,
        connection.id,
        failure_details,
    )
    .await;
    // W3-26 slot legs (TS order): mirror, then ensure, then
    // project into details (key was omitted pre-W3-26).
    crate::routes_tool_runtime_slots::mirror_slot_health(
        state,
        connection,
        "error",
        Some(&message),
        &at,
    )
    .await?;
    crate::routes_tool_runtime_slots::ensure_slot_for_connection(state, connection).await?;
    let runtime_slot = crate::routes_tool_runtime_slots::slot_projection(state, connection).await?;
    let status = StatusCode::from_u16(failure_http_status(code)).unwrap_or(StatusCode::BAD_GATEWAY);
    Ok(json_response(
        status,
        json!({
            "error": message,
            "code": code,
            "details": {
                "code": code,
                "connection": saved.as_ref().map(connection_json),
                "runtimeSlot": runtime_slot,
            },
        }),
    ))
}

// -- projection -----------------------------------------------------------------

fn lenient_json(text: &str, fallback_object: bool) -> Value {
    match serde_json::from_str::<Value>(text) {
        Ok(value) => value,
        Err(_) if fallback_object => json!({}),
        Err(_) => Value::Null,
    }
}

pub(crate) fn catalog_json(row: &ToolCatalogEntryRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "applicationId": row.application_id.map(|id| id.to_string()),
        "connectionId": row.connection_id.to_string(),
        "entryKind": row.entry_kind,
        "name": row.name,
        "toolName": row.tool_name,
        "title": row.title,
        "description": row.description,
        "inputSchema": lenient_json(&row.input_schema, true),
        "outputSchema": row.output_schema.as_deref().map(|text| lenient_json(text, false)),
        "annotations": lenient_json(&row.annotations, true),
        "icons": row.icons.as_deref().map(|text| lenient_json(text, false)),
        "riskLevel": row.risk_level,
        "isReadOnly": row.is_read_only,
        "isWrite": row.is_write,
        "isDestructive": row.is_destructive,
        "status": row.status,
        "addedAt": row.first_seen_at,
        "version": row.version,
        "versionHash": row.version_hash,
        "schemaHash": row.schema_hash,
        "firstSeenAt": row.first_seen_at,
        "lastSeenAt": row.last_seen_at,
        "reviewedAt": row.reviewed_at,
        "reviewedByAgentId": row.reviewed_by_agent_id.map(|id| id.to_string()),
        "reviewedByUserId": row.reviewed_by_user_id,
        "quarantinedAt": row.quarantined_at,
        "quarantineReason": row.quarantine_reason,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

// -- handlers -------------------------------------------------------------------

async fn list_catalog(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    let rows = state
        .store
        .list_tool_catalog_entries(connection.company_id, connection.id)
        .await?;
    let catalog: Vec<Value> = rows.iter().map(catalog_json).collect();
    Ok(json_response(StatusCode::OK, json!({ "catalog": catalog })))
}

async fn refresh_catalog(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    if connection.connection_purpose == "ai" {
        return Ok(json_response(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!({ "error": "AI connections do not have a tool catalog" }),
        ));
    }
    let descriptors = match discover_tools(&connection) {
        Ok(descriptors) => descriptors,
        Err((code, raw)) => {
            return health_failure(
                &state,
                &actor,
                &connection,
                &code,
                &raw,
                "tool_connection.catalog_refresh",
                json!({ "status": "error" }),
            )
            .await;
        }
    };
    let refreshed_at = stamp_now();
    let (discovered_count, quarantined_count) =
        publish_catalog(&state, &connection, descriptors, &refreshed_at).await?;
    let saved = state
        .store
        .record_catalog_refresh_success(connection.company_id, connection.id, &refreshed_at)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))?;
    log_catalog_activity(
        &state,
        &actor,
        connection.company_id,
        "tool_connection.catalog_refresh",
        connection.id,
        json!({
            "discoveredCount": discovered_count,
            "quarantinedCount": quarantined_count,
        }),
    )
    .await;
    let rows = state
        .store
        .list_tool_catalog_entries(connection.company_id, connection.id)
        .await?;
    let catalog: Vec<Value> = rows.iter().map(catalog_json).collect();
    Ok(json_response(
        StatusCode::OK,
        json!({
            "connection": connection_json(&saved),
            "catalog": catalog,
            "discoveredCount": discovered_count,
            "quarantinedCount": quarantined_count,
        }),
    ))
}

async fn health_check(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    if connection.connection_purpose == "ai" {
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "connection": connection_json(&connection),
                "runtimeSlot": crate::routes_tool_runtime_slots::slot_projection(
                    &state,
                    &connection,
                )
                .await?,
            }),
        ));
    }
    match probe_connection(&connection) {
        Ok(()) => {
            // W3-26 slot legs (seam is dead today; kept correct
            // for the W3-22b probe landing).
            let at = stamp_now();
            let message = if connection.transport == "local_stdio" {
                "Approved stdio template is ready."
            } else {
                "Remote MCP server responded to tools/list."
            };
            crate::routes_tool_runtime_slots::mirror_slot_health(
                &state,
                &connection,
                "ok",
                Some(message),
                &at,
            )
            .await?;
            crate::routes_tool_runtime_slots::ensure_slot_for_connection(&state, &connection)
                .await?;
            Ok(json_response(
                StatusCode::OK,
                json!({
                    "connection": connection_json(&connection),
                    "runtimeSlot": crate::routes_tool_runtime_slots::slot_projection(
                        &state,
                        &connection,
                    )
                    .await?,
                }),
            ))
        }
        Err((code, raw)) => {
            health_failure(
                &state,
                &actor,
                &connection,
                &code,
                &raw,
                "tool_connection.health_check",
                json!({ "status": "error", "transport": connection.transport }),
            )
            .await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn descriptor(name: &str, annotations: Value) -> ToolDescriptor {
        ToolDescriptor {
            name: name.to_owned(),
            title: None,
            description: None,
            input_schema: json!({ "type": "object" }),
            annotations,
            ui: None,
            icons: None,
        }
    }

    #[test]
    fn classify_risk_table() {
        let cases: &[(&str, Value, &str)] = &[
            ("get_weather", json!({}), "read"),
            ("create_issue", json!({}), "write"),
            ("github:create_issue", json!({}), "write"),
            ("postMessage", json!({}), "write"),
            ("delete_file", json!({}), "destructive"),
            ("get_x", json!({ "destructiveHint": true }), "destructive"),
            (
                "get_x",
                json!({ "readOnlyHint": true, "destructiveHint": true }),
                "destructive",
            ),
            ("get_x", json!({ "writeHint": true }), "write"),
            ("get_x", json!({ "readOnlyHint": false }), "write"),
            ("settings_update", json!({}), "write"),
            ("budget", json!({}), "read"),
            ("mark_done", json!({}), "write"),
            ("remove_user", json!({}), "destructive"),
            ("list_items", json!({ "readOnlyHint": true }), "read"),
        ];
        for (name, annotations, expected) in cases {
            assert_eq!(
                classify_risk(&descriptor(name, annotations.clone())),
                *expected,
                "{name} {annotations}"
            );
        }
    }

    #[test]
    fn stable_hash_ignores_key_order_and_icons() {
        assert_eq!(
            stable_hash(&json!({ "b": 1, "a": { "d": 4, "c": 3 } })),
            stable_hash(&json!({ "a": { "c": 3, "d": 4 }, "b": 1 }))
        );
        let mut plain = descriptor("get_x", json!({}));
        plain.icons = Some(json!([{ "src": "a.png" }]));
        plain.ui = Some(json!({ "visibility": "list" }));
        let bare = descriptor("get_x", json!({}));
        assert_eq!(
            descriptor_hash(&plain, "read"),
            descriptor_hash(&bare, "read")
        );
        let mut changed = bare.clone();
        changed.description = Some("different".to_owned());
        assert_ne!(
            descriptor_hash(&changed, "read"),
            descriptor_hash(&bare, "read")
        );
    }

    #[test]
    fn failure_classifier_table() {
        for code in [
            "tool_connection_transport_unsupported",
            "oauth_challenge",
            "oauth_client_not_configured",
            "missing_secret",
            "x_endpoint_rejected",
            "aws_s3_failed",
        ] {
            assert_eq!(failure_http_status(code), 422, "{code}");
        }
        for code in ["aws_unavailable", "runtime_error", "anything_else"] {
            assert_eq!(failure_http_status(code), 502, "{code}");
        }
        assert_eq!(
            sanitize_failure_message("oauth_challenge", "raw boom"),
            "This app needs you to sign in."
        );
        assert_eq!(
            sanitize_failure_message("oauth_refresh_missing", "raw boom"),
            "OAuth credentials have expired and need to be reconnected."
        );
        assert_eq!(
            sanitize_failure_message("missing_secret", "raw boom"),
            "A configured credential secret could not be resolved."
        );
        let long = "x".repeat(300);
        assert_eq!(
            sanitize_failure_message("runtime_error", &long)
                .chars()
                .count(),
            240
        );
    }

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-catalog-route-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state.clone());
        (router, state)
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        transport: &str,
        purpose: &str,
        config: Value,
        status: &str,
    ) -> ToolConnectionRow {
        let suffix = Uuid::now_v7();
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(format!("app-{suffix}")),
                    name: format!("App {suffix}"),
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
            .expect("create app");
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             connection_purpose, transport, status, config, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{id}"))
        .bind(purpose)
        .bind(transport)
        .bind(status)
        .bind(config.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        state
            .store
            .get_tool_connection_by_id(id)
            .await
            .expect("load seeded")
            .expect("row")
    }

    async fn set_connection_config(state: &AppState, conn_id: Uuid, config: Value) {
        sqlx::query("UPDATE tool_connections SET config = ? WHERE id = ?")
            .bind(config.to_string())
            .bind(conn_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("set config");
    }

    fn item_uri(conn_id: Uuid, suffix: &str) -> String {
        format!("/api/tool-connections/{conn_id}{suffix}")
    }

    async fn reload_connection(state: &AppState, conn_id: Uuid) -> ToolConnectionRow {
        state
            .store
            .get_tool_connection_by_id(conn_id)
            .await
            .expect("reload")
            .expect("row")
    }

    #[tokio::test]
    async fn publish_quarantine_opt_in_marks_new_entries() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MA").await;
        let conn = seed_connection(
            &state,
            cid,
            "mcp_remote",
            "tool",
            json!({ "quarantineNewEntries": true }),
            "active",
        )
        .await;
        let (discovered, quarantined) = publish_catalog(
            &state,
            &conn,
            vec![
                descriptor("get_a", json!({})),
                descriptor("get_b", json!({})),
            ],
            AT,
        )
        .await
        .expect("publish");
        assert_eq!((discovered, quarantined), (2, 2));
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert_eq!(row.status, "quarantined");
            assert_eq!(row.quarantine_reason.as_deref(), Some("pending_review"));
            assert_eq!(row.quarantined_at.as_deref(), Some(AT));
        }
    }

    #[tokio::test]
    async fn publish_changed_requarantines_unchanged_stays_active() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MB").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;
        let mut first = descriptor("get_a", json!({}));
        first.description = Some("v1".to_owned());
        let second = descriptor("get_b", json!({}));
        publish_catalog(&state, &conn, vec![first.clone(), second.clone()], AT)
            .await
            .expect("publish plain");
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert!(rows.iter().all(|row| row.status == "active"));

        set_connection_config(&state, conn.id, json!({ "quarantineNewEntries": true })).await;
        let conn = reload_connection(&state, conn.id).await;
        let at2 = "2026-06-02T12:00:00.000Z";
        let (discovered, quarantined) =
            publish_catalog(&state, &conn, vec![first.clone(), second.clone()], at2)
                .await
                .expect("publish unchanged under quarantine");
        assert_eq!((discovered, quarantined), (2, 0));

        let mut changed = first;
        changed.description = Some("v2".to_owned());
        let (_, quarantined) = publish_catalog(
            &state,
            &conn,
            vec![changed, second],
            "2026-06-03T12:00:00.000Z",
        )
        .await
        .expect("publish changed");
        assert_eq!(quarantined, 1);
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        let changed_row = rows
            .iter()
            .find(|row| row.tool_name == "get_a")
            .expect("row");
        assert_eq!(changed_row.status, "quarantined");
        let steady_row = rows
            .iter()
            .find(|row| row.tool_name == "get_b")
            .expect("row");
        assert_eq!(steady_row.status, "active");
    }

    #[tokio::test]
    async fn publish_preserves_operator_disabled_and_dedupes() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MC").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;
        let mut v1 = descriptor("get_a", json!({}));
        v1.description = Some("dup v1".to_owned());
        let mut v2 = v1.clone();
        v2.description = Some("dup v2".to_owned());
        let (discovered, _) = publish_catalog(&state, &conn, vec![v1, v2.clone()], AT)
            .await
            .expect("publish dupes");
        assert_eq!(discovered, 1);
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].description.as_deref(), Some("dup v2"));
        let kept_id = rows[0].id;
        let kept_first_seen = rows[0].first_seen_at.clone();

        let mut disabled = rows[0].clone();
        disabled.status = "disabled".to_owned();
        disabled.quarantine_reason = None;
        state
            .store
            .apply_catalog_chunk(&[disabled])
            .await
            .expect("disable");

        let mut v3 = v2;
        v3.description = Some("dup v3".to_owned());
        publish_catalog(&state, &conn, vec![v3], "2026-06-02T12:00:00.000Z")
            .await
            .expect("publish over disabled");
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, kept_id);
        assert_eq!(rows[0].first_seen_at, kept_first_seen);
        assert_eq!(rows[0].status, "disabled");
        assert_eq!(rows[0].description.as_deref(), Some("dup v3"));
    }

    #[tokio::test]
    async fn publish_plugin_transport_sweeps_removed() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MD").await;
        let conn = seed_connection(&state, cid, "plugin", "tool", json!({}), "active").await;
        publish_catalog(
            &state,
            &conn,
            vec![descriptor("keep", json!({})), descriptor("gone", json!({}))],
            AT,
        )
        .await
        .expect("publish both");
        publish_catalog(
            &state,
            &conn,
            vec![descriptor("keep", json!({}))],
            "2026-06-02T12:00:00.000Z",
        )
        .await
        .expect("publish one");
        let rows = state
            .store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        let gone = rows
            .iter()
            .find(|row| row.tool_name == "gone")
            .expect("gone row");
        assert_eq!(gone.status, "removed");
        assert_eq!(
            gone.quarantine_reason.as_deref(),
            Some("provider_tool_removed")
        );
        let kept = rows
            .iter()
            .find(|row| row.tool_name == "keep")
            .expect("kept row");
        assert_eq!(kept.status, "active");
    }

    #[tokio::test]
    async fn get_catalog_projection_and_empty() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ME").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &item_uri(conn.id, "/catalog"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "catalog": [] }));

        let mut desc = descriptor("get_a", json!({ "readOnlyHint": true }));
        desc.title = Some("Get A".to_owned());
        desc.ui = Some(json!({ "visibility": "list" }));
        publish_catalog(&state, &conn, vec![desc], AT)
            .await
            .expect("publish");
        let (status, body) = send(
            router,
            board_request(Method::GET, &item_uri(conn.id, "/catalog"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entry = &body["catalog"][0];
        let keys: Vec<&String> = entry.as_object().expect("object").keys().collect();
        assert_eq!(keys.len(), 31, "{entry}");
        assert!(entry.get("uiMeta").is_none(), "{entry}");
        assert_eq!(entry["addedAt"], entry["firstSeenAt"]);
        assert_eq!(entry["title"], "Get A");
        assert_eq!(entry["riskLevel"], "read");
        assert_eq!(entry["isReadOnly"], true);
    }

    #[tokio::test]
    async fn refresh_ai_connection_422_without_health_write() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MF").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "ai", json!({}), "active").await;
        let (status, body) = send(
            router,
            board_request(Method::POST, &item_uri(conn.id, "/catalog/refresh"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "AI connections do not have a tool catalog");
        let reloaded = reload_connection(&state, conn.id).await;
        assert_eq!(reloaded.health_status, "unchecked");
        assert_eq!(reloaded.last_catalog_refresh_at, None);
    }

    #[tokio::test]
    async fn refresh_unsupported_persists_health_error() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MG").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &item_uri(conn.id, "/catalog/refresh"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "tool_connection_transport_unsupported");
        assert_eq!(body["error"], UNSUPPORTED_MSG);
        assert_eq!(body["details"]["connection"]["healthStatus"], "error");

        let reloaded = reload_connection(&state, conn.id).await;
        assert_eq!(reloaded.health_status, "error");
        assert_eq!(reloaded.health_message.as_deref(), Some(UNSUPPORTED_MSG));
        assert!(reloaded.health_checked_at.is_some());
        assert_eq!(reloaded.last_catalog_refresh_at, None);
        let failures: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE action = 'tool_connection.catalog_refresh'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("activity count");
        assert_eq!(failures, 1);
    }

    #[tokio::test]
    async fn health_check_ai_unchanged_and_unsupported_persists() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MH").await;
        let ai_conn = seed_connection(&state, cid, "mcp_remote", "ai", json!({}), "active").await;
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &item_uri(ai_conn.id, "/health-check"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["runtimeSlot"], Value::Null);
        assert_eq!(body["connection"]["healthStatus"], "unchecked");
        let reloaded = reload_connection(&state, ai_conn.id).await;
        assert_eq!(reloaded.health_checked_at, None);

        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;
        let (status, body) = send(
            router,
            board_request(Method::POST, &item_uri(conn.id, "/health-check"), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "tool_connection_transport_unsupported");
        assert_eq!(body["details"]["connection"]["healthStatus"], "error");
        let reloaded = reload_connection(&state, conn.id).await;
        assert_eq!(reloaded.health_status, "error");
        assert_eq!(reloaded.last_error.as_deref(), Some(UNSUPPORTED_MSG));
    }

    #[tokio::test]
    async fn catalog_gates_mask_and_refuse() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "MI").await;
        let foreign_cid = create_company(&router, "MJ").await;
        let conn = seed_connection(&state, cid, "mcp_remote", "tool", json!({}), "active").await;

        let (status, body) = send(
            router.clone(),
            anonymous_request(Method::GET, &item_uri(conn.id, "/catalog")),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &item_uri(Uuid::new_v4(), "/catalog"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/tool-connections/nope/catalog", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");

        let foreign_board = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![foreign_cid],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let result = list_catalog(
            State(state.clone()),
            foreign_board,
            Path(conn.id.to_string()),
        )
        .await;
        let err = result.expect_err("foreign board masked");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
        let _ = router;
    }
}
