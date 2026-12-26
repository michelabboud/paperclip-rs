//! Issue recovery-action reads (W2-42):
//! `GET /api/issues/{id}/recovery-actions` over the
//! `issue_recovery_actions` store rows (migration 0075).
//!
//! Two shapes: the default branch returns `{active, actions}`
//! with the active row first followed by retained holds; the
//! inspect branch (`inspectSourceRunId`, optionally with
//! `inspectSourceActionId`) returns the rows recorded for one
//! source run. Gate order is 401 (no actor) → 404 (bad or
//! missing issue id) → company fence (`require_company`):
//! cross-company reads answer 404, board viewers 403 — the
//! house divergence from TS `assertIssueReadAllowed`, shared
//! with the other issue reads.
//!
//! `POST …/resolve` answers one that asks about a task that stands
//! still (P99, `docs/plans/parity/p99-answers-to-standing-tasks.md`).
//!
//! The steps for workspaces of native runs: `routes_workspace_recovery`.
//!
//! Deferred loudly (W2-42b, after W2-40 execution workspaces): the
//! `inspectWorkspaceSource` projection (`sourceInspection` key
//! omitted), TS's read-time active revalidation sweep (the
//! active row is read as stored), `nativeRunActivity` in the
//! projection, pg_notify side effects, and the aux tables
//! `issue_recovery_full_passes` / `issue_recovery_deferrals`.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::task_claims::Expected;
use paperclip_db::task_moves::{Retried, WantedRetry};
use paperclip_db::{ResolveIssueRecoveryAction, StoreError};
use paperclip_domain::{Issue, IssueStatus};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::{board_user_id, change_task, issue_value};
use crate::routes_privacy::note_change;
use crate::routes_task_moves::{may_retry, moved_by};
use crate::services::agent_files::to_the_end;
use crate::services::task_monitors::cannot_work;

/// Of what somebody notes about it.
const LONGEST_NOTE: usize = 4000;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/recovery-actions",
            get(list_recovery_actions),
        )
        .route("/api/issues/{id}/recovery-actions/resolve", post(resolve))
}

type HandlerResult = Result<Response, ApiError>;

async fn list_recovery_actions(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue_id =
        Uuid::parse_str(raw_id.trim()).map_err(|_| ApiError::not_found("Issue not found"))?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("Issue not found"),
            other => ApiError::from(other),
        })?;
    if !crate::services::authorization::issue_readable(&state.store, &actor, &issue).await? {
        return Err(ApiError::not_found("Issue not found"));
    }
    let company_id = issue.company_id;
    actor.require_company(company_id)?;

    let store = &state.store;
    if query.contains_key("inspectSourceRunId") || query.contains_key("inspectSourceActionId") {
        let run_id = query
            .get("inspectSourceRunId")
            .and_then(|raw| Uuid::parse_str(raw.trim()).ok());
        let action_id = query
            .get("inspectSourceActionId")
            .map(|raw| Uuid::parse_str(raw.trim()).ok());
        let (Some(run_id), action_id) = (run_id, action_id) else {
            return Err(ApiError::bad_request(
                "A valid source run and optional recovery action are required.",
            ));
        };
        let action_id = match action_id {
            None => None,
            Some(Some(id)) => Some(id),
            Some(None) => {
                return Err(ApiError::bad_request(
                    "A valid source run and optional recovery action are required.",
                ));
            }
        };
        let rows = store
            .list_recovery_actions_by_source_run(company_id, issue_id, run_id, action_id)
            .await?;
        if action_id.is_some() && rows.is_empty() {
            return Err(ApiError::not_found("Recovery source not found."));
        }
        let active = rows
            .iter()
            .find(|row| matches!(row["status"].as_str(), Some("active") | Some("escalated")))
            .cloned();
        return Ok((
            StatusCode::OK,
            Json(json!({ "active": active, "actions": rows })),
        )
            .into_response());
    }

    let active = store
        .get_active_recovery_action(company_id, issue_id)
        .await?;
    let holds = store
        .list_recovery_actions_for_issue(company_id, issue_id)
        .await?;
    let active_id = active
        .as_ref()
        .and_then(|row| row["id"].as_str().map(ToOwned::to_owned));
    let mut actions: Vec<Value> = Vec::new();
    if let Some(row) = &active {
        actions.push(row.clone());
    }
    for hold in holds {
        if active_id.as_deref() != hold["id"].as_str() {
            actions.push(hold);
        }
    }
    Ok((
        StatusCode::OK,
        Json(json!({ "active": active, "actions": actions })),
    )
        .into_response())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Restored,
    FalsePositive,
    Blocked,
    Cancelled,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ResolveBody {
    action_id: Option<Uuid>,
    outcome: Outcome,
    source_issue_status: IssueStatus,
    resolution_note: Option<String>,
    execution_reconciliation: Option<Value>,
    workspace_base_ref: Option<Value>,
}

