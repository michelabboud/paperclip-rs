//! Queued comments (W2-12): board queue reads and mutations for
//! messages waiting on a verified wake. The store owns the locked
//! queue transaction; these handlers own visibility, writer context,
//! body validation, and response shaping.

use axum::Json;
use axum::extract::{Path, State, rejection::JsonRejection};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use paperclip_db::queued_comments::{QueueInterrupt, QueuedCommentChange, QueuedCommentResult};
use paperclip_domain::Issue;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::{ApiError, ApiResult};
use crate::routes_external_objects::issue_for_external_objects;
use crate::routes_issues::{board_user_id, end_stopped};
use crate::services::agent_files::to_the_end;
use crate::services::task_wakes;
use crate::services::trust_preset::{
    Exposure, IssueTrustContext, reader_exposure, sanitize_quarantined_comment,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/queued-comments",
            get(get_queued_comments_handler),
        )
        .route(
            "/api/issues/{id}/queued-comments/order",
            put(reorder_queued_comments),
        )
        .route(
            "/api/issues/{id}/queued-comments/{commentId}",
            patch(edit_queued_comment).delete(discard_queued_comment),
        )
        .route(
            "/api/issues/{id}/queued-comments/interrupt",
            post(interrupt_for_queued_comments),
        )
        .route(
            "/api/issues/{id}/queued-comments/{commentId}/steer",
            post(steer_queued_comment),
        )
}

/// Load an issue reference with the W2-11 external-object visibility
/// gate (anonymous 401; missing/foreign/unreadable concealed 404).
/// Shared with the board comment wake admission in routes_core.
pub(crate) async fn load_queued_comment_issue(
    state: &AppState,
    actor: &Actor,
    reference: &str,
) -> Result<Issue, ApiError> {
    issue_for_external_objects(state, actor, reference).await
}

fn require_board_user_context(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board {
            user_id, source, ..
        } => {
            if *user_id == Uuid::nil() && *source != BoardSource::LocalImplicit {
                return Err(ApiError::forbidden("Board user context required"));
            }
            Ok(board_user_id(actor))
        }
        _ => Err(ApiError::forbidden("board access required")),
    }
}

/// Effective board writer identity for this company: `None` for
/// read-only viewers and board keys without write rights here.
async fn queue_writer_id(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
) -> Result<Option<String>, ApiError> {
    let Actor::Board {
        user_id,
        instance_admin,
        read_only,
        read_only_companies,
        ..
    } = actor
    else {
        return Ok(None);
    };
    if *read_only || read_only_companies.contains(&cid) {
        return Ok(None);
    }
    let identity = board_user_id(actor);
    if *user_id == Uuid::nil() || *instance_admin {
        return Ok(Some(identity));
    }
    let roles = state
        .store
        .list_user_company_roles(*user_id)
        .await
        .map_err(ApiError::from)?;
    for (company_id, role) in roles {
        if company_id == cid && role.as_deref() != Some("viewer") {
            return Ok(Some(identity));
        }
    }
    Ok(None)
}

async fn apply_trust_exposure(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    mut snapshot: Value,
) -> ApiResult<Value> {
    if matches!(actor, Actor::Board { .. }) {
        return Ok(snapshot);
    }
    let context = IssueTrustContext {
        issue_id: issue.id,
        company_id: issue.company_id,
        project_id: issue.project_id,
    };
    let exposure = reader_exposure(&state.store, actor, &context)
        .await
        .map_err(|deny| ApiError::forbidden(deny.detail))?;
    if exposure == Exposure::Redact
        && let Some(entries) = snapshot["entries"].as_array_mut()
    {
        for entry in entries {
            if let Some(comment) = entry.get("comment").cloned() {
                entry["comment"] = sanitize_quarantined_comment(&comment);
            }
        }
    }
    Ok(snapshot)
}

fn snapshot_response(snapshot: Value) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    (StatusCode::OK, headers, Json(snapshot)).into_response()
}

fn conflict_response(message: &str, code: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": message,
            "details": {"code": code},
        })),
    )
        .into_response()
}

fn map_change_result(result: QueuedCommentResult, snapshot: &Value) -> Result<Value, Response> {
    match result {
        QueuedCommentResult::Updated(_) => Ok(snapshot.clone()),
        QueuedCommentResult::IssueNotFound => Err((
            StatusCode::NOT_FOUND,
            Json(json!({"error": "Issue not found"})),
        )
            .into_response()),
        QueuedCommentResult::NotPending => Err(conflict_response(
            "The queued message is no longer pending",
            "queued_comment_not_pending",
        )),
        QueuedCommentResult::AlreadyDispatching => Err(conflict_response(
            "The queued message is already being dispatched",
            "queued_comment_already_dispatching",
        )),
        QueuedCommentResult::StaleQueue => Err(conflict_response(
            "The queued message targets a stale queue",
            "queued_comment_stale_queue",
        )),
        QueuedCommentResult::StaleRevision => Err(conflict_response(
            "The queued messages changed in another session",
            "queued_comment_revision_conflict",
        )),
        QueuedCommentResult::OrderMismatch => Err(conflict_response(
            "The queued message order does not match the current queue",
            "queued_comment_order_mismatch",
        )),
        QueuedCommentResult::EditForbidden => {
            Err(ApiError::forbidden("Only the queued message author can edit it").into_response())
        }
        QueuedCommentResult::DiscardForbidden => Err(ApiError::forbidden(
            "Only the queued message author can discard it",
        )
        .into_response()),
        QueuedCommentResult::DeliveryTooLarge => Err(ApiError::bad_request(
            "Queued messages are too large for one delivery",
        )
        .into_response()),
    }
}

fn parse_json_body(body: Result<Json<Value>, JsonRejection>) -> ApiResult<Value> {
    body.map(|Json(value)| value).map_err(|err| match err {
        JsonRejection::JsonSyntaxError(_) => ApiError::bad_request("Invalid JSON body"),
        _ => ApiError::bad_request("Validation error"),
    })
}

