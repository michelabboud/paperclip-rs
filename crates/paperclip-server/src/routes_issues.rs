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
        // Phase 9 Tier B1 breakdown reads (board-only; legacy routes
        // above keep their exact gates/shapes).
        .route(
            "/api/companies/{cid}/costs/by-agent-model",
            get(costs_by_agent_model),
        )
        .route(
            "/api/companies/{cid}/costs/by-provider",
            get(costs_by_provider),
        )
        .route("/api/companies/{cid}/costs/by-biller", get(costs_by_biller))
        .route(
            "/api/companies/{cid}/costs/by-project",
            get(costs_by_project),
        )
        .route(
            "/api/companies/{cid}/costs/window-spend",
            get(cost_window_spend),
        )
        .route(
            "/api/companies/{cid}/issues/{issueId}/cost-summary",
            get(issue_cost_summary),
        )
        .route(
            "/api/companies/{cid}/budgets/overview",
            get(budget_overview),
        )
        .route(
            "/api/companies/{cid}/budgets/policies",
            post(upsert_budget_policy),
        )
        .route(
            "/api/companies/{cid}/budget-incidents/{incidentId}/resolve",
            post(resolve_budget_incident),
        )
        .route("/api/companies/{cid}/budgets", patch(patch_company_budget))
        .route("/api/companies/{cid}/cost-events", post(create_cost_event))
        // Phase 10 Tier B2 finance events (board-only; migration
        // 0021). CLI finance verbs stay deferred loud.
        .route(
            "/api/companies/{cid}/finance-events",
            post(create_finance_event).get(list_finance_events_route),
        )
        .route(
            "/api/companies/{cid}/costs/finance-summary",
            get(finance_summary),
        )
        .route(
            "/api/companies/{cid}/costs/finance-by-biller",
            get(finance_by_biller),
        )
        .route(
            "/api/companies/{cid}/costs/finance-by-kind",
            get(finance_by_kind),
        )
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
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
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
    // Phase 11 S1.5: absent `None` / null `Some(None)` (clear) /
    // value `Some(Some(..))`. Board-only (D2 pin). Plain derive
    // cannot distinguish absent from null for Option<Option<_>>
    // (serde_json maps null to the outer None), hence the custom
    // deserializer below.
    #[serde(default, deserialize_with = "de_opt_opt_value")]
    execution_policy: Option<Option<Value>>,
}