impl ResolveBody {
    fn check(&self) -> Result<(), ApiError> {
        use IssueStatus::{Blocked, Done, InReview, Todo};
        let (goes, else_said) = match self.outcome {
            Outcome::Restored => (
                [Todo, Done, InReview].contains(&self.source_issue_status),
                "Restored recovery actions must move the source issue to todo, done, or in_review",
            ),
            Outcome::Blocked => (
                self.source_issue_status == Blocked,
                "Blocked recovery actions must move the source issue to blocked",
            ),
            Outcome::FalsePositive | Outcome::Cancelled => (
                [Done, InReview].contains(&self.source_issue_status),
                "This recovery outcome requires sourceIssueStatus to be done or in_review",
            ),
        };
        if !goes {
            return Err(ApiError::validation(else_said));
        }
        let note = self.resolution_note.as_deref().unwrap_or_default();
        if note.chars().count() > LONGEST_NOTE {
            return Err(ApiError::validation(format!(
                "resolutionNote must have at most {LONGEST_NOTE} characters"
            )));
        }
        if self.execution_reconciliation.is_some() || self.workspace_base_ref.is_some() {
            // Nothing on this server asks for those.
            return Err(ApiError::conflict(
                "This recovery action needs no evidence of a run and no other branch",
            ));
        }
        Ok(())
    }

    /// How the action ended, as TS writes it.
    fn ending(&self) -> (&'static str, &'static str) {
        match (self.outcome, self.source_issue_status) {
            (Outcome::Restored, IssueStatus::Todo) => ("resolved", "handed_back"),
            (Outcome::Restored, IssueStatus::Done) => ("resolved", "owner_completed"),
            (Outcome::Restored, _) => ("resolved", "restored"),
            (Outcome::FalsePositive, _) => ("resolved", "false_positive"),
            (Outcome::Blocked, _) => ("resolved", "blocked"),
            (Outcome::Cancelled, _) => ("cancelled", "cancelled"),
        }
    }
}

/// Say what becomes of a task about which a person was asked.
async fn resolve(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<ResolveBody>,
) -> Result<Json<Value>, ApiError> {
    let task = moved_by(&state, &actor, &id).await?;
    body.check()?;
    if body.source_issue_status == IssueStatus::Todo {
        may_retry(&state, &actor, &task).await?;
    }
    to_the_end(async move { answer(&state, &actor, &task, &body).await }).await
}

fn gone() -> ApiError {
    ApiError::not_found("Active recovery action not found")
}

