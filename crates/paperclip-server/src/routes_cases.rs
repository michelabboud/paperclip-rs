//! Cases bounded-core routes (Phase 10 contract section S3):
//! upsert-by-(company,type,key) with identity allocation, types,
//! bounded list, detail, patch, issue links, events, and the
//! issue-to-cases read — all behind `enableCases` (default
//! false -> 404 `cases_disabled`, checked FIRST).
//!
//! Authz is the recorded bounded divergence D3: `require_company`
//! plus company-scoped SQL everywhere (cross-company 404).
//! Upstream retained-source filtering and the sourceTrust write
//! gate are DEFERRED LOUD; `case_access_sources` rows are still
//! written on link/project retain semantics by the store so the
//! substrate is not re-migrated later. Case documents,
//! attachments, labels, handoffs, the agentRead variant, and
//! auto-linking the run issue stay deferred with no route.
//!
//! Detail emits the deferred embeds absent/null (`documents`,
//! `attachments`, `labels` empty; `workIssue`, `workflow`,
//! `pendingHandoff`, `taskRollup` null) plus `parent` and
//! `links`. Links have no pinned store op, so one direct pool
//! read shapes them (precedent: workspace-preferences).
//! Wiring (`pub mod`, `app()` merge, ROUTE_CATALOG) is INT's.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

