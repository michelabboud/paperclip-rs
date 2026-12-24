//! Tool application management (W3-06): POST/PATCH/DELETE over
//! the 0076-widened `tool_applications` substrate, projecting
//! the TS `ToolApplication` read model (14 keys; `applicationKey`
//! omitted when null, TS `?? undefined` parity).
//!
//! Gates are board-only (documented divergence, mirroring
//! `routes_tool_connections.rs` E36-6): upstream requires the
//! `connections:configure` management guard (agents/creators
//! with `tools:manage_connections`, provider scope, responsible
//! -user intersection); Rust has no such evaluator yet, so
//! same-company agents answer 403 `board access required` and
//! viewers 403 via `require_company` — fail-closed. Single-item
//! routes load-first and mask cross-company existence behind
//! 404 `Tool application not found`.
//!
//! Deferred loud: GET list (W3-07) and GET single; the faithful
//! `connections:configure` guard incl. provider scope from
//! `metadata.sourceTemplateKey`; the plugin existence 422
//! (no `plugins` catalog table in this port — `plugin_id` is
//! stored unchecked); `archived_at` revival paths on connection
//! revival; the auto-archive `tool_application.archived`
//! activity event (the store still stamps `archived_at`).
//!
//! TS PATCH quirks are replicated deliberately: `type` and
//! `applicationKey` validate but are never written, explicit
//! `null` never clears a field, and `status: "archived"` does
//! not stamp `archived_at`.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{patch, post};
use paperclip_db::{
    DeleteToolApplicationOutcome, NewToolApplicationFull, StoreError, ToolApplicationPatch,
    ToolApplicationRow,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type HandlerResult = Result<Response, ApiError>;

const NOT_FOUND: &str = "Tool application not found";
const NAME_CONFLICT: &str = "A tool access record with that name already exists";
const NAME_CONFLICT_CODE: &str = "tool_access_name_conflict";
const DELETE_BLOCKED: &str = "This application still has connections. \
    Remove its connections or archive the application instead of deleting it.";
const OWNER_AGENT_422: &str = "Tool application owner agent must belong to the same company";
const TYPES: &[&str] = &[
    "rest_api",
    "mcp_http",
    "mcp_stdio",
    "paperclip_plugin",
    "a2a",
    "chat",
];
const STATUSES: &[&str] = &["draft", "active", "disabled", "archived"];
const KNOWN_KEYS: &[&str] = &[
    "name",
    "type",
    "applicationKey",
    "description",
    "status",
    "pluginId",
    "ownerAgentId",
    "ownerUserId",
    "metadata",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/tools/applications",
            post(create_application),
        )
        .route(
            "/api/tool-applications/{id}",
            patch(update_application).delete(delete_application),
        )
}

fn bad(message: impl Into<String>) -> ApiError {
    ApiError::bad_request(message)
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

fn require_company_board_masked(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    require_company_board(actor, company_id).map_err(|err| match err {
        ApiError::NotFound(_) => ApiError::not_found(NOT_FOUND),
        other => other,
    })
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn name_conflict_response() -> Response {
    json_response(
        StatusCode::CONFLICT,
        json!({ "error": NAME_CONFLICT, "code": NAME_CONFLICT_CODE }),
    )
}

fn unprocessable(message: &str) -> Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({ "error": message }),
    )
}

/// Port of upstream `identifiers.ts:4-13` (copied from
/// `routes_tool_connections.rs`): trim, lowercase, each
/// maximal run of non-`[a-z0-9._:-]` chars becomes one `-`,
/// strip edge `-`, take 160 chars, empty answers `tool`.
fn normalize_key(input: &str) -> String {
    let lowered = input.trim().to_lowercase();
    let mut out = String::new();
    let mut in_bad_run = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-') {
            out.push(ch);
            in_bad_run = false;
        } else if !in_bad_run {
            out.push('-');
            in_bad_run = true;
        }
    }
    let taken: String = out.trim_matches('-').chars().take(160).collect();
    if taken.is_empty() {
        "tool".to_owned()
    } else {
        taken
    }
}

fn valid_application_key(key: &str) -> bool {
    // Upstream regex ^[a-z0-9][a-z0-9._:-]*$ case-insensitive.
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

/// Stored TEXT parsed leniently (connections-route precedent):
/// malformed or non-object JSON answers `{}`.
fn object_json(text: &str) -> Value {
    serde_json::from_str::<Value>(text)
        .ok()
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}))
}