fn required_nonempty<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
) -> ApiResult<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| ApiError::bad_request("Validation error"))
}

fn parse_target(body: Result<Json<Value>, JsonRejection>) -> ApiResult<(String, String)> {
    let value = parse_json_body(body)?;
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    Ok((
        required_nonempty(object, "queueId")?.to_owned(),
        required_nonempty(object, "revision")?.to_owned(),
    ))
}

fn parse_edit_body(
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<(String, String, String)> {
    let value = parse_json_body(body)?;
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    let queue_id = required_nonempty(object, "queueId")?.to_owned();
    let revision = required_nonempty(object, "revision")?.to_owned();
    let text = object
        .get("body")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    if text.trim().is_empty() || text.encode_utf16().count() > 200_000 {
        return Err(ApiError::bad_request("Validation error"));
    }
    Ok((queue_id, revision, text.to_owned()))
}

fn parse_reorder_body(
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<(String, String, Vec<String>)> {
    let value = parse_json_body(body)?;
    let object = value
        .as_object()
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    let queue_id = required_nonempty(object, "queueId")?.to_owned();
    let revision = required_nonempty(object, "revision")?.to_owned();
    let raw_ids = object
        .get("orderedCommentIds")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::bad_request("Validation error"))?;
    if raw_ids.len() > 500 {
        return Err(ApiError::bad_request("Validation error"));
    }
    let mut ordered = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let text = raw
            .as_str()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| ApiError::bad_request("Validation error"))?;
        ordered.push(text.to_owned());
    }
    Ok((queue_id, revision, ordered))
}

/// `GET /api/issues/{id}/queued-comments`
async fn get_queued_comments_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    // Run-identity D10: queued listing converged onto the
    // `issue:read` rule conjunctively in this handler only —
    // the shared external-objects loader (wake admission,
    // queued mutations, external routes) keeps its gate.
    if !crate::routes_issues::issue_read_allowed(&state, &actor, &issue).await? {
        return Err(ApiError::not_found("Issue not found"));
    }
    let writer_id = queue_writer_id(&state, &actor, issue.company_id).await?;
    let snapshot = state
        .store
        .get_queued_comments(issue.company_id, issue.id, writer_id.as_deref())
        .await
        .map_err(ApiError::from)?;
    let snapshot = apply_trust_exposure(&state, &actor, &issue, snapshot).await?;
    Ok(snapshot_response(snapshot))
}

async fn run_board_change(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    writer_id: &str,
    queue_id: &str,
    revision: &str,
    change: QueuedCommentChange,
) -> Result<Response, ApiError> {
    let result = state
        .store
        .change_queued_comments(
            issue.company_id,
            issue.id,
            writer_id,
            queue_id,
            revision,
            change,
            |text, pairs, source_issue| {
                crate::issue_references::extract_reference_targets(text, pairs, source_issue)
            },
        )
        .await
        .map_err(ApiError::from)?;
    let snapshot = match &result {
        QueuedCommentResult::Updated(snapshot) => snapshot.clone(),
        _ => Value::Null,
    };
    match map_change_result(result, &snapshot) {
        Ok(snapshot) => {
            let snapshot = apply_trust_exposure(state, actor, issue, snapshot).await?;
            Ok(snapshot_response(snapshot))
        }
        Err(response) => Ok(response),
    }
}

fn parse_comment_uuid(raw: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Comment not found"))
}

/// The run that somebody saw at work. An answer to `null` is that none was.
fn parse_run(body: &Result<Json<Value>, JsonRejection>) -> ApiResult<Option<String>> {
    // What else is wrong with it is told with the rest.
    let Ok(Json(value)) = body else {
        return Ok(None);
    };
    match value.get("targetRunId") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(run)) if !run.is_empty() => Ok(Some(run.clone())),
        _ => Err(ApiError::bad_request("Validation error")),
    }
}

fn not_as_seen(refused: QueuedCommentResult) -> Response {
    match map_change_result(refused, &Value::Null) {
        Ok(snapshot) => snapshot_response(snapshot),
        Err(response) => response,
    }
}

/// `POST /api/issues/{id}/queued-comments/interrupt`: stop the run at work, so
/// that the messages that wait are heard at once.
async fn interrupt_for_queued_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    let writer_id = require_board_user_context(&actor)?;
    let target = parse_run(&body)?;
    let (queue_id, revision) = parse_target(body)?;
    if issue.conversation_agent_id.is_some()
        && issue.conversation_user_id.as_deref() != Some(writer_id.as_str())
    {
        return Err(ApiError::forbidden(
            "Only the conversation owner can interrupt a chat to send queued messages",
        ));
    }
    // As for stopping it with what is said now.
    if let Some(agent) = issue.assignee_agent_id
        && !task_wakes::may_speak_for(&state, &actor, &issue, agent).await
    {
        return Err(ApiError::forbidden(
            "Only who takes part in a private task can interrupt its run",
        ));
    }
    // Else a run could be stopped and its program go on.
    to_the_end(async move {
        let (of, queue) = (
            (issue.company_id, issue.id),
            (queue_id.as_str(), revision.as_str()),
        );
        let done = state
            .store
            .interrupt_for_queue(of, &writer_id, queue, target.as_deref());
        match done.await? {
            QueueInterrupt::Stopped { run, snapshot } => {
                let source = "queued_comment_interrupt";
                end_stopped(&state, &actor, &issue, run, source).await?;
                Ok(snapshot_response(snapshot))
            }
            QueueInterrupt::Refused(refused) => Ok(not_as_seen(refused)),
            QueueInterrupt::NotWaiting => Ok(conflict_response(
                "This queue does not support interruption",
                "queued_comment_not_waiting",
            )),
            QueueInterrupt::StaleTarget => Ok(conflict_response(
                "The queued message targets a stale run",
                "queued_comment_stale_target",
            )),
        }
    })
    .await
}