const CASE_STATUSES: [&str; 6] = [
    "draft",
    "in_progress",
    "in_review",
    "approved",
    "done",
    "cancelled",
];
const LINK_ROLES: [&str; 3] = ["origin", "work", "reference"];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/cases",
            post(create_case).get(list_cases),
        )
        .route("/api/companies/{cid}/cases/types", get(list_case_types))
        .route("/api/cases/{id}", get(get_case).patch(patch_case_handler))
        .route("/api/cases/{id}/links", post(create_case_link))
        .route("/api/cases/{id}/events", get(list_case_events))
        .route("/api/issues/{issue_id}/cases", get(list_cases_for_issue))
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Flag check FIRST on every S3 route (contract section 2.3).
async fn assert_enabled(state: &AppState) -> Result<(), ApiError> {
    let settings = state.store.get_instance_settings().await?;
    let enabled = settings
        .get("experimental")
        .and_then(|e| e.get("enableCases"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if enabled {
        Ok(())
    } else {
        Err(ApiError::not_found("cases_disabled"))
    }
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

/// Actor identity for case rows/events: board user id string
/// (`local-board` for the nil-UUID implicit board, house
/// precedent) or the agent id.
fn actor_values(actor: &Actor) -> (&'static str, Option<String>, Option<Uuid>) {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => ("user", Some("local-board".to_owned()), None),
        Actor::Board { user_id, .. } if !user_id.is_nil() => {
            ("user", Some(user_id.to_string()), None)
        }
        Actor::Board { .. } => ("user", Some("local-board".to_owned()), None),
        Actor::Agent { agent_id, .. } => ("agent", None, Some(*agent_id)),
        Actor::None => ("system", None, None),
    }
}

fn row_str(row: &Value, key: &str) -> Option<String> {
    row.get(key).and_then(Value::as_str).map(str::to_owned)
}

struct LoadedCase {
    row: Value,
    company_id: Uuid,
    case_id: Uuid,
}

/// Locate a case by UUID id or identifier (upstream
/// `loadCaseByIdOrIdentifier` bounded to the actor's company
/// gate): a pool read finds the owning company, `require_company`
/// answers cross-company 404, then the pinned by-ref op loads
/// the row.
async fn load_case(state: &AppState, actor: &Actor, raw_ref: &str) -> Result<LoadedCase, ApiError> {
    let trimmed = raw_ref.trim();
    let found = if let Ok(case_uuid) = Uuid::parse_str(trimmed) {
        sqlx::query(
            "SELECT company_id FROM cases WHERE id = ? OR lower(identifier) = lower(?) LIMIT 1",
        )
        .bind(case_uuid.to_string())
        .bind(trimmed)
        .fetch_optional(state.store.pool())
        .await
    } else {
        sqlx::query("SELECT company_id FROM cases WHERE lower(identifier) = lower(?) LIMIT 1")
            .bind(trimmed)
            .fetch_optional(state.store.pool())
            .await
    }
    .map_err(|e| ApiError::from(paperclip_db::StoreError::Database(e)))?;
    let Some(found) = found else {
        return Err(ApiError::not_found("Case not found"));
    };
    let company_raw: String = sqlx::Row::try_get(&found, "company_id").unwrap_or_default();
    let company_id =
        Uuid::parse_str(&company_raw).map_err(|_| ApiError::not_found("Case not found"))?;
    actor.require_company(company_id)?;
    let row = state
        .store
        .get_case_by_ref(company_id, trimmed)
        .await?
        .ok_or_else(|| ApiError::not_found("Case not found"))?;
    let case_id = row_str(&row, "id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| ApiError::internal("case row missing id"))?;
    Ok(LoadedCase {
        row,
        company_id,
        case_id,
    })
}

/// Detail shape: the row plus deferred embeds absent/null,
/// `parent` summary, and issue links.
async fn case_detail(state: &AppState, loaded: &LoadedCase) -> Result<Value, ApiError> {
    let mut obj = loaded.row.as_object().cloned().unwrap_or_default();
    obj.insert("documents".to_owned(), json!([]));
    obj.insert("attachments".to_owned(), json!([]));
    obj.insert("labels".to_owned(), json!([]));
    obj.insert("workIssue".to_owned(), Value::Null);
    obj.insert("workflow".to_owned(), Value::Null);
    obj.insert("pendingHandoff".to_owned(), Value::Null);
    obj.insert("taskRollup".to_owned(), Value::Null);
    let parent = match row_str(&loaded.row, "parentCaseId").and_then(|s| Uuid::parse_str(&s).ok()) {
        Some(parent_id) => state
            .store
            .get_case_by_ref(loaded.company_id, &parent_id.to_string())
            .await?
            .map(|p| {
                json!({
                    "id": p.get("id").cloned().unwrap_or(Value::Null),
                    "identifier": p.get("identifier").cloned().unwrap_or(Value::Null),
                    "title": p.get("title").cloned().unwrap_or(Value::Null),
                    "caseType": p.get("caseType").cloned().unwrap_or(Value::Null),
                    "status": p.get("status").cloned().unwrap_or(Value::Null),
                })
            }),
        None => None,
    };
    obj.insert("parent".to_owned(), parent.unwrap_or(Value::Null));
    obj.insert(
        "links".to_owned(),
        json!(load_case_links(state, loaded).await?),
    );
    Ok(Value::Object(obj))
}

async fn load_case_links(state: &AppState, loaded: &LoadedCase) -> Result<Value, ApiError> {
    let rows = sqlx::query(
        "SELECT * FROM case_issue_links WHERE company_id = ? AND case_id = ? \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(loaded.company_id.to_string())
    .bind(loaded.case_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(|e| ApiError::from(paperclip_db::StoreError::Database(e)))?;
    let mut links = Vec::with_capacity(rows.len());
    for row in &rows {
        let text =
            |key: &str| -> Option<String> { sqlx::Row::try_get(row, key).unwrap_or_default() };
        links.push(json!({
            "id": text("id"),
            "companyId": text("company_id"),
            "caseId": text("case_id"),
            "issueId": text("issue_id"),
            "role": text("role"),
            "createdByRunId": text("created_by_run_id"),
            "createdAt": text("created_at"),
            "updatedAt": text("updated_at"),
        }));
    }
    Ok(Value::Array(links))
}

// -- body validation -------------------------------------------------------------

fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))
}

fn reject_only_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

fn present(body: &Value, key: &str) -> bool {
    body.as_object().is_some_and(|o| o.contains_key(key))
}

fn req_trimmed(body: &Value, key: &str, min: usize, max: usize) -> Result<String, ApiError> {
    match body.get(key) {
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(text.to_owned())
        }
        _ => Err(ApiError::validation(format!("field {key} is required"))),
    }
}

fn opt_trimmed_nullable(
    body: &Value,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(Some(text.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

fn opt_raw_string_max(body: &Value, key: &str, max: usize) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.chars().count() <= max => Ok(Some(raw.clone())),
        Some(Value::String(_)) => Err(ApiError::validation(format!(
            "field {key} must be at most {max} characters"
        ))),
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

fn opt_uuid(body: &Value, key: &str) -> Result<Option<Uuid>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| ApiError::validation(format!("field {key} must be a UUID string"))),
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a UUID string or null"
        ))),
    }
}