/// Single route-layer projection (TS `projection.ts`): exactly
/// the 14 read-model keys; `applicationKey` is omitted when
/// null. Timestamps echo the stored TEXT verbatim.
pub(crate) fn application_json(row: &ToolApplicationRow) -> Value {
    let mut map = Map::new();
    map.insert("id".to_owned(), Value::String(row.id.to_string()));
    map.insert(
        "companyId".to_owned(),
        Value::String(row.company_id.to_string()),
    );
    if let Some(key) = &row.application_key {
        map.insert("applicationKey".to_owned(), Value::String(key.clone()));
    }
    map.insert("name".to_owned(), Value::String(row.name.clone()));
    map.insert(
        "description".to_owned(),
        row.description.clone().map_or(Value::Null, Value::String),
    );
    map.insert("type".to_owned(), Value::String(row.type_.clone()));
    map.insert("status".to_owned(), Value::String(row.status.clone()));
    map.insert(
        "pluginId".to_owned(),
        row.plugin_id.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "ownerAgentId".to_owned(),
        row.owner_agent_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    map.insert(
        "ownerUserId".to_owned(),
        row.owner_user_id.clone().map_or(Value::Null, Value::String),
    );
    map.insert("metadata".to_owned(), object_json(&row.metadata));
    map.insert(
        "archivedAt".to_owned(),
        row.archived_at.clone().map_or(Value::Null, Value::String),
    );
    map.insert(
        "createdAt".to_owned(),
        Value::String(row.created_at.clone()),
    );
    map.insert(
        "updatedAt".to_owned(),
        Value::String(row.updated_at.clone()),
    );
    Value::Object(map)
}

async fn load_application(state: &AppState, raw_id: &str) -> Result<ToolApplicationRow, ApiError> {
    let id = Uuid::parse_str(raw_id).map_err(|_| ApiError::not_found(NOT_FOUND))?;
    state
        .store
        .find_tool_application(id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))
}

async fn log_application_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    row: &ToolApplicationRow,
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
            "tool_application",
            &row.id.to_string(),
            None,
            actor.run_id(),
            &details,
        )
        .await;
}

// -- body validation -----------------------------------------------------------

fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| bad("request body must be an object"))
}

/// Tri-state string field: outer `None` = absent, `Some(None)`
/// = explicit null, `Some(Some(s))` = string value.
fn opt_string_field<'a>(
    obj: &'a Map<String, Value>,
    key: &str,
) -> Result<Option<Option<&'a str>>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value) => match value.as_str() {
            Some(text) => Ok(Some(Some(text))),
            None => Err(bad(format!("{key} must be a string"))),
        },
    }
}

fn trimmed_len_ok(text: &str, key: &str, min: usize, max: usize) -> Result<String, ApiError> {
    let trimmed = text.trim();
    let len = trimmed.chars().count();
    if !(min..=max).contains(&len) {
        return Err(bad(format!(
            "{key} must be between {min} and {max} characters"
        )));
    }
    Ok(trimmed.to_owned())
}

fn enum_string(text: &str, key: &str, allowed: &[&str]) -> Result<String, ApiError> {
    if allowed.contains(&text) {
        Ok(text.to_owned())
    } else {
        Err(bad(format!("{key} is not a supported value")))
    }
}

fn uuid_string_field(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<Option<Uuid>>, ApiError> {
    match opt_string_field(obj, key)? {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(raw)) => Uuid::parse_str(raw.trim())
            .map(|id| Some(Some(id)))
            .map_err(|_| bad(format!("{key} must be a valid uuid"))),
    }
}

fn metadata_field(obj: &Map<String, Value>) -> Result<Option<String>, ApiError> {
    match obj.get("metadata") {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value.to_string())),
        Some(_) => Err(bad("metadata must be an object")),
    }
}