/// `POST /api/issues/{id}/queued-comments/{commentId}/steer`: have the run at
/// work hear a message in the turn it is in. No agent that works here can.
async fn steer_queued_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    require_board_user_context(&actor)?;
    let comment = parse_comment_uuid(&comment_id)?;
    let target = parse_run(&body)?;
    let (queue_id, revision) = parse_target(body)?;
    if target.is_none() {
        return Err(ApiError::bad_request("Validation error"));
    }
    if issue.conversation_agent_id.is_some() {
        return Err(ApiError::conflict(
            "Conversation messages are processed in order at turn boundaries",
        ));
    }
    let (of, queue) = (
        (issue.company_id, issue.id),
        (queue_id.as_str(), revision.as_str()),
    );
    let checked = state.store.check_queued_comments(of, queue, comment);
    Ok(match checked.await? {
        Some(refused) => not_as_seen(refused),
        None => conflict_response(
            "This runner does not support same-turn steering",
            "steering_unsupported",
        ),
    })
}

/// `PATCH /api/issues/{id}/queued-comments/{commentId}`
async fn edit_queued_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    let writer_id = require_board_user_context(&actor)?;
    let comment_uuid = parse_comment_uuid(&comment_id)?;
    let (queue_id, revision, text) = parse_edit_body(body)?;
    let response = run_board_change(
        &state,
        &actor,
        &issue,
        &writer_id,
        &queue_id,
        &revision,
        QueuedCommentChange::Edit {
            comment_id: comment_uuid,
            body: text,
        },
    )
    .await?;
    if response.status() == StatusCode::OK {
        crate::routes_external_objects::sync_external_source_safely(
            &state,
            issue.company_id,
            issue.id,
            paperclip_db::external_objects::ExternalSource::Comment(comment_uuid),
        )
        .await;
    }
    Ok(response)
}

/// `PUT /api/issues/{id}/queued-comments/order`
async fn reorder_queued_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    let writer_id = require_board_user_context(&actor)?;
    let (queue_id, revision, ordered) = parse_reorder_body(body)?;
    run_board_change(
        &state,
        &actor,
        &issue,
        &writer_id,
        &queue_id,
        &revision,
        QueuedCommentChange::Reorder {
            ordered_comment_ids: ordered,
        },
    )
    .await
}