fn opt_status(body: &Value) -> Result<Option<String>, ApiError> {
    match body.get("status") {
        None => Ok(None),
        Some(Value::String(s)) if CASE_STATUSES.contains(&s.as_str()) => Ok(Some(s.clone())),
        _ => Err(ApiError::validation(
            "field status must be one of draft, in_progress, in_review, approved, done, cancelled",
        )),
    }
}

async fn assert_project_belongs(
    state: &AppState,
    company_id: Uuid,
    project_id: Uuid,
) -> Result<(), ApiError> {
    let project = state
        .store
        .get_project(project_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::validation("Project does not belong to company")
            }
            other => ApiError::from(other),
        })?;
    if project.company_id != company_id {
        return Err(ApiError::validation("Project does not belong to company"));
    }
    Ok(())
}

async fn assert_parent_belongs(
    state: &AppState,
    company_id: Uuid,
    parent_case_id: Uuid,
) -> Result<(), ApiError> {
    let parent = state
        .store
        .get_case_by_ref(company_id, &parent_case_id.to_string())
        .await?;
    if parent.is_none() {
        return Err(ApiError::validation(
            "Parent case does not belong to company",
        ));
    }
    Ok(())
}

// -- handlers ------------------------------------------------------------------------

const CREATE_KEYS: [&str; 8] = [
    "projectId",
    "caseType",
    "key",
    "title",
    "summary",
    "status",
    "fields",
    "parentCaseId",
];

