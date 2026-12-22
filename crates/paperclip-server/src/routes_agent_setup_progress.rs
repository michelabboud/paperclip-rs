//! Agent setup progress (W4-24): the board-to-agent checklist
//! handoff over migration 0105.
//!
//! Real here: board create (201 handoff with the one-time
//! `pcsp_` token; only its SHA-256 hash is stored), the three
//! token-authenticated agent writes (checklist replace, item
//! merge, one-shot finish) with CAS on `update_count`, per-create
//! cleanup, and the in-transaction activity rows.
//!
//! Deferred loudly: the typed WS live publish
//! `agent_setup_progress.updated` (F3 — Rust live events are
//! poll-based, no broadcast bus; consumers poll activity and the
//! W4-06 board read); the faithful `connections:configure`
//! scoped-grant guard on create (F2 — board-only divergence,
//! subject 422/404 parity kept); the OpenAPI
//! `AgentSetupTokenAuth` documentation (F4). The board read GET
//! is W4-06.
//!
//! Gate order (TS parity, frozen): agent routes validate the body
//! (400) → item-key pattern 404 → malformed-id 404 → token gate
//! 401/410/409/429 → existence 404/422 → CAS 409. The three agent
//! routes are auth-exempt at the middleware (handlers carry no
//! Actor extractor); board create stays behind the board gate.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{post, put};
use base64::Engine as _;
use paperclip_db::AgentSetupProgressRow;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_skill_test_fixtures::board_actor_id;

type HandlerResult = Result<Response, ApiError>;

const MAX_ITEMS: usize = 20;
const MAX_TITLE: usize = 120;
const MAX_DETAIL: usize = 500;
const MAX_UPDATES: i64 = 300;
const ITEM_STATUSES: [&str; 4] = ["pending", "in_progress", "done", "failed"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/agent-setup-progress/{id}/checklist",
            put(set_checklist),
        )
        .route(
            "/api/agent-setup-progress/{id}/items/{key}",
            post(update_item),
        )
        .route(
            "/api/agent-setup-progress/{id}/finish",
            post(finish_progress),
        )
        .route(
            "/api/companies/{cid}/agent-setup-progress",
            post(create_progress),
        )
}

// -- token mint/verify ---------------------------------------------------

fn mint_setup_token() -> Result<String, ApiError> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(format!(
        "pcsp_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    ))
}

fn token_hashes_match(left: &str, right: &str) -> bool {
    use subtle::ConstantTimeEq;
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

/// TS `openForAgent` header parse: `^Bearer\s+(\S+)$` case-insensitive.
fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let raw = headers.get("authorization")?.to_str().ok()?;
    let prefix = raw.get(..6)?;
    if !prefix.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let rest = &raw[6..];
    let token = rest.trim_start();
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return None;
    }
    Some(token.to_owned())
}

fn now_stamp() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::now_utc()
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn coded(status: StatusCode, message: &str, code: &str) -> ApiError {
    ApiError::detailed(status, message, code, json!({}))
}

fn unauthorized() -> ApiError {
    coded(
        StatusCode::UNAUTHORIZED,
        "This setup progress link is not valid. Copy the setup prompt from Paperclip again.",
        "agent_setup_progress_unauthorized",
    )
}

/// Token gate (TS `openForAgent`): token match → expiry (410) →
/// finished (409) → update limit (429). Unknown id answers the
/// same 401 as a wrong token.
async fn open_for_agent(
    state: &AppState,
    headers: &HeaderMap,
    id: Uuid,
) -> Result<AgentSetupProgressRow, ApiError> {
    let Some(token) = bearer_token(headers) else {
        return Err(unauthorized());
    };
    let Some(row) = state.store.get_agent_setup_progress(id).await? else {
        return Err(unauthorized());
    };
    if !token_hashes_match(&sha256_hex(&token), &row.token_hash) {
        return Err(unauthorized());
    }
    if row.expires_at.as_str() <= now_stamp().as_str() {
        return Err(coded(
            StatusCode::GONE,
            "This setup progress link expired. Copy the setup prompt from Paperclip again.",
            "agent_setup_progress_expired",
        ));
    }
    if row.status == "done" || row.status == "failed" {
        return Err(coded(
            StatusCode::CONFLICT,
            "This setup already finished.",
            "agent_setup_progress_finished",
        ));
    }
    if row.update_count >= MAX_UPDATES {
        return Err(coded(
            StatusCode::TOO_MANY_REQUESTS,
            "This setup checklist has had too many updates.",
            "agent_setup_progress_update_limit",
        ));
    }
    Ok(row)
}