/// Present-null → `Some(None)`; present value → `Some(Some(v))`;
/// absent field never reaches here (`#[serde(default)]` → `None`).
fn de_opt_opt_value<'de, D>(deserializer: D) -> Result<Option<Option<Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptOptVisitor;
    impl<'de> serde::de::Visitor<'de> for OptOptVisitor {
        type Value = Option<Option<Value>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or a JSON value")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_some<D2: serde::Deserializer<'de>>(
            self,
            deserializer: D2,
        ) -> Result<Self::Value, D2::Error> {
            Value::deserialize(deserializer).map(|value| Some(Some(value)))
        }
    }
    deserializer.deserialize_option(OptOptVisitor)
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
    biller: Option<String>,
    billing_type: Option<String>,
    goal_id: Option<String>,
    responsible_user_id: Option<String>,
    input_tokens: Option<i64>,
    cached_input_tokens: Option<i64>,
    output_tokens: Option<i64>,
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
/// RS1 reference sync (Phase 9 contract section 5.2, L4 hooks):
/// resolve company identifiers server-side, extract targets with
/// L2's pure extractor, persist via the L1 replace op. Errors
/// propagate loud (mirrors the L2 document-hook posture).
async fn sync_issue_references(
    state: &AppState,
    company_id: Uuid,
    source_issue_id: Uuid,
    source_kind: &str,
    source_record_id: &str,
    text: &str,
) -> Result<(), ApiError> {
    let issues = state
        .store
        .list_issues(company_id, None, None)
        .await
        .map_err(ApiError::from)?;
    let company_issues: Vec<(Uuid, String)> = issues
        .iter()
        .filter_map(|issue| {
            issue
                .identifier
                .as_ref()
                .filter(|identifier| !identifier.is_empty())
                .map(|identifier| (issue.id, identifier.clone()))
        })
        .collect();
    let targets = crate::routes_mcp4::issue_references::extract_reference_targets(
        text,
        &company_issues,
        source_issue_id,
    );
    state
        .store
        .replace_issue_reference_mentions(
            company_id,
            source_issue_id,
            source_kind,
            source_record_id,
            None,
            &targets,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

async fn sync_issue_title_description(state: &AppState, issue: &Issue) -> Result<(), ApiError> {
    let record_id = issue.id.to_string();
    sync_issue_references(
        state,
        issue.company_id,
        issue.id,
        "title",
        &record_id,
        &issue.title,
    )
    .await?;
    sync_issue_references(
        state,
        issue.company_id,
        issue.id,
        "description",
        &record_id,
        issue.description.as_deref().unwrap_or_default(),
    )
    .await
}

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
    let issue = state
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
        .map_err(ApiError::from)?;
    // RS1: sync title + description references for the new issue.
    sync_issue_title_description(state, &issue).await?;
    Ok(issue)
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
    // sourceTrust writer gate (Phase 11 S1.5, D2 board-only):
    // an agent presenting `executionPolicy` (any value incl.
    // null) answers 403 before the assignee gate; board values
    // validate the trust subtree (stages/monitor stay opaque).
    // Null clears via the widened setter (S1.6.2).
    if body.execution_policy.is_some() {
        if matches!(actor, Actor::Agent { .. }) {
            return Err(ApiError::forbidden(
                "executionPolicy can only be set by board users",
            ));
        }
        if let Some(Some(value)) = &body.execution_policy {
            if !value.is_object() {
                return Err(validation(
                    "field executionPolicy must be an object or null",
                ));
            }
            crate::services::trust_preset::validate_trust_policy(value)
                .map_err(|reason| validation(format!("invalid executionPolicy: {reason}")))?;
        }
    }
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
    if body.execution_policy.is_some() {
        let clear = Value::Null;
        let policy: &Value = match &body.execution_policy {
            Some(Some(value)) => value,
            _ => &clear,
        };
        state
            .store
            .set_issue_execution_policy(issue.company_id, id, policy)
            .await
            .map_err(ApiError::from)?;
    }
    let updated = state.store.get_issue(id).await.map_err(ApiError::from)?;
    // RS1: re-sync title + description references after update.
    sync_issue_title_description(&state, &updated).await?;
    if body.execution_policy.is_some() {
        let mut value = serde_json::to_value(&updated)
            .map_err(|e| ApiError::internal(format!("issue serialize: {e}")))?;
        let read_back = state
            .store
            .get_issue_execution_policy(id)
            .await
            .map_err(ApiError::from)?
            .unwrap_or(Value::Null);
        if let Some(map) = value.as_object_mut() {
            map.insert("executionPolicy".to_owned(), read_back);
        }
        return Ok(json_response(StatusCode::OK, value));
    }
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
    // RS1: title changed via PUT — re-sync its references.
    sync_issue_references(
        &state,
        updated.company_id,
        updated.id,
        "title",
        &updated.id.to_string(),
        &updated.title,
    )
    .await?;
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
        let (run, checked_out) = state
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
        // sourceTrust retain (Phase 11 S1.2): run_once retains
        // again at claim; retain here too so a denied checkout
        // never stands. Explicit-runId arm does not re-retain.
        match crate::services::trust_preset::resolve_and_retain_run_trust_preset(
            &state.store,
            issue.company_id,
            agent_id,
            run.id,
        )
        .await
        {
            Ok(_) => {}
            Err(
                err @ (crate::services::trust_preset::RetainError::Denied { .. }
                | crate::services::trust_preset::RetainError::Conflict(_)),
            ) => {
                let message = err.to_string();
                let _ = state
                    .store
                    .settle_run(
                        run.id,
                        paperclip_domain::HeartbeatRunStatus::Failed,
                        None,
                        None,
                        Some(&message),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await;
                return Err(ApiError::forbidden(message));
            }
            Err(crate::services::trust_preset::RetainError::Store(err)) => {
                return Err(ApiError::from(err));
            }
        }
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

/// Reader-relative comment exposure (Phase 11 S1.4): denied
/// readers answer 403; standard readers redact quarantined
/// bodies (`sourceTrust` projection per S1.6.5 / migration 0029).
async fn comment_exposure(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<crate::services::trust_preset::Exposure, ApiError> {
    let ctx = crate::services::trust_preset::IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    crate::services::trust_preset::reader_exposure(&state.store, actor, &ctx)
        .await
        .map_err(|deny| ApiError::forbidden(deny.detail))
}

fn redact_comment_values(
    comments: Vec<Value>,
    exposure: crate::services::trust_preset::Exposure,
) -> Vec<Value> {
    if exposure == crate::services::trust_preset::Exposure::Redact {
        comments
            .iter()
            .map(crate::services::trust_preset::sanitize_quarantined_comment)
            .collect()
    } else {
        comments
    }
}

async fn list_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    let issue = load_issue(&state, &actor, id).await?;
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(
        StatusCode::OK,
        Value::Array(redact_comment_values(comments, exposure)),
    ))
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
    // sourceTrust stamping (Phase 11 S1.3): the stored run is
    // the validated actor run; body `runId` is parsed for shape
    // compatibility but ignored for storage and trust.
    let _body_run_id = parse_opt_uuid(&body.run_id, "runId")?;
    let write_trust = crate::services::trust_preset::resolve_document_write_source_trust(
        &state.store,
        &crate::services::trust_preset::IssueTrustContext {
            issue_id: issue.id,
            company_id: issue.company_id,
            project_id: issue.project_id,
        },
        &actor,
    )
    .await
    .map_err(|deny| ApiError::forbidden(deny.detail))?;
    let created_by_run_id = write_trust.created_by_run_id;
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
            write_trust.source_trust.as_ref(),
        )
        .await
        .map_err(ApiError::from)?;
    // RS1: sync this comment's references.
    sync_issue_references(
        &state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        &text,
    )
    .await?;
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comments = redact_comment_values(comments, exposure);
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
    let exposure = comment_exposure(&state, &actor, &issue).await?;
    let comments = state
        .store
        .list_comments(issue.id)
        .await
        .map_err(ApiError::from)?;
    let comments = redact_comment_values(comments, exposure);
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
    // RS1: comment deleted — clear its reference rows (empty text).
    sync_issue_references(
        &state,
        issue.company_id,
        issue.id,
        "comment",
        &comment_id.to_string(),
        "",
    )
    .await?;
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
    // Phase 9 B1 additive side-write: also upsert the company policy
    // row. Response is unchanged; a failed side-write is loud.
    state
        .store
        .upsert_budget_policy(
            cid,
            "company",
            &cid.to_string(),
            "month",
            monthly_cents,
            80,
            monthly_cents > 0,
        )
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
    let goal_id = parse_opt_uuid(&body.goal_id, "goalId")?;
    let input_tokens = body.input_tokens.unwrap_or(0);
    let cached_input_tokens = body.cached_input_tokens.unwrap_or(0);
    let output_tokens = body.output_tokens.unwrap_or(0);
    if input_tokens < 0 || cached_input_tokens < 0 || output_tokens < 0 {
        return Err(validation("token counts must not be negative"));
    }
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
        biller: body.biller.filter(|s| !s.is_empty()),
        billing_type: body.billing_type.filter(|s| !s.is_empty()),
        goal_id,
        responsible_user_id: body.responsible_user_id.filter(|s| !s.is_empty()),
        input_tokens,
        cached_input_tokens,
        output_tokens,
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

// -- Phase 9 Tier B1 budget breakdowns (board-only reads) ------------------
//
// Range contract (upstream `costs.ts:42`–`:68` `parseCostDateRange` /
// `parseCostLimit`): `?period=all|month&from=&to=`; `all` forbids
// bounds; date-only bounds normalize to day start/end;
/// Canonical stamp format shared with the store (UTC, ms, `Z`):
/// lexical order equals chronological order.
fn fmt_cost_ts(value: time::OffsetDateTime) -> String {
    value
        .format(&time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}

fn normalize_cost_bound(raw: &str, is_from: bool, field: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    // Date-only: normalize to T00:00:00Z / T23:59:59.999Z.
    if trimmed.len() == 10
        && let Ok(date) = time::Date::parse(
            trimmed,
            &time::macros::format_description!("[year]-[month]-[day]"),
        )
    {
        let suffix = if is_from {
            "T00:00:00.000Z"
        } else {
            "T23:59:59.999Z"
        };
        return Ok(format!(
            "{}{suffix}",
            date.format(&time::macros::format_description!("[year]-[month]-[day]"))
                .map_err(|_| validation(format!("invalid '{field}' date")))?
        ));
    }
    let parsed =
        time::OffsetDateTime::parse(trimmed, &time::format_description::well_known::Rfc3339)
            .map_err(|_| validation(format!("invalid '{field}' date")))?;
    Ok(fmt_cost_ts(parsed))
}

fn parse_cost_range(
    query: &HashMap<String, String>,
) -> Result<(Option<String>, Option<String>), ApiError> {
    let period = query.get("period").map(|s| s.as_str());
    match period {
        None | Some("all") | Some("month") => {}
        Some(_) => return Err(validation("invalid 'period'")),
    }
    let from_raw = query.get("from").filter(|s| !s.trim().is_empty());
    let to_raw = query.get("to").filter(|s| !s.trim().is_empty());
    if period == Some("all") {
        if from_raw.is_some() || to_raw.is_some() {
            return Err(validation("all-time period cannot have date bounds"));
        }
        return Ok((None, None));
    }
    if period == Some("month") {
        let now = time::OffsetDateTime::now_utc();
        let (year, month) = (now.year(), now.month());
        let first = time::Date::from_calendar_date(year, month, 1)
            .map_err(|_| validation("invalid 'period'"))?;
        let (next_year, next_month) = if month == time::Month::December {
            (year + 1, time::Month::January)
        } else {
            (year, month.next())
        };
        let next_first = time::Date::from_calendar_date(next_year, next_month, 1)
            .map_err(|_| validation("invalid 'period'"))?;
        let start = first.with_time(time::Time::MIDNIGHT).assume_utc();
        let end = next_first.with_time(time::Time::MIDNIGHT).assume_utc()
            - time::Duration::milliseconds(1);
        return Ok((Some(fmt_cost_ts(start)), Some(fmt_cost_ts(end))));
    }
    let from = match from_raw {
        Some(raw) => Some(normalize_cost_bound(raw, true, "from")?),
        None => None,
    };
    let to = match to_raw {
        Some(raw) => Some(normalize_cost_bound(raw, false, "to")?),
        None => None,
    };
    if let (Some(f), Some(t)) = (&from, &to) {
        let parse = |s: &str| {
            time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        };
        if let (Ok(fp), Ok(tp)) = (parse(f), parse(t))
            && fp > tp
        {
            return Err(validation("from must not be after to"));
        }
    }
    Ok((from, to))
}

fn parse_cost_limit(query: &HashMap<String, String>) -> Result<usize, ApiError> {
    match query.get("limit") {
        None => Ok(100),
        Some(raw) if raw.trim().is_empty() => Ok(100),
        Some(raw) => {
            let parsed: i64 = raw
                .trim()
                .parse()
                .map_err(|_| validation("invalid 'limit' value"))?;
            if !(1..=500).contains(&parsed) {
                return Err(validation("invalid 'limit' value"));
            }
            Ok(parsed as usize)
        }
    }
}

fn require_board_company(actor: &Actor, cid: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(cid)
}

async fn costs_by_agent_model(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_range(&query)?;
    let limit = parse_cost_limit(&query)?;
    let mut rows = state
        .store
        .costs_by_agent_model(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(limit);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_provider(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_range(&query)?;
    let limit = parse_cost_limit(&query)?;
    let mut rows = state
        .store
        .costs_by_provider(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(limit);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_biller(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_range(&query)?;
    let limit = parse_cost_limit(&query)?;
    let mut rows = state
        .store
        .costs_by_biller(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(limit);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn costs_by_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to) = parse_cost_range(&query)?;
    let limit = parse_cost_limit(&query)?;
    let mut rows = state
        .store
        .costs_by_project(cid, from.as_deref(), to.as_deref())
        .await
        .map_err(ApiError::from)?;
    rows.truncate(limit);
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn cost_window_spend(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let rows = state
        .store
        .window_spend(cid)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, Value::Array(rows)))
}

async fn issue_cost_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, issue_id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let iid = path_uuid(&issue_id)?;
    if query
        .get("excludeRoot")
        .is_some_and(|v| v == "true" || v == "1")
    {
        return Err(validation("subtree cost summary deferred"));
    }
    match state.store.get_issue(iid).await {
        Ok(found) if found.company_id == cid => {}
        Ok(_) => return Err(ApiError::not_found("issue not found")),
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::not_found("issue not found"));
        }
        Err(err) => return Err(ApiError::from(err)),
    }
    let summary = state
        .store
        .issue_cost_summary(cid, iid)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, summary))
}

async fn budget_overview(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let overview = state
        .store
        .budget_overview(cid)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, overview))
}