async fn create_case(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    body_object(&body)?;
    reject_only_keys(&body, &CREATE_KEYS)?;
    let case_type = req_trimmed(&body, "caseType", 1, 120)?;
    let key = opt_trimmed_nullable(&body, "key", 1, 512)?;
    let title = req_trimmed(&body, "title", 1, 500)?;
    let summary = opt_raw_string_max(&body, "summary", 8_000)?;
    let status = opt_status(&body)?;
    let project_id = opt_uuid(&body, "projectId")?;
    let parent_case_id = opt_uuid(&body, "parentCaseId")?;
    let fields = match body.get("fields") {
        None => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return Err(ApiError::validation("field fields must be an object"));
        }
    };
    if let Some(project_id) = project_id {
        assert_project_belongs(&state, company_id, project_id).await?;
    }
    if let Some(parent_id) = parent_case_id {
        assert_parent_belongs(&state, company_id, parent_id).await?;
    }
    let (_actor_type, user_id, agent_id) = actor_values(&actor);
    let mut input = Map::new();
    input.insert("caseType".to_owned(), json!(case_type));
    input.insert("key".to_owned(), key.map_or(Value::Null, |v| json!(v)));
    input.insert("title".to_owned(), json!(title));
    input.insert(
        "summary".to_owned(),
        summary.map_or(Value::Null, |v| json!(v)),
    );
    input.insert(
        "status".to_owned(),
        status.map_or(Value::Null, |v| json!(v)),
    );
    input.insert(
        "projectId".to_owned(),
        project_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert(
        "parentCaseId".to_owned(),
        parent_case_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert("fields".to_owned(), fields.unwrap_or_else(|| json!({})));
    input.insert(
        "createdByAgentId".to_owned(),
        agent_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    input.insert(
        "createdByUserId".to_owned(),
        user_id.map_or(Value::Null, |v| json!(v)),
    );
    let (row, created) = state
        .store
        .create_case_upsert(company_id, &Value::Object(input))
        .await?;
    let new_case_id = row_str(&row, "id")
        .and_then(|s| Uuid::parse_str(&s).ok())
        .ok_or_else(|| ApiError::internal("case row missing id"))?;
    let loaded = LoadedCase {
        row,
        company_id,
        case_id: new_case_id,
    };
    let detail = case_detail(&state, &loaded).await?;
    json_response(
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        detail,
    )
}

async fn list_case_types(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let types = state.store.list_case_types(company_id).await?;
    json_response(StatusCode::OK, json!(types))
}

const LIST_KEYS: [&str; 8] = [
    "type", "status", "project", "q", "parent", "limit", "offset", "sort",
];

fn query_int(
    params: &HashMap<String, String>,
    key: &str,
    min: i64,
    max: i64,
    default: i64,
) -> Result<i64, ApiError> {
    match params.get(key) {
        None => Ok(default),
        Some(raw) => {
            let parsed: i64 = raw.parse().map_err(|_| {
                ApiError::validation(format!(
                    "query parameter {key} must be an integer between {min} and {max}"
                ))
            })?;
            if !(min..=max).contains(&parsed) {
                return Err(ApiError::validation(format!(
                    "query parameter {key} must be an integer between {min} and {max}"
                )));
            }
            Ok(parsed)
        }
    }
}

async fn list_cases(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    // Bounded subset only: anything else (label filters,
    // includeAncestors, groupBy, sortField/sortDir, ...) is a
    // loud 422, never a silent empty result (contract S3.1).
    for key in params.keys() {
        if !LIST_KEYS.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unsupported case filter: {key}"
            )));
        }
    }
    let case_type = match params.get("type") {
        None => None,
        Some(raw) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 120 {
                return Err(ApiError::validation(
                    "query parameter type must be 1 to 120 characters",
                ));
            }
            Some(text.to_owned())
        }
    };
    let (status_filter, active_only) = match params.get("status").map(String::as_str) {
        None => (None, false),
        Some("active") => (None, true),
        Some(s @ ("draft" | "in_progress" | "in_review" | "approved" | "done" | "cancelled")) => {
            (Some(s.to_owned()), false)
        }
        Some(_) => return Err(ApiError::validation("Invalid case status")),
    };
    let project_id = match params.get("project") {
        None => None,
        Some(raw) => {
            Some(Uuid::parse_str(raw).map_err(|_| ApiError::validation("Invalid project id"))?)
        }
    };
    let parent_id = match params.get("parent") {
        None => None,
        Some(raw) => Some(
            Uuid::parse_str(raw)
                .map_err(|_| ApiError::validation("field parent must be a UUID string"))?,
        ),
    };
    let q = match params.get("q") {
        None => None,
        Some(raw) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 200 {
                return Err(ApiError::validation(
                    "query parameter q must be 1 to 200 characters",
                ));
            }
            Some(text.to_owned())
        }
    };
    let sort = match params.get("sort").map(String::as_str) {
        None => "updated",
        Some(s @ ("updated" | "created" | "title")) => s,
        Some(_) => {
            return Err(ApiError::validation(
                "query parameter sort must be one of updated, created, title",
            ));
        }
    };
    let limit = query_int(&params, "limit", 1, 200, 100)?;
    let offset = query_int(&params, "offset", 0, 100_000, 0)?;
    let mut filters = Map::new();
    if let Some(v) = case_type {
        filters.insert("caseType".to_owned(), json!(v));
    }
    if let Some(v) = status_filter {
        filters.insert("status".to_owned(), json!(v));
    }
    if let Some(v) = project_id {
        filters.insert("projectId".to_owned(), json!(v.to_string()));
    }
    if let Some(v) = parent_id {
        filters.insert("parentCaseId".to_owned(), json!(v.to_string()));
    }
    if let Some(v) = q {
        filters.insert("q".to_owned(), json!(v));
    }
    filters.insert("sort".to_owned(), json!(sort));
    let mut rows = state
        .store
        .list_cases(company_id, &Value::Object(filters), limit, offset)
        .await?;
    if active_only {
        // Bounded divergence: the pinned store filters one exact
        // status, so the upstream `active` pseudo-status is
        // post-filtered here (page may short-fill).
        rows.retain(|row| {
            !matches!(
                row.get("status").and_then(Value::as_str),
                Some("done") | Some("cancelled")
            )
        });
    }
    json_response(StatusCode::OK, Value::Array(rows))
}

async fn get_case(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    if params.contains_key("agentRead") {
        return Err(ApiError::validation(
            "agentRead is deferred in this bounded slice",
        ));
    }
    let loaded = load_case(&state, &actor, &id).await?;
    json_response(StatusCode::OK, case_detail(&state, &loaded).await?)
}

