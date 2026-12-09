//! Issues, comments, costs, activity, and dashboard routes.
//!
//! Company-scoped paths gate through [`Actor::require_company`]; by-id
//! paths fetch first, then answer 404 to a cross-company agent (never a
//! 403 existence oracle).

use std::collections::HashMap;
use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use paperclip_db::{IssueUpdate, NewIssue};
use paperclip_domain::{CostEvent, CostStatus, Issue, IssuePriority, IssueStatus, new_id, now};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type HandlerResult = Result<Response, ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/issues",
            get(list_issues).post(create_issue),
        )
        .route(
            "/api/issues/{ref}",
            get(get_issue).patch(patch_issue).delete(delete_issue),
        )
        .route("/api/issues/{id}/title", put(put_issue_title))
        .route("/api/issues/{id}/children", post(create_child_issue))
        .route("/api/issues/{id}/checkout", post(checkout_issue))
        .route("/api/issues/{id}/release", post(release_issue))
        .route(
            "/api/issues/{id}/comments",
            get(list_comments).post(create_comment),
        )
        .route(
            "/api/issues/{id}/comments/{commentId}",
            get(get_comment).delete(delete_comment),
        )
        .route(
            "/api/issues/{id}/admin/force-release",
            post(force_release_issue),
        )
        .route("/api/companies/{cid}/costs/summary", get(cost_summary))
        .route("/api/companies/{cid}/costs/by-agent", get(costs_by_agent))
        .route("/api/companies/{cid}/budgets", patch(patch_company_budget))
        .route("/api/companies/{cid}/cost-events", post(create_cost_event))
        .route(
            "/api/companies/{cid}/activity",
            get(list_activity).post(create_activity),
        )
        .route("/api/companies/{cid}/dashboard", get(dashboard))
}

// -- helpers ---------------------------------------------------------------

fn validation(message: impl Into<String>) -> ApiError {
    ApiError::validation(message)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn issue_response(status: StatusCode, issue: &Issue) -> HandlerResult {
    let value = serde_json::to_value(issue)
        .map_err(|e| ApiError::internal(format!("issue serialize: {e}")))?;
    Ok(json_response(status, value))
}

fn parse_opt_uuid(value: &Option<String>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match value {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Err(validation(format!("{field} must not be empty"))),
        Some(raw) => Uuid::parse_str(raw.trim())
            .map(Some)
            .map_err(|_| validation(format!("{field} must be a valid uuid"))),
    }
}

fn parse_priority(value: &Option<String>) -> Result<IssuePriority, ApiError> {
    match value {
        None => Ok(IssuePriority::Medium),
        Some(raw) => IssuePriority::from_str(raw.trim())
            .map_err(|_| validation(format!("invalid priority {raw:?}"))),
    }
}

/// G: malformed path UUIDs answer 404, never axum's default 400.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } => user_id.clone().unwrap_or_else(|| "local-board".to_owned()),
        _ => "local-board".to_owned(),
    }
}

/// Fetch by id, then cross-company agents get 404 via `require_company`.
async fn load_issue(state: &AppState, actor: &Actor, id: Uuid) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = state.store.get_issue(id).await.map_err(ApiError::from)?;
    actor.require_company(issue.company_id)?;
    Ok(issue)
}

async fn load_issue_by_ref(
    state: &AppState,
    actor: &Actor,
    reference: &str,
) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue = state
        .store
        .get_issue_by_ref(reference)
        .await
        .map_err(ApiError::from)?;
    actor.require_company(issue.company_id)?;
    Ok(issue)
}

/// Agent-actor gate for PATCH / title: only the current agent assignee.
fn require_assignee_actor(actor: &Actor, issue: &Issue) -> Result<(), ApiError> {
    if let Actor::Agent { agent_id, .. } = actor
        && issue.assignee_agent_id != Some(*agent_id)
    {
        return Err(ApiError::forbidden(
            "only the assignee agent may modify this issue",
        ));
    }
    Ok(())
}