async fn upsert_budget_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let scope_type = body
        .get("scopeType")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation("scopeType is required"))?;
    if !matches!(scope_type, "company" | "agent" | "project") {
        return Err(validation(format!(
            "invalid scopeType {scope_type:?} (expected company, agent or project)"
        )));
    }
    let scope_id = body
        .get("scopeId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| validation("scopeId is required"))?;
    if Uuid::parse_str(scope_id).is_err() {
        return Err(validation("scopeId must be a UUID"));
    }
    if let Some(metric) = body.get("metric").and_then(|v| v.as_str())
        && metric != "billed_cents"
    {
        return Err(validation(format!(
            "invalid metric {metric:?} (expected billed_cents)"
        )));
    }
    let window_kind = body
        .get("windowKind")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("calendar_month_utc");
    let amount_cents = body
        .get("amountCents")
        .or_else(|| body.get("amount"))
        .and_then(|v| v.as_i64())
        .ok_or_else(|| validation("amountCents is required"))?;
    if amount_cents < 0 {
        return Err(validation("amountCents must not be negative"));
    }
    let warn_percent = match body.get("warnPercent") {
        None => 80,
        Some(v) => v
            .as_i64()
            .filter(|n| (1..=99).contains(n))
            .ok_or_else(|| validation("warnPercent must be an integer in 1..=99"))?,
    };
    let hard_stop = body
        .get("hardStopEnabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(amount_cents > 0);
    let policy = state
        .store
        .upsert_budget_policy(
            cid,
            scope_type,
            scope_id,
            window_kind,
            amount_cents,
            warn_percent,
            hard_stop,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, policy))
}