const PATCH_KEYS: [&str; 8] = [
    "projectId",
    "title",
    "summary",
    "status",
    "fields",
    "parentCaseId",
    "labels",
    "labelIds",
];

async fn patch_case_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    body_object(&body)?;
    if present(&body, "labels") || present(&body, "labelIds") {
        return Err(ApiError::validation(
            "labels are not supported in this bounded slice",
        ));
    }
    reject_only_keys(&body, &PATCH_KEYS)?;
    let mut set = Map::new();
    if present(&body, "title") {
        let title = req_trimmed(&body, "title", 1, 500)?;
        set.insert("title".to_owned(), json!(title));
    }
    if present(&body, "summary") {
        let summary = opt_raw_string_max(&body, "summary", 8_000)?;
        set.insert(
            "summary".to_owned(),
            summary.map_or(Value::Null, |v| json!(v)),
        );
    }
    if let Some(status) = opt_status(&body)? {
        set.insert("status".to_owned(), json!(status));
    }
    if present(&body, "fields") {
        match body.get("fields") {
            Some(value @ Value::Object(_)) => {
                set.insert("fields".to_owned(), value.clone());
            }
            _ => {
                return Err(ApiError::validation("field fields must be an object"));
            }
        }
    }
    let project_id = if present(&body, "projectId") {
        let parsed = opt_uuid(&body, "projectId")?;
        set.insert(
            "projectId".to_owned(),
            parsed.map_or(Value::Null, |v| json!(v.to_string())),
        );
        parsed
    } else {
        None
    };
    let parent_case_id = if present(&body, "parentCaseId") {
        let parsed = opt_uuid(&body, "parentCaseId")?;
        set.insert(
            "parentCaseId".to_owned(),
            parsed.map_or(Value::Null, |v| json!(v.to_string())),
        );
        parsed
    } else {
        None
    };

    let loaded = load_case(&state, &actor, &id).await?;
    if let Some(project_id) = project_id {
        assert_project_belongs(&state, loaded.company_id, project_id).await?;
    }
    if let Some(parent_id) = parent_case_id {
        if parent_id == loaded.case_id {
            return Err(ApiError::validation("A case cannot be its own parent"));
        }
        assert_parent_belongs(&state, loaded.company_id, parent_id).await?;
    }
    // Actor ride-along read by the pinned patch op for its event.
    let (actor_type, user_id, agent_id) = actor_values(&actor);
    set.insert("actorType".to_owned(), json!(actor_type));
    set.insert(
        "actorUserId".to_owned(),
        user_id.clone().map_or(Value::Null, |v| json!(v)),
    );
    set.insert(
        "actorAgentId".to_owned(),
        agent_id.map_or(Value::Null, |v| json!(v.to_string())),
    );
    let updated = state
        .store
        .patch_case(loaded.company_id, loaded.case_id, &Value::Object(set))
        .await?;
    if let Some(parent_id) = parent_case_id {
        // The pinned op writes updated/status_changed/
        // fields_changed only; record the child link with its
        // own event (upstream writes child_linked instead).
        if let Err(err) = state
            .store
            .insert_case_event(
                loaded.company_id,
                loaded.case_id,
                "child_linked",
                actor_type,
                agent_id,
                &json!({ "parentCaseId": parent_id.to_string() }),
            )
            .await
        {
            tracing::warn!(%err, "case child_linked event write failed");
        }
    }
    let reloaded = LoadedCase {
        row: updated,
        company_id: loaded.company_id,
        case_id: loaded.case_id,
    };
    json_response(StatusCode::OK, case_detail(&state, &reloaded).await?)
}

async fn create_case_link(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    body_object(&body)?;
    reject_only_keys(&body, &["issueId", "role"])?;
    let issue_id = match body.get("issueId") {
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map_err(|_| ApiError::validation("field issueId must be a UUID string"))?,
        _ => return Err(ApiError::validation("field issueId is required")),
    };
    let role = match body.get("role") {
        Some(Value::String(s)) if LINK_ROLES.contains(&s.as_str()) => s.clone(),
        _ => {
            return Err(ApiError::validation(
                "field role must be one of origin, work, reference",
            ));
        }
    };
    let loaded = load_case(&state, &actor, &id).await?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::validation("Issue does not belong to case company")
            }
            other => ApiError::from(other),
        })?;
    if issue.company_id != loaded.company_id {
        return Err(ApiError::validation(
            "Issue does not belong to case company",
        ));
    }
    // Retain the source unless role=reference (bounded: rows are
    // written by the store; reads do not filter on them yet).
    let retain_source = role != "reference";
    let link = state
        .store
        .create_case_link(
            loaded.company_id,
            loaded.case_id,
            issue_id,
            &role,
            retain_source,
        )
        .await?;
    json_response(StatusCode::CREATED, link)
}