// -- request bodies --------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateIssueBody {
    title: Option<String>,
    description: Option<String>,
    priority: Option<String>,
    project_id: Option<String>,
    goal_id: Option<String>,
    parent_id: Option<String>,
    assignee_agent_id: Option<String>,
    assignee_user_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchIssueBody {
    title: Option<String>,
    description: Option<Option<String>>,
    priority: Option<String>,
    assignee_agent_id: Option<Option<String>>,
    assignee_user_id: Option<Option<String>>,
    status: Option<String>,
}

#[derive(Deserialize)]
struct TitleBody {
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CheckoutBody {
    agent_id: Option<String>,
    run_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseBody {
    run_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentBody {
    body: Option<String>,
    client_request_id: Option<String>,
    run_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BudgetBody {
    monthly_cents: Option<i64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CostEventBody {
    amount_sub_cents: Option<i64>,
    amount_cents: Option<f64>,
    provider: Option<String>,
    model: Option<String>,
    agent_id: Option<String>,
    issue_id: Option<String>,
    project_id: Option<String>,
    idempotency_key: Option<String>,
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActivityBody {
    action: Option<String>,
    entity_type: Option<String>,
    entity_id: Option<String>,
    details: Option<Value>,
}

// -- issues ----------------------------------------------------------------

async fn list_issues(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let status = match query.get("status") {
        Some(raw) => Some(
            IssueStatus::from_str(raw.trim())
                .map_err(|_| validation(format!("invalid status {raw:?}")))?,
        ),
        None => None,
    };
    let assignee = match query.get("assigneeAgentId") {
        Some(raw) => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("assigneeAgentId must be a valid uuid"))?,
        ),
        None => None,
    };
    let issues = state
        .store
        .list_issues(cid, status, assignee)
        .await
        .map_err(ApiError::from)?;
    let mut values = Vec::with_capacity(issues.len());
    for issue in &issues {
        values.push(
            serde_json::to_value(issue)
                .map_err(|e| ApiError::internal(format!("issue serialize: {e}")))?,
        );
    }
    Ok(json_response(StatusCode::OK, Value::Array(values)))
}

/// Shared create path for company issues and children. `parent_id` in the
/// body is overridden by the caller when creating a child.
async fn create_issue_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    parent_override: Option<Uuid>,
    body: CreateIssueBody,
) -> Result<Issue, ApiError> {
    let title = body.title.unwrap_or_default();
    if title.trim().is_empty() {
        return Err(validation("title is required"));
    }
    let priority = parse_priority(&body.priority)?;
    let project_id = parse_opt_uuid(&body.project_id, "projectId")?;
    let goal_id = parse_opt_uuid(&body.goal_id, "goalId")?;
    let parent_id = parent_override.or(parse_opt_uuid(&body.parent_id, "parentId")?);
    let assignee_agent_id = parse_opt_uuid(&body.assignee_agent_id, "assigneeAgentId")?;
    let assignee_user_id = body.assignee_user_id.filter(|s| !s.is_empty());
    if assignee_agent_id.is_some() && assignee_user_id.is_some() {
        return Err(validation("issue can only have one assignee"));
    }
    if let Actor::Agent { agent_id, .. } = actor {
        if assignee_user_id.is_some() {
            return Err(ApiError::forbidden(
                "agents may only assign issues to themselves",
            ));
        }
        if let Some(target) = assignee_agent_id
            && target != *agent_id
        {
            return Err(ApiError::forbidden(
                "agents may only assign issues to themselves",
            ));
        }
    }
    // H5 (route-level, defense in depth with the store): a board actor
    // assigning an issue must name a same-company agent.
    if let Some(target) = assignee_agent_id {
        match state.store.get_agent(target).await {
            Ok(assignee) if assignee.company_id == company_id => {}
            Ok(_) => {
                return Err(validation("assigneeAgentId belongs to another company"));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(validation("assigneeAgentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    state
        .store
        .create_issue(
            company_id,
            NewIssue {
                project_id,
                goal_id,
                parent_id,
                title,
                description: body.description,
                priority,
                assignee_agent_id,
                assignee_user_id,
            },
        )
        .await
        .map_err(ApiError::from)
}

async fn create_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CreateIssueBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let issue = create_issue_inner(&state, &actor, cid, None, body).await?;
    issue_response(StatusCode::CREATED, &issue)
}

async fn get_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> HandlerResult {
    let issue = load_issue_by_ref(&state, &actor, &reference).await?;
    issue_response(StatusCode::OK, &issue)
}

async fn patch_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<PatchIssueBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let agent_value = match &body.assignee_agent_id {
        Some(Some(raw)) => Some(
            Uuid::parse_str(raw.trim())
                .map_err(|_| validation("assigneeAgentId must be a valid uuid"))?,
        ),
        _ => None,
    };
    let user_present = body.assignee_agent_id.is_some();
    let user_value: Option<String> = match &body.assignee_user_id {
        Some(Some(raw)) if !raw.is_empty() => Some(raw.clone()),
        _ => None,
    };
    let user_field_present = body.assignee_user_id.is_some();
    if user_present && user_field_present && agent_value.is_some() && user_value.is_some() {
        return Err(validation("issue can only have one assignee"));
    }
    require_assignee_actor(&actor, &issue)?;
    if let Some(title) = &body.title
        && title.trim().is_empty()
    {
        return Err(validation("title must not be empty"));
    }
    let priority = match &body.priority {
        Some(raw) => Some(
            IssuePriority::from_str(raw.trim())
                .map_err(|_| validation(format!("invalid priority {raw:?}")))?,
        ),
        None => None,
    };
    let status = match &body.status {
        Some(raw) => Some(
            IssueStatus::from_str(raw.trim())
                .map_err(|_| validation(format!("invalid status {raw:?}")))?,
        ),
        None => None,
    };
    // Setting one assignee kind clears the other (single-assignee rule),
    // unless the body explicitly sets the other field itself.
    let mut assignee_agent_id = if user_present {
        Some(agent_value)
    } else {
        None
    };
    let mut assignee_user_id = if user_field_present {
        Some(user_value.clone())
    } else {
        None
    };
    if agent_value.is_some() && !user_field_present {
        assignee_user_id = Some(None);
    }
    if user_value.is_some() && !user_present {
        assignee_agent_id = Some(None);
    }
    let has_other_fields = body.title.is_some()
        || body.description.is_some()
        || priority.is_some()
        || assignee_agent_id.is_some()
        || assignee_user_id.is_some();
    if has_other_fields {
        state
            .store
            .update_issue(
                id,
                IssueUpdate {
                    title: body.title.clone(),
                    description: body.description.clone(),
                    priority,
                    assignee_agent_id,
                    assignee_user_id,
                },
            )
            .await
            .map_err(ApiError::from)?;
    }
    if let Some(new_status) = status {
        let stamp = if new_status.is_terminal() {
            Some(now())
        } else {
            None
        };
        state
            .store
            .set_issue_status(id, new_status, stamp)
            .await
            .map_err(ApiError::from)?;
    }
    let updated = state.store.get_issue(id).await.map_err(ApiError::from)?;
    issue_response(StatusCode::OK, &updated)
}

async fn put_issue_title(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<TitleBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    require_assignee_actor(&actor, &issue)?;
    let title = body.title.unwrap_or_default();
    if title.trim().is_empty() {
        return Err(validation("title is required"));
    }
    let updated = state
        .store
        .update_issue(
            id,
            IssueUpdate {
                title: Some(title),
                ..Default::default()
            },
        )
        .await
        .map_err(ApiError::from)?;
    issue_response(StatusCode::OK, &updated)
}

async fn delete_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    // Load first: missing/cross-tenant answers 404 (load_issue also
    // answers 401 for Actor::None), so a same-company agent probing an
    // id gets the honest board-gate 403 only for issues that exist in
    // its company — never an existence oracle across tenants.
    let issue = load_issue(&state, &actor, id).await?;
    actor.require_board()?;
    state
        .store
        .delete_issue(issue.id)
        .await
        .map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn create_child_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CreateIssueBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let parent = load_issue(&state, &actor, id).await?;
    let issue = create_issue_inner(&state, &actor, parent.company_id, Some(id), body).await?;
    issue_response(StatusCode::CREATED, &issue)
}

// -- checkout / release ------------------------------------------------------

async fn checkout_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CheckoutBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let body_agent = parse_opt_uuid(&body.agent_id, "agentId")?;
    let agent_id = match &actor {
        Actor::Agent {
            agent_id: self_id, ..
        } => {
            if let Some(target) = body_agent
                && target != *self_id
            {
                return Err(ApiError::forbidden(
                    "agents may only check out issues for themselves",
                ));
            }
            Some(*self_id).or(body_agent)
        }
        Actor::Board { .. } => body_agent.or(issue.assignee_agent_id),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let Some(agent_id) = agent_id.or(issue.assignee_agent_id) else {
        return Err(validation("agentId is required to check out an issue"));
    };
    // F: without an explicit runId, enqueue + checkout atomically in
    // the store (409 via ApiError::from on Conflict).
    if body.run_id.is_none() {
        let (actor_type, actor_id) = match &actor {
            Actor::Agent { agent_id: aid, .. } => ("agent".to_owned(), aid.to_string()),
            Actor::Board { .. } => ("board".to_owned(), board_user_id(&actor)),
            Actor::None => ("board".to_owned(), board_user_id(&actor)),
        };
        let (_run, checked_out) = state
            .store
            .enqueue_and_checkout(
                issue.company_id,
                agent_id,
                id,
                "checkout",
                None,
                &json!({}),
                None,
                Some(&actor_type),
                Some(&actor_id),
            )
            .await
            .map_err(ApiError::from)?;
        return issue_response(StatusCode::CREATED, &checked_out);
    }
    let run_id = match &body.run_id {
        Some(raw) if !raw.trim().is_empty() => {
            Uuid::parse_str(raw.trim()).map_err(|_| validation("runId must be a valid uuid"))?
        }
        Some(_) => return Err(validation("runId must be a valid uuid")),
        None => unreachable!("handled above"),
    };
    let checked_out = state
        .store
        .checkout_issue(id, agent_id, run_id)
        .await
        .map_err(ApiError::from)?;
    issue_response(StatusCode::CREATED, &checked_out)
}

async fn release_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ReleaseBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    if let Actor::Agent { agent_id, .. } = &actor
        && issue.assignee_agent_id != Some(*agent_id)
    {
        return Err(ApiError::forbidden(
            "only the assignee agent may release this issue",
        ));
    }
    let Some(raw_run) = body.run_id.as_deref().filter(|s| !s.trim().is_empty()) else {
        return Err(validation("runId is required"));
    };
    let run_id =
        Uuid::parse_str(raw_run.trim()).map_err(|_| validation("runId must be a valid uuid"))?;
    state
        .store
        .release_issue(id, run_id)
        .await
        .map_err(ApiError::from)?;
    let updated = state.store.get_issue(id).await.map_err(ApiError::from)?;
    issue_response(StatusCode::OK, &updated)
}

// -- comments ----------------------------------------------------------------

async fn list_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, Value::Array(comments)))
}

async fn create_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CommentBody>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let text = body.body.unwrap_or_default();
    if text.trim().is_empty() {
        return Err(validation("body is required"));
    }
    let created_by_run_id = parse_opt_uuid(&body.run_id, "runId")?;
    let (author_agent_id, author_user_id) = match &actor {
        Actor::Agent { agent_id, .. } => (Some(*agent_id), None),
        Actor::Board { .. } => (None, Some(board_user_id(&actor))),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let author_user_ref = author_user_id.as_deref();
    let comment_id = state
        .store
        .create_comment(
            issue.company_id,
            issue.id,
            author_agent_id,
            author_user_ref,
            created_by_run_id,
            &text,
            body.client_request_id.as_deref(),
        )
        .await
        .map_err(ApiError::from)?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let created = comments
        .into_iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .unwrap_or_else(|| json!({ "id": comment_id.to_string(), "issueId": issue.id.to_string(), "body": text }));
    Ok(json_response(StatusCode::CREATED, created))
}

/// D: fetch one comment by id (issue gates first: 404/401 as usual).
async fn get_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let comment_id = path_uuid(&comment_id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comment = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .ok_or_else(|| ApiError::not_found(format!("comment {comment_id}")))?;
    Ok(json_response(StatusCode::OK, comment.clone()))
}

/// D: board-only checkout override; clears checkout/execution locks.
async fn force_release_issue(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    actor.require_board()?;
    state
        .store
        .force_release_issue(issue.id)
        .await
        .map_err(ApiError::from)?;
    let updated = state
        .store
        .get_issue(issue.id)
        .await
        .map_err(ApiError::from)?;
    issue_response(StatusCode::OK, &updated)
}

async fn delete_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let comment_id = path_uuid(&comment_id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comment = comments
        .iter()
        .find(|c| c.get("id").and_then(Value::as_str) == Some(comment_id.to_string().as_str()))
        .ok_or_else(|| ApiError::not_found(format!("comment {comment_id}")))?;
    let (deleted_by_agent, deleted_by_user) = match &actor {
        Actor::Board { .. } => (None, Some(board_user_id(&actor))),
        Actor::Agent { agent_id, .. } => {
            let author = comment.get("authorAgentId").and_then(Value::as_str);
            if author != Some(agent_id.to_string().as_str()) {
                return Err(ApiError::forbidden(
                    "only the comment author or board may delete this comment",
                ));
            }
            (Some(*agent_id), None)
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    state
        .store
        .soft_delete_comment(comment_id, deleted_by_agent, deleted_by_user.as_deref())
        .await
        .map_err(ApiError::from)?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

// -- costs & budgets ---------------------------------------------------------

async fn cost_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let summary = state
        .store
        .cost_summary(cid)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, summary))
}

async fn costs_by_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let summary = state
        .store
        .cost_summary(cid)
        .await
        .map_err(ApiError::from)?;
    let by_agent = summary
        .get("byAgent")
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Ok(json_response(
        StatusCode::OK,
        json!({ "byAgent": by_agent }),
    ))
}