async fn answer(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    body: &ResolveBody,
) -> Result<Json<Value>, ApiError> {
    let (store, company) = (&state.store, task.company_id);
    let active = store.get_active_recovery_action(company, task.id).await?;
    let id_of = |action: &Value| action["id"].as_str().and_then(|id| id.parse::<Uuid>().ok());
    let wanted = body.action_id;
    let active = active.filter(|action| wanted.is_none() || id_of(action) == wanted);
    let Some(active) = active else {
        // The same answer again, as when the first one got lost.
        let id = wanted.ok_or_else(gone)?;
        let settled = store.settled_recovery_action(company, task.id, id).await?;
        return Ok(Json(json!({
            "issue": issue_value(state, actor, task).await?,
            "recoveryAction": settled.ok_or_else(gone)?,
        })));
    };
    let id = id_of(&active).ok_or_else(gone)?;
    let mut request = None;
    if body.source_issue_status == IssueStatus::Todo {
        request = hand_back(state, actor, task, (id, &active)).await?;
    } else {
        if body.outcome == Outcome::Blocked && !store.waits_for_tasks(company, task.id).await? {
            return Err(ApiError::validation(
                "Blocked recovery resolution requires an unresolved first-class blocker on the \
                 source issue",
            ));
        }
        if task.status != body.source_issue_status {
            let to = json!({ "status": body.source_issue_status });
            let as_seen = Expected {
                status: Some(task.status),
                ..Expected::default()
            };
            change_task(state, actor, task.id, to, as_seen, None).await?;
        }
    }
    let (status, outcome) = body.ending();
    let end = ResolveIssueRecoveryAction {
        company_id: company,
        source_issue_id: task.id,
        action_id: Some(id),
        kind: None,
        cause: None,
        fingerprint: None,
        status: status.to_owned(),
        outcome: outcome.to_owned(),
        resolution_note: body.resolution_note.clone(),
        source_terminal: false,
    };
    let settled = store.resolve_active_recovery_action(&end).await?;
    // What this person says is kept, though somebody else or the server saw
    // first that the task went on.
    let details = json!({
        "identifier": task.identifier,
        "recoveryActionId": id,
        "recoveryActionStatus": status,
        "outcome": outcome,
        "sourceIssueStatus": body.source_issue_status,
        "resolutionNote": body.resolution_note,
        "requestId": request,
        "alreadySettled": settled.is_none(),
    });
    let (action, entity) = ("issue.recovery_action_resolved", ("issue", task.id));
    note_change(state, actor, company, action, entity, &details).await;
    let settled = match settled {
        Some(settled) => Some(settled),
        None => store.settled_recovery_action(company, task.id, id).await?,
    };
    let now = store.get_issue(task.id).await?;
    Ok(Json(json!({
        "issue": issue_value(state, actor, &now).await?,
        "recoveryAction": settled.ok_or_else(gone)?,
    })))
}