/// `DELETE /api/issues/{id}/queued-comments/{commentId}`
async fn discard_queued_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, comment_id)): Path<(String, String)>,
    body: Result<Json<Value>, JsonRejection>,
) -> Result<Response, ApiError> {
    if let Actor::Agent { agent_id, .. } = &actor {
        // Agents never mutate through the board queue route; load
        // visibility first so denials do not confirm hidden issues.
        let issue = load_queued_comment_issue(&state, &actor, &id).await?;
        let comment_uuid = parse_comment_uuid(&comment_id)?;
        let comment = state
            .store
            .get_issue_comment(comment_uuid)
            .await
            .map_err(ApiError::from)?;
        let Some(comment) = comment else {
            return Err(ApiError::not_found("Comment not found"));
        };
        if comment["issueId"] != json!(issue.id.to_string()) {
            return Err(ApiError::not_found("Comment not found"));
        }
        if comment["authorAgentId"] == json!(agent_id.to_string()) {
            return Err(ApiError::forbidden(
                "Agents cannot discard queued comments through the board queue route",
            ));
        }
        return Err(ApiError::forbidden(
            "Only the queued message author can discard it",
        ));
    }
    actor.require_board()?;
    let issue = load_queued_comment_issue(&state, &actor, &id).await?;
    actor.require_company(issue.company_id)?;
    let writer_id = require_board_user_context(&actor)?;
    let comment_uuid = parse_comment_uuid(&comment_id)?;
    let (queue_id, revision) = parse_target(body)?;
    let response = run_board_change(
        &state,
        &actor,
        &issue,
        &writer_id,
        &queue_id,
        &revision,
        QueuedCommentChange::Discard {
            comment_id: comment_uuid,
        },
    )
    .await?;
    if response.status() == StatusCode::OK {
        crate::routes_external_objects::sync_external_source_safely(
            &state,
            issue.company_id,
            issue.id,
            paperclip_db::external_objects::ExternalSource::Comment(comment_uuid),
        )
        .await;
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_db::external_objects::ExternalSource;
    use paperclip_domain::{AdapterType, AgentRole, HeartbeatRunStatus, IssuePriority};
    use tower::ServiceExt;

    use crate::routes_summary_slots::tests::World;

    const BASE: &str = "2026-01-01T00:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-queued-comments-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn memory_state() -> AppState {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company("Acme", prefix)
            .await
            .expect("company")
            .id
    }

    async fn sql_exec(state: &AppState, sql: &'static str, binds: Vec<Option<String>>) {
        let mut query = sqlx::query(sql);
        for bind in &binds {
            query = query.bind(bind);
        }
        query.execute(state.store.pool()).await.expect("sql exec");
    }

    async fn sql_count(state: &AppState, sql: &'static str, bind: Option<String>) -> i64 {
        let mut query = sqlx::query_scalar::<_, i64>(sql);
        if let Some(value) = bind {
            query = query.bind(value);
        }
        query.fetch_one(state.store.pool()).await.expect("count")
    }

    async fn seed_membership(state: &AppState, cid: Uuid, user_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, \
                  membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'member', ?, ?)",
            vec![
                Some(Uuid::new_v4().to_string()),
                Some(cid.to_string()),
                Some(user_id.to_string()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
    }

    fn board_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn viewer_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
            restricted_key: false,
        }
    }

    fn local_board_actor() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(agent_id: Uuid, cid: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    async fn seeded_board_actor(state: &AppState, cid: Uuid, label: &str) -> (Uuid, Actor) {
        let user = state
            .store
            .create_user(label, &format!("{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        seed_membership(state, cid, user.id).await;
        (user.id, board_actor(user.id, cid))
    }

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &serde_json::json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str, assignee: Uuid) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(assignee),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sql_exec(
            state,
            "UPDATE issues SET visibility = 'open', status = 'todo' WHERE id = ?",
            vec![Some(issue.id.to_string())],
        )
        .await;
        issue.id
    }

    async fn seed_board_comment(
        state: &AppState,
        cid: Uuid,
        issue: Uuid,
        author: &str,
        body: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, author_type, body, \
                  created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'user', ?, ?, ?)",
            vec![
                Some(id.to_string()),
                Some(cid.to_string()),
                Some(issue.to_string()),
                Some(author.to_owned()),
                Some(body.to_owned()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        id
    }

    async fn seed_agent_comment(
        state: &AppState,
        cid: Uuid,
        issue: Uuid,
        author: Uuid,
        body: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_agent_id, author_type, body, \
                  created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'agent', ?, ?, ?)",
            vec![
                Some(id.to_string()),
                Some(cid.to_string()),
                Some(issue.to_string()),
                Some(author.to_string()),
                Some(body.to_owned()),
                Some(BASE.to_owned()),
                Some(BASE.to_owned()),
            ],
        )
        .await;
        id
    }

    async fn enqueue_board_comment(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        issue: Uuid,
        comment: Uuid,
        author: &str,
    ) -> Uuid {
        let payload = json!({
            "issueId": issue.to_string(),
            "commentId": comment.to_string(),
            "wakeReason": "issue_commented",
            "source": "issue.comment",
        });
        state
            .store
            .enqueue_wakeup(
                cid,
                agent,
                Some(issue),
                "manual",
                None,
                &payload,
                None,
                Some("board"),
                Some(author),
            )
            .await
            .expect("enqueue")
            .id
    }

    async fn decode(result: Result<Response, ApiError>) -> (StatusCode, Value, String) {
        let response = match result {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    async fn call_get(
        state: &AppState,
        actor: Actor,
        reference: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            get_queued_comments_handler(State(state.clone()), actor, Path(reference.to_owned()))
                .await,
        )
        .await
    }

    async fn call_edit(
        state: &AppState,
        actor: Actor,
        issue: &str,
        comment: &str,
        body: Value,
    ) -> (StatusCode, Value, String) {
        decode(
            edit_queued_comment(
                State(state.clone()),
                actor,
                Path((issue.to_owned(), comment.to_owned())),
                Ok(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_reorder(
        state: &AppState,
        actor: Actor,
        issue: &str,
        body: Value,
    ) -> (StatusCode, Value, String) {
        decode(
            reorder_queued_comments(
                State(state.clone()),
                actor,
                Path(issue.to_owned()),
                Ok(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_discard(
        state: &AppState,
        actor: Actor,
        issue: &str,
        comment: &str,
        body: Value,
    ) -> (StatusCode, Value, String) {
        decode(
            discard_queued_comment(
                State(state.clone()),
                actor,
                Path((issue.to_owned(), comment.to_owned())),
                Ok(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn http(
        app: &axum::Router,
        method: Method,
        uri: &str,
        raw_body: Option<&str>,
    ) -> (StatusCode, Value, String) {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        if raw_body.is_some() {
            builder = builder.header("content-type", "application/json");
        }
        let mut req = builder
            .body(match raw_body {
                Some(text) => Body::from(text.to_owned()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(7)));
        let response = app.clone().oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    #[tokio::test]
    async fn queued_board_wake_admission_and_claim() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Admission", agent).await;
        let first = seed_board_comment(&state, cid, issue, "local-board", "first message").await;
        let second = seed_board_comment(&state, cid, issue, "local-board", "second message").await;
        let app = crate::app(state.clone());

        let (status, run, text) = http(
            &app,
            Method::POST,
            &format!("/api/agents/{agent}/wakeup"),
            Some(
                &json!({
                    "issueId": issue.to_string(),
                    "commentId": first.to_string(),
                })
                .to_string(),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{text}");
        let run_id = Uuid::parse_str(run["id"].as_str().expect("run id")).expect("run uuid");

        // The second comment coalesces into the same wake and run.
        let coalesced =
            enqueue_board_comment(&state, cid, agent, issue, second, "local-board").await;
        assert_eq!(coalesced, run_id);

        let (status, snapshot, text) =
            call_get(&state, local_board_actor(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["state"], "queued");
        assert!(snapshot["queueId"].is_string(), "{snapshot}");
        assert!(snapshot["targetRunId"].is_null());
        let entries = snapshot["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 2, "{snapshot}");
        assert_eq!(entries[0]["comment"]["id"], first.to_string());
        assert_eq!(entries[0]["position"], 0);
        assert_eq!(entries[0]["canEdit"], true);
        assert_eq!(entries[1]["comment"]["id"], second.to_string());
        assert_eq!(entries[1]["position"], 1);

        let payload_text: String =
            sqlx::query_scalar("SELECT payload FROM agent_wakeup_requests WHERE run_id = ?")
                .bind(run_id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("wake payload");
        let payload: Value = serde_json::from_str(&payload_text).expect("payload json");
        assert_eq!(
            payload["_paperclipWakeContext"]["wakeCommentIds"],
            json!([first.to_string(), second.to_string()])
        );
        assert!(payload.get("wakeCommentIds").is_none(), "{payload}");

        let claimed_run = state
            .store
            .claim_next_run(agent)
            .await
            .expect("claim")
            .expect("claimed run");
        assert_eq!(claimed_run.id, run_id);
        let claimed = state
            .store
            .claimed_queued_comments(cid, issue, run_id)
            .await
            .expect("claimed comments");
        assert_eq!(claimed.len(), 2);
        assert_eq!(claimed[0].body, "first message");
        assert_eq!(claimed[1].body, "second message");

        let (status, snapshot, text) =
            call_get(&state, local_board_actor(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["queueId"], Value::Null);
        assert_eq!(snapshot["entries"], json!([]));
    }

    #[tokio::test]
    async fn queued_edit_reorder_and_discard() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (user, board) = seeded_board_actor(&state, cid, "Author").await;
        let (_other_user, other_board) = seeded_board_actor(&state, cid, "Other").await;
        let agent = seed_agent(&state, cid, "worker").await;
        sql_exec(
            &state,
            "UPDATE instance_settings \
             SET experimental_json = '{\"enableExternalObjects\":true}' \
             WHERE singleton_key = 'default'",
            vec![],
        )
        .await;
        let issue = seed_issue(&state, cid, "Mutations", agent).await;
        let author = user.to_string();
        let first = seed_board_comment(
            &state,
            cid,
            issue,
            &author,
            "one https://github.com/owner/repo/pull/1",
        )
        .await;
        let second = seed_board_comment(&state, cid, issue, &author, "two").await;
        let agent_comment = seed_agent_comment(&state, cid, issue, agent, "three").await;
        enqueue_board_comment(&state, cid, agent, issue, first, &author).await;
        enqueue_board_comment(&state, cid, agent, issue, second, &author).await;
        crate::routes_external_objects::sync_external_source_safely(
            &state,
            cid,
            issue,
            ExternalSource::Comment(first),
        )
        .await;
        let queue_id: String =
            sqlx::query_scalar("SELECT queue_id FROM queued_comments WHERE comment_id = ?")
                .bind(first.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("queue id");
        sql_exec(
            &state,
            "INSERT INTO queued_comments \
                 (company_id, issue_id, queue_id, comment_id, position, created_at) \
             VALUES (?, ?, ?, ?, 2, ?)",
            vec![
                Some(cid.to_string()),
                Some(issue.to_string()),
                Some(queue_id.clone()),
                Some(agent_comment.to_string()),
                Some(BASE.to_owned()),
            ],
        )
        .await;

        let (status, snapshot, text) = call_get(&state, board.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let revision = snapshot["revision"].as_str().expect("revision").to_owned();
        assert_eq!(snapshot["entries"].as_array().expect("entries").len(), 3);

        let (status, edited, text) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({
                "queueId": queue_id,
                "revision": revision,
                "body": "one edited body",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let new_revision = edited["revision"]
            .as_str()
            .expect("new revision")
            .to_owned();
        assert_ne!(new_revision, revision);
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM external_object_mentions WHERE source_record_id = ?",
                Some(first.to_string()),
            )
            .await,
            0
        );

        // Replay with the spent revision conflicts.
        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({
                "queueId": queue_id,
                "revision": revision,
                "body": "replay",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["details"]["code"], "queued_comment_revision_conflict");

        // A non-author board member cannot edit.
        let (status, body, _) = call_edit(
            &state,
            other_board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({
                "queueId": queue_id,
                "revision": new_revision,
                "body": "hijack",
            }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "Only the queued message author can edit it");

        // Malformed comment id, missing revision, blank body, foreign issue.
        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            "nope",
            json!({"queueId": queue_id, "revision": new_revision, "body": "x"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Comment not found");
        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "body": "x"}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Validation error");
        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": new_revision, "body": "  "}),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Validation error");
        let cid_b = seed_company(&state, "BB").await;
        let foreign_issue = {
            let created = state
                .store
                .create_issue(
                    cid_b,
                    NewIssue {
                        project_id: None,
                        goal_id: None,
                        parent_id: None,
                        title: "foreign".to_owned(),
                        description: None,
                        priority: IssuePriority::Medium,
                        assignee_agent_id: None,
                        assignee_user_id: None,
                        blocked_by_issue_ids: vec![],
                    },
                )
                .await
                .expect("foreign issue");
            created.id
        };
        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &foreign_issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": new_revision, "body": "x"}),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Issue not found");

        // Reorder, then reject a non-permutation.
        let (status, reordered, text) = call_reorder(
            &state,
            board.clone(),
            &issue.to_string(),
            json!({
                "queueId": queue_id,
                "revision": new_revision,
                "orderedCommentIds": [
                    second.to_string(),
                    first.to_string(),
                    agent_comment.to_string(),
                ],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let order_revision = reordered["revision"].as_str().expect("revision").to_owned();
        let ids: Vec<String> = reordered["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["comment"]["id"].as_str().expect("id").to_owned())
            .collect();
        assert_eq!(
            ids,
            vec![
                second.to_string(),
                first.to_string(),
                agent_comment.to_string()
            ]
        );
        let (status, body, _) = call_reorder(
            &state,
            board.clone(),
            &issue.to_string(),
            json!({
                "queueId": queue_id,
                "revision": order_revision,
                "orderedCommentIds": [first.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["details"]["code"], "queued_comment_order_mismatch");

        // Discard the agent-authored entry as board, then the rest.
        let (status, after, text) = call_discard(
            &state,
            board.clone(),
            &issue.to_string(),
            &agent_comment.to_string(),
            json!({"queueId": queue_id, "revision": order_revision}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let revision2 = after["revision"].as_str().expect("revision").to_owned();
        let (status, after, text) = call_discard(
            &state,
            board.clone(),
            &issue.to_string(),
            &second.to_string(),
            json!({"queueId": queue_id, "revision": revision2}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let revision3 = after["revision"].as_str().expect("revision").to_owned();
        let (status, emptied, text) = call_discard(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision3}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(emptied["queueId"], Value::Null);
        assert_eq!(emptied["entries"], json!([]));

        let wake_status: String =
            sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE id = ?")
                .bind(&queue_id)
                .fetch_one(state.store.pool())
                .await
                .expect("wake status");
        assert_eq!(wake_status, "cancelled");
        let run_row: (String, Option<String>) = sqlx::query_as(
            "SELECT r.status AS status, r.error_code AS error_code FROM heartbeat_runs r \
             JOIN agent_wakeup_requests w ON w.run_id = r.id WHERE w.id = ?",
        )
        .bind(&queue_id)
        .fetch_one(state.store.pool())
        .await
        .expect("run row");
        assert_eq!(run_row.0, "cancelled");
        assert_eq!(run_row.1.as_deref(), Some("queued_comment_discarded"));
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.queued_comment_edited'",
                None,
            )
            .await,
            1
        );
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.queued_comments_reordered'",
                None,
            )
            .await,
            1
        );
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM activity_log WHERE action = 'issue.queued_comment_discarded'",
                None,
            )
            .await,
            3
        );

        // Replay of the final discard is not-pending.
        let (status, body, _) = call_discard(
            &state,
            board,
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision3}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["details"]["code"], "queued_comment_not_pending");
    }

    #[tokio::test]
    async fn queued_concurrent_claim_wins() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (user, board) = seeded_board_actor(&state, cid, "Author").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Race", agent).await;
        let author = user.to_string();
        let first = seed_board_comment(&state, cid, issue, &author, "first").await;
        let second = seed_board_comment(&state, cid, issue, &author, "second").await;
        let run_id = enqueue_board_comment(&state, cid, agent, issue, first, &author).await;
        enqueue_board_comment(&state, cid, agent, issue, second, &author).await;

        let (status, snapshot, text) = call_get(&state, board.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let queue_id = snapshot["queueId"].as_str().expect("queue id").to_owned();
        let revision = snapshot["revision"].as_str().expect("revision").to_owned();

        let claimed = state
            .store
            .claim_next_run(agent)
            .await
            .expect("claim")
            .expect("run");
        assert_eq!(claimed.id, run_id);

        let (status, body, _) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision, "body": "late edit"}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body["details"]["code"],
            "queued_comment_already_dispatching"
        );
        let (status, body, _) = call_reorder(
            &state,
            board.clone(),
            &issue.to_string(),
            json!({
                "queueId": queue_id,
                "revision": revision,
                "orderedCommentIds": [second.to_string(), first.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body["details"]["code"],
            "queued_comment_already_dispatching"
        );
        let (status, body, _) = call_discard(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(
            body["details"]["code"],
            "queued_comment_already_dispatching"
        );

        let body_now: String = sqlx::query_scalar("SELECT body FROM issue_comments WHERE id = ?")
            .bind(first.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("body");
        assert_eq!(body_now, "first");
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM queued_comments WHERE queue_id = ?",
                Some(queue_id),
            )
            .await,
            2
        );
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM activity_log WHERE action LIKE 'issue.queued_comment%'",
                None,
            )
            .await,
            0
        );
    }

    #[tokio::test]
    async fn queued_legacy_receipt_and_agent_mutation() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (user, board) = seeded_board_actor(&state, cid, "Author").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Legacy", agent).await;
        let author = user.to_string();
        let first = seed_board_comment(&state, cid, issue, &author, "legacy one").await;
        enqueue_board_comment(&state, cid, agent, issue, first, &author).await;
        // Simulate a pre-index wake: no queued_comments rows.
        sql_exec(&state, "DELETE FROM queued_comments", vec![]).await;

        let (status, snapshot, text) = call_get(&state, board.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let queue_id = snapshot["queueId"].as_str().expect("queue id").to_owned();
        let revision = snapshot["revision"].as_str().expect("revision").to_owned();
        let entries = snapshot["entries"].as_array().expect("entries");
        assert_eq!(entries.len(), 1, "{snapshot}");
        assert_eq!(entries[0]["comment"]["id"], first.to_string());

        let (status, _edited, text) = call_edit(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision, "body": "legacy edited"}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM queued_comments WHERE comment_id = ?",
                Some(first.to_string()),
            )
            .await,
            1
        );

        // An agent-authored entry joins the same queue.
        let agent_comment = seed_agent_comment(&state, cid, issue, agent, "agent note").await;
        sql_exec(
            &state,
            "INSERT INTO queued_comments                  (company_id, issue_id, queue_id, comment_id, position, created_at)              VALUES (?, ?, ?, ?, 1, ?)",
            vec![
                Some(cid.to_string()),
                Some(issue.to_string()),
                Some(queue_id.clone()),
                Some(agent_comment.to_string()),
                Some(BASE.to_owned()),
            ],
        )
        .await;

        let (status, body, _) = call_discard(
            &state,
            agent_actor(agent, cid),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "Only the queued message author can discard it"
        );

        let (status, body, _) = call_discard(
            &state,
            agent_actor(agent, cid),
            &issue.to_string(),
            &agent_comment.to_string(),
            json!({"queueId": queue_id, "revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "Agents cannot discard queued comments through the board queue route"
        );

        let (status, snapshot, text) = call_get(&state, board, &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["entries"].as_array().expect("entries").len(), 2);
    }

    #[tokio::test]
    async fn queued_soft_delete_guard() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (user, board) = seeded_board_actor(&state, cid, "Author").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Guard", agent).await;
        let author = user.to_string();
        let first = seed_board_comment(&state, cid, issue, &author, "guarded").await;
        enqueue_board_comment(&state, cid, agent, issue, first, &author).await;

        let err = state
            .store
            .soft_delete_comment(first, None, Some(&author))
            .await
            .expect_err("queued delete refused");
        assert!(
            err.to_string().contains("discarded from its queue"),
            "{err}"
        );
        let deleted: Option<String> =
            sqlx::query_scalar("SELECT deleted_at FROM issue_comments WHERE id = ?")
                .bind(first.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("deleted_at");
        assert!(deleted.is_none());

        let (status, snapshot, text) = call_get(&state, board.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let queue_id = snapshot["queueId"].as_str().expect("queue id").to_owned();
        let revision = snapshot["revision"].as_str().expect("revision").to_owned();
        let (status, _body, text) = call_discard(
            &state,
            board.clone(),
            &issue.to_string(),
            &first.to_string(),
            json!({"queueId": queue_id, "revision": revision}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        state
            .store
            .soft_delete_comment(first, None, Some(&author))
            .await
            .expect("delete after discard is a no-op");

        // Legacy receipts are guarded too.
        let second = seed_board_comment(&state, cid, issue, &author, "legacy").await;
        enqueue_board_comment(&state, cid, agent, issue, second, &author).await;
        sql_exec(
            &state,
            "DELETE FROM queued_comments WHERE comment_id = ?",
            vec![Some(second.to_string())],
        )
        .await;
        let err = state
            .store
            .soft_delete_comment(second, None, Some(&author))
            .await
            .expect_err("legacy queued delete refused");
        assert!(
            err.to_string().contains("discarded from its queue"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn queued_permissions_and_claim_placement() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let cid_b = seed_company(&state, "BB").await;
        let (user_u, board_u) = seeded_board_actor(&state, cid, "UserU").await;
        let (user_v, board_v) = seeded_board_actor(&state, cid, "UserV").await;
        let (_foreign_user, foreign_board) = seeded_board_actor(&state, cid_b, "Foreign").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Placement", agent).await;

        let first = seed_board_comment(&state, cid, issue, &user_u.to_string(), "u one").await;
        let second = seed_board_comment(&state, cid, issue, &user_u.to_string(), "u two").await;
        let third = seed_board_comment(&state, cid, issue, &user_v.to_string(), "v one").await;
        let run_u =
            enqueue_board_comment(&state, cid, agent, issue, first, &user_u.to_string()).await;
        let coalesced =
            enqueue_board_comment(&state, cid, agent, issue, second, &user_u.to_string()).await;
        assert_eq!(coalesced, run_u);
        let run_v =
            enqueue_board_comment(&state, cid, agent, issue, third, &user_v.to_string()).await;
        assert_ne!(run_v, run_u);

        let (status, snapshot, text) = call_get(&state, board_u.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(
            snapshot["entries"].as_array().expect("entries").len(),
            2,
            "{snapshot}"
        );
        assert_eq!(snapshot["entries"][0]["canEdit"], true);

        let (status, snapshot, text) =
            call_get(&state, viewer_actor(user_u, cid), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["entries"][0]["canEdit"], false);
        assert_eq!(snapshot["entries"][0]["canDiscard"], false);

        let (status, snapshot, text) =
            call_get(&state, local_board_actor(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["entries"][0]["canEdit"], false);

        let (status, _body, _) = call_get(&state, foreign_board, &issue.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, body, _) = call_get(&state, Actor::None, &issue.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");

        // Empty snapshot revision is the shared empty-hash constant.
        let empty_issue = seed_issue(&state, cid, "Empty queue", agent).await;
        let (status, snapshot, text) =
            call_get(&state, board_u.clone(), &empty_issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(snapshot["queueId"], Value::Null);
        assert_eq!(snapshot["revision"], "5e99497165f934b249e2d2ffb7532e93");

        // Anonymous agent-wakeup is rejected before enqueue.
        let app = crate::app(state.clone());
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(format!("/api/agents/{agent}/wakeup"))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"issueId": issue.to_string(), "commentId": first.to_string()}).to_string(),
            ))
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
            IpAddr::from([203, 0, 113, 9]),
            49152,
        )));
        let response = app.clone().oneshot(req).await.expect("oneshot");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Claim placement: the oldest queue claims first; a second
        // queue run is fenced while its issue execution is held by
        // the running first run, then claims and materializes.
        sql_exec(
            &state,
            "DELETE FROM queued_comments WHERE comment_id = ?",
            vec![Some(third.to_string())],
        )
        .await;
        let claimed_u = state
            .store
            .claim_next_run(agent)
            .await
            .expect("claim u")
            .expect("run u");
        assert_eq!(claimed_u.id, run_u);
        sql_exec(
            &state,
            "UPDATE issues SET execution_run_id = ? WHERE id = ?",
            vec![Some(run_u.to_string()), Some(issue.to_string())],
        )
        .await;
        let fenced = state
            .store
            .claim_next_run(agent)
            .await
            .expect("claim fenced");
        assert!(fenced.is_none());
        sql_exec(
            &state,
            "UPDATE issues SET execution_run_id = NULL WHERE id = ?",
            vec![Some(issue.to_string())],
        )
        .await;
        let claimed_v = state
            .store
            .claim_next_run(agent)
            .await
            .expect("claim v")
            .expect("run v");
        assert_eq!(claimed_v.id, run_v);
        assert_eq!(
            sql_count(
                &state,
                "SELECT COUNT(*) FROM queued_comments WHERE comment_id = ?",
                Some(third.to_string()),
            )
            .await,
            1
        );
        let _ = board_v;
    }

    #[tokio::test]
    async fn queued_get_converged_on_issue_read_conversation_clause() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AA").await;
        let (user_u, board_u) = seeded_board_actor(&state, cid, "UserU").await;
        let (_user_v, board_v) = seeded_board_actor(&state, cid, "UserV").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue(&state, cid, "Conv queue", agent).await;
        sql_exec(
            &state,
            "UPDATE issues SET conversation_agent_id = ?, \
             conversation_user_id = ? WHERE id = ?",
            vec![
                Some(agent.to_string()),
                Some(user_u.to_string()),
                Some(issue.to_string()),
            ],
        )
        .await;

        // Owner board reads the queued listing; a same-company
        // non-owner member is concealed (run-identity D10).
        let (status, _snapshot, text) = call_get(&state, board_u.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let (status, _body, _text) = call_get(&state, board_v, &issue.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    /// A run of the first agent for Ann, and a message of hers that waits.
    async fn at_work_with_a_message() -> (World, Uuid, Uuid) {
        let w = World::new().await;
        let given = json!({ "title": "Fix it", "assigneeAgentId": w.writer });
        let task = w.files_task(&w.ann, given).await;
        let agent = w.works_for_ann(task).await;
        let said = w.speaks(&w.ann, task, json!({ "body": "Use blue." })).await;
        said.unwrap();
        (w, task, agent.run_id().unwrap())
    }

    async fn asks_for(w: &World, by: &Actor, task: Uuid, body: Value) -> (StatusCode, Value) {
        let (state, body) = (State(w.state.clone()), Ok(Json(body)));
        let done = interrupt_for_queued_comments(state, by.clone(), Path(task.to_string()), body);
        let (status, value, _) = decode(done.await).await;
        (status, value)
    }

    #[tokio::test]
    async fn waiting_messages_are_heard_at_once_when_the_run_is_interrupted() {
        let (w, task, run) = at_work_with_a_message().await;
        let seen = call_get(&w.state, w.ann.clone(), &task.to_string()).await.1;
        assert_eq!(seen["state"], "deferred", "{seen}");
        assert_eq!(seen["targetRunId"], json!(run));
        let good = json!({
            "queueId": seen["queueId"], "revision": seen["revision"], "targetRunId": run,
        });
        for (name, value, status) in [
            ("targetRunId", json!(Uuid::now_v7()), 409),
            ("targetRunId", Value::Null, 409),
            ("targetRunId", json!(1), 400),
            ("revision", json!("old"), 409),
            ("queueId", json!(Uuid::now_v7()), 409),
        ] {
            let mut bad = good.clone();
            bad[name] = value;
            let got = asks_for(&w, &w.ann, task, bad.clone()).await;
            assert_eq!(got.0, status, "{bad}: {}", got.1);
        }
        let store = &w.state.store;
        let status = store.get_run(run).await.unwrap().status;
        assert_eq!(status, HeartbeatRunStatus::Running);

        let got = asks_for(&w, &w.ann, task, good.clone()).await;
        assert_eq!(got.0, 200, "{}", got.1);
        assert_eq!(got.1["entries"][0]["comment"]["body"], "Use blue.");
        let status = store.get_run(run).await.unwrap().status;
        assert_eq!(status, HeartbeatRunStatus::Cancelled);
        let why = store.get_run(run).await.unwrap().error;
        assert_eq!(why.as_deref(), Some("Interrupted to send queued messages"));
        // Now they are next anyway.
        let mut again = good;
        again["revision"] = got.1["revision"].clone();
        again["targetRunId"] = Value::Null;
        assert_eq!(asks_for(&w, &w.ann, task, again).await.0, 409);
        let next = store.claim_next_run(w.writer).await.unwrap().unwrap().id;
        let told = store.claimed_queued_comments(w.company, task, next).await;
        assert_eq!(told.unwrap()[0].body, "Use blue.");
    }

    #[tokio::test]
    async fn not_everybody_interrupts_a_run() {
        let (w, task, run) = at_work_with_a_message().await;
        let seen = call_get(&w.state, w.ann.clone(), &task.to_string()).await.1;
        let good = json!({
            "queueId": seen["queueId"], "revision": seen["revision"], "targetRunId": run,
        });
        let mut stranger = w.ben.clone();
        if let Actor::Board { memberships, .. } = &mut stranger {
            *memberships = vec![Uuid::now_v7()];
        }
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ann),
            run_id: Some(run),
            relayed_human_user_id: None,
        };
        for (by, status) in [(&w.viewer(), 403), (&agent, 403), (&stranger, 404)] {
            let got = asks_for(&w, by, task, good.clone()).await;
            assert_eq!(got.0, status, "{by:?}: {}", got.1);
        }
        // Its agent gives the task away and still works.
        let kind = "claude_local".parse().unwrap();
        let role = paperclip_domain::AgentRole::General;
        let store = &w.state.store;
        let plain = json!({});
        let other = store.create_agent(w.company, "Other", role, &kind, &plain, None, false);
        let other = other.await.unwrap().id.to_string();
        w.run(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&other, &task.to_string()],
        )
        .await;
        let got = asks_for(&w, &w.ann, task, good.clone()).await;
        assert_eq!(got.0, 409, "{}", got.1);
        // A chat is for one person.
        w.run(
            "UPDATE issues SET conversation_agent_id = assignee_agent_id, \
               conversation_user_id = ? WHERE id = ?",
            &[&board_user_id(&w.ann), &task.to_string()],
        )
        .await;
        let got = asks_for(&w, &w.ben, task, good).await;
        assert_eq!(got.0, 404, "{}", got.1);
        let status = store.get_run(run).await.unwrap().status;
        assert_eq!(status, HeartbeatRunStatus::Running);
    }

    #[tokio::test]
    async fn no_agent_here_hears_a_message_within_its_turn() {
        let (w, task, run) = at_work_with_a_message().await;
        let seen = call_get(&w.state, w.ann.clone(), &task.to_string()).await.1;
        let body = json!({
            "queueId": seen["queueId"], "revision": seen["revision"], "targetRunId": run,
        });
        let comment = seen["entries"][0]["comment"]["id"].as_str().unwrap();
        let at = Path((task.to_string(), comment.to_owned()));
        let state = State(w.state.clone());
        let got = steer_queued_comment(state, w.ann.clone(), at, Ok(Json(body)));
        let (status, told, _) = decode(got.await).await;
        assert_eq!(status, 409, "{told}");
        assert_eq!(told["details"]["code"], "steering_unsupported");
        let status = w.state.store.get_run(run).await.unwrap().status;
        assert_eq!(status, HeartbeatRunStatus::Running);
    }
}