async fn resolve_budget_incident(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, incident_id)): Path<(String, String)>,
    Json(_body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let incident_id = path_uuid(&incident_id)?;
    // Status flip only: approval/attention side-effects are deferred
    // loud (contract section 8.3); body fields beyond this endpoint
    // are accepted and ignored this phase.
    let incident = state
        .store
        .resolve_budget_incident(cid, incident_id)
        .await
        .map_err(ApiError::from)?;
    Ok(json_response(StatusCode::OK, incident))
}

// -- Phase 10 Tier B2 finance events (board-only) -------------------------
//
// `record_finance_event` ports the upstream validator + service
// store-side (enums, money scaler, receipt hash, idempotency,
// belongs checks, provider_cost_report exclusion). The handler
// pins the wire contract: strict body keys, required RFC3339
// `occurredAt`, client-set `metadata.source =
// 'provider_cost_report'` refused 422, and store `InvalidData`
// mapped to 422 (Conflict → 409, NotFound → 404 via `ApiError`).
// Reads reuse the B1 range/limit contract; an absent bound maps
// to the lexical sentinels the store range compare expects.

const FINANCE_BODY_KEYS: [&str; 21] = [
    "idempotencyKey",
    "agentId",
    "issueId",
    "projectId",
    "goalId",
    "heartbeatRunId",
    "costEventId",
    "billingCode",
    "description",
    "eventKind",
    "direction",
    "biller",
    "provider",
    "executionAdapterType",
    "pricingTier",
    "region",
    "model",
    "quantity",
    "unit",
    "amountCents",
    "currency",
];