fn parse_create_body(body: &Value) -> Result<NewToolApplicationFull, ApiError> {
    let obj = body_object(body)?;
    let name = match opt_string_field(obj, "name")? {
        Some(Some(raw)) => trimmed_len_ok(raw, "name", 1, 160)?,
        Some(None) => return Err(bad("name must be a string")),
        None => return Err(bad("name is required")),
    };
    let type_ = match opt_string_field(obj, "type")? {
        Some(Some(raw)) => enum_string(raw, "type", TYPES)?,
        Some(None) => return Err(bad("type must be a string")),
        None => return Err(bad("type is required")),
    };
    let application_key = match opt_string_field(obj, "applicationKey")? {
        Some(Some(raw)) => {
            let trimmed = trimmed_len_ok(raw, "applicationKey", 1, 160)?;
            if !valid_application_key(&trimmed) {
                return Err(bad("applicationKey has an invalid format"));
            }
            Some(trimmed)
        }
        _ => Some(normalize_key(&name)),
    };
    let description = match opt_string_field(obj, "description")? {
        Some(Some(raw)) => {
            if raw.chars().count() > 4000 {
                return Err(bad("description must be at most 4000 characters"));
            }
            Some(raw.to_owned())
        }
        _ => None,
    };
    let status = match opt_string_field(obj, "status")? {
        Some(Some(raw)) => enum_string(raw, "status", STATUSES)?,
        _ => "active".to_owned(),
    };
    let plugin_id = uuid_string_field(obj, "pluginId")?
        .flatten()
        .map(|id| id.to_string());
    let owner_agent_id = uuid_string_field(obj, "ownerAgentId")?.flatten();
    let owner_user_id = match opt_string_field(obj, "ownerUserId")? {
        Some(Some(raw)) => Some(raw.to_owned()),
        _ => None,
    };
    let metadata = metadata_field(obj)?.unwrap_or_else(|| "{}".to_owned());
    Ok(NewToolApplicationFull {
        application_key,
        name,
        type_,
        status,
        description,
        plugin_id,
        owner_agent_id,
        owner_user_id,
        metadata,
    })
}

fn parse_patch_body(body: &Value) -> Result<ToolApplicationPatch, ApiError> {
    let obj = body_object(body)?;
    if !KNOWN_KEYS.iter().any(|key| obj.contains_key(*key)) {
        return Err(bad("At least one tool application field is required"));
    }
    // TS quirks: `type` and `applicationKey` validate but are
    // never written; explicit nulls keep existing values.
    if let Some(Some(raw)) = opt_string_field(obj, "type")? {
        enum_string(raw, "type", TYPES)?;
    }
    if let Some(Some(raw)) = opt_string_field(obj, "applicationKey")? {
        let trimmed = trimmed_len_ok(raw, "applicationKey", 1, 160)?;
        if !valid_application_key(&trimmed) {
            return Err(bad("applicationKey has an invalid format"));
        }
    }
    let name = match opt_string_field(obj, "name")? {
        Some(Some(raw)) => Some(trimmed_len_ok(raw, "name", 1, 160)?),
        _ => None,
    };
    let description = match opt_string_field(obj, "description")? {
        Some(Some(raw)) => {
            if raw.chars().count() > 4000 {
                return Err(bad("description must be at most 4000 characters"));
            }
            Some(raw.to_owned())
        }
        _ => None,
    };
    let status = match opt_string_field(obj, "status")? {
        Some(Some(raw)) => Some(enum_string(raw, "status", STATUSES)?),
        _ => None,
    };
    let plugin_id = uuid_string_field(obj, "pluginId")?
        .flatten()
        .map(|id| id.to_string());
    let owner_agent_id = uuid_string_field(obj, "ownerAgentId")?.flatten();
    let owner_user_id = match opt_string_field(obj, "ownerUserId")? {
        Some(Some(raw)) => Some(raw.to_owned()),
        _ => None,
    };
    let metadata = metadata_field(obj)?;
    Ok(ToolApplicationPatch {
        name,
        description,
        status,
        plugin_id,
        owner_agent_id,
        owner_user_id,
        metadata,
    })
}

async fn check_owner_agent(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
) -> Result<(), Response> {
    match state.store.get_agent(agent_id).await {
        Ok(agent) if agent.company_id == company_id => Ok(()),
        Ok(_) | Err(StoreError::NotFound(_)) => Err(unprocessable(OWNER_AGENT_422)),
        Err(err) => Err(ApiError::from(err).into_response()),
    }
}

// -- handlers ------------------------------------------------------------------