async fn list_case_events(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    for key in params.keys() {
        if key != "limit" {
            return Err(ApiError::validation("Invalid case events query"));
        }
    }
    let limit = query_int(&params, "limit", 1, 500, 100)
        .map_err(|_| ApiError::validation("Invalid case events query"))?;
    let loaded = load_case(&state, &actor, &id).await?;
    let events = state.store.list_case_events(loaded.case_id, limit).await?;
    json_response(StatusCode::OK, Value::Array(events))
}

async fn list_cases_for_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue_id): Path<String>,
    Query(_params): Query<HashMap<String, String>>,
) -> HandlerResult {
    assert_enabled(&state).await?;
    let issue = state
        .store
        .get_issue_by_ref(issue_id.trim())
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Issue not found"),
            other => ApiError::from(other),
        })?;
    actor.require_company(issue.company_id)?;
    // Bounded divergence: the pinned op returns full case rows;
    // upstream wraps each in {link id, role, createdAt, case}.
    let rows = state
        .store
        .list_cases_for_issue(issue.company_id, issue.id)
        .await?;
    json_response(StatusCode::OK, Value::Array(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use crate::auth::hash_agent_key;
    use crate::config::Config;

    #[allow(dead_code)]
    struct Seed {
        company_a: Uuid,
        company_b: Uuid,
        agent_a: Uuid,
        project_a: Uuid,
        project_b: Uuid,
        issue_a: Uuid,
        issue_b: Uuid,
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    async fn make_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("agent key");
        agent.id
    }

    async fn make_issue(store: &paperclip_db::Store, company_id: Uuid, title: &str) -> Uuid {
        store
            .create_issue(
                company_id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn setup(enabled: bool) -> (Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
        let _agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
        let project_a = store
            .create_project(company_a.id, None, "Proj A", None)
            .await
            .expect("project a")
            .id;
        let project_b = store
            .create_project(company_b.id, None, "Proj B", None)
            .await
            .expect("project b")
            .id;
        let issue_a = make_issue(&store, company_a.id, "Issue A").await;
        let issue_b = make_issue(&store, company_b.id, "Issue B").await;
        if enabled {
            store
                .set_instance_experimental(&json!({ "enableCases": true }))
                .await
                .expect("flag on");
        }
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let router = Router::new()
            .merge(routes())
            .merge(crate::routes_environments::routes())
            .with_state(state);
        (
            router,
            store,
            Seed {
                company_a: company_a.id,
                company_b: company_b.id,
                agent_a,
                project_a,
                project_b,
                issue_a,
                issue_b,
            },
        )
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
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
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
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn cases_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/cases")
    }

    fn case_uri(id: &str) -> String {
        format!("/api/cases/{id}")
    }

    async fn create_case_http(router: &Router, cid: Uuid, payload: Value) -> (StatusCode, Value) {
        send(
            router.clone(),
            board_request(Method::POST, &cases_uri(cid), Some(payload)),
        )
        .await
    }

    #[tokio::test]
    async fn flag_off_cases_disabled_then_public_setter() {
        let (router, _store, seed) = setup(false).await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("cases_disabled"));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/experimental",
                Some(json!({ "enableCases": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enableCases"], json!(true));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn create_upsert_identity_types_safe_and_detail_by_ref() {
        let (router, _store, seed) = setup(true).await;
        let (status, first) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "key": "acme", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        assert_eq!(first["identifier"], json!("ALA-C1"));
        assert_eq!(first["caseNumber"], json!(1));
        assert_eq!(first["status"], json!("draft"));
        assert_eq!(first["documents"], json!([]));
        assert_eq!(first["workIssue"], Value::Null);
        assert_eq!(first["parent"], Value::Null);
        assert_eq!(first["links"], json!([]));
        let first_id = first["id"].as_str().expect("id").to_owned();

        // Same (type, key) upserts the same row at 200.
        let (status, again) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "key": "acme", "title": "Acme Renamed" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], json!(first_id));
        assert_eq!(again["title"], json!("Acme Renamed"));
        assert_eq!(again["identifier"], json!("ALA-C1"));

        // No key -> fresh row, next number in the same type.
        let (status, second) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Beta" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{second}");
        assert_eq!(second["identifier"], json!("ALA-C2"));

        // The identifier counter is per-company (global across types).
        let (status, support) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "support", "title": "Ticket" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{support}");
        assert_eq!(support["identifier"], json!("ALA-C3"));

        // Types list is distinct + sorted.
        let (status, types) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}/types", cases_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{types}");
        assert_eq!(types, json!(["deal", "support"]));

        // Detail by UUID and by lowercase identifier both resolve.
        for reference in [first_id.as_str(), "ala-c1"] {
            let (status, detail) = send(
                router.clone(),
                board_request(Method::GET, &case_uri(reference), None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{reference} {detail}");
            assert_eq!(detail["id"], json!(first_id));
        }
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &case_uri("ALA-C99"), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Cross-company agent cannot read the case (404).
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &case_uri(&first_id), "key-b", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn list_filters_sort_and_unsupported_keys_422() {
        let (router, _store, seed) = setup(true).await;
        for payload in [
            json!({ "caseType": "deal", "key": "acme", "title": "Acme", "status": "done" }),
            json!({ "caseType": "deal", "key": "beta", "title": "Beta" }),
            json!({
                "caseType": "support", "title": "Gamma ticket",
                "status": "in_progress", "projectId": seed.project_a.to_string(),
            }),
        ] {
            let (status, body) = create_case_http(&router, seed.company_a, payload).await;
            assert_eq!(status, StatusCode::CREATED, "{body}");
        }
        async fn list(router: Router, cid: Uuid, suffix: &str) -> (StatusCode, Value) {
            send(
                router,
                board_request(Method::GET, &format!("{}{suffix}", cases_uri(cid)), None),
            )
            .await
        }

        let (status, body) = list(router.clone(), seed.company_a, "?type=deal").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("rows").len(), 2);

        let (_status, body) = list(router.clone(), seed.company_a, "?status=done").await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");
        assert_eq!(body[0]["status"], json!("done"));

        let (_status, body) = list(router.clone(), seed.company_a, "?status=active").await;
        assert_eq!(body.as_array().expect("rows").len(), 2, "{body}");

        let (status, body) = list(router.clone(), seed.company_a, "?status=bogus").await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Invalid case status"));

        let (status, body) = list(router.clone(), seed.company_a, "?q=acm").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.as_array()
                .expect("rows")
                .iter()
                .any(|row| row["identifier"] == json!("ALA-C1")),
            "{body}"
        );

        let (_status, body) = list(
            router.clone(),
            seed.company_a,
            &format!("?project={}", seed.project_a),
        )
        .await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");

        let (_status, body) = list(router.clone(), seed.company_a, "?sort=title").await;
        let titles: Vec<&str> = body
            .as_array()
            .expect("rows")
            .iter()
            .map(|row| row["title"].as_str().expect("title"))
            .collect();
        assert_eq!(titles, vec!["Acme", "Beta", "Gamma ticket"]);

        let (_status, body) = list(router.clone(), seed.company_a, "?limit=1&offset=1").await;
        assert_eq!(body.as_array().expect("rows").len(), 1, "{body}");

        for suffix in [
            "?label=ops",
            "?includeAncestors=true",
            "?groupBy=type",
            "?limit=0",
            "?limit=201",
            "?offset=-1",
        ] {
            let (status, body) = list(router.clone(), seed.company_a, suffix).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{suffix} {body}");
        }
    }

    #[tokio::test]
    async fn patch_completed_at_events_and_parent_rules() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let uri = case_uri(&case_id);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "status": "done", "title": "Acme Closed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("done"));
        assert_eq!(body["title"], json!("Acme Closed"));
        assert!(body["completedAt"].is_string(), "{body}");

        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        let kinds: Vec<&str> = events
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["kind"].as_str().expect("kind"))
            .collect();
        assert!(kinds.contains(&"created"), "{kinds:?}");
        assert!(kinds.contains(&"status_changed"), "{kinds:?}");

        // Fields-only patch records fields_changed.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "fields": { "amount": 5 } })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let (_status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("fields_changed"))
        );

        // Leaving done clears completedAt.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "status": "in_progress" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["completedAt"], Value::Null);

        // Labels are deferred loud on patch.
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, &uri, Some(json!({ "labels": [] }))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Self-parent and cross-company parent both 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": case_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        let (foreign, _) = store
            .create_case_upsert(
                seed.company_b,
                &json!({
                    "caseType": "deal", "title": "Foreign",
                    "createdByAgentId": null, "createdByUserId": null,
                }),
            )
            .await
            .expect("foreign case");
        let foreign_id = foreign["id"].as_str().expect("foreign id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": foreign_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Parent case does not belong to company")
        );

        // Valid parent links and records child_linked.
        let (status, parent) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "support", "title": "Parent" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{parent}");
        let parent_id = parent["id"].as_str().expect("parent id").to_owned();
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &uri,
                Some(json!({ "parentCaseId": parent_id })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["parentCaseId"], json!(parent_id));
        assert_eq!(body["parent"]["id"], json!(parent_id));
        let (_status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}/events"), None),
        )
        .await;
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("child_linked"))
        );
    }

    #[tokio::test]
    async fn links_retain_source_and_issue_cases_listing() {
        let (router, store, seed) = setup(true).await;
        let (status, case) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "Acme" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{case}");
        let case_id = case["id"].as_str().expect("id").to_owned();
        let links_uri = format!("{}/links", case_uri(&case_id));

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["role"], json!("work"));
        assert_eq!(body["issueId"], json!(seed.issue_a.to_string()));

        // Retain substrate row written by the store.
        let retained: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM case_access_sources WHERE company_id = ? AND case_id = ?",
        )
        .bind(seed.company_a.to_string())
        .bind(&case_id)
        .fetch_one(store.pool())
        .await
        .expect("retain count");
        assert_eq!(retained, 1);

        // Cross-company issue: 422.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_b.to_string(), "role": "work" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Issue does not belong to case company")
        );

        // Bad role: 422.
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &links_uri,
                Some(json!({ "issueId": seed.issue_a.to_string(), "role": "owner" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Issue -> cases listing contains the case.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/issues/{}/cases", seed.issue_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(
            body.as_array()
                .expect("rows")
                .iter()
                .any(|row| row["id"] == json!(case_id))
        );

        // Cross-company issue cases read: 404 for company-A agent.
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("/api/issues/{}/cases", seed.issue_b),
                "key-a",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Link event recorded by the store op.
        let (status, events) = send(
            router.clone(),
            board_request(Method::GET, &format!("{}/events", case_uri(&case_id)), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{events}");
        assert!(
            events
                .as_array()
                .expect("events")
                .iter()
                .any(|e| e["kind"] == json!("issue_linked"))
        );
    }

    #[tokio::test]
    async fn agent_create_actor_and_belongs_guards() {
        let (router, _store, seed) = setup(true).await;

        // Agent-created case records the agent actor.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &cases_uri(seed.company_a),
                "key-a",
                Some(json!({ "caseType": "deal", "title": "Via agent" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["createdByAgentId"], json!(seed.agent_a.to_string()));

        // Cross-company create: 404.
        let (status, _) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &cases_uri(seed.company_a),
                "key-b",
                Some(json!({ "caseType": "deal", "title": "Nope" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Foreign project: 422 belongs rule.
        let (status, body) = create_case_http(
            &router,
            seed.company_a,
            json!({
                "caseType": "deal", "title": "Wrong project",
                "projectId": seed.project_b.to_string(),
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Project does not belong to company"));

        // Unknown key and missing title: 422.
        let (status, _) = create_case_http(
            &router,
            seed.company_a,
            json!({ "caseType": "deal", "title": "T", "bogus": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let (status, _) =
            create_case_http(&router, seed.company_a, json!({ "caseType": "deal" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
}