/// Finance store errors → wire: validation-grade `InvalidData`
/// is a 422 here (the store validated client input), not a 500.
fn finance_store_error(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::InvalidData(field, message) => {
            ApiError::validation(format!("{field}: {message}"))
        }
        other => ApiError::from(other),
    }
}

fn finance_range(query: &HashMap<String, String>) -> Result<(String, String, usize), ApiError> {
    let (from, to) = parse_cost_range(query)?;
    let limit = parse_cost_limit(query)?;
    Ok((
        from.unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_owned()),
        to.unwrap_or_else(|| "9999-12-31T23:59:59.999Z".to_owned()),
        limit,
    ))
}

async fn create_finance_event(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let Some(record) = body.as_object() else {
        return Err(validation("request body must be a JSON object"));
    };
    for key in record.keys() {
        if !FINANCE_BODY_KEYS.contains(&key.as_str())
            && !matches!(
                key.as_str(),
                "estimated" | "externalInvoiceId" | "metadataJson" | "occurredAt"
            )
        {
            return Err(validation(format!("unknown field '{key}'")));
        }
    }
    let occurred_at = record
        .get("occurredAt")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("occurredAt is required"))?;
    time::OffsetDateTime::parse(occurred_at, &time::format_description::well_known::Rfc3339)
        .map_err(|_| validation("occurredAt must be an RFC3339 datetime"))?;
    if record
        .get("metadataJson")
        .and_then(|meta| meta.get("source"))
        .and_then(Value::as_str)
        == Some("provider_cost_report")
    {
        return Err(validation(
            "metadataJson.source provider_cost_report is server-forced",
        ));
    }
    let event = state
        .store
        .record_finance_event(cid, &body)
        .await
        .map_err(finance_store_error)?;
    Ok(json_response(StatusCode::CREATED, event))
}

