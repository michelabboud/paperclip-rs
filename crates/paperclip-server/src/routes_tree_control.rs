//! Board operations for previewing and controlling an issue subtree.

use axum::Json;
use axum::extract::{Path, Query, State, rejection::JsonRejection};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::StoreError;
use paperclip_db::tree_control::{HoldOptions, HoldStatus, ReleasePolicy, TreeMode};
use paperclip_domain::Issue;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::{ApiError, ApiResult};
use crate::routes_issues::board_user_id;
use crate::services::authorization::{DecideAction, DecideResource, decide, http_actor};
use crate::services::heartbeat::signal_cancel;

const REASON_LIMIT: usize = 1000;
const NOTE_LIMIT: usize = 500;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{id}/tree-control/preview", post(preview))
        .route("/api/issues/{id}/tree-control/state", get(state))
        .route("/api/issues/{id}/tree-holds", get(list).post(create))
        .route("/api/issues/{id}/tree-holds/{holdId}", get(detail))
        .route(
            "/api/issues/{id}/tree-holds/{holdId}/release",
            post(release),
        )
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PreviewRequest {
    mode: TreeMode,
    release_policy: Option<ReleasePolicy>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateRequest {
    mode: TreeMode,
    reason: Option<String>,
    release_policy: Option<ReleasePolicy>,
    metadata: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ReleaseRequest {
    reason: Option<String>,
    release_policy: Option<ReleasePolicy>,
    metadata: Option<Map<String, Value>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListQuery {
    status: Option<String>,
    mode: Option<String>,
    include_members: Option<String>,
}

fn validate_text(value: Option<String>, name: &str, limit: usize) -> ApiResult<Option<String>> {
    value
        .map(|value| {
            let value = value.trim();
            if value.is_empty() || value.chars().count() > limit {
                return Err(ApiError::validation(format!(
                    "{name} must contain 1 to {limit} characters"
                )));
            }
            Ok(value.to_owned())
        })
        .transpose()
}

fn validate_policy(policy: Option<ReleasePolicy>) -> ApiResult<Option<ReleasePolicy>> {
    policy
        .map(|mut value| {
            value.note = validate_text(value.note, "releasePolicy.note", NOTE_LIMIT)?;
            Ok(value)
        })
        .transpose()
}

fn options(
    reason: Option<String>,
    release_policy: Option<ReleasePolicy>,
    metadata: Option<Map<String, Value>>,
) -> ApiResult<HoldOptions> {
    Ok(HoldOptions {
        reason: validate_text(reason, "reason", REASON_LIMIT)?,
        release_policy: validate_policy(release_policy)?,
        metadata,
    })
}

fn body<T>(body: Result<Json<T>, JsonRejection>) -> ApiResult<T> {
    match body {
        Ok(Json(value)) => Ok(value),
        Err(err @ JsonRejection::JsonSyntaxError(_)) => Err(ApiError::bad_request(err.body_text())),
        Err(err) => Err(ApiError::validation(err.body_text())),
    }
}

async fn root_issue(state: &AppState, actor: &Actor, id: &str) -> ApiResult<Issue> {
    fn concealed() -> ApiError {
        ApiError::not_found("Root issue not found")
    }

    actor.require_board()?;
    let root = state
        .store
        .get_issue_by_ref(&id.trim().to_ascii_uppercase())
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => concealed(),
            other => ApiError::from(other),
        })?;
    actor
        .require_company(root.company_id)
        .map_err(|_| concealed())?;

    let Actor::Board { instance_admin, .. } = actor else {
        return Err(ApiError::forbidden("board access required"));
    };
    if !*instance_admin {
        let user_id = board_user_id(actor);
        // This port has the issue visibility column and implicit principals.
        // The upstream private-issue grant/inheritance substrate is absent.
        let readable = sqlx::query_scalar::<_, String>(
            "SELECT id FROM issues WHERE company_id = ? AND id = ? AND \
             (visibility = 'open' OR created_by_user_id = ? OR assignee_user_id = ? OR responsible_user_id = ?)",
        )
        .bind(root.company_id.to_string())
        .bind(root.id.to_string())
        .bind(&user_id)
        .bind(&user_id)
        .bind(&user_id)
        .fetch_optional(state.store.pool())
        .await
        .map_err(StoreError::from)?
        .is_some();
        if !readable {
            return Err(concealed());
        }
        if let Some(project_id) = root.project_id {
            let inputs = state
                .store
                .load_authorization_inputs(
                    root.company_id,
                    "user",
                    &user_id,
                    None,
                    Some(project_id),
                )
                .await?;
            if inputs.project_visibility.as_deref() == Some("private")
                && !decide(
                    &http_actor(actor),
                    DecideAction::ProjectRead,
                    &DecideResource::Project {
                        company_id: root.company_id,
                        project_id: Some(project_id),
                    },
                    &inputs,
                )
                .allowed
            {
                return Err(concealed());
            }
        }
    }
    Ok(root)
}

fn hold_uuid(raw: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| ApiError::bad_request("Invalid hold ID"))
}