fn parse_progress_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw.trim()).map_err(|_| ApiError::not_found("Setup progress not found"))
}

// -- validation ------------------------------------------------------------

fn validation_error() -> ApiError {
    ApiError::bad_request("Validation error")
}

fn check_strict(obj: &serde_json::Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    if obj.keys().all(|key| allowed.contains(&key.as_str())) {
        Ok(())
    } else {
        Err(validation_error())
    }
}

/// TS `text(max)`: trim, min 1, max `max` (chars after trim).
fn parse_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<String, ApiError> {
    let raw = obj
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(validation_error)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max {
        return Err(validation_error());
    }
    Ok(trimmed.to_owned())
}

fn parse_optional_text(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match obj.get(key) {
        None => Ok(None),
        Some(_) => Ok(Some(parse_text(obj, key, max)?)),
    }
}

fn valid_item_key(key: &str) -> bool {
    // `/^[a-z0-9][a-z0-9_-]{0,39}$/` after zod trim.
    let trimmed = key.trim();
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) if first.is_ascii_lowercase() || first.is_ascii_digit() => {}
        _ => return false,
    }
    trimmed.chars().count() <= 40
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

struct ChecklistItem {
    key: String,
    title: String,
    status: String,
    detail: Option<String>,
}

fn parse_set_checklist(body: &Value) -> Result<Vec<ChecklistItem>, ApiError> {
    let obj = body.as_object().ok_or_else(validation_error)?;
    check_strict(obj, &["items"])?;
    let raw_items = obj
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(validation_error)?;
    if raw_items.is_empty() || raw_items.len() > MAX_ITEMS {
        return Err(validation_error());
    }
    let mut items = Vec::with_capacity(raw_items.len());
    let mut seen: Vec<String> = Vec::new();
    for raw in raw_items {
        let item = raw.as_object().ok_or_else(validation_error)?;
        check_strict(item, &["key", "title", "status", "detail"])?;
        // detail is NOT nullable on set: present non-string fails.
        if matches!(item.get("detail"), Some(Value::Null)) {
            return Err(validation_error());
        }
        let key_raw = item
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(validation_error)?;
        if !valid_item_key(key_raw) {
            return Err(validation_error());
        }
        let key = key_raw.trim().to_owned();
        if seen.contains(&key) {
            return Err(validation_error());
        }
        seen.push(key.clone());
        let title = parse_text(item, "title", MAX_TITLE)?;
        let status = match item.get("status") {
            None => "pending".to_owned(),
            Some(Value::String(text)) if ITEM_STATUSES.contains(&text.as_str()) => text.clone(),
            _ => return Err(validation_error()),
        };
        let detail = parse_optional_text(item, "detail", MAX_DETAIL)?;
        items.push(ChecklistItem {
            key,
            title,
            status,
            detail,
        });
    }
    Ok(items)
}

fn items_json(items: &[ChecklistItem]) -> String {
    Value::Array(
        items
            .iter()
            .map(|item| {
                json!({
                    "key": item.key,
                    "title": item.title,
                    "status": item.status,
                    "detail": item.detail,
                })
            })
            .collect(),
    )
    .to_string()
}

// -- projection / responses ------------------------------------------------

fn progress_view(row: &AgentSetupProgressRow) -> Value {
    let items: Value = serde_json::from_str(&row.items_json).unwrap_or_else(|_| json!([]));
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "purpose": row.purpose,
        "subjectId": row.subject_id,
        "status": row.status,
        "items": items,
        "summary": row.summary,
        "expiresAt": row.expires_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn progress_response(row: &AgentSetupProgressRow, status: StatusCode) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert("cache-control", HeaderValue::from_static("no-store"));
    (status, headers, Json(progress_view(row))).into_response()
}

fn conflict_error() -> ApiError {
    coded(
        StatusCode::CONFLICT,
        "The checklist changed at the same time. Send the update again.",
        "agent_setup_progress_conflict",
    )
}