async fn finance_summary(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, _limit) = finance_range(&query)?;
    let summary = state
        .store
        .finance_summary(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    Ok(json_response(StatusCode::OK, summary))
}

async fn finance_by_biller(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let mut rows = state
        .store
        .finance_by_biller(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    if let Some(array) = rows.as_array_mut() {
        array.truncate(limit);
    }
    Ok(json_response(StatusCode::OK, rows))
}

async fn finance_by_kind(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let mut rows = state
        .store
        .finance_by_kind(cid, &from, &to)
        .await
        .map_err(finance_store_error)?;
    if let Some(array) = rows.as_array_mut() {
        array.truncate(limit);
    }
    Ok(json_response(StatusCode::OK, rows))
}

async fn list_finance_events_route(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_board_company(&actor, cid)?;
    let (from, to, limit) = finance_range(&query)?;
    let rows = state
        .store
        .list_finance_events(cid, &from, &to, limit as i64)
        .await
        .map_err(finance_store_error)?;
    Ok(json_response(StatusCode::OK, rows))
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

#[cfg(test)]
mod budget_range_tests {
    use super::*;

    fn query(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn date_only_bounds_normalize_to_day_edges() {
        let (from, to) = parse_cost_range(&query(&[("from", "2026-01-05"), ("to", "2026-01-07")]))
            .expect("range parses");
        assert_eq!(from.as_deref(), Some("2026-01-05T00:00:00.000Z"));
        assert_eq!(to.as_deref(), Some("2026-01-07T23:59:59.999Z"));
    }

    #[test]
    fn all_period_forbids_bounds_and_bad_values_fail() {
        let err = parse_cost_range(&query(&[("period", "all"), ("from", "2026-01-01")]))
            .expect_err("all+from refused");
        assert!(err.to_string().contains("all-time"), "{err}");
        assert!(parse_cost_range(&query(&[("period", "week")])).is_err());
        assert!(parse_cost_range(&query(&[("from", "not-a-date")])).is_err());
        assert!(
            parse_cost_range(&query(&[("from", "2026-02-01"), ("to", "2026-01-01")])).is_err(),
            "from after to refused"
        );
    }

    #[test]
    fn limit_defaults_and_bounds() {
        assert_eq!(parse_cost_limit(&query(&[])).expect("default"), 100);
        assert_eq!(
            parse_cost_limit(&query(&[("limit", "500")])).expect("max"),
            500
        );
        assert!(parse_cost_limit(&query(&[("limit", "0")])).is_err());
        assert!(parse_cost_limit(&query(&[("limit", "501")])).is_err());
        assert!(parse_cost_limit(&query(&[("limit", "abc")])).is_err());
    }
}