async fn preview(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    request: Result<Json<PreviewRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let root = root_issue(&state, &actor, &id).await?;
    let request = body(request)?;
    let result = state
        .store
        .preview_issue_tree_control(
            root.company_id,
            root.id,
            request.mode,
            validate_policy(request.release_policy)?,
            &board_user_id(&actor),
        )
        .await?;
    Ok(Json(result).into_response())
}

async fn create(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    request: Result<Json<CreateRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let root = root_issue(&state, &actor, &id).await?;
    let request = body(request)?;
    let options = options(request.reason, request.release_policy, request.metadata)?;
    let result = state
        .store
        .create_issue_tree_hold(
            root.company_id,
            root.id,
            request.mode,
            options,
            &board_user_id(&actor),
        )
        .await?;
    for run_id in &result.interrupted_run_ids {
        signal_cancel(run_id);
    }
    let status = match request.mode {
        TreeMode::Pause | TreeMode::Cancel => StatusCode::CREATED,
        TreeMode::Resume | TreeMode::Restore => StatusCode::OK,
    };
    Ok((status, Json(result)).into_response())
}

async fn state(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let issue = root_issue(&state, &actor, &id).await?;
    let gate = state
        .store
        .active_issue_tree_pause(issue.company_id, issue.id)
        .await?;
    Ok(Json(json!({"activePauseHold": gate})).into_response())
}

async fn list(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<ListQuery>,
) -> ApiResult<Response> {
    let root = root_issue(&state, &actor, &id).await?;
    let status = query
        .status
        .as_deref()
        .and_then(|raw| raw.parse::<HoldStatus>().ok());
    let mode = query
        .mode
        .as_deref()
        .and_then(|raw| raw.parse::<TreeMode>().ok());
    let holds = state
        .store
        .list_issue_tree_holds(
            root.company_id,
            root.id,
            status,
            mode,
            query.include_members.as_deref() == Some("true"),
        )
        .await?;
    Ok(Json(holds).into_response())
}

async fn detail(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, hold_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    let root = root_issue(&state, &actor, &id).await?;
    let hold = state
        .store
        .get_issue_tree_hold(root.company_id, root.id, hold_uuid(&hold_id)?)
        .await?;
    Ok(Json(hold).into_response())
}

async fn release(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, hold_id)): Path<(String, String)>,
    request: Result<Json<ReleaseRequest>, JsonRejection>,
) -> ApiResult<Response> {
    let root = root_issue(&state, &actor, &id).await?;
    let hold_id = hold_uuid(&hold_id)?;
    let request = body(request)?;
    let options = options(request.reason, request.release_policy, request.metadata)?;
    let hold = state
        .store
        .release_issue_tree_hold(
            root.company_id,
            root.id,
            hold_id,
            options,
            &board_user_id(&actor),
        )
        .await?;
    Ok(Json(hold).into_response())
}