async fn create_application(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = parse_company(&raw_cid)?;
    require_company_board(&actor, company_id)?;
    let new = parse_create_body(&body)?;
    if let Some(agent_id) = new.owner_agent_id
        && let Err(response) = check_owner_agent(&state, company_id, agent_id).await
    {
        return Ok(response);
    }
    let row = match state.store.create_tool_application(company_id, &new).await {
        Ok(row) => row,
        Err(StoreError::Conflict(_)) => return Ok(name_conflict_response()),
        Err(err) => return Err(ApiError::from(err)),
    };
    log_application_activity(
        &state,
        &actor,
        company_id,
        "tool_application.created",
        &row,
        json!({ "type": row.type_, "name": row.name }),
    )
    .await;
    Ok(json_response(StatusCode::CREATED, application_json(&row)))
}

async fn update_application(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let existing = load_application(&state, &raw_id).await?;
    require_company_board_masked(&actor, existing.company_id)?;
    let patch = parse_patch_body(&body)?;
    if let Some(agent_id) = patch.owner_agent_id
        && let Err(response) = check_owner_agent(&state, existing.company_id, agent_id).await
    {
        return Ok(response);
    }
    let row = match state
        .store
        .update_tool_application(existing.company_id, existing.id, &patch)
        .await
    {
        Ok(Some(row)) => row,
        Ok(None) => return Err(ApiError::not_found(NOT_FOUND)),
        Err(StoreError::Conflict(_)) => return Ok(name_conflict_response()),
        Err(err) => return Err(ApiError::from(err)),
    };
    log_application_activity(
        &state,
        &actor,
        existing.company_id,
        "tool_application.updated",
        &row,
        json!({ "status": row.status, "name": row.name }),
    )
    .await;
    Ok(json_response(StatusCode::OK, application_json(&row)))
}