/// Have the agent go on, once for each time that a person was asked. What was
/// asked of it.
async fn hand_back(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    (id, action): (Uuid, &Value),
) -> Result<Option<Uuid>, ApiError> {
    let changed = || {
        ApiError::conflict(
            "This recovery notice no longer matches the task. Refresh the task before choosing \
             its next step.",
        )
    };
    let agent = task.assignee_agent_id.ok_or_else(changed)?;
    if action["returnOwnerAgentId"] != json!(agent) {
        return Err(changed());
    }
    if let Some(why) = cannot_work(state, task.company_id, agent).await? {
        return Err(ApiError::conflict(why));
    }
    let seen = action["evidence"]["latestRunId"].as_str();
    let person = board_user_id(actor);
    let wanted = WantedRetry {
        company: task.company_id,
        task: task.id,
        person: &person,
        key: id,
        seen: seen.and_then(|run| run.parse().ok()),
        moves_on: false,
        answers: true,
    };
    match state.store.retry_task(&wanted).await? {
        Retried::Asked { request, .. } => Ok(Some(request)),
        Retried::MovedOn(_) => Ok(None),
        Retried::Waits => Err(ApiError::conflict(
            "Resolve the task’s blockers before retrying.",
        )),
        Retried::TooLate(_) => Err(changed()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use crate::routes_summary_slots::tests::{World, status_of};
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
            "paperclip-recovery-actions-route-test-{}-{}",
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

    async fn agent_key(router: &Router, cid: Uuid) -> String {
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
        let agent_id = agent["id"].as_str().expect("agent id");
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
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    fn uri(issue_id: Uuid) -> String {
        format!("/api/issues/{issue_id}/recovery-actions")
    }

    async fn seed_issue(state: &AppState, prefix: &str) -> (Uuid, Uuid) {
        let company = state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("create company");
        let issue = state
            .store
            .create_issue(
                company.id,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Stuck".to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("create issue");
        (company.id, issue.id)
    }

    async fn seed_hold_row(state: &AppState, company_id: Uuid, issue_id: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        let stamp = "2026-06-01T12:00:00.000Z";
        sqlx::query(
            "INSERT INTO issue_recovery_actions (id, company_id, source_issue_id, kind, \
             status, owner_type, cause, fingerprint, evidence, next_action, attempt_count, \
             outcome, resolution_note, resolved_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'stranded_assigned_issue', 'resolved', 'agent', \
             'uncertain_provider_action', 'fp-hold', '{}', 'Seeded hold', 1, 'blocked', \
             'note', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .bind(stamp)
        .execute(state.store.pool())
        .await
        .expect("seed hold row");
        id
    }

    fn upsert_input(
        company_id: Uuid,
        issue_id: Uuid,
        run_id: Uuid,
    ) -> paperclip_db::UpsertIssueRecoveryAction {
        paperclip_db::UpsertIssueRecoveryAction {
            company_id,
            source_issue_id: issue_id,
            recovery_issue_id: None,
            kind: "stranded_assigned_issue".to_owned(),
            owner_type: None,
            owner_agent_id: None,
            owner_user_id: None,
            previous_owner_agent_id: None,
            return_owner_agent_id: None,
            cause: "test_cause".to_owned(),
            fingerprint: "fp-1".to_owned(),
            evidence: Some(json!({ "runId": run_id.to_string() })),
            evidence_on_create: None,
            next_action: "Manual review".to_owned(),
            wake_policy: None,
            monitor_policy: None,
            max_attempts: None,
            timeout_at: None,
            last_attempt_at: None,
            attempt_count: None,
            supersede_on_identity_change: false,
            create_only: false,
            preserve_existing_owner: false,
        }
    }

    #[tokio::test]
    async fn default_shape_active_first_then_holds() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RA").await;
        let run_id = Uuid::new_v4();
        let active = state
            .store
            .upsert_source_scoped_recovery_action(&upsert_input(cid, issue_id, run_id))
            .await
            .expect("upsert");
        let hold_id = seed_hold_row(&state, cid, issue_id).await;

        let (status, body) = send(router, board_request(Method::GET, &uri(issue_id), None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["active"]["id"], active["id"]);
        let actions = body["actions"].as_array().expect("actions array");
        assert_eq!(actions.len(), 2, "{body}");
        assert_eq!(actions[0]["id"], active["id"]);
        assert_eq!(actions[1]["id"], hold_id.to_string());
    }

    #[tokio::test]
    async fn inspect_branch_and_action_404() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RB").await;
        let run_id = Uuid::new_v4();
        let saved = state
            .store
            .upsert_source_scoped_recovery_action(&upsert_input(cid, issue_id, run_id))
            .await
            .expect("upsert");
        let action_id = saved["id"].as_str().expect("action id").to_owned();

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?inspectSourceRunId={run_id}", uri(issue_id)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["active"]["id"], action_id);
        assert_eq!(body["actions"].as_array().expect("actions").len(), 1);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "{}?inspectSourceRunId={run_id}&inspectSourceActionId={action_id}",
                    uri(issue_id)
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["actions"].as_array().expect("actions").len(), 1);

        let (status, body) = send(
            router,
            board_request(
                Method::GET,
                &format!(
                    "{}?inspectSourceRunId={run_id}&inspectSourceActionId={}",
                    uri(issue_id),
                    Uuid::new_v4()
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Recovery source not found.");
    }

    #[tokio::test]
    async fn bad_inspect_uuids_answer_400() {
        let (router, state) = local_router().await;
        let (_, issue_id) = seed_issue(&state, "RC").await;
        for suffix in [
            "?inspectSourceRunId=nope".to_owned(),
            "?inspectSourceActionId=nope".to_owned(),
            format!(
                "?inspectSourceRunId={}&inspectSourceActionId=nope",
                Uuid::new_v4()
            ),
        ] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &format!("{}{suffix}", uri(issue_id)), None),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{suffix}: {body}");
            assert_eq!(
                body["error"],
                "A valid source run and optional recovery action are required."
            );
        }
    }

    #[tokio::test]
    async fn gate_matrix() {
        let (router, state) = local_router().await;
        let (cid, issue_id) = seed_issue(&state, "RD").await;
        let (foreign_cid, _) = seed_issue(&state, "RE").await;

        let (status, body) = send(
            router.clone(),
            anonymous_request(Method::GET, &uri(issue_id)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/issues/nope/recovery-actions", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &uri(Uuid::new_v4()), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        let own_key = agent_key(&router, cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(issue_id), &own_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let foreign_key = agent_key(&router, foreign_cid).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &uri(issue_id), &foreign_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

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
        let result = list_recovery_actions(
            State(state.clone()),
            viewer,
            Path(issue_id.to_string()),
            Query(HashMap::new()),
        )
        .await;
        let err = result.expect_err("viewer refused");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
    }

    impl World {
        async fn settles(&self, by: &Actor, task: Uuid, body: Value) -> Result<Value, ApiError> {
            let body = Json(serde_json::from_value(body).unwrap());
            let (state, at) = (State(self.state.clone()), Path(task.to_string()));
            resolve(state, by.clone(), at, body)
                .await
                .map(|Json(told)| told)
        }

        async fn asked_about(&self, task: Uuid) -> Option<Value> {
            let store = &self.state.store;
            let asked = store.get_active_recovery_action(self.company, task).await;
            asked.unwrap()
        }
    }

    #[tokio::test]
    async fn a_person_has_the_agent_go_on_once() {
        let w = World::new().await;
        let task = w.asks_a_person().await;
        let asked = w.asked_about(task).await.unwrap();
        let shown = w.state.store.get_issue(task).await.unwrap();
        let shown = issue_value(&w.state, &w.ann, &shown).await.unwrap();
        assert_eq!(shown["activeRecoveryAction"]["id"], asked["id"]);
        let body = json!({
            "actionId": asked["id"],
            "outcome": "restored",
            "sourceIssueStatus": "todo",
            "resolutionNote": "Only the first part",
        });
        for _ in 0..2 {
            let told = w.settles(&w.ann, task, body.clone()).await.unwrap();
            let settled = &told["recoveryAction"];
            assert_eq!(settled["id"], asked["id"]);
            assert_eq!(settled["outcome"], "handed_back");
            assert_eq!(settled["resolutionNote"], "Only the first part");
            assert_eq!(told["issue"]["activeRecoveryAction"], Value::Null);
            assert_eq!(w.awaits(task).await, ["task_retry"]);
        }
        // It is known no more without its name.
        let mut body = body;
        body.as_object_mut().unwrap().remove("actionId");
        assert_eq!(status_of(w.settles(&w.ann, task, body).await), 404);
    }

    #[tokio::test]
    async fn anybody_can_finish_an_answer_that_was_cut_off() {
        let w = World::new().await;
        let task = w.asks_a_person().await;
        let go_on = json!({ "outcome": "restored", "sourceIssueStatus": "todo" });
        w.settles(&w.ann, task, go_on.clone()).await.unwrap();
        // The server ended between the two halves.
        let open = "UPDATE issue_recovery_actions SET status = 'active', outcome = NULL";
        w.run(open, &[]).await;
        w.settles(&w.ben, task, go_on).await.unwrap();
        assert_eq!(w.awaits(task).await, ["task_retry"]);
        assert_eq!(w.asked_about(task).await, None);
    }

    #[tokio::test]
    async fn a_task_that_was_set_aside_does_not_go_on() {
        for status in ["backlog", "in_review", "blocked"] {
            let w = World::new().await;
            let task = w.asks_a_person().await;
            let id = task.to_string();
            let aside = "UPDATE issues SET status = ? WHERE id = ?";
            w.run(aside, &[status, &id]).await;
            let go_on = json!({ "outcome": "restored", "sourceIssueStatus": "todo" });
            let told = w.settles(&w.ann, task, go_on).await;
            assert_eq!(status_of(told), 409, "{status}");
            assert!(w.awaits(task).await.is_empty(), "{status}");
        }
    }

    #[tokio::test]
    async fn a_newer_run_answers_what_was_asked() {
        let w = World::new().await;
        let task = w.asks_a_person().await;
        let store = &w.state.store;
        assert_eq!(store.settle_standing().await.unwrap(), 0);
        let run = w.failed_run(w.writer, Some(task)).await;
        let later = "UPDATE heartbeat_runs SET created_at = '2999-01-01T00:00:00.000Z' \
                     WHERE id = ?";
        w.run(later, &[&run]).await;
        assert_eq!(store.settle_standing().await.unwrap(), 1);
        assert_eq!(w.asked_about(task).await, None);
    }

    #[tokio::test]
    async fn a_person_says_that_a_task_is_done() {
        let w = World::new().await;
        let task = w.asks_a_person().await;
        let done = json!({ "outcome": "false_positive", "sourceIssueStatus": "done" });
        let told = w.settles(&w.ann, task, done).await.unwrap();
        assert_eq!(told["issue"]["status"], "done");
        assert_eq!(told["recoveryAction"]["outcome"], "false_positive");
        assert_eq!(w.asked_about(task).await, None);
        assert!(w.awaits(task).await.is_empty());
    }

    #[tokio::test]
    async fn what_does_not_fit_the_task_is_refused() {
        let w = World::new().await;
        let task = w.asks_a_person().await;
        let go_on = json!({ "outcome": "restored", "sourceIssueStatus": "todo" });
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(status_of(w.settles(&agent, task, go_on.clone()).await), 403);
        for (body, status) in [
            (
                json!({ "outcome": "restored", "sourceIssueStatus": "blocked" }),
                422,
            ),
            (
                json!({ "outcome": "cancelled", "sourceIssueStatus": "todo" }),
                422,
            ),
            // It waits for no other task.
            (
                json!({ "outcome": "blocked", "sourceIssueStatus": "blocked" }),
                422,
            ),
            (
                json!({
                    "outcome": "restored", "sourceIssueStatus": "todo",
                    "executionReconciliation": {},
                }),
                409,
            ),
            (
                json!({
                    "actionId": Uuid::now_v7(), "outcome": "restored",
                    "sourceIssueStatus": "todo",
                }),
                404,
            ),
        ] {
            let told = w.settles(&w.ann, task, body.clone()).await;
            assert_eq!(status_of(told), status, "{body}");
        }
        w.run("UPDATE agents SET status = 'paused'", &[]).await;
        assert_eq!(status_of(w.settles(&w.ann, task, go_on.clone()).await), 409);
        assert!(w.awaits(task).await.is_empty());
        assert!(w.asked_about(task).await.is_some());
        // Somebody else has it by now.
        w.run("UPDATE agents SET status = 'idle'", &[]).await;
        w.run("UPDATE issues SET assignee_agent_id = NULL", &[])
            .await;
        assert_eq!(status_of(w.settles(&w.ann, task, go_on).await), 409);
    }
}