async fn patch_company_budget(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<BudgetBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    actor.require_board()?;
    let Some(monthly_cents) = body.monthly_cents else {
        return Err(validation("monthlyCents is required"));
    };
    if monthly_cents < 0 {
        return Err(validation("monthlyCents must not be negative"));
    }
    let company = state
        .store
        .set_company_budget(cid, monthly_cents)
        .await
        .map_err(ApiError::from)?;
    let value = serde_json::to_value(&company)
        .map_err(|e| ApiError::internal(format!("company serialize: {e}")))?;
    Ok(json_response(StatusCode::OK, value))
}

async fn create_cost_event(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CostEventBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    // H4: an agent actor may only record costs against itself.
    let body_agent_id = parse_opt_uuid(&body.agent_id, "agentId")?;
    let agent_id = match &actor {
        Actor::Agent { agent_id: own, .. } => {
            if let Some(forged) = body_agent_id
                && forged != *own
            {
                return Err(ApiError::forbidden(
                    "agents may only record cost events for themselves",
                ));
            }
            Some(*own)
        }
        Actor::Board { .. } => body_agent_id,
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    // M9: caps. amountCents <= 10_000_000 ($100k); amountSubCents <= 1e14.
    const MAX_AMOUNT_CENTS: f64 = 10_000_000.0;
    const MAX_AMOUNT_SUB_CENTS: i64 = 100_000_000_000_000;
    let amount_sub_cents = if let Some(sub) = body.amount_sub_cents {
        if sub < 0 {
            return Err(validation("amount must not be negative"));
        }
        if sub > MAX_AMOUNT_SUB_CENTS {
            return Err(validation("amountSubCents exceeds maximum allowed"));
        }
        sub
    } else if let Some(cents) = body.amount_cents {
        if !cents.is_finite() || cents < 0.0 {
            return Err(validation("amount must not be negative"));
        }
        if cents > MAX_AMOUNT_CENTS {
            return Err(validation("amountCents exceeds maximum allowed"));
        }
        let scaled = (cents * 10_000_000.0).round();
        if !scaled.is_finite() || scaled < 0.0 || scaled > MAX_AMOUNT_SUB_CENTS as f64 {
            return Err(validation("amount exceeds maximum allowed"));
        }
        scaled as i64
    } else {
        return Err(validation("amountSubCents or amountCents is required"));
    };
    let issue_id = parse_opt_uuid(&body.issue_id, "issueId")?;
    let project_id = parse_opt_uuid(&body.project_id, "projectId")?;
    // H4: every referenced agent/issue/project must belong to cid.
    if let Some(target) = agent_id {
        match state.store.get_agent(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) => return Err(validation("agentId belongs to another company")),
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(validation("agentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(target) = issue_id {
        match state.store.get_issue(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) => return Err(validation("issueId belongs to another company")),
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(validation("issueId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(target) = project_id {
        match state.store.get_project(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) => return Err(validation("projectId belongs to another company")),
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(validation("projectId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let status = match &body.status {
        Some(raw) if !raw.trim().is_empty() => CostStatus::from_str(raw.trim())
            .map_err(|_| validation(format!("invalid status {raw:?}")))?,
        _ => CostStatus::Reported,
    };
    let event = CostEvent {
        id: new_id(),
        company_id: cid,
        agent_id,
        issue_id,
        heartbeat_run_id: None,
        project_id,
        idempotency_key: body.idempotency_key.filter(|s| !s.is_empty()),
        status,
        amount_sub_cents,
        provider: body.provider.filter(|s| !s.is_empty()),
        model: body.model.filter(|s| !s.is_empty()),
        occurred_at: now(),
        created_at: now(),
    };
    let id = state
        .store
        .record_cost(&event)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(
        StatusCode::CREATED,
        json!({ "id": id.to_string() }),
    ))
}

// -- activity ----------------------------------------------------------------

async fn list_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let limit: i64 = match query.get("limit") {
        Some(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .map_err(|_| validation("limit must be an integer"))?;
            if parsed < 1 {
                return Err(validation("limit must be positive"));
            }
            parsed.min(500)
        }
        None => 100,
    };
    let rows = state
        .store
        .list_activity(cid, limit)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn create_activity(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<ActivityBody>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let action = body.action.unwrap_or_default();
    let entity_type = body.entity_type.unwrap_or_default();
    let entity_id = body.entity_id.unwrap_or_default();
    if action.trim().is_empty() || entity_type.trim().is_empty() || entity_id.trim().is_empty() {
        return Err(validation("action, entityType, and entityId are required"));
    }
    let (actor_type, actor_id, agent_id) = match &actor {
        Actor::Agent { agent_id: aid, .. } => ("agent", aid.to_string(), Some(*aid)),
        Actor::Board { .. } => ("board", board_user_id(&actor), None),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    state
        .store
        .log_activity(
            cid,
            actor_type,
            &actor_id,
            &action,
            &entity_type,
            &entity_id,
            agent_id,
            None,
            &body.details.clone().unwrap_or_else(|| json!({})),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::CREATED, json!({ "ok": true })))
}

// -- dashboard ---------------------------------------------------------------

async fn dashboard(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let company = state.store.get_company(cid).await.map_err(ApiError::from)?;
    let agents = state.store.list_agents(cid).await.map_err(ApiError::from)?;
    let issues = state
        .store
        .list_issues(cid, None, None)
        .await
        .map_err(ApiError::from)?;
    let spent = state
        .store
        .spent_this_month(cid)
        .await
        .map_err(ApiError::from)?;
    let mut agent_counts: HashMap<String, i64> = HashMap::new();
    for agent in &agents {
        *agent_counts
            .entry(agent.status.as_str().to_owned())
            .or_insert(0) += 1;
    }
    let mut issue_counts: HashMap<String, i64> = HashMap::new();
    for issue in &issues {
        *issue_counts
            .entry(issue.status.as_str().to_owned())
            .or_insert(0) += 1;
    }
    let company_value = serde_json::to_value(&company)
        .map_err(|e| ApiError::internal(format!("company serialize: {e}")))?;
    Ok(json_response(
        StatusCode::OK,
        json!({
            "company": company_value,
            "agentCounts": agent_counts,
            "issueCounts": issue_counts,
            "spentThisMonthSubCents": spent,
            "budgetMonthlyCents": company.budget_monthly_cents,
        }),
    ))
}