// -- agent handlers (no Actor) ----------------------------------------------

async fn set_checklist(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> HandlerResult {
    let items = parse_set_checklist(&body)?;
    let id = parse_progress_id(&raw_id)?;
    let row = open_for_agent(&state, &headers, id).await?;
    let item_count = items.len();
    match state
        .store
        .set_agent_setup_checklist(id, row.update_count, &items_json(&items), item_count)
        .await?
    {
        Some(saved) => Ok(progress_response(&saved, StatusCode::OK)),
        None => Err(conflict_error()),
    }
}

async fn update_item(
    State(state): State<AppState>,
    Path((raw_id, raw_key)): Path<(String, String)>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> HandlerResult {
    // Validate body first (TS parity), then URL key pattern, then
    // malformed-id 404, then the token gate.
    let obj = body.as_object().ok_or_else(validation_error)?;
    check_strict(obj, &["status", "detail"])?;
    let status = match obj.get("status") {
        Some(Value::String(text)) if ITEM_STATUSES.contains(&text.as_str()) => text.clone(),
        _ => return Err(validation_error()),
    };
    let detail: Option<Option<String>> = match obj.get("detail") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(_) => Some(Some(parse_text(obj, "detail", MAX_DETAIL)?)),
    };
    if !valid_item_key(&raw_key) {
        return Err(ApiError::not_found("Checklist item not found"));
    }
    let id = parse_progress_id(&raw_id)?;
    let row = open_for_agent(&state, &headers, id).await?;
    match state
        .store
        .update_agent_setup_item(id, row.update_count, raw_key.trim(), &status, detail)
        .await
    {
        Ok(saved) => Ok(progress_response(&saved, StatusCode::OK)),
        Err(paperclip_db::StoreError::Conflict(_)) => Err(conflict_error()),
        Err(paperclip_db::StoreError::NotFound(key)) => Err(ApiError::not_found(format!(
            "The checklist has no item \"{key}\". Set the checklist first, then update its items by key."
        ))),
        Err(e) => Err(e.into()),
    }
}

async fn finish_progress(
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> HandlerResult {
    let obj = body.as_object().ok_or_else(validation_error)?;
    check_strict(obj, &["status", "summary"])?;
    let status = match obj.get("status") {
        Some(Value::String(text)) if text == "done" || text == "failed" => text.clone(),
        _ => return Err(validation_error()),
    };
    let summary = parse_optional_text(obj, "summary", MAX_DETAIL)?;
    let id = parse_progress_id(&raw_id)?;
    let row = open_for_agent(&state, &headers, id).await?;
    // Empty + done → 422 before the CAS (TS service order).
    let items_empty = serde_json::from_str::<Value>(&row.items_json)
        .map(|value| value.as_array().is_some_and(|arr| arr.is_empty()))
        .unwrap_or(true);
    if items_empty && status == "done" {
        return Err(coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Set the checklist before finishing.",
            "agent_setup_progress_empty",
        ));
    }
    match state
        .store
        .finish_agent_setup_progress(id, row.update_count, &status, summary)
        .await
    {
        Ok(saved) => Ok(progress_response(&saved, StatusCode::OK)),
        Err(paperclip_db::StoreError::Conflict(_)) => Err(conflict_error()),
        Err(paperclip_db::StoreError::InvalidData(kind, _))
            if kind == "agent_setup_progress_empty" =>
        {
            Err(coded(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Set the checklist before finishing.",
                "agent_setup_progress_empty",
            ))
        }
        Err(e) => Err(e.into()),
    }
}

// -- board create -------------------------------------------------------------

async fn create_progress(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_cid): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> HandlerResult {
    // TS order: validate → board → companyId parse → company access
    // → subject guard. House strings for the board/company fences.
    let obj = body.as_object().ok_or_else(validation_error)?;
    check_strict(obj, &["purpose", "subjectId"])?;
    let purpose = match obj.get("purpose") {
        Some(Value::String(text)) if text == "aws_connection" => text.clone(),
        _ => return Err(validation_error()),
    };
    let subject_id = parse_optional_text(obj, "subjectId", 200)?;
    actor.require_board()?;
    let cid = Uuid::parse_str(raw_cid.trim()).map_err(|_| validation_error())?;
    actor.require_company(cid)?;
    // Subject guard (aws_connection only; the sole purpose):
    // scoped-grant `connections:configure` check deferred (F2).
    let Some(subject_raw) = subject_id else {
        return Err(coded(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Name the connection being set up.",
            "agent_setup_progress_subject_required",
        ));
    };
    let subject_uuid = Uuid::parse_str(&subject_raw)
        .map_err(|_| ApiError::not_found("Tool connection not found"))?;
    if state
        .store
        .get_tool_connection_in_company(cid, subject_uuid)
        .await?
        .is_none()
    {
        return Err(ApiError::not_found("Tool connection not found"));
    }

    let token = mint_setup_token()?;
    let token_hash = sha256_hex(&token);
    let actor_id = board_actor_id(&actor);
    let row = state
        .store
        .create_agent_setup_progress(
            cid,
            &purpose,
            Some(&subject_raw),
            &token_hash,
            Some(&actor_id),
            &actor_id,
        )
        .await?;

    let origin = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .map(|host| format!("http://{host}"))
        .unwrap_or_default()
        .trim_end_matches('/')
        .to_owned();
    let base = format!("{origin}/api/agent-setup-progress/{}", row.id);
    let mut response_headers = HeaderMap::new();
    response_headers.insert("cache-control", HeaderValue::from_static("no-store"));
    response_headers.insert("pragma", HeaderValue::from_static("no-cache"));
    Ok((
        StatusCode::CREATED,
        response_headers,
        Json(json!({
            "progress": progress_view(&row),
            "token": token,
            "urls": {
                "checklist": format!("{base}/checklist"),
                "item": format!("{base}/items/{{key}}"),
                "finish": format!("{base}/finish"),
            },
        })),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::body::to_bytes;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-setup-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn fresh_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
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

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn seed_connection(state: &AppState, cid: Uuid, tag: &str) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-{tag}")),
                    name: format!("App {tag}"),
                    type_: "paperclip_plugin".to_owned(),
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
        state
            .store
            .create_tool_connection(
                cid,
                &NewToolConnection {
                    id: Uuid::now_v7(),
                    application_id: app.id,
                    application_to_create: None,
                    name: format!("Conn {tag}"),
                    uid: format!("conn/{tag}"),
                    connection_kind: "managed".to_owned(),
                    connection_purpose: "ai".to_owned(),
                    ownership: "customer".to_owned(),
                    transport: "mcp_remote".to_owned(),
                    auth_kind: "oauth".to_owned(),
                    credential_policy: "per_user".to_owned(),
                    status: "active".to_owned(),
                    enabled: true,
                    agent_instructions: None,
                    config: "{}".to_owned(),
                    transport_config: "{}".to_owned(),
                    credential_refs: "[]".to_owned(),
                    credential_secret_refs: "[]".to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: Some("owner".to_owned()),
                },
            )
            .await
            .expect("connection")
            .id
    }

    fn auth_header(token: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            HeaderValue::from_str(&format!("Bearer {token}")).expect("header"),
        );
        headers.insert("host", HeaderValue::from_static("localhost"));
        headers
    }

    async fn create_handoff(state: &AppState, cid: Uuid, subject: Uuid) -> (Uuid, String) {
        let actor = session_board(Uuid::new_v4(), vec![cid]);
        let (status, body) = finish(
            create_progress(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                auth_header("unused"),
                Json(json!({
                    "purpose": "aws_connection",
                    "subjectId": subject.to_string()
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id: Uuid = serde_json::from_value(body["progress"]["id"].clone()).expect("id");
        let token = body["token"].as_str().expect("token").to_owned();
        (id, token)
    }

    #[tokio::test]
    async fn lifecycle_create_set_update_finish() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "SPL1").await;
        let subject = seed_connection(&state, cid, "one").await;
        let (id, token) = create_handoff(&state, cid, subject).await;
        assert!(token.starts_with("pcsp_"), "{token}");
        assert_eq!(token.len(), 48);

        // Set checklist.
        let (status, body) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&token),
                Json(json!({
                    "items": [
                        {"key": "aws-creds", "title": "AWS creds"},
                        {"key": "region", "title": "Region", "status": "in_progress",
                         "detail": "choosing"}
                    ]
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "in_progress");
        assert_eq!(body["items"][0]["status"], "pending");
        assert_eq!(body["items"][0]["detail"], Value::Null);
        assert!(body.get("tokenHash").is_none());

        // Update one item.
        let (status, body) = finish(
            update_item(
                State(state.clone()),
                Path((id.to_string(), "aws-creds".to_owned())),
                auth_header(&token),
                Json(json!({ "status": "done", "detail": "configured" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"][0]["status"], "done");
        assert_eq!(body["items"][0]["detail"], "configured");

        // Finish done ticks everything.
        let (status, body) = finish(
            finish_progress(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&token),
                Json(json!({ "status": "done", "summary": "ready" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "done");
        assert_eq!(body["summary"], "ready");
        assert_eq!(body["items"][1]["status"], "done");

        // Second finish: 409 finished.
        let (status, body) = finish(
            finish_progress(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&token),
                Json(json!({ "status": "done" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "agent_setup_progress_finished");
    }

    #[tokio::test]
    async fn token_gate_matrix_and_order_pins() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "SPL2").await;
        let subject = seed_connection(&state, cid, "two").await;
        let (id, token) = create_handoff(&state, cid, subject).await;
        let valid_body = json!({
            "items": [{"key": "a", "title": "A"}]
        });

        // Bad body + no token: 400 first (TS parity pin).
        let (status, _) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                HeaderMap::new(),
                Json(json!({ "items": [] })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        // Malformed id + valid body + no token: 404 before token.
        let (status, body) = finish(
            set_checklist(
                State(state.clone()),
                Path("nope".to_owned()),
                HeaderMap::new(),
                Json(valid_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Setup progress not found");

        // Bad URL key beats malformed id (item route order).
        let (status, body) = finish(
            update_item(
                State(state.clone()),
                Path(("nope".to_owned(), "Bad Key!".to_owned())),
                HeaderMap::new(),
                Json(json!({ "status": "done" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Checklist item not found");

        // Missing token → 401 coded.
        let (status, body) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                HeaderMap::new(),
                Json(valid_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["code"], "agent_setup_progress_unauthorized");

        // Wrong token → same 401.
        let (status, _) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                auth_header("pcsp_wrong"),
                Json(valid_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Another row's token → same 401.
        let (other_id, other_token) = create_handoff(&state, cid, subject).await;
        assert_ne!(other_id, id);
        let (status, _) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&other_token),
                Json(valid_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Unknown (well-formed) id + token → 401, not 404.
        let (status, _) = finish(
            set_checklist(
                State(state.clone()),
                Path(Uuid::new_v4().to_string()),
                auth_header(&token),
                Json(valid_body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Expired (forced) → 410.
        sqlx::query("UPDATE agent_setup_progress SET expires_at = ? WHERE id = ?")
            .bind("2020-01-01T00:00:00.000Z")
            .bind(id.to_string())
            .execute(state.store.pool())
            .await
            .expect("force expiry");
        let (status, body) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&token),
                Json(valid_body),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::GONE);
        assert_eq!(body["code"], "agent_setup_progress_expired");
    }

    #[tokio::test]
    async fn update_limit_and_unknown_item() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "SPL3").await;
        let subject = seed_connection(&state, cid, "three").await;
        let (id, token) = create_handoff(&state, cid, subject).await;

        let (status, _) = finish(
            set_checklist(
                State(state.clone()),
                Path(id.to_string()),
                auth_header(&token),
                Json(json!({ "items": [{"key": "a", "title": "A"}] })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Unknown well-formed key → exact 404 sentence.
        let (status, body) = finish(
            update_item(
                State(state.clone()),
                Path((id.to_string(), "missing".to_owned())),
                auth_header(&token),
                Json(json!({ "status": "done" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body["error"],
            "The checklist has no item \"missing\". Set the checklist first, then update its items by key."
        );

        // Forced update_count at the 300 ceiling → 429 before CAS.
        sqlx::query("UPDATE agent_setup_progress SET update_count = 300 WHERE id = ?")
            .bind(id.to_string())
            .execute(state.store.pool())
            .await
            .expect("force count");
        let (status, body) = finish(
            update_item(
                State(state.clone()),
                Path((id.to_string(), "a".to_owned())),
                auth_header(&token),
                Json(json!({ "status": "done" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["code"], "agent_setup_progress_update_limit");
    }

    #[tokio::test]
    async fn validation_bounds_matrix() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "SPL4").await;
        let subject = seed_connection(&state, cid, "four").await;
        let (id, token) = create_handoff(&state, cid, subject).await;
        let headers = auth_header(&token);

        let set_cases: Vec<Value> = vec![
            json!({ "items": [] }),
            json!({ "items": [{"key": "Bad", "title": "T"}] }),
            json!({ "items": [{"key": "a", "title": "T"}, {"key": "a", "title": "T2"}] }),
            json!({ "items": [{"key": "a", "title": "x".repeat(121)}] }),
            json!({ "items": [{"key": "a", "title": "T", "detail": "x".repeat(501)}] }),
            json!({ "items": [{"key": "a", "title": "T", "detail": null}] }),
            json!({ "items": [{"key": "a", "title": "   "}] }),
            json!({ "items": [{"key": "a", "title": "T", "bogus": 1}] }),
            json!({ "items": [{"key": "a", "title": "T"}], "extra": 1 }),
            json!({ "items": [{"key": "a", "title": "T", "status": "bogus"}] }),
            json!({ "items": (0..21).map(|i| json!({"key": format!("k{i}"), "title": "T"})).collect::<Vec<_>>() }),
        ];
        for body in set_cases {
            let (status, resp) = finish(
                set_checklist(
                    State(state.clone()),
                    Path(id.to_string()),
                    headers.clone(),
                    Json(body),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{resp}");
        }

        // Finish: bad status enum; empty + done → 422; empty + failed OK.
        let (status, _) = finish(
            finish_progress(
                State(state.clone()),
                Path(id.to_string()),
                headers.clone(),
                Json(json!({ "status": "pending" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);

        let (status, body) = finish(
            finish_progress(
                State(state.clone()),
                Path(id.to_string()),
                headers.clone(),
                Json(json!({ "status": "done" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["code"], "agent_setup_progress_empty");

        let (status, body) = finish(
            finish_progress(
                State(state.clone()),
                Path(id.to_string()),
                headers,
                Json(json!({ "status": "failed" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");
    }

    #[tokio::test]
    async fn create_subject_guard_and_handoff_shape() {
        let state = fresh_state().await;
        let cid = seed_company(&state, "SPL5").await;
        let other_cid = seed_company(&state, "SPL6").await;
        let subject = seed_connection(&state, cid, "five").await;
        let foreign_subject = seed_connection(&state, other_cid, "six").await;
        let actor = session_board(Uuid::new_v4(), vec![cid]);

        // Missing subject → 422 coded.
        let (status, body) = finish(
            create_progress(
                State(state.clone()),
                actor.clone(),
                Path(cid.to_string()),
                auth_header("x"),
                Json(json!({ "purpose": "aws_connection" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "Name the connection being set up.");
        assert_eq!(body["code"], "agent_setup_progress_subject_required");

        // Non-UUID subject → identical 404 (never 500).
        let (status, body) = finish(
            create_progress(
                State(state.clone()),
                actor.clone(),
                Path(cid.to_string()),
                auth_header("x"),
                Json(json!({ "purpose": "aws_connection", "subjectId": "abc" })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Tool connection not found");

        // Foreign connection → identical 404.
        let (status, _) = finish(
            create_progress(
                State(state.clone()),
                actor.clone(),
                Path(cid.to_string()),
                auth_header("x"),
                Json(json!({
                    "purpose": "aws_connection",
                    "subjectId": foreign_subject.to_string()
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Happy: 201 handoff with literal {key} URL + no-store.
        let (status, body) = finish(
            create_progress(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                auth_header("x"),
                Json(json!({
                    "purpose": "aws_connection",
                    "subjectId": subject.to_string()
                })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["progress"]["status"], "waiting");
        assert_eq!(body["progress"]["subjectId"], subject.to_string());
        assert!(
            body["urls"]["item"]
                .as_str()
                .expect("item url")
                .contains("{key}")
        );
        assert!(
            body["urls"]["checklist"]
                .as_str()
                .expect("cl")
                .ends_with("/checklist")
        );
        assert!(body["token"].as_str().expect("token").starts_with("pcsp_"));
    }
}
