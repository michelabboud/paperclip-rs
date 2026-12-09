//! Routine routes: CRUD-lite, manual fire, trigger creation, run list.
//!
//! Phase 1 honesty notes:
//! - The store has no routine field-update method, so PATCH supports
//!   `status` only; a present `title` or `assigneeAgentId` answers 422
//!   instead of silently ignoring the field.
//! - Schedule triggers store their `timezone` but next-fire math is
//!   UTC (see `services::routines`).
//! - The public webhook fire endpoint is excluded (Phase 1.5 HMAC,
//!   review B5). Webhook triggers can be created and listed here only
//!   in the sense that creation returns their `publicId`.
//! - Mutations beyond reads require board or the routine's assigned
//!   agent (self); cross-company access answers 404.

use std::str::FromStr;

use axum::Json;
use axum::Router;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, post};
use paperclip_domain::IssuePriority;
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::routines::{RoutineError, fire_routine, next_fire_after};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{cid}/routines",
            get(list_routines).post(create_routine),
        )
        .route("/api/routines/{id}", get(get_routine).patch(patch_routine))
        .route("/api/routines/{id}/run", post(run_routine))
        .route("/api/routines/{id}/triggers", post(create_trigger))
        .route("/api/routines/{id}/runs", get(list_runs))
}

fn map_routine_error(err: RoutineError) -> ApiError {
    match err {
        RoutineError::Store(store_err) => ApiError::from(store_err),
        RoutineError::InvalidRoutine(msg) => ApiError::validation(msg),
        RoutineError::NoAssignee(_) => ApiError::validation("routine has no assignee agent"),
    }
}

/// Load a routine and check the actor's company scope. Cross-company
/// access answers 404 via `require_company`; a missing routine is 404.
async fn load_routine(state: &AppState, actor: &Actor, id: Uuid) -> Result<Value, ApiError> {
    let routine = state.store.get_routine(id).await?;
    let company_id = routine
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine row missing companyId"))?;
    actor.require_company(company_id)?;
    Ok(routine)
}

/// G: malformed path UUIDs answer 404, never axum's default 400.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn routine_assignee(routine: &Value) -> Option<Uuid> {
    routine
        .get("assigneeAgentId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

/// Board, or the routine's own assignee agent, may fire and add
/// triggers. Call only after the company check has passed.
fn require_board_or_assignee(actor: &Actor, routine: &Value) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } if routine_assignee(routine) == Some(*agent_id) => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "only the board or the assigned agent may do this",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn parse_optional_uuid(value: &Option<String>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match value {
        None => Ok(None),
        Some(text) => Uuid::parse_str(text)
            .map(Some)
            .map_err(|_| ApiError::validation(format!("invalid {field} uuid"))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRoutineBody {
    title: String,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    #[serde(default)]
    assignee_agent_id: Option<String>,
    #[serde(default)]
    priority: Option<String>,
}

async fn list_routines(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let routines = state.store.list_routines(cid).await?;
    Ok(Json(json!(routines)))
}

async fn create_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CreateRoutineBody>,
) -> Result<impl IntoResponse, ApiError> {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    if body.title.trim().is_empty() {
        return Err(ApiError::validation("title must not be empty"));
    }
    let priority = match &body.priority {
        None => IssuePriority::Medium,
        Some(text) => IssuePriority::from_str(text)
            .map_err(|_| ApiError::validation(format!("invalid priority {text:?}")))?,
    };
    let assignee_agent_id = parse_optional_uuid(&body.assignee_agent_id, "assigneeAgentId")?;
    // M1: the assignee must belong to this company.
    if let Some(target) = assignee_agent_id {
        match state.store.get_agent(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) => {
                return Err(ApiError::validation(
                    "assigneeAgentId belongs to another company",
                ));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("assigneeAgentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let routine = state
        .store
        .create_routine(
            cid,
            body.title.trim(),
            parse_optional_uuid(&body.project_id, "projectId")?,
            parse_optional_uuid(&body.goal_id, "goalId")?,
            assignee_agent_id,
            priority,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(routine)))
}
async fn get_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    Ok(Json(load_routine(&state, &actor, id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchRoutineBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    assignee_agent_id: Option<String>,
}

async fn patch_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<PatchRoutineBody>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    // M1: board-or-assignee only (cross-company already 404 above).
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    // The Phase-1 store can only change status; refuse the rest
    // loudly instead of pretending the update landed.
    if body.title.is_some() {
        return Err(ApiError::validation("title update not in Phase-1 store"));
    }
    if body.assignee_agent_id.is_some() {
        return Err(ApiError::validation(
            "assigneeAgentId update not in Phase-1 store",
        ));
    }
    match &body.status {
        Some(status) => {
            let status = status.trim();
            if status.is_empty() {
                return Err(ApiError::validation("status must not be empty"));
            }
            if !matches!(status, "active" | "paused" | "archived") {
                return Err(ApiError::validation(format!(
                    "invalid status {status:?}; expected active, paused, or archived"
                )));
            }
            Ok(Json(state.store.set_routine_status(id, status).await?))
        }
        // No updatable field supplied: return the routine unchanged.
        None => Ok(Json(routine)),
    }
}

async fn run_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let id = path_uuid(&id)?;
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    let (issue_id, run_id) = fire_routine(&state.store, &routine, None, "manual")
        .await
        .map_err(map_routine_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "issueId": issue_id.to_string(),
            "routineRunId": run_id.to_string(),
        })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateTriggerBody {
    kind: String,
    #[serde(default)]
    cron_expression: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
}

async fn create_trigger(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CreateTriggerBody>,
) -> Result<impl IntoResponse, ApiError> {
    let id = path_uuid(&id)?;
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    let company_id = routine
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine row missing companyId"))?;

    match body.kind.as_str() {
        "schedule" => {
            let expression = body
                .cron_expression
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| ApiError::validation("cronExpression is required"))?;
            if let Some(tz) = &body.timezone
                && tz.trim().is_empty()
            {
                return Err(ApiError::validation("timezone must not be empty"));
            }
            let next_run_at =
                next_fire_after(expression, paperclip_domain::now()).ok_or_else(|| {
                    ApiError::validation("invalid cron expression or no upcoming fire time")
                })?;
            let trigger_id = state
                .store
                .create_routine_trigger(
                    company_id,
                    id,
                    "schedule",
                    Some(expression),
                    body.timezone.as_deref(),
                    Some(next_run_at),
                    None,
                )
                .await?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "id": trigger_id.to_string(),
                    "kind": "schedule",
                    "nextRunAt": next_run_at
                        .format(&time::format_description::well_known::Rfc3339)
                        .map_err(|_| ApiError::internal("nextRunAt format failed"))?,
                })),
            ))
        }
        "webhook" => {
            let public_id = format!("rt_{}", Uuid::new_v4().simple());
            let trigger_id = state
                .store
                .create_routine_trigger(
                    company_id,
                    id,
                    "webhook",
                    None,
                    None,
                    None,
                    Some(&public_id),
                )
                .await?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "id": trigger_id.to_string(),
                    "kind": "webhook",
                    "publicId": public_id,
                })),
            ))
        }
        other => Err(ApiError::validation(format!(
            "unknown trigger kind {other:?}; expected schedule or webhook"
        ))),
    }
}

async fn list_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    load_routine(&state, &actor, id).await?;
    let runs = state.store.list_routine_runs(id).await?;
    Ok(Json(json!(runs)))
}