async fn delete_application(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let existing = load_application(&state, &raw_id).await?;
    require_company_board_masked(&actor, existing.company_id)?;
    match state
        .store
        .delete_tool_application(existing.company_id, existing.id)
        .await?
    {
        DeleteToolApplicationOutcome::Deleted(row) => {
            log_application_activity(
                &state,
                &actor,
                existing.company_id,
                "tool_application.deleted",
                &row,
                json!({ "type": row.type_, "name": row.name }),
            )
            .await;
            Ok(json_response(StatusCode::OK, application_json(&row)))
        }
        DeleteToolApplicationOutcome::Blocked(Some(count)) => Ok(json_response(
            StatusCode::CONFLICT,
            json!({
                "error": DELETE_BLOCKED,
                "details": { "connectionCount": count },
            }),
        )),
        DeleteToolApplicationOutcome::Blocked(None) => Ok(json_response(
            StatusCode::CONFLICT,
            json!({ "error": DELETE_BLOCKED }),
        )),
        DeleteToolApplicationOutcome::NotFound => Err(ApiError::not_found(NOT_FOUND)),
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

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-applications-route-test-{}-{}",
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

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn anonymous_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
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

    async fn agent_key(router: &Router, cid: Uuid) -> (Uuid, String) {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
        let (status, key_body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        let key = key_body["key"].as_str().expect("plaintext key").to_owned();
        (agent_id, key)
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn company_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/tools/applications")
    }

    fn item_uri(id: Uuid) -> String {
        format!("/api/tool-applications/{id}")
    }

    async fn create_app(router: &Router, cid: Uuid, body: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &company_uri(cid), Some(body)),
        )
        .await
    }

    async fn activity_count(state: &AppState, action: &str) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity_log WHERE action = ?")
            .bind(action)
            .fetch_one(state.store.pool())
            .await
            .expect("activity count")
    }

    async fn seed_connection(state: &AppState, cid: Uuid, application_id: Uuid) {
        let id = Uuid::now_v7();
        let stamp = "2026-06-01T12:00:00.000Z";
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'rest_api', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(application_id.to_string())
        .bind(format!("conn/{id}"))
        .bind(stamp)
        .bind(stamp)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
    }

    async fn body_of(response: Response) -> (StatusCode, Value) {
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
    async fn post_happy_defaults_and_shape() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KA").await;
        let (status, body) = create_app(
            &router,
            cid,
            json!({ "name": "My Cool App!", "type": "mcp_http" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["companyId"], cid.to_string());
        assert_eq!(body["applicationKey"], "my-cool-app");
        assert_eq!(body["name"], "My Cool App!");
        assert_eq!(body["type"], "mcp_http");
        assert_eq!(body["status"], "active");
        assert_eq!(body["description"], Value::Null);
        assert_eq!(body["pluginId"], Value::Null);
        assert_eq!(body["ownerAgentId"], Value::Null);
        assert_eq!(body["ownerUserId"], Value::Null);
        assert_eq!(body["metadata"], json!({}));
        assert_eq!(body["archivedAt"], Value::Null);
        assert_eq!(body.as_object().expect("object").len(), 14);
        assert_eq!(activity_count(&state, "tool_application.created").await, 1);
    }

    #[tokio::test]
    async fn post_explicit_fields_echo() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KB").await;
        let plugin_id = Uuid::new_v4();
        let (status, body) = create_app(
            &router,
            cid,
            json!({
                "name": "Full App",
                "type": "rest_api",
                "applicationKey": "Custom.Key_1:2",
                "description": "Some description",
                "status": "draft",
                "pluginId": plugin_id.to_string(),
                "ownerUserId": "user-9",
                "metadata": { "x": 1 },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["applicationKey"], "Custom.Key_1:2");
        assert_eq!(body["description"], "Some description");
        assert_eq!(body["status"], "draft");
        assert_eq!(body["pluginId"], plugin_id.to_string());
        assert_eq!(body["ownerUserId"], "user-9");
        assert_eq!(body["metadata"], json!({ "x": 1 }));
        let _ = state;
    }

    #[tokio::test]
    async fn post_duplicate_name_and_key_answer_409() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "KC").await;
        let (status, _) = create_app(
            &router,
            cid,
            json!({ "name": "App One", "type": "rest_api", "applicationKey": "key-one" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);

        for body in [
            json!({ "name": "App One", "type": "rest_api", "applicationKey": "key-two" }),
            json!({ "name": "App Two", "type": "rest_api", "applicationKey": "key-one" }),
        ] {
            let (status, response) = create_app(&router, cid, body).await;
            assert_eq!(status, StatusCode::CONFLICT, "{response}");
            assert_eq!(
                response["error"],
                "A tool access record with that name already exists"
            );
            assert_eq!(response["code"], "tool_access_name_conflict");
        }
    }

    #[tokio::test]
    async fn post_validation_matrix() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "KD").await;
        let long_description = "x".repeat(4001);
        for body in [
            json!({ "type": "rest_api" }),
            json!({ "name": "   ", "type": "rest_api" }),
            json!({ "name": "Ok", "type": "bogus" }),
            json!({ "name": "Ok", "type": "rest_api", "applicationKey": "-leading" }),
            json!({ "name": "Ok", "type": "rest_api", "applicationKey": "has space" }),
            json!({ "name": "Ok", "type": "rest_api", "description": long_description }),
            json!({ "name": "Ok", "type": "rest_api", "metadata": [1, 2] }),
            json!({ "name": "Ok", "type": "rest_api", "ownerAgentId": "nope" }),
            json!({ "name": "Ok", "type": "rest_api", "status": "bogus" }),
        ] {
            let (status, response) = create_app(&router, cid, body.clone()).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
        }
    }

    #[tokio::test]
    async fn post_owner_agent_cross_company_422_and_gates() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KE").await;
        let foreign_cid = create_company(&router, "KF").await;
        let (foreign_agent, _) = agent_key(&router, foreign_cid).await;

        let (status, body) = create_app(
            &router,
            cid,
            json!({
                "name": "Owned Elsewhere", "type": "rest_api",
                "ownerAgentId": foreign_agent.to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Tool application owner agent must belong to the same company"
        );

        let (status, body) = create_app(
            &router,
            cid,
            json!({
                "name": "Owned Ghost", "type": "rest_api",
                "ownerAgentId": Uuid::new_v4().to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (status, body) = send(
            router.clone(),
            anonymous_request(
                Method::POST,
                &company_uri(cid),
                Some(json!({ "name": "Anon", "type": "rest_api" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (_, own_key) = agent_key(&router, cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &company_uri(cid),
                &own_key,
                Some(json!({ "name": "Agent App", "type": "rest_api" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        let viewer = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
            restricted_key: false,
        };
        let result = create_application(
            State(state.clone()),
            viewer,
            Path(cid.to_string()),
            Json(json!({ "name": "Viewer App", "type": "rest_api" })),
        )
        .await;
        let err = result.expect_err("viewer refused");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn patch_happy_ignores_type_and_key_and_logs() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KG").await;
        let (status, created) = create_app(
            &router,
            cid,
            json!({ "name": "Original", "type": "rest_api" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &item_uri(id),
                Some(json!({
                    "name": "Renamed", "type": "chat", "applicationKey": "other-key"
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Renamed");
        assert_eq!(body["type"], "rest_api");
        assert_eq!(body["applicationKey"], created["applicationKey"]);
        assert_eq!(activity_count(&state, "tool_application.updated").await, 1);
        let detail: String = sqlx::query_scalar(
            "SELECT details FROM activity_log WHERE action = 'tool_application.updated'",
        )
        .fetch_one(state.store.pool())
        .await
        .expect("activity details");
        let parsed: Value = serde_json::from_str(&detail).expect("details json");
        assert_eq!(parsed["name"], "Renamed");
    }

    #[tokio::test]
    async fn patch_empty_refine_and_null_never_clears() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "KH").await;
        let (status, created) = create_app(
            &router,
            cid,
            json!({ "name": "App", "type": "rest_api", "description": "Keep me" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");

        for body in [json!({}), json!({ "unknownKey": 1 })] {
            let (status, response) = send(
                router.clone(),
                board_request(Method::PATCH, &item_uri(id), Some(body.clone())),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {response}");
            assert_eq!(
                response["error"],
                "At least one tool application field is required"
            );
        }

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &item_uri(id),
                Some(json!({ "description": null, "metadata": null, "type": "chat" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["description"], "Keep me");
        assert_eq!(body["type"], "rest_api");

        let (status, body) = send(
            router,
            board_request(
                Method::PATCH,
                &item_uri(id),
                Some(json!({ "description": "" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["description"], "");
    }

    #[tokio::test]
    async fn patch_duplicate_name_and_masking() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KI").await;
        let foreign_cid = create_company(&router, "KJ").await;
        let (_, first) =
            create_app(&router, cid, json!({ "name": "First", "type": "rest_api" })).await;
        let _ = first;
        let (status, second) = create_app(
            &router,
            cid,
            json!({ "name": "Second", "type": "rest_api" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        let second_id = Uuid::parse_str(second["id"].as_str().expect("id")).expect("uuid");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &item_uri(second_id),
                Some(json!({ "name": "First" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "A tool access record with that name already exists"
        );
        assert_eq!(body["code"], "tool_access_name_conflict");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &item_uri(Uuid::new_v4()),
                Some(json!({ "name": "Ghost" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool application not found");

        // Foreign application under a same-company board actor:
        // masked to the same 404 (direct call).
        let (status, foreign) = create_app(
            &router,
            foreign_cid,
            json!({ "name": "Foreign", "type": "rest_api" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{foreign}");
        let foreign_id = Uuid::parse_str(foreign["id"].as_str().expect("id")).expect("uuid");
        let result = update_application(
            State(state.clone()),
            session_board(Uuid::new_v4(), vec![cid]),
            Path(foreign_id.to_string()),
            Json(json!({ "name": "Nope" })),
        )
        .await;
        let (status, body) = match result {
            Ok(response) => body_of(response).await,
            Err(err) => body_of(err.into_response()).await,
        };
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool application not found");
    }

    #[tokio::test]
    async fn delete_happy_blocked_and_masking() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "KK").await;
        let (status, created) = create_app(
            &router,
            cid,
            json!({ "name": "Deletable", "type": "rest_api" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");

        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &item_uri(id), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["name"], "Deletable");
        assert!(
            state
                .store
                .get_tool_application(cid, id)
                .await
                .expect("reread")
                .is_none()
        );
        assert_eq!(activity_count(&state, "tool_application.deleted").await, 1);

        let (status, created) = create_app(
            &router,
            cid,
            json!({ "name": "Blocked", "type": "rest_api" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let blocked_id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        seed_connection(&state, cid, blocked_id).await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &item_uri(blocked_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "This application still has connections. \
             Remove its connections or archive the application instead of deleting it."
        );
        assert_eq!(body["details"]["connectionCount"], 1);
        assert!(
            state
                .store
                .get_tool_application(cid, blocked_id)
                .await
                .expect("reread")
                .is_some()
        );

        let (status, body) = send(
            router.clone(),
            anonymous_request(Method::DELETE, &item_uri(blocked_id), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, body) = send(
            router,
            board_request(Method::DELETE, &item_uri(Uuid::new_v4()), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool application not found");
    }
}
