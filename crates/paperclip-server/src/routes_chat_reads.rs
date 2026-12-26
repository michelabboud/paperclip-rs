//! Chat reads (W2-04): my company chats with unread counts,
//! the chat-handoff page (always empty without the handoff
//! ledger), conversation decision receipts and pending
//! questions over readable direct tasks. Read-only: nothing
//! here posts, marks read, or wakes an agent.

use std::collections::BTreeSet;

use axum::Json;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderValue, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::StoreError;
use paperclip_domain::Issue;
use paperclip_domain::redaction::redact_value;
use serde::Deserialize;
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_issues::p13_presence_user;
use crate::routes_mcp4::{
    read_issue_interactions, read_issue_interactions_as_stored, validate_ask_user_questions,
};
use crate::routes_tree_control::tree_board_actor;
use crate::services::trust_preset::is_low_trust_quarantined;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/chats", get(company_chats))
        .route("/api/issues/{id}/chat-handoffs", get(chat_handoffs))
        .route("/api/issues/{id}/decision-receipts", get(decision_receipts))
        .route("/api/issues/{id}/pending-questions", get(pending_questions))
}

fn internal_error() -> ApiError {
    ApiError::internal("internal server error")
}

fn parse_rfc3339(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
}

fn format_rfc3339_millis(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .unwrap_or_default()
}

fn rfc3339_json(text: &str) -> Value {
    match parse_rfc3339(text) {
        Some(instant) => serde_json::json!(format_rfc3339_millis(instant)),
        None => Value::String(text.to_owned()),
    }
}

fn millis_key(text: &str) -> Option<i128> {
    parse_rfc3339(text).map(|dt| dt.unix_timestamp_nanos() / 1_000_000)
}

pub(crate) fn json_no_store(value: Value) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn encode_segment(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn issue_href(company_prefix: &str, issue: &Issue) -> String {
    let reference = issue
        .identifier
        .clone()
        .unwrap_or_else(|| issue.id.to_string());
    format!(
        "/{}/issues/{}",
        encode_segment(company_prefix),
        encode_segment(&reference)
    )
}

/// Query shapes for the paged reads. Unknown or repeated keys
/// fail extraction (serde `deny_unknown_fields`); the route
/// maps any failure to its pinned filter error.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatFilters {
    cursor: Option<String>,
    limit: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PendingQuestionFilters {}

struct PageQuery {
    cursor: Option<String>,
    limit: usize,
}

fn parse_limit(raw: Option<&str>, filter_error: &str) -> Result<usize, ApiError> {
    match raw {
        None => Ok(40),
        Some(text) => {
            let trimmed = text.trim();
            let invalid = || ApiError::bad_request(filter_error.to_owned());
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            let value: usize = trimmed.parse().map_err(|_| invalid())?;
            if (1..=100).contains(&value) {
                Ok(value)
            } else {
                Err(invalid())
            }
        }
    }
}

fn chat_page_query(uri: &Uri, filter_error: &str) -> Result<PageQuery, ApiError> {
    let filters = Query::<ChatFilters>::try_from_uri(uri)
        .map_err(|_| ApiError::bad_request(filter_error.to_owned()))?
        .0;
    let cursor = filters.cursor.filter(|c| !c.is_empty());
    if let Some(text) = &cursor
        && text.chars().count() > 1000
    {
        return Err(ApiError::bad_request(filter_error.to_owned()));
    }
    let limit = parse_limit(filters.limit.as_deref(), filter_error)?;
    Ok(PageQuery { cursor, limit })
}

fn encode_receipt_cursor(at_millis_text: &str, id: &str) -> String {
    let payload = serde_json::json!({
        "at": at_millis_text,
        "id": id,
        "sort": "newest",
    });
    URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes())
}

fn decode_receipt_cursor(cursor: &str) -> Result<(i128, String), ApiError> {
    let invalid = || ApiError::bad_request("Invalid decision history cursor");
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let at = value
        .get("at")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if value.get("sort").and_then(Value::as_str) != Some("newest") {
        return Err(invalid());
    }
    let Some((kind, uuid_text)) = id.split_once(':') else {
        return Err(invalid());
    };
    if !matches!(kind, "decision" | "issue_thread_interaction" | "approval") {
        return Err(invalid());
    }
    Uuid::parse_str(uuid_text).map_err(|_| invalid())?;
    let millis = millis_key(at).ok_or_else(invalid)?;
    Ok((millis, id.to_owned()))
}

fn decode_handoff_cursor(cursor: &str) -> Result<(), ApiError> {
    let invalid = || ApiError::bad_request("Invalid chat handoff cursor");
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let text = String::from_utf8(bytes).map_err(|_| invalid())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| invalid())?;
    let at = value
        .get("at")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if millis_key(at).is_none() {
        return Err(invalid());
    }
    Uuid::parse_str(id).map_err(|_| invalid())?;
    Ok(())
}

/// Company-chats gate: anonymous 401, malformed/missing/
/// inaccessible companies concealed as 404 `resource not
/// found`, same-company agents 403, then the board identity
/// (`local-board` for the implicit local board).
pub(crate) async fn resolve_company_chats(
    state: &AppState,
    actor: &Actor,
    cid_text: &str,
) -> Result<(Uuid, String), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let concealed = || ApiError::not_found("resource not found");
    let cid = Uuid::parse_str(cid_text).map_err(|_| concealed())?;
    state.store.get_company(cid).await.map_err(|e| match e {
        StoreError::NotFound(_) => concealed(),
        _ => internal_error(),
    })?;
    if !actor.can_access_company(cid) {
        return Err(concealed());
    }
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden("Board user access required"));
    }
    let identity = p13_presence_user(actor)?;
    Ok((cid, identity))
}

/// Conversation gate shared by the three issue reads:
/// anonymous 401; missing issue, inaccessible company,
/// unreadable row, non-conversation row, or another owner's
/// conversation all conceal as 404 `Conversation not found`;
/// same-company agents get the board-access 403 before the
/// owner check, so even administrators must own the chat.
async fn resolve_conversation(
    state: &AppState,
    actor: &Actor,
    reference: &str,
) -> Result<(Issue, String), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    // Before the lookup, so an agent learns nothing about the ID.
    actor.require_board()?;
    let concealed = || ApiError::not_found("Conversation not found");
    let trimmed = reference.trim();
    let wanted = if Uuid::parse_str(trimmed).is_ok() {
        trimmed.to_owned()
    } else {
        trimmed.to_uppercase()
    };
    let issue = state
        .store
        .get_issue_by_ref(&wanted)
        .await
        .map_err(|e| match e {
            StoreError::NotFound(_) => concealed(),
            _ => internal_error(),
        })?;
    if !actor.can_access_company(issue.company_id) {
        return Err(concealed());
    }
    let identity = p13_presence_user(actor)?;
    let tree_actor = tree_board_actor(actor).ok_or_else(internal_error)?;
    let readable = state
        .store
        .readable_tree_issues(issue.company_id, &tree_actor, &BTreeSet::from([issue.id]))
        .await
        .map_err(|_| internal_error())?;
    if !readable.contains(&issue.id)
        || issue.conversation_agent_id.is_none()
        || issue.conversation_user_id.as_deref() != Some(identity.as_str())
    {
        return Err(concealed());
    }
    Ok((issue, identity))
}

/// Readable, non-quarantined direct tasks for a conversation:
/// created by the owner, assigned to the conversation agent,
/// passing the board tree-readability test. Low-trust
/// quarantined tasks are skipped entirely.
async fn direct_tasks(
    state: &AppState,
    actor: &Actor,
    conversation: &Issue,
    identity: &str,
) -> Result<Vec<Issue>, ApiError> {
    let agent_id = conversation
        .conversation_agent_id
        .ok_or_else(internal_error)?;
    let rows = state
        .store
        .list_chat_direct_tasks(conversation.company_id, identity, agent_id)
        .await
        .map_err(|_| internal_error())?;
    let candidates: BTreeSet<Uuid> = rows.iter().map(|row| row.id).collect();
    let tree_actor = tree_board_actor(actor).ok_or_else(internal_error)?;
    let readable = state
        .store
        .readable_tree_issues(conversation.company_id, &tree_actor, &candidates)
        .await
        .map_err(|_| internal_error())?;
    Ok(rows
        .into_iter()
        .filter(|row| {
            readable.contains(&row.id)
                && row.id != conversation.id
                && !is_low_trust_quarantined(row.source_trust.as_ref())
        })
        .collect())
}

async fn readable_set(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    mut readable: BTreeSet<Uuid>,
    candidates: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    if candidates.is_empty() {
        return Ok(readable);
    }
    let tree_actor = tree_board_actor(actor).ok_or_else(internal_error)?;
    let extra = state
        .store
        .readable_tree_issues(company_id, &tree_actor, &candidates)
        .await
        .map_err(|_| internal_error())?;
    readable.extend(extra);
    Ok(readable)
}

async fn same_company_agent_name(
    state: &AppState,
    company_id: Uuid,
    agent_id: Option<Uuid>,
) -> Result<Option<String>, ApiError> {
    let Some(agent_id) = agent_id else {
        return Ok(None);
    };
    match state.store.get_agent(agent_id).await {
        Ok(row) if row.company_id == company_id => Ok(Some(row.name)),
        Ok(_) => Ok(None),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(_) => Err(internal_error()),
    }
}

async fn same_company_project_name(
    state: &AppState,
    company_id: Uuid,
    project_id: Option<Uuid>,
) -> Result<Option<String>, ApiError> {
    let Some(project_id) = project_id else {
        return Ok(None);
    };
    match state.store.get_project(project_id).await {
        Ok(row) if row.company_id == company_id => Ok(Some(row.name)),
        Ok(_) => Ok(None),
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(_) => Err(internal_error()),
    }
}

/// The task's project as a receipt shows it: nothing when the caller
/// may not read the project, which the task itself does not grant.
async fn receipt_project(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(Option<Uuid>, Option<String>), ApiError> {
    let (Some(project_id), Some(scope)) = (
        task.project_id,
        crate::services::authorization::read_scope(actor),
    ) else {
        return Ok((None, None));
    };
    let readable = state
        .store
        .project_readable(task.company_id, &scope, project_id)
        .await
        .map_err(|_| internal_error())?;
    if !readable {
        return Ok((None, None));
    }
    let name = same_company_project_name(state, task.company_id, Some(project_id)).await?;
    Ok((Some(project_id), name))
}

async fn company_prefix(state: &AppState, company_id: Uuid) -> Result<String, ApiError> {
    state
        .store
        .get_company(company_id)
        .await
        .map(|row| row.issue_prefix)
        .map_err(|_| internal_error())
}

fn value_uuid(value: &Value) -> Option<Uuid> {
    value.as_str().and_then(|text| Uuid::parse_str(text).ok())
}

fn json_value<T: serde::Serialize>(value: T) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn nonblank(value: Option<&str>) -> Option<String> {
    value
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

fn reason_text(value: Option<&str>) -> Value {
    match nonblank(value) {
        Some(text) => Value::String(text),
        None => Value::Null,
    }
}

/// A chat as its person sees it in the list: every field, and what is unread.
pub(crate) async fn chat_view(
    state: &AppState,
    issue: &Issue,
    identity: &str,
) -> Result<Value, ApiError> {
    let (count, latest) = state
        .store
        .chat_unread_state(issue.company_id, issue.id, identity)
        .await
        .map_err(|_| internal_error())?;
    let mut object = serde_json::to_value(issue).map_err(|_| internal_error())?;
    let Some(map) = object.as_object_mut() else {
        return Err(internal_error());
    };
    for key in [
        "projectId",
        "goalId",
        "parentId",
        "description",
        "assigneeAgentId",
        "assigneeUserId",
        "checkoutRunId",
        "executionRunId",
        "identifier",
        "issueNumber",
        "startedAt",
        "completedAt",
        "cancelledAt",
        "conversationAgentId",
        "conversationUserId",
        "conversationState",
        "conversationBoundaryCommentId",
    ] {
        map.entry(key.to_owned()).or_insert(Value::Null);
    }
    map.insert("isUnreadForMe".to_owned(), Value::Bool(count > 0));
    map.insert("unreadMessageCount".to_owned(), Value::Number(count.into()));
    map.insert(
        "lastExternalCommentAt".to_owned(),
        latest
            .map(|text| rfc3339_json(&text))
            .unwrap_or(Value::Null),
    );
    Ok(object)
}

/// `GET /api/companies/{cid}/chats`: the caller's readable
/// owned conversations with explicit-null issue fields plus
/// unread count/latest-incoming fields. Query ignored.
async fn company_chats(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let (cid, identity) = resolve_company_chats(&state, &actor, &cid).await?;
    let rows = state
        .store
        .list_owned_chats(cid, &identity)
        .await
        .map_err(|_| internal_error())?;
    let candidates: BTreeSet<Uuid> = rows.iter().map(|row| row.id).collect();
    let tree_actor = tree_board_actor(&actor).ok_or_else(internal_error)?;
    let readable = state
        .store
        .readable_tree_issues(cid, &tree_actor, &candidates)
        .await
        .map_err(|_| internal_error())?;
    let mut out: Vec<Value> = Vec::new();
    for issue in &rows {
        if !readable.contains(&issue.id) {
            continue;
        }
        out.push(chat_view(&state, issue, &identity).await?);
    }
    Ok(json_no_store(Value::Array(out)))
}

/// `GET /api/issues/{id}/chat-handoffs`: the handoff ledger
/// is absent in this port, so after authorization and cursor
/// validation the page is always empty; no row in Rust proves
/// the original handoff provenance.
async fn chat_handoffs(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    let (conversation, _identity) = resolve_conversation(&state, &actor, &id).await?;
    let _ = conversation;
    let page = chat_page_query(&uri, "Invalid chat handoff filters")?;
    if let Some(cursor) = &page.cursor {
        decode_handoff_cursor(cursor)?;
    }
    Ok(json_no_store(
        serde_json::json!({ "items": [], "nextCursor": null }),
    ))
}

/// Receipt-history lower bound (millis): the boundary
/// comment's creation time when the named comment verifiably
/// belongs to this conversation, else the conversation's
/// creation time at generation 0. `None` at generation > 0
/// without a verifiable boundary fails closed (no receipts).
async fn receipt_bound(state: &AppState, conversation: &Issue) -> Result<Option<i128>, ApiError> {
    if let Some(boundary_id) = conversation.conversation_boundary_comment_id {
        let comment = state
            .store
            .get_issue_comment(boundary_id)
            .await
            .map_err(|_| internal_error())?;
        if let Some(comment) = comment
            && comment.get("companyId").and_then(Value::as_str)
                == Some(conversation.company_id.to_string().as_str())
            && comment.get("issueId").and_then(Value::as_str)
                == Some(conversation.id.to_string().as_str())
            && let Some(created) = comment.get("createdAt").and_then(Value::as_str)
            && let Some(millis) = millis_key(created)
        {
            return Ok(Some(millis));
        }
    }
    if conversation.conversation_session_generation == 0 {
        return Ok(millis_key(&format_rfc3339_millis(conversation.created_at)));
    }
    Ok(None)
}

fn resolved_millis(row: &Value) -> Option<(i128, String)> {
    let text = row
        .get("decidedAt")
        .and_then(Value::as_str)
        .or_else(|| row.get("updatedAt").and_then(Value::as_str))?;
    millis_key(text).map(|millis| (millis, text.to_owned()))
}

#[allow(clippy::too_many_arguments)]
async fn decision_receipt(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    prefix: &str,
    row: &Value,
    targets: &[Uuid],
    readable: &BTreeSet<Uuid>,
    bound: i128,
) -> Result<Option<Value>, ApiError> {
    if !targets.iter().all(|target| readable.contains(target)) {
        return Ok(None);
    }
    let Some((millis, resolved_raw)) = resolved_millis(row) else {
        return Ok(None);
    };
    if millis < bound {
        return Ok(None);
    }
    let Some(source_id) = row.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let decided_by = row.get("decidedByUserId").and_then(Value::as_str);
    let chosen_label = row
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            let chosen = row.get("chosenOptionId").and_then(Value::as_str)?;
            options
                .iter()
                .find(|option| option.get("id").and_then(Value::as_str) == Some(chosen))
                .and_then(|option| option.get("label").and_then(Value::as_str))
                .map(str::to_owned)
        });
    let label = match (&chosen_label, status) {
        (Some(label), _) => label.clone(),
        (None, "expired") => "Expired".to_owned(),
        (None, "cancelled") if decided_by.is_some() => "Withdrawn by user".to_owned(),
        (None, "cancelled") => "Cancelled".to_owned(),
        (None, _) => "Decision recorded".to_owned(),
    };
    let withdrawn = status == "cancelled" && decided_by.is_some();
    let action = if decided_by.is_none() {
        Value::Null
    } else if status == "decided" {
        serde_json::json!({ "outcome": "decided", "detail": chosen_label })
    } else if status == "cancelled" {
        serde_json::json!({ "outcome": "withdrawn", "detail": null })
    } else {
        Value::Null
    };
    let reason = reason_text(
        row.get("metadata")
            .and_then(|metadata| metadata.get("cancelReason"))
            .and_then(Value::as_str),
    );
    let agent_id = value_uuid(row.get("originAgentId").unwrap_or(&Value::Null));
    let agent_name = same_company_agent_name(state, task.company_id, agent_id).await?;
    let (project_id, project_name) = receipt_project(state, actor, task).await?;
    let href = format!(
        "{}#decision-{}",
        issue_href(prefix, task),
        encode_segment(source_id)
    );
    Ok(Some(serde_json::json!({
        "id": format!("decision:{source_id}"),
        "sourceKind": "decision",
        "sourceId": source_id,
        "issueId": task.id,
        "issueIdentifier": task.identifier,
        "issueTitle": task.title,
        "agentId": row.get("originAgentId").cloned().unwrap_or(Value::Null),
        "agentName": agent_name,
        "projectId": project_id,
        "projectName": project_name,
        "title": row.get("title").and_then(Value::as_str).unwrap_or_default(),
        "outcome": status,
        "resultOutcome": if withdrawn { Some("withdrawn") } else { None },
        "label": label,
        "action": action,
        "reason": reason,
        "resolvedAt": rfc3339_json(&resolved_raw),
        "resolvedByUserId": row.get("decidedByUserId").cloned().unwrap_or(Value::Null),
        "resolvedByAgentId": null,
        "handledForUserId": null,
        "href": href,
        "target": null,
    })))
}

/// One approval receipt, or `None` when the approval is
/// suppressed: any linked issue unreadable, or any payload
/// issue claim that is not a readable same-company issue
/// (conversation claims also require the chat owner). Budget
/// override approvals use the budget labels/actions.
#[allow(clippy::too_many_arguments)]
async fn approval_receipt(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    prefix: &str,
    row: &Value,
    linked: &[Uuid],
    readable: &BTreeSet<Uuid>,
    bound: i128,
    owner: &str,
) -> Result<Option<Value>, ApiError> {
    if !linked.iter().all(|link| readable.contains(link)) {
        return Ok(None);
    }
    let payload = row.get("payload").cloned().unwrap_or(Value::Null);
    for key in ["issueId", "sourceIssueId"] {
        let Some(claim) = payload.get(key) else {
            continue;
        };
        if claim.is_null() {
            continue;
        }
        let Some(text) = claim.as_str() else {
            return Ok(None);
        };
        let Ok(claim_id) = Uuid::parse_str(text) else {
            return Ok(None);
        };
        let claim_issue = match state.store.get_issue(claim_id).await {
            Ok(issue) => issue,
            Err(StoreError::NotFound(_)) => return Ok(None),
            Err(_) => return Err(internal_error()),
        };
        if claim_issue.company_id != task.company_id
            || !readable.contains(&claim_id)
            || (claim_issue.conversation_agent_id.is_some()
                && claim_issue.conversation_user_id.as_deref() != Some(owner))
        {
            return Ok(None);
        }
    }
    let Some((millis, resolved_raw)) = resolved_millis(row) else {
        return Ok(None);
    };
    if millis < bound {
        return Ok(None);
    }
    let Some(source_id) = row.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let approval_type = row.get("type").and_then(Value::as_str).unwrap_or_default();
    let decided_by = row.get("decidedByUserId").and_then(Value::as_str);
    let budget_action = if approval_type == "budget_override_required" {
        match status {
            "approved" => Some(("limit_raised", "Limit raised")),
            "rejected" => Some(("kept_paused", "Kept paused")),
            _ => None,
        }
    } else {
        None
    };
    let label = if status == "cancelled" && decided_by.is_some() {
        "Withdrawn by user".to_owned()
    } else if let Some((_, text)) = budget_action {
        text.to_owned()
    } else {
        match status {
            "approved" => "Approved".to_owned(),
            "rejected" => "Rejected".to_owned(),
            "revision_requested" => "Revision requested".to_owned(),
            "cancelled" => "Cancelled".to_owned(),
            _ => "Decision recorded".to_owned(),
        }
    };
    let action = if decided_by.is_none() {
        Value::Null
    } else if let Some((outcome, _)) = budget_action {
        serde_json::json!({ "outcome": outcome, "detail": null })
    } else {
        match status {
            "approved" => serde_json::json!({ "outcome": "approved", "detail": null }),
            "rejected" => serde_json::json!({ "outcome": "rejected", "detail": null }),
            "revision_requested" => {
                serde_json::json!({ "outcome": "revision_requested", "detail": null })
            }
            "cancelled" => serde_json::json!({ "outcome": "withdrawn", "detail": null }),
            _ => Value::Null,
        }
    };
    let withdrawn = status == "cancelled" && decided_by.is_some();
    let reason = if status == "cancelled" {
        reason_text(row.get("decisionNote").and_then(Value::as_str))
    } else {
        Value::Null
    };
    let title = nonblank(payload.get("title").and_then(Value::as_str))
        .or_else(|| nonblank(payload.get("summary").and_then(Value::as_str)))
        .unwrap_or_else(|| approval_type.replace('_', " "));
    let agent_id = value_uuid(row.get("requestedByAgentId").unwrap_or(&Value::Null));
    let agent_name = same_company_agent_name(state, task.company_id, agent_id).await?;
    let (project_id, project_name) = receipt_project(state, actor, task).await?;
    let href = format!(
        "/{}/approvals/{}",
        encode_segment(prefix),
        encode_segment(source_id)
    );
    Ok(Some(serde_json::json!({
        "id": format!("approval:{source_id}"),
        "sourceKind": "approval",
        "sourceId": source_id,
        "issueId": task.id,
        "issueIdentifier": task.identifier,
        "issueTitle": task.title,
        "agentId": row.get("requestedByAgentId").cloned().unwrap_or(Value::Null),
        "agentName": agent_name,
        "projectId": project_id,
        "projectName": project_name,
        "title": title,
        "outcome": status,
        "resultOutcome": if withdrawn { Some("withdrawn") } else { None },
        "label": label,
        "action": action,
        "reason": reason,
        "resolvedAt": rfc3339_json(&resolved_raw),
        "resolvedByUserId": row.get("decidedByUserId").cloned().unwrap_or(Value::Null),
        "resolvedByAgentId": null,
        "handledForUserId": null,
        "href": href,
        "target": null,
    })))
}

fn history_label(key: &str) -> Option<&'static str> {
    Some(match key {
        "accepted" => "Approved",
        "rejected" => "Changes requested",
        "answered" => "Answers recorded",
        "cancelled" => "Cancelled",
        "expired" => "Expired",
        "failed" => "Failed",
        "stale_target" | "superseded_by_newer_request" => "Superseded",
        "superseded_by_comment" => "Answered in task",
        "withdrawn" => "Withdrawn",
        "withdrawn_by_user" => "Withdrawn by user",
        "skipped" => "Skipped",
        "issue_closed" => "Closed with task",
        _ => return None,
    })
}

fn item_verdicts_label(result: &Value) -> Option<String> {
    if result.get("outcome").and_then(Value::as_str) != Some("resolved") {
        return None;
    }
    let items = result.get("items")?.as_array()?;
    let (mut approve, mut reject, mut defer) = (0usize, 0usize, 0usize);
    for item in items {
        match item.get("verdict").and_then(Value::as_str) {
            Some("approve") => approve += 1,
            Some("reject") => reject += 1,
            Some("defer") => defer += 1,
            _ => {}
        }
    }
    let mut parts: Vec<String> = Vec::new();
    if approve > 0 {
        parts.push(format!("{approve} approved"));
    }
    if reject > 0 {
        parts.push(format!("{reject} rejected"));
    }
    if defer > 0 {
        parts.push(format!("{defer} deferred"));
    }
    if parts.is_empty() {
        Some("Review recorded".to_owned())
    } else {
        Some(parts.join(" · "))
    }
}

/// One stored interaction receipt, or `None` when suppressed:
/// pending/unresolved, addressed to another user or an agent,
/// targeting an attachment, or naming an unverifiable
/// document issue. Attachment targets are omitted until a
/// same-company, same-issue attachment can be verified.
#[allow(clippy::too_many_arguments)]
async fn interaction_receipt(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    prefix: &str,
    value: &Value,
    bound: i128,
    owner: &str,
    readable: &BTreeSet<Uuid>,
) -> Result<Option<Value>, ApiError> {
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == "pending" {
        return Ok(None);
    }
    let Some(resolved_raw) = value.get("resolvedAt").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(millis) = millis_key(resolved_raw) else {
        return Ok(None);
    };
    if millis < bound {
        return Ok(None);
    }
    if !value.get("addresseeAgentId").is_none_or(Value::is_null) {
        return Ok(None);
    }
    if let Some(addressee) = value.get("addresseeUserId").and_then(Value::as_str)
        && addressee != owner
    {
        return Ok(None);
    }
    let Some(source_id) = value.get("id").and_then(Value::as_str) else {
        return Ok(None);
    };
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let result = value.get("result").cloned().unwrap_or(Value::Null);
    let result_outcome_text = result.get("outcome").and_then(Value::as_str);
    let result_outcome: Option<&str> = match result_outcome_text {
        Some(outcome @ ("withdrawn" | "skipped" | "issue_closed")) => Some(outcome),
        _ => None,
    };
    let resolved_by_user = value.get("resolvedByUserId").and_then(Value::as_str);
    let verdicts = if kind == "request_item_verdicts" {
        item_verdicts_label(&result)
    } else {
        None
    };
    let outcome_key = result_outcome_text.unwrap_or(status);
    let label_key = if outcome_key == "withdrawn" && resolved_by_user.is_some() {
        "withdrawn_by_user"
    } else {
        outcome_key
    };
    let label = verdicts
        .clone()
        .or_else(|| history_label(label_key).map(str::to_owned))
        .or_else(|| history_label(status).map(str::to_owned))
        .unwrap_or_else(|| "Decision recorded".to_owned());
    let action = if resolved_by_user.is_none() {
        Value::Null
    } else if matches!(result_outcome, Some("withdrawn" | "skipped")) {
        serde_json::json!({ "outcome": result_outcome, "detail": null })
    } else if result_outcome.is_some() {
        Value::Null
    } else {
        match status {
            "accepted" => serde_json::json!({ "outcome": "approved", "detail": null }),
            "rejected" => {
                serde_json::json!({ "outcome": "changes_requested", "detail": null })
            }
            "answered" => serde_json::json!({
                "outcome": "answered",
                "detail": if kind == "request_item_verdicts" { serde_json::to_value(&verdicts).unwrap_or(Value::Null) } else { Value::Null },
            }),
            _ => Value::Null,
        }
    };
    let reason = reason_text(
        result
            .get("reason")
            .and_then(Value::as_str)
            .or_else(|| result.get("cancellationReason").and_then(Value::as_str)),
    );
    let payload = value.get("payload").cloned().unwrap_or(Value::Null);
    let target_obj = payload.get("target");
    let target_type = target_obj
        .and_then(|target| target.get("type"))
        .and_then(Value::as_str);
    if target_type == Some("issue_attachment") {
        return Ok(None);
    }
    let base_href = issue_href(prefix, task);
    let (target_json, href) = if target_type == Some("issue_document") {
        let target = target_obj.expect("document target present");
        let key = target.get("key").and_then(Value::as_str);
        let revision = target.get("revisionId").and_then(Value::as_str);
        match (key, revision) {
            (Some(key), Some(revision)) if Uuid::parse_str(revision).is_ok() => {
                let explicit = target
                    .get("issueId")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty());
                if let Some(explicit_text) = explicit {
                    let Ok(explicit_id) = Uuid::parse_str(explicit_text) else {
                        return Ok(None);
                    };
                    let claim_issue = match state.store.get_issue(explicit_id).await {
                        Ok(issue) => issue,
                        Err(StoreError::NotFound(_)) => return Ok(None),
                        Err(_) => return Err(internal_error()),
                    };
                    if claim_issue.company_id != task.company_id || !readable.contains(&explicit_id)
                    {
                        return Ok(None);
                    }
                }
                let mut href = format!(
                    "{}#document-{}&revision={}&interaction={}",
                    base_href,
                    encode_segment(key),
                    encode_segment(revision),
                    encode_segment(source_id)
                );
                if let Some(explicit_text) = explicit {
                    href.push_str(&format!("&documentIssue={}", encode_segment(explicit_text)));
                }
                (
                    serde_json::json!({
                        "kind": "issue_document",
                        "issueId": explicit,
                        "key": key,
                        "revisionId": revision,
                    }),
                    href,
                )
            }
            _ => (
                Value::Null,
                format!("{}#interaction-{}", base_href, encode_segment(source_id)),
            ),
        }
    } else {
        (
            Value::Null,
            format!("{}#interaction-{}", base_href, encode_segment(source_id)),
        )
    };
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| task.title.clone());
    let agent_id = value_uuid(value.get("createdByAgentId").unwrap_or(&Value::Null));
    let agent_name = same_company_agent_name(state, task.company_id, agent_id).await?;
    let (project_id, project_name) = receipt_project(state, actor, task).await?;
    Ok(Some(serde_json::json!({
        "id": format!("issue_thread_interaction:{source_id}"),
        "sourceKind": "issue_thread_interaction",
        "sourceId": source_id,
        "issueId": task.id,
        "issueIdentifier": task.identifier,
        "issueTitle": task.title,
        "agentId": value.get("createdByAgentId").cloned().unwrap_or(Value::Null),
        "agentName": agent_name,
        "projectId": project_id,
        "projectName": project_name,
        "title": title,
        "outcome": status,
        "resultOutcome": result_outcome,
        "label": label,
        "action": action,
        "reason": reason,
        "resolvedAt": rfc3339_json(resolved_raw),
        "resolvedByUserId": value.get("resolvedByUserId").cloned().unwrap_or(Value::Null),
        "resolvedByAgentId": value.get("resolvedByAgentId").cloned().unwrap_or(Value::Null),
        "handledForUserId": null,
        "href": href,
        "target": target_json,
    })))
}

fn receipt_sort_key(item: &Value) -> (i128, String) {
    let millis = item
        .get("resolvedAt")
        .and_then(Value::as_str)
        .and_then(millis_key)
        .unwrap_or(i128::MIN);
    let id = item
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    (millis, id)
}

/// `GET /api/issues/{id}/decision-receipts`: resolved
/// decisions, approvals and stored interactions on the
/// readable direct tasks, at or after the reset boundary,
/// newest-first keyset pages. Cursor validated even when the
/// boundary fails closed to an empty page.
async fn decision_receipts(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    let (conversation, identity) = resolve_conversation(&state, &actor, &id).await?;
    let page = chat_page_query(&uri, "Invalid decision receipt filters")?;
    let cursor = match &page.cursor {
        Some(text) => Some(decode_receipt_cursor(text)?),
        None => None,
    };
    let bound = receipt_bound(&state, &conversation).await?;
    let mut items: Vec<(i128, String, Value)> = Vec::new();
    if let Some(bound_ms) = bound {
        let tasks = direct_tasks(&state, &actor, &conversation, &identity).await?;
        let prefix = company_prefix(&state, conversation.company_id).await?;
        let mut decision_rows: Vec<(usize, Value, Vec<Uuid>)> = Vec::new();
        let mut approval_rows: Vec<(usize, Value, Vec<Uuid>)> = Vec::new();
        let mut extras: BTreeSet<Uuid> = BTreeSet::new();
        for (index, task) in tasks.iter().enumerate() {
            let rows = state
                .store
                .list_chat_decision_rows(task.company_id, task.id)
                .await
                .map_err(|_| internal_error())?;
            for (row, targets) in rows {
                extras.extend(targets.iter().copied());
                decision_rows.push((index, row, targets));
            }
            let rows = state
                .store
                .list_chat_approval_rows(task.company_id, task.id)
                .await
                .map_err(|_| internal_error())?;
            for (row, linked) in rows {
                extras.extend(linked.iter().copied());
                if let Some(payload) = row.get("payload") {
                    for key in ["issueId", "sourceIssueId"] {
                        if let Some(claim) = value_uuid(payload.get(key).unwrap_or(&Value::Null)) {
                            extras.insert(claim);
                        }
                    }
                }
                approval_rows.push((index, row, linked));
            }
        }
        let readable = readable_set(
            &state,
            &actor,
            conversation.company_id,
            tasks.iter().map(|task| task.id).collect(),
            extras,
        )
        .await?;
        for (index, row, targets) in &decision_rows {
            let item = decision_receipt(
                &state,
                &actor,
                &tasks[*index],
                &prefix,
                row,
                targets,
                &readable,
                bound_ms,
            )
            .await?;
            if let Some(item) = item {
                let (millis, key_id) = receipt_sort_key(&item);
                items.push((millis, key_id, item));
            }
        }
        for (index, row, linked) in &approval_rows {
            let item = approval_receipt(
                &state,
                &actor,
                &tasks[*index],
                &prefix,
                row,
                linked,
                &readable,
                bound_ms,
                &identity,
            )
            .await?
            .map(|item| {
                let (millis, key_id) = receipt_sort_key(&item);
                (millis, key_id, item)
            });
            if let Some(entry) = item {
                items.push(entry);
            }
        }
        for task in &tasks {
            let values = read_issue_interactions_as_stored(&state, task).await?;
            for value in &values {
                let item = interaction_receipt(
                    &state, &actor, task, &prefix, value, bound_ms, &identity, &readable,
                )
                .await?;
                if let Some(item) = item {
                    let (millis, key_id) = receipt_sort_key(&item);
                    items.push((millis, key_id, item));
                }
            }
        }
    }
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    if let Some((cursor_millis, cursor_id)) = cursor {
        items.retain(|(millis, key_id, _)| {
            *millis < cursor_millis
                || (*millis == cursor_millis && key_id.as_str() < cursor_id.as_str())
        });
    }
    let has_more = items.len() > page.limit;
    let emitted: Vec<Value> = items
        .into_iter()
        .take(page.limit)
        .map(|(_, _, item)| redact_value(&item))
        .collect();
    let next_cursor = if has_more {
        emitted.last().and_then(|item| {
            let at = item.get("resolvedAt")?.as_str()?;
            let key_id = item.get("id")?.as_str()?;
            Some(encode_receipt_cursor(at, key_id))
        })
    } else {
        None
    };
    Ok(json_no_store(serde_json::json!({
        "items": emitted,
        "nextCursor": next_cursor,
    })))
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(*key).unwrap_or_default(),
                        canonical_json(&map[*key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        other => other.to_string(),
    }
}

fn change_fingerprint(payload: &Value) -> String {
    let digest = sha256_hex(&canonical_json(&redact_value(payload)));
    format!("{}.me", &digest[..32])
}

/// One pending-questions attention card for a live direct-task
/// `ask_user_questions` interaction. Invalid legacy payloads
/// keep the card with an explicit null interaction.
async fn question_card(
    state: &AppState,
    task: &Issue,
    prefix: &str,
    value: &Value,
    owner: &str,
) -> Result<Value, ApiError> {
    let interaction_id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let payload = value.get("payload").cloned().unwrap_or(Value::Null);
    let created_by_agent = value_uuid(value.get("createdByAgentId").unwrap_or(&Value::Null));
    let created_by_user = value.get("createdByUserId").and_then(Value::as_str);
    let agent_name = same_company_agent_name(state, task.company_id, created_by_agent).await?;
    let requester = if let Some(agent_id) = created_by_agent {
        serde_json::json!({
            "kind": "agent",
            "id": agent_id,
            "name": agent_name,
        })
    } else if let Some(user_id) = created_by_user {
        serde_json::json!({
            "kind": "user",
            "id": user_id,
            "name": null,
        })
    } else {
        Value::Null
    };
    let questions = payload.get("questions").and_then(Value::as_array);
    let question_count = questions.map_or(0, Vec::len);
    let first_question = questions
        .and_then(|items| items.first())
        .and_then(|item| item.get("prompt"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let mut validated_payload = payload.clone();
    let interaction = if validate_ask_user_questions(&mut validated_payload).is_ok() {
        let mut hydrated = value.clone();
        hydrated["payload"] = validated_payload;
        hydrated
    } else {
        Value::Null
    };
    let subject_title = nonblank(value.get("title").and_then(Value::as_str))
        .or_else(|| nonblank(value.get("summary").and_then(Value::as_str)))
        .unwrap_or_else(|| "Questions need answers".to_owned());
    let task_href = issue_href(prefix, task);
    let audience_reason = if value.get("addresseeUserId").and_then(Value::as_str) == Some(owner) {
        "addressee"
    } else {
        "instigator"
    };
    let subject = serde_json::json!({
        "kind": "interaction",
        "id": interaction_id,
        "companyId": task.company_id,
        "title": subject_title,
        "identifier": null,
        "status": "pending",
        "href": format!("{}#interaction-{}", task_href, encode_segment(&interaction_id)),
        "metadata": {
            "kind": "ask_user_questions",
            "issueId": task.id,
            "createdByAgentId": value.get("createdByAgentId").cloned().unwrap_or(Value::Null),
            "createdByUserId": value.get("createdByUserId").cloned().unwrap_or(Value::Null),
            "isPlanTarget": false,
            "targetDocumentKey": null,
            "requestKind": null,
        },
    });
    let related_issue = serde_json::json!({
        "kind": "issue",
        "id": task.id,
        "companyId": task.company_id,
        "title": task.title,
        "identifier": task.identifier,
        "status": task.status,
        "href": task_href,
        "metadata": {
            "priority": task.priority,
            "assigneeAgentId": task.assignee_agent_id,
            "assigneeUserId": task.assignee_user_id,
        },
    });
    let detail = serde_json::json!({
        "kind": "questions",
        "questionCount": question_count,
        "firstQuestionText": first_question,
        "images": [],
    });
    let resolver_audience = serde_json::json!({
        "requestedResolverPolicy": value.get("requestedResolverPolicy").cloned().unwrap_or(Value::Null),
        "effectiveResolverPolicy": value.get("effectiveResolverPolicy").cloned().unwrap_or(Value::Null),
        "effectiveResolverPolicySource": value.get("effectiveResolverPolicySource").cloned().unwrap_or(Value::Null),
        "resolverPolicyProvenance": value.get("resolverPolicyProvenance").cloned().unwrap_or(Value::Null),
        "addresseeAgentId": value.get("addresseeAgentId").cloned().unwrap_or(Value::Null),
        "addresseeUserId": value.get("addresseeUserId").cloned().unwrap_or(Value::Null),
        "addresseeName": null,
        "createdByAgentId": value.get("createdByAgentId").cloned().unwrap_or(Value::Null),
        "createdByAgentName": agent_name.clone(),
    });
    let mut card = serde_json::Map::new();
    let updated_text = value
        .get("updatedAt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let created_text = value
        .get("createdAt")
        .and_then(Value::as_str)
        .unwrap_or_default();
    card.insert(
        "id".to_owned(),
        Value::String(format!(
            "issue_thread_interaction:interaction:{interaction_id}"
        )),
    );
    card.insert("companyId".to_owned(), json_value(task.company_id));
    card.insert(
        "sourceKind".to_owned(),
        Value::String("issue_thread_interaction".to_owned()),
    );
    card.insert("subject".to_owned(), subject);
    card.insert("relatedIssue".to_owned(), related_issue);
    card.insert(
        "whyNow".to_owned(),
        Value::String("Questions need answers on an issue thread.".to_owned()),
    );
    card.insert(
        "decisionVerbs".to_owned(),
        serde_json::json!([{
            "id": "respond",
            "label": "Respond",
            "description": "Submit answers to the pending questions.",
        }]),
    );
    card.insert("inlineResolvable".to_owned(), Value::Bool(true));
    card.insert(
        "entryRule".to_owned(),
        Value::String("issue_thread_interactions.status = 'pending'".to_owned()),
    );
    card.insert(
        "exitRule".to_owned(),
        Value::String("Interaction resolves, expires, fails, or is cancelled.".to_owned()),
    );
    card.insert(
        "dedupKey".to_owned(),
        Value::String(format!("interaction:{interaction_id}")),
    );
    card.insert(
        "dismissalKey".to_owned(),
        Value::String(format!("attention:interaction:{interaction_id}")),
    );
    card.insert("dismissal".to_owned(), Value::Null);
    card.insert("severity".to_owned(), Value::String("medium".to_owned()));
    card.insert("rank".to_owned(), Value::Number(0.into()));
    card.insert("activityAt".to_owned(), rfc3339_json(updated_text));
    card.insert("createdAt".to_owned(), rfc3339_json(created_text));
    card.insert("updatedAt".to_owned(), rfc3339_json(updated_text));
    card.insert(
        "audience".to_owned(),
        serde_json::json!({
            "kind": "user",
            "userId": owner,
            "reason": audience_reason,
        }),
    );
    card.insert("stale".to_owned(), Value::Null);
    card.insert("required".to_owned(), Value::Bool(false));
    card.insert(
        "closeModes".to_owned(),
        serde_json::json!(["withdraw", "archive", "snooze"]),
    );
    card.insert("obligationKey".to_owned(), Value::Null);
    card.insert("obligationLeadId".to_owned(), Value::Null);
    card.insert("project".to_owned(), Value::Null);
    card.insert("workspace".to_owned(), Value::Null);
    card.insert("expiresAt".to_owned(), Value::Null);
    card.insert("ruleKey".to_owned(), Value::Null);
    card.insert(
        "originAgentName".to_owned(),
        serde_json::to_value(&agent_name).unwrap_or(Value::Null),
    );
    card.insert("requester".to_owned(), requester);
    card.insert("providerLimit".to_owned(), Value::Null);
    card.insert("queues".to_owned(), Value::Array(Vec::new()));
    card.insert("shelf".to_owned(), Value::Bool(false));
    card.insert("retentionDays".to_owned(), Value::Number(30.into()));
    card.insert("keep".to_owned(), Value::Bool(false));
    card.insert("archivedAt".to_owned(), Value::Null);
    card.insert("retentionVersion".to_owned(), Value::Number(0.into()));
    card.insert("decideBy".to_owned(), Value::Null);
    card.insert("decideByAttribution".to_owned(), Value::Null);
    card.insert("snoozedUntil".to_owned(), Value::Null);
    card.insert("trainingExampleId".to_owned(), Value::Null);
    card.insert("detail".to_owned(), detail);
    card.insert("resolverAudience".to_owned(), resolver_audience);
    card.insert(
        "changeFingerprint".to_owned(),
        Value::String(change_fingerprint(&payload)),
    );
    card.insert("interaction".to_owned(), interaction);
    Ok(Value::Object(card))
}

/// `GET /api/issues/{id}/pending-questions`: attention cards
/// for the conversation's current pending questions on
/// readable direct tasks, newest interaction first. No time
/// cutoff: a reset does not close a task's question.
async fn pending_questions(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    let (conversation, identity) = resolve_conversation(&state, &actor, &id).await?;
    Query::<PendingQuestionFilters>::try_from_uri(&uri)
        .map_err(|_| ApiError::bad_request("Invalid pending question filters"))?;
    let tasks = direct_tasks(&state, &actor, &conversation, &identity).await?;
    let prefix = company_prefix(&state, conversation.company_id).await?;
    let mut cards: Vec<(i128, String, Value)> = Vec::new();
    for task in &tasks {
        // Terminal presentation: a stored-pending question on a
        // closed task projects as expired and is not live.
        let values = read_issue_interactions(&state, task).await?;
        for value in &values {
            if value.get("kind").and_then(Value::as_str) != Some("ask_user_questions")
                || value.get("status").and_then(Value::as_str) != Some("pending")
            {
                continue;
            }
            if !value.get("addresseeAgentId").is_none_or(Value::is_null) {
                continue;
            }
            if let Some(addressee) = value.get("addresseeUserId").and_then(Value::as_str)
                && addressee != identity.as_str()
            {
                continue;
            }
            let card = question_card(&state, task, &prefix, value, &identity).await?;
            let millis = value
                .get("updatedAt")
                .and_then(Value::as_str)
                .and_then(millis_key)
                .unwrap_or(i128::MIN);
            let sort_id = value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            cards.push((millis, sort_id, redact_value(&card)));
        }
    }
    cards.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let out: Vec<Value> = cards.into_iter().map(|(_, _, card)| card).collect();
    Ok(json_no_store(Value::Array(out)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::{ConnectInfo, OriginalUri};
    use axum::http::{Method, Request, StatusCode, Uri};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-chat-reads-test-{}-{}",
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

    async fn sql_exec(state: &AppState, sql: &'static str, binds: Vec<String>) {
        let mut query = sqlx::query(sql);
        for bind in &binds {
            query = query.bind(bind);
        }
        query.execute(state.store.pool()).await.expect("sql exec");
    }

    async fn seed_membership(state: &AppState, cid: Uuid, user_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'member', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                user_id.to_string(),
            ],
        )
        .await;
    }

    fn board_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn seeded_board_actor(state: &AppState, cid: Uuid) -> (Uuid, Actor) {
        let user = state
            .store
            .create_user("Member", &format!("m{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        seed_membership(state, cid, user.id).await;
        (user.id, board_actor(user.id, cid))
    }

    async fn seeded_admin_actor(state: &AppState) -> Actor {
        let user = state
            .store
            .create_user("Admin", &format!("a{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        Actor::Board {
            user_id: user.id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn local_board_actor() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: crate::auth::BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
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

    async fn seed_issue_raw(state: &AppState, cid: Uuid, title: &str, at: &str) -> Uuid {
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
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sql_exec(
            state,
            "UPDATE issues SET created_at = ?, updated_at = ?, visibility = 'open', created_by_user_id = ? WHERE id = ?",
            vec![
                at.to_owned(),
                at.to_owned(),
                Uuid::new_v4().to_string(),
                issue.id.to_string(),
            ],
        )
        .await;
        issue.id
    }

    #[allow(clippy::too_many_arguments)]
    async fn mark_conversation(
        state: &AppState,
        issue_id: Uuid,
        agent_id: Uuid,
        user_id: &str,
        generation: i64,
        boundary: Option<Uuid>,
        created_at: &str,
        updated_at: &str,
    ) {
        sql_exec(
            state,
            "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = ?, \
                    conversation_state = 'open', conversation_boundary_comment_id = ?, \
                    conversation_session_generation = ?, created_at = ?, updated_at = ? \
             WHERE id = ?",
            vec![
                agent_id.to_string(),
                user_id.to_owned(),
                boundary.map(|v| v.to_string()).unwrap_or_default(),
                generation.to_string(),
                created_at.to_owned(),
                updated_at.to_owned(),
                issue_id.to_string(),
            ],
        )
        .await;
        // Empty string would fake a boundary id; store NULL instead.
        if boundary.is_none() {
            sql_exec(
                state,
                "UPDATE issues SET conversation_boundary_comment_id = NULL WHERE id = ?",
                vec![issue_id.to_string()],
            )
            .await;
        }
    }

    async fn seed_direct_task(
        state: &AppState,
        cid: Uuid,
        title: &str,
        owner: &str,
        agent_id: Uuid,
        at: &str,
    ) -> Uuid {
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
                    assignee_agent_id: Some(agent_id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("direct task");
        sql_exec(
            state,
            "UPDATE issues SET created_at = ?, updated_at = ?, visibility = 'open', created_by_user_id = ? WHERE id = ?",
            vec![
                at.to_owned(),
                at.to_owned(),
                owner.to_owned(),
                issue.id.to_string(),
            ],
        )
        .await;
        issue.id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_comment_full(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        author_agent: Option<Uuid>,
        author_user: Option<&str>,
        author_type: Option<&str>,
        origin: &str,
        presentation: Option<&str>,
        deleted: bool,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, author_agent_id, author_type, origin, presentation, body, deleted_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'body', ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(issue_id.to_string());
        query = query.bind(author_user.map(str::to_owned));
        query = query.bind(author_agent.map(|v| v.to_string()));
        query = query.bind(author_type.map(str::to_owned));
        query = query.bind(origin.to_owned());
        query = query.bind(presentation.map(str::to_owned));
        query = query.bind(if deleted { Some(at.to_owned()) } else { None });
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("comment");
        id
    }

    async fn seed_read_state(state: &AppState, cid: Uuid, issue_id: Uuid, user_id: &str, at: &str) {
        sql_exec(
            state,
            "INSERT INTO issue_read_states \
                 (id, company_id, issue_id, user_id, last_read_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                user_id.to_owned(),
                at.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
    }

    async fn seed_run(state: &AppState, cid: Uuid, agent_id: Uuid) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', NULL, 'succeeded', NULL, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(agent_id.to_string());
        query.execute(state.store.pool()).await.expect("run");
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_decision(
        state: &AppState,
        cid: Uuid,
        origin_agent: Uuid,
        origin_issue: Uuid,
        title: &str,
        status: &str,
        chosen: Option<&str>,
        decided_by: Option<&str>,
        decided_at: Option<&str>,
        options_json: &str,
        metadata_json: &str,
        at: &str,
    ) -> Uuid {
        let run_id = seed_run(state, cid, origin_agent).await;
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO decisions \
                 (id, company_id, origin_agent_id, origin_issue_id, origin_run_id, title, body, options_json, status, chosen_option_id, decided_by_user_id, decided_at, expires_at, signed_spec, target_snapshots_json, metadata_json, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'body', ?, ?, ?, ?, ?, '2099-01-01T00:00:00.000Z', 'spec', '[]', ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(origin_agent.to_string());
        query = query.bind(origin_issue.to_string());
        query = query.bind(run_id.to_string());
        query = query.bind(title.to_owned());
        query = query.bind(options_json.to_owned());
        query = query.bind(status.to_owned());
        query = query.bind(chosen.map(str::to_owned));
        query = query.bind(decided_by.map(str::to_owned));
        query = query.bind(decided_at.map(str::to_owned));
        query = query.bind(metadata_json.to_owned());
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("decision");
        id
    }

    async fn seed_decision_target(state: &AppState, decision_id: Uuid, issue_id: Uuid, cid: Uuid) {
        sql_exec(
            state,
            "INSERT INTO decision_target_issues (decision_id, issue_id, company_id) VALUES (?, ?, ?)",
            vec![
                decision_id.to_string(),
                issue_id.to_string(),
                cid.to_string(),
            ],
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_approval(
        state: &AppState,
        cid: Uuid,
        requester: Option<Uuid>,
        approval_type: &str,
        status: &str,
        payload: &str,
        decision_note: Option<&str>,
        decided_by: Option<&str>,
        decided_at: Option<&str>,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO approvals \
                 (id, company_id, type, requested_by_agent_id, status, payload, decision_note, decided_by_user_id, decided_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(approval_type.to_owned());
        query = query.bind(requester.map(|v| v.to_string()));
        query = query.bind(status.to_owned());
        query = query.bind(payload.to_owned());
        query = query.bind(decision_note.map(str::to_owned));
        query = query.bind(decided_by.map(str::to_owned));
        query = query.bind(decided_at.map(str::to_owned));
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("approval");
        id
    }

    async fn seed_approval_link(state: &AppState, cid: Uuid, approval_id: Uuid, issue_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO issue_approvals (issue_id, approval_id, company_id, created_at) \
             VALUES (?, ?, ?, '2026-01-01T00:00:00.000Z')",
            vec![
                issue_id.to_string(),
                approval_id.to_string(),
                cid.to_string(),
            ],
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_interaction(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        kind: &str,
        status: &str,
        payload: &str,
        result: Option<&str>,
        resolved_at: Option<&str>,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO issue_thread_interactions \
                 (id, company_id, issue_id, kind, status, payload, result, resolved_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(issue_id.to_string());
        query = query.bind(kind.to_owned());
        query = query.bind(status.to_owned());
        query = query.bind(payload.to_owned());
        query = query.bind(result.map(str::to_owned));
        query = query.bind(resolved_at.map(str::to_owned));
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query
            .execute(state.store.pool())
            .await
            .expect("interaction");
        id
    }

    async fn set_interaction_fields(
        state: &AppState,
        interaction_id: Uuid,
        title: Option<&str>,
        created_by_agent: Option<Uuid>,
        addressee_user: Option<&str>,
        resolved_by_user: Option<&str>,
    ) {
        sql_exec(
            state,
            "UPDATE issue_thread_interactions \
             SET title = ?, created_by_agent_id = ?, addressee_user_id = ?, resolved_by_user_id = ? \
             WHERE id = ?",
            vec![
                title.unwrap_or_default().to_owned(),
                created_by_agent.map(|v| v.to_string()).unwrap_or_default(),
                addressee_user.unwrap_or_default().to_owned(),
                resolved_by_user.unwrap_or_default().to_owned(),
                interaction_id.to_string(),
            ],
        )
        .await;
        // Empty strings would fake addresses; null them out.
        sql_exec(
            state,
            "UPDATE issue_thread_interactions SET title = NULL WHERE id = ? AND title = ''",
            vec![interaction_id.to_string()],
        )
        .await;
        sql_exec(
            state,
        "UPDATE issue_thread_interactions SET created_by_agent_id = NULL WHERE id = ? AND created_by_agent_id = ''",
            vec![interaction_id.to_string()],
        )
        .await;
        sql_exec(
            state,
            "UPDATE issue_thread_interactions SET addressee_user_id = NULL WHERE id = ? AND addressee_user_id = ''",
            vec![interaction_id.to_string()],
        )
        .await;
        sql_exec(
            state,
            "UPDATE issue_thread_interactions SET resolved_by_user_id = NULL WHERE id = ? AND resolved_by_user_id = ''",
            vec![interaction_id.to_string()],
        )
        .await;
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

    fn uri_for(target: &str) -> OriginalUri {
        OriginalUri(target.parse::<Uri>().expect("uri"))
    }

    async fn call_chats(state: &AppState, actor: Actor, cid: &str) -> (StatusCode, Value, String) {
        decode(company_chats(State(state.clone()), actor, Path(cid.to_owned())).await).await
    }

    async fn call_handoffs(
        state: &AppState,
        actor: Actor,
        id: &str,
        query: &str,
    ) -> (StatusCode, Value, String) {
        let target = format!("/api/issues/{id}/chat-handoffs{query}");
        decode(
            chat_handoffs(
                State(state.clone()),
                actor,
                Path(id.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    async fn call_receipts(
        state: &AppState,
        actor: Actor,
        id: &str,
        query: &str,
    ) -> (StatusCode, Value, String) {
        let target = format!("/api/issues/{id}/decision-receipts{query}");
        decode(
            decision_receipts(
                State(state.clone()),
                actor,
                Path(id.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    async fn call_questions(
        state: &AppState,
        actor: Actor,
        id: &str,
        query: &str,
    ) -> (StatusCode, Value, String) {
        let target = format!("/api/issues/{id}/pending-questions{query}");
        decode(
            pending_questions(
                State(state.clone()),
                actor,
                Path(id.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    fn b64url(json: &str) -> String {
        URL_SAFE_NO_PAD.encode(json.as_bytes())
    }

    #[tokio::test]
    async fn chat_reads_require_company_and_board() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let own_agent = seed_agent(&state, cid, "own").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let (user_id, viewer) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;
        let conv = seed_issue_raw(&state, cid, "Chat", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            conv,
            own_agent,
            &user_id.to_string(),
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        )
        .await;

        let (status, body, _) = call_chats(&state, Actor::None, &cid.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body, _) =
            call_chats(&state, agent_actor(own_agent, cid), &cid.to_string()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Board user access required");

        let (status, body, _) = call_chats(
            &state,
            agent_actor(foreign_agent, other_cid),
            &cid.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body, _) = call_chats(&state, viewer.clone(), "not-a-uuid").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body, _) =
            call_chats(&state, viewer.clone(), &Uuid::new_v4().to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, body, _) = call_chats(&state, viewer.clone(), &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);

        let (status, body, _) = call_chats(&state, admin, &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body, _) = call_handoffs(&state, Actor::None, &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");
        let (status, body, _) = call_receipts(&state, Actor::None, &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body, _) = call_questions(&state, Actor::None, &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        let (status, body, _) =
            call_handoffs(&state, agent_actor(own_agent, cid), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");
        let (status, body, _) =
            call_receipts(&state, agent_actor(own_agent, cid), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");
        let (status, body, _) =
            call_questions(&state, agent_actor(own_agent, cid), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body, _) = call_handoffs(
            &state,
            agent_actor(foreign_agent, other_cid),
            &conv.to_string(),
            "",
        )
        .await;
        // The same refusal, so no agent learns whether the chat exists.
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        let (status, body, _) =
            call_handoffs(&state, viewer.clone(), &Uuid::new_v4().to_string(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Conversation not found");

        let (status, body, _) = call_handoffs(&state, viewer, &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Router-level smoke through the full app.
        // Loopback resolves the implicit local board: the list
        // answers 200, and another owner's conversation 404s.
        let app = crate::app(state.clone());
        let smoke: Vec<(String, StatusCode)> = vec![
            (format!("/api/companies/{cid}/chats"), StatusCode::OK),
            (
                format!("/api/issues/{conv}/chat-handoffs"),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("/api/issues/{conv}/decision-receipts"),
                StatusCode::NOT_FOUND,
            ),
            (
                format!("/api/issues/{conv}/pending-questions"),
                StatusCode::NOT_FOUND,
            ),
        ];
        for (uri, expected) in smoke {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(uri.as_str())
                .header("host", "localhost")
                .body(Body::empty())
                .expect("request");
            req.extensions_mut().insert(ConnectInfo(peer(9)));
            let response = app.clone().oneshot(req).await.expect("oneshot");
            assert_eq!(response.status(), expected, "{uri}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn agent_comment(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        agent_id: Uuid,
        at: &str,
        presentation: Option<&str>,
        deleted: bool,
        origin: &str,
        author_type: Option<&str>,
    ) {
        seed_comment_full(
            state,
            cid,
            issue_id,
            Some(agent_id),
            None,
            author_type,
            origin,
            presentation,
            deleted,
            at,
        )
        .await;
    }

    #[tokio::test]
    async fn owned_chats_count_only_incoming_messages() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_id, actor) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let owner = user_id.to_string();

        let conv = seed_issue_raw(&state, cid, "Chat one", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            conv,
            agent,
            &owner,
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-09T00:00:00.000Z",
        )
        .await;
        // Before the watermark: read.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-02T00:00:00.000Z",
            None,
            false,
            "comment",
            None,
        )
        .await;
        // Exactly at the watermark: not counted (strictly later).
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-03T00:00:00.000Z",
            None,
            false,
            "comment",
            None,
        )
        .await;
        // After: the single unread incoming message.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-04T05:06:07.000Z",
            None,
            false,
            "comment",
            None,
        )
        .await;
        // User-authored: ineligible.
        seed_comment_full(
            &state,
            cid,
            conv,
            None,
            Some(&owner),
            None,
            "comment",
            None,
            false,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        // Deleted agent comment: ineligible.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-06T00:00:00.000Z",
            None,
            true,
            "comment",
            None,
        )
        .await;
        // System author type: ineligible.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-07T00:00:00.000Z",
            None,
            false,
            "comment",
            Some("system"),
        )
        .await;
        // System-notice presentation: ineligible.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-08T00:00:00.000Z",
            Some(r#"{"kind":"system_notice"}"#),
            false,
            "comment",
            None,
        )
        .await;
        // Non-comment origin: ineligible.
        agent_comment(
            &state,
            cid,
            conv,
            agent,
            "2026-01-09T00:00:00.000Z",
            None,
            false,
            "agent_run",
            None,
        )
        .await;
        seed_read_state(&state, cid, conv, &owner, "2026-01-03T00:00:00.000Z").await;

        let empty_agent = seed_agent(&state, cid, "worker-empty").await;
        let empty = seed_issue_raw(&state, cid, "Chat empty", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            empty,
            empty_agent,
            &owner,
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-02T00:00:00.000Z",
        )
        .await;

        let read_agent = seed_agent(&state, cid, "worker-read").await;
        let read_all = seed_issue_raw(&state, cid, "Chat read", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            read_all,
            read_agent,
            &owner,
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        agent_comment(
            &state,
            cid,
            read_all,
            agent,
            "2026-01-02T00:00:00.000Z",
            None,
            false,
            "comment",
            None,
        )
        .await;
        seed_read_state(&state, cid, read_all, &owner, "2026-01-05T00:00:00.000Z").await;

        let (status, body, _) = call_chats(&state, actor, &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body.as_array().expect("array");
        assert_eq!(rows.len(), 3);
        let by_id = |id: Uuid| {
            rows.iter()
                .find(|row| row["id"] == id.to_string())
                .unwrap_or_else(|| panic!("chat {id} present"))
                .clone()
        };
        let one = by_id(conv);
        assert_eq!(one["unreadMessageCount"], 1);
        assert_eq!(one["isUnreadForMe"], true);
        assert_eq!(one["lastExternalCommentAt"], "2026-01-04T05:06:07.000Z");
        assert_eq!(one["conversationAgentId"], agent.to_string());
        assert_eq!(one["conversationUserId"], owner);
        assert_eq!(one["conversationSessionGeneration"], 0);
        assert_eq!(one["projectId"], Value::Null);
        assert!(
            one["identifier"]
                .as_str()
                .is_some_and(|text| text.starts_with("AC-"))
        );
        assert_eq!(one["sourceTrust"], Value::Null);

        let none = by_id(empty);
        assert_eq!(none["unreadMessageCount"], 0);
        assert_eq!(none["isUnreadForMe"], false);
        assert_eq!(none["lastExternalCommentAt"], Value::Null);

        let seen = by_id(read_all);
        assert_eq!(seen["unreadMessageCount"], 0);
        assert_eq!(seen["isUnreadForMe"], false);
        assert_eq!(seen["lastExternalCommentAt"], "2026-01-02T00:00:00.000Z");
    }

    #[tokio::test]
    async fn another_users_chat_stays_hidden() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";

        let conv_a = seed_issue_raw(&state, cid, "A chat", base).await;
        mark_conversation(
            &state,
            conv_a,
            agent,
            &user_a.to_string(),
            0,
            None,
            base,
            base,
        )
        .await;
        let conv_b = seed_issue_raw(&state, cid, "B chat", base).await;
        mark_conversation(
            &state,
            conv_b,
            agent,
            &user_b.to_string(),
            0,
            None,
            base,
            base,
        )
        .await;
        let conv_local = seed_issue_raw(&state, cid, "Local chat", base).await;
        mark_conversation(
            &state,
            conv_local,
            agent,
            "local-board",
            0,
            None,
            base,
            base,
        )
        .await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let conv_foreign = seed_issue_raw(&state, other_cid, "Foreign chat", base).await;
        mark_conversation(
            &state,
            conv_foreign,
            foreign_agent,
            &user_a.to_string(),
            0,
            None,
            base,
            base,
        )
        .await;

        let chat_ids = |body: &Value| -> Vec<String> {
            body.as_array()
                .expect("array")
                .iter()
                .filter_map(|row| row["id"].as_str().map(str::to_owned))
                .collect()
        };
        let (status, body, _) = call_chats(&state, actor_a.clone(), &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let a_ids = chat_ids(&body);
        assert!(a_ids.contains(&conv_a.to_string()), "{a_ids:?}");
        assert!(!a_ids.contains(&conv_b.to_string()), "{a_ids:?}");
        assert!(!a_ids.contains(&conv_local.to_string()), "{a_ids:?}");

        let (status, body, _) = call_chats(&state, actor_b.clone(), &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let b_ids = chat_ids(&body);
        assert!(b_ids.contains(&conv_b.to_string()), "{b_ids:?}");
        assert!(!b_ids.contains(&conv_a.to_string()), "{b_ids:?}");

        let (status, body, _) = call_chats(&state, admin.clone(), &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 0);

        let (status, body, _) = call_chats(&state, local_board_actor(), &cid.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let local_ids = chat_ids(&body);
        assert!(local_ids.contains(&conv_local.to_string()), "{local_ids:?}");
        assert!(!local_ids.contains(&conv_a.to_string()), "{local_ids:?}");

        for (label, (status, body, _)) in [
            (
                "handoffs",
                call_handoffs(&state, actor_a.clone(), &conv_b.to_string(), "").await,
            ),
            (
                "receipts",
                call_receipts(&state, actor_a.clone(), &conv_b.to_string(), "").await,
            ),
            (
                "questions",
                call_questions(&state, actor_a.clone(), &conv_b.to_string(), "").await,
            ),
        ] {
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}");
            assert_eq!(body["error"], "Conversation not found", "{label}");
        }

        let (status, body, _) = call_handoffs(&state, admin.clone(), &conv_a.to_string(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body, _) =
            call_receipts(&state, local_board_actor(), &conv_a.to_string(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, body, _) =
            call_questions(&state, actor_a.clone(), &conv_foreign.to_string(), "").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Conversation not found");

        let (status, body, _) =
            call_handoffs(&state, actor_a.clone(), &conv_a.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = call_receipts(&state, actor_b, &conv_b.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn chat_queries_have_exact_errors() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (_user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let conv = seed_issue_raw(&state, cid, "Chat", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            conv,
            agent,
            &user_a.to_string(),
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let conv_text = conv.to_string();

        for query in [
            "?foo=bar",
            "?limit=1&limit=2",
            "?limit=0",
            "?limit=101",
            "?limit=abc",
            "?limit=",
        ] {
            let (status, body, _) = call_handoffs(&state, actor_a.clone(), &conv_text, query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}");
            assert_eq!(body["error"], "Invalid chat handoff filters", "{query}");
        }
        let (status, body, _) =
            call_handoffs(&state, actor_a.clone(), &conv_text, "?cursor=").await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let bad_handoff_cursor = b64url(r#"{"at":"2026-01-01T00:00:00.000Z","id":"nope"}"#);
        let (status, body, _) = call_handoffs(
            &state,
            actor_a.clone(),
            &conv_text,
            &format!("?cursor={bad_handoff_cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid chat handoff cursor");

        let (status, body, _) =
            call_receipts(&state, actor_a.clone(), &conv_text, "?view=mine").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid decision receipt filters");

        let long_cursor = "x".repeat(1001);
        let (status, body, _) = call_handoffs(
            &state,
            actor_a.clone(),
            &conv_text,
            &format!("?cursor={long_cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid chat handoff filters");

        let corrupt = b64url("not json at all");
        let (status, body, _) = call_receipts(
            &state,
            actor_a.clone(),
            &conv_text,
            &format!("?cursor={corrupt}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid decision history cursor");

        let wrong_sort = b64url(&format!(
            r#"{{"at":"2026-01-01T00:00:00.000Z","id":"decision:{}","sort":"oldest"}}"#,
            Uuid::new_v4()
        ));
        let (status, body, _) = call_receipts(
            &state,
            actor_a.clone(),
            &conv_text,
            &format!("?cursor={wrong_sort}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid decision history cursor");

        let wrong_type = b64url(r#"{"at":42,"id":"decision:x","sort":"newest"}"#);
        let (status, body, _) = call_receipts(
            &state,
            actor_a.clone(),
            &conv_text,
            &format!("?cursor={wrong_type}"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid decision history cursor");

        let (status, body, _) =
            call_questions(&state, actor_a.clone(), &conv_text, "?limit=1").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid pending question filters");

        // Access errors win over query errors.
        let (status, body, _) = call_handoffs(&state, Actor::None, &conv_text, "?foo=bar").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, body, _) = call_handoffs(&state, actor_b, &conv_text, "?foo=bar").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Conversation not found");
    }

    #[tokio::test]
    async fn handoffs_require_committed_provenance() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_id, actor) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let conv = seed_issue_raw(&state, cid, "Chat", "2026-01-01T00:00:00.000Z").await;
        mark_conversation(
            &state,
            conv,
            agent,
            &user_id.to_string(),
            0,
            None,
            "2026-01-01T00:00:00.000Z",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let child = seed_direct_task(
            &state,
            cid,
            "Suggested child",
            &user_id.to_string(),
            agent,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        // A suggest_tasks acceptance in the transcript is not
        // committed handoff provenance in this port.
        seed_interaction(
            &state,
            cid,
            conv,
            "suggest_tasks",
            "accepted",
            "{}",
            Some(&format!(r#"{{"createdTasks":[{{"issueId":"{child}"}}]}}"#)),
            Some("2026-01-02T01:00:00.000Z"),
            "2026-01-02T01:00:00.000Z",
        )
        .await;

        async fn count_interactions(state: &AppState) -> i64 {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_thread_interactions")
                .fetch_one(state.store.pool())
                .await
                .expect("count")
        }
        let before = count_interactions(&state).await;

        let (status, body, _) = call_handoffs(&state, actor.clone(), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "items": [], "nextCursor": null }));

        let cursor = b64url(&format!(
            r#"{{"at":"2026-01-02T00:00:00.000Z","id":"{child}"}}"#
        ));
        let (status, body, _) = call_handoffs(
            &state,
            actor,
            &conv.to_string(),
            &format!("?cursor={cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "items": [], "nextCursor": null }));
        assert_eq!(count_interactions(&state).await, before);
    }

    #[tokio::test]
    async fn receipts_page_resolved_readable_tasks() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, _actor_b) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let base = "2026-01-01T00:00:00.000Z";

        let conv = seed_issue_raw(&state, cid, "Chat", base).await;
        mark_conversation(
            &state,
            conv,
            agent,
            &user_a.to_string(),
            0,
            None,
            base,
            base,
        )
        .await;
        let task =
            seed_direct_task(&state, cid, "Task One", &user_a.to_string(), agent, base).await;
        let other_task =
            seed_direct_task(&state, cid, "Other Task", &user_b.to_string(), agent, base).await;

        let private_issue = seed_issue_raw(&state, cid, "CANARYPRIVATE", base).await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private', created_by_user_id = ?, assignee_user_id = ? WHERE id = ?",
            vec![
                user_b.to_string(),
                user_b.to_string(),
                private_issue.to_string(),
            ],
        )
        .await;

        let decided = seed_decision(
            &state,
            cid,
            agent,
            task,
            "Ship?",
            "decided",
            Some("opt-1"),
            Some(&user_a.to_string()),
            Some("2026-01-10T00:00:00.000Z"),
            r#"[{"id":"opt-1","label":"Ship it"},{"id":"opt-2","label":"Hold"}]"#,
            "{}",
            base,
        )
        .await;
        seed_decision_target(&state, decided, task, cid).await;
        let open_decision = seed_decision(
            &state,
            cid,
            agent,
            task,
            "Open one",
            "open",
            None,
            None,
            None,
            r#"[{"id":"opt-1","label":"Ship it"}]"#,
            "{}",
            base,
        )
        .await;
        let targeted_private = seed_decision(
            &state,
            cid,
            agent,
            task,
            "Private target",
            "decided",
            Some("opt-1"),
            Some(&user_a.to_string()),
            Some("2026-01-11T00:00:00.000Z"),
            r#"[{"id":"opt-1","label":"Ship it"}]"#,
            "{}",
            base,
        )
        .await;
        seed_decision_target(&state, targeted_private, private_issue, cid).await;
        let other_decision = seed_decision(
            &state,
            cid,
            agent,
            other_task,
            "Other user decision",
            "decided",
            Some("opt-1"),
            Some(&user_b.to_string()),
            Some("2026-01-14T00:00:00.000Z"),
            r#"[{"id":"opt-1","label":"Ship it"}]"#,
            "{}",
            base,
        )
        .await;

        let interaction = seed_interaction(
            &state,
            cid,
            task,
            "ask_user_questions",
            "answered",
            "{}",
            Some(r#"{"outcome":"resolved","answers":[]}"#),
            Some("2026-01-10T00:00:00.000Z"),
            base,
        )
        .await;
        set_interaction_fields(
            &state,
            interaction,
            None,
            Some(agent),
            None,
            Some(&user_a.to_string()),
        )
        .await;

        let approval = seed_approval(
            &state,
            cid,
            Some(agent),
            "deployment",
            "approved",
            &format!(r#"{{"title":"Deploy","issueId":"{task}"}}"#),
            None,
            Some(&user_a.to_string()),
            Some("2026-01-12T00:00:00.000Z"),
            base,
        )
        .await;
        seed_approval_link(&state, cid, approval, task).await;
        let claiming_private = seed_approval(
            &state,
            cid,
            Some(agent),
            "deployment",
            "approved",
            &format!(r#"{{"issueId":"{private_issue}"}}"#),
            None,
            Some(&user_a.to_string()),
            Some("2026-01-13T00:00:00.000Z"),
            base,
        )
        .await;
        seed_approval_link(&state, cid, claiming_private, task).await;

        let (status, page1, _) =
            call_receipts(&state, actor_a.clone(), &conv.to_string(), "?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{page1}");
        let items1 = page1["items"].as_array().expect("items");
        assert_eq!(items1.len(), 2, "{page1}");
        assert_eq!(items1[0]["id"], format!("approval:{approval}"));
        assert_eq!(items1[0]["sourceKind"], "approval");
        assert_eq!(items1[0]["title"], "Deploy");
        assert_eq!(items1[0]["label"], "Approved");
        assert_eq!(
            items1[0]["action"],
            serde_json::json!({ "outcome": "approved", "detail": null })
        );
        assert_eq!(items1[0]["href"], format!("/AC/approvals/{approval}"));
        assert_eq!(items1[0]["agentName"], "Worker");
        assert_eq!(
            items1[1]["id"],
            format!("issue_thread_interaction:{interaction}")
        );
        assert_eq!(items1[1]["title"], "Task One");
        assert_eq!(items1[1]["label"], "Answers recorded");
        assert_eq!(
            items1[1]["action"],
            serde_json::json!({ "outcome": "answered", "detail": null })
        );
        assert!(page1["nextCursor"].is_string(), "{page1}");

        let cursor = page1["nextCursor"].as_str().expect("cursor").to_owned();
        let (status, page2, text2) = call_receipts(
            &state,
            actor_a.clone(),
            &conv.to_string(),
            &format!("?cursor={cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page2}");
        let items2 = page2["items"].as_array().expect("items");
        assert_eq!(items2.len(), 1, "{page2}");
        assert_eq!(items2[0]["id"], format!("decision:{decided}"));
        assert_eq!(items2[0]["label"], "Ship it");
        assert_eq!(
            items2[0]["action"],
            serde_json::json!({ "outcome": "decided", "detail": "Ship it" })
        );
        assert_eq!(items2[0]["resolvedByUserId"], user_a.to_string());
        assert_eq!(items2[0]["resolvedByAgentId"], Value::Null);
        assert!(
            items2[0]["href"]
                .as_str()
                .expect("href")
                .ends_with(&format!("#decision-{decided}"))
        );
        assert_eq!(page2["nextCursor"], Value::Null);
        assert!(!text2.contains("CANARYPRIVATE"), "{text2}");
        assert!(!text2.contains(&open_decision.to_string()), "{text2}");
        assert!(!text2.contains(&other_decision.to_string()), "{text2}");
        assert!(!text2.contains(&targeted_private.to_string()), "{text2}");
        assert!(!text2.contains(&claiming_private.to_string()), "{text2}");

        let (status, repeat, _) =
            call_receipts(&state, actor_a, &conv.to_string(), "?limit=2").await;
        assert_eq!(status, StatusCode::OK, "{repeat}");
        assert_eq!(repeat, page1);
    }

    #[tokio::test]
    async fn reset_boundary_does_not_hide_current_questions() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, _actor_b) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let owner = user_a.to_string();
        let other = user_b.to_string();

        let conv = seed_issue_raw(&state, cid, "Chat", base).await;
        let boundary = seed_comment_full(
            &state,
            cid,
            conv,
            Some(agent),
            None,
            None,
            "comment",
            None,
            false,
            "2026-02-01T00:00:00.000Z",
        )
        .await;
        mark_conversation(
            &state,
            conv,
            agent,
            &owner,
            1,
            Some(boundary),
            base,
            "2026-02-02T00:00:00.000Z",
        )
        .await;
        let task = seed_direct_task(&state, cid, "Task One", &owner, agent, base).await;
        let closed_task = seed_direct_task(&state, cid, "Closed Task", &owner, agent, base).await;
        sql_exec(
            &state,
            "UPDATE issues SET status = 'done' WHERE id = ?",
            vec![closed_task.to_string()],
        )
        .await;

        let before_reset = seed_interaction(
            &state,
            cid,
            task,
            "ask_user_questions",
            "answered",
            "{}",
            Some(r#"{"outcome":"resolved"}"#),
            Some("2026-01-15T00:00:00.000Z"),
            base,
        )
        .await;
        let after_reset = seed_interaction(
            &state,
            cid,
            task,
            "ask_user_questions",
            "answered",
            "{}",
            Some(r#"{"outcome":"resolved"}"#),
            Some("2026-02-05T00:00:00.000Z"),
            base,
        )
        .await;
        let live_question = seed_interaction(
            &state, cid, task, "ask_user_questions", "pending",
            r#"{"version":1,"questions":[{"id":"q1","prompt":"Pick?","selectionMode":"single","options":[{"id":"a","label":"A"}]}]}"#,
            None, None, "2026-01-10T00:00:00.000Z",
        )
        .await;
        let foreign_question = seed_interaction(
            &state, cid, task, "ask_user_questions", "pending",
            r#"{"version":1,"questions":[{"id":"q1","prompt":"Whose?","selectionMode":"single","options":[{"id":"a","label":"A"}]}]}"#,
            None, None, "2026-01-11T00:00:00.000Z",
        )
        .await;
        set_interaction_fields(
            &state,
            foreign_question,
            None,
            Some(agent),
            Some(&other),
            None,
        )
        .await;
        let terminal_question = seed_interaction(
            &state, cid, closed_task, "ask_user_questions", "pending",
            r#"{"version":1,"questions":[{"id":"q1","prompt":"Late?","selectionMode":"single","options":[{"id":"a","label":"A"}]}]}"#,
            None, None, "2026-01-12T00:00:00.000Z",
        )
        .await;
        set_interaction_fields(&state, terminal_question, None, Some(agent), None, None).await;

        let (status, body, _) = call_receipts(&state, actor_a.clone(), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 1, "{body}");
        assert_eq!(
            items[0]["id"],
            format!("issue_thread_interaction:{after_reset}")
        );

        let (status, body, _) =
            call_questions(&state, actor_a.clone(), &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cards = body.as_array().expect("array");
        assert_eq!(cards.len(), 1, "{body}");
        assert_eq!(
            cards[0]["id"],
            format!("issue_thread_interaction:interaction:{live_question}")
        );

        // Generation > 0 without a verifiable boundary: receipts
        // fail closed, questions stay visible.
        let agent2 = seed_agent(&state, cid, "Worker2").await;
        let conv2 = seed_issue_raw(&state, cid, "Chat two", base).await;
        mark_conversation(
            &state,
            conv2,
            agent2,
            &owner,
            1,
            Some(Uuid::new_v4()),
            base,
            base,
        )
        .await;
        let task3 = seed_direct_task(&state, cid, "Task Three", &owner, agent2, base).await;
        seed_interaction(
            &state,
            cid,
            task3,
            "ask_user_questions",
            "answered",
            "{}",
            Some(r#"{"outcome":"resolved"}"#),
            Some("2026-02-05T00:00:00.000Z"),
            base,
        )
        .await;
        let q3 = seed_interaction(
            &state, cid, task3, "ask_user_questions", "pending",
            r#"{"version":1,"questions":[{"id":"q1","prompt":"Still?","selectionMode":"single","options":[{"id":"a","label":"A"}]}]}"#,
            None, None, base,
        )
        .await;
        let cursor = b64url(&format!(
            r#"{{"at":"2026-02-06T00:00:00.000Z","id":"decision:{}","sort":"newest"}}"#,
            Uuid::new_v4()
        ));
        let (status, body, _) = call_receipts(
            &state,
            actor_a.clone(),
            &conv2.to_string(),
            &format!("?cursor={cursor}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, serde_json::json!({ "items": [], "nextCursor": null }));

        let (status, body, _) = call_questions(&state, actor_a, &conv2.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cards = body.as_array().expect("array");
        assert_eq!(cards.len(), 1, "{body}");
        assert_eq!(
            cards[0]["id"],
            format!("issue_thread_interaction:interaction:{q3}")
        );

        let _ = before_reset;
    }

    #[tokio::test]
    async fn pending_questions_keep_legacy_cards_without_inline_payloads() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let owner = user_a.to_string();

        let conv = seed_issue_raw(&state, cid, "Chat", base).await;
        mark_conversation(&state, conv, agent, &owner, 0, None, base, base).await;
        let task1 = seed_direct_task(&state, cid, "Task One", &owner, agent, base).await;
        let task2 = seed_direct_task(&state, cid, "Task Two", &owner, agent, base).await;

        let valid_payload = r#"{"version":1,"questions":[{"id":"q1","prompt":"Which route should we take?","selectionMode":"single","options":[{"id":"a","label":"Alpha"},{"id":"b","label":"Beta"}]}]}"#;
        let valid = seed_interaction(
            &state,
            cid,
            task1,
            "ask_user_questions",
            "pending",
            valid_payload,
            None,
            None,
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        set_interaction_fields(&state, valid, Some("Pick a route"), Some(agent), None, None).await;

        let legacy_payload = r#"{"version":1,"questions":[{"id":"q1","prompt":"Old prompt?"}]}"#;
        let legacy = seed_interaction(
            &state,
            cid,
            task2,
            "ask_user_questions",
            "pending",
            legacy_payload,
            None,
            None,
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        sql_exec(
            &state,
            "UPDATE issue_thread_interactions SET summary = 'Legacy summary', created_by_user_id = ?, created_by_agent_id = NULL WHERE id = ?",
            vec![owner.clone(), legacy.to_string()],
        )
        .await;

        let (status, body, _) = call_questions(&state, actor_a, &conv.to_string(), "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let cards = body.as_array().expect("array");
        assert_eq!(cards.len(), 2, "{body}");

        // Newest first: the legacy card.
        let legacy_card = &cards[0];
        assert_eq!(
            legacy_card["id"],
            format!("issue_thread_interaction:interaction:{legacy}")
        );
        assert_eq!(legacy_card["interaction"], Value::Null);
        assert_eq!(legacy_card["detail"]["questionCount"], 1);
        assert_eq!(legacy_card["detail"]["firstQuestionText"], "Old prompt?");
        assert_eq!(legacy_card["subject"]["title"], "Legacy summary");
        assert_eq!(legacy_card["subject"]["kind"], "interaction");
        assert_eq!(legacy_card["subject"]["status"], "pending");
        assert_eq!(
            legacy_card["requester"],
            serde_json::json!({ "kind": "user", "id": owner, "name": null })
        );
        assert_eq!(legacy_card["audience"]["reason"], "instigator");
        assert_eq!(legacy_card["audience"]["userId"], owner);
        assert_eq!(
            legacy_card["whyNow"],
            "Questions need answers on an issue thread."
        );
        assert_eq!(legacy_card["severity"], "medium");
        assert_eq!(legacy_card["rank"], 0);
        assert!(
            legacy_card["changeFingerprint"]
                .as_str()
                .expect("fingerprint")
                .ends_with(".me")
        );

        let valid_card = &cards[1];
        assert_eq!(
            valid_card["id"],
            format!("issue_thread_interaction:interaction:{valid}")
        );
        assert_eq!(valid_card["subject"]["title"], "Pick a route");
        assert_eq!(
            valid_card["detail"]["firstQuestionText"],
            "Which route should we take?"
        );
        assert_eq!(valid_card["detail"]["questionCount"], 1);
        assert_eq!(
            valid_card["requester"],
            serde_json::json!({ "kind": "agent", "id": agent.to_string(), "name": "Worker" })
        );
        assert_eq!(valid_card["originAgentName"], "Worker");
        assert_eq!(valid_card["interaction"]["id"], valid.to_string());
        assert_eq!(
            valid_card["interaction"]["payload"]["questions"][0]["prompt"],
            "Which route should we take?"
        );
        assert_eq!(
            valid_card["interaction"]["payload"]["supersedeOnUserComment"],
            false
        );
        let fingerprint = valid_card["changeFingerprint"]
            .as_str()
            .expect("fingerprint");
        assert_eq!(fingerprint.len(), 35);
        assert!(fingerprint.ends_with(".me"));
        assert!(!fingerprint.ends_with(".other"));
    }

    #[tokio::test]
    async fn chat_reads_leave_state_unchanged() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let owner = user_a.to_string();

        let conv = seed_issue_raw(&state, cid, "Chat", base).await;
        mark_conversation(
            &state,
            conv,
            agent,
            &owner,
            0,
            None,
            base,
            "2026-01-09T00:00:00.000Z",
        )
        .await;
        let task = seed_direct_task(&state, cid, "Task One", &owner, agent, base).await;
        seed_comment_full(
            &state,
            cid,
            conv,
            Some(agent),
            None,
            None,
            "comment",
            None,
            false,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        seed_read_state(&state, cid, conv, &owner, "2026-01-03T00:00:00.000Z").await;
        seed_interaction(
            &state, cid, task, "ask_user_questions", "pending",
            r#"{"version":1,"questions":[{"id":"q1","prompt":"Pick?","selectionMode":"single","options":[{"id":"a","label":"A"}]}]}"#,
            None, None, base,
        )
        .await;

        async fn count_rows(state: &AppState, sql: &'static str) -> i64 {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(state.store.pool())
                .await
                .expect("count")
        }
        let snapshot = (
            count_rows(&state, "SELECT COUNT(*) FROM issue_read_states").await,
            count_rows(&state, "SELECT COUNT(*) FROM activity_log").await,
            count_rows(&state, "SELECT COUNT(*) FROM issue_thread_interactions").await,
            count_rows(&state, "SELECT COUNT(*) FROM issue_comments").await,
        );

        let (s1, chats1, _) = call_chats(&state, actor_a.clone(), &cid.to_string()).await;
        let (s2, handoffs1, _) =
            call_handoffs(&state, actor_a.clone(), &conv.to_string(), "").await;
        let (s3, receipts1, _) =
            call_receipts(&state, actor_a.clone(), &conv.to_string(), "").await;
        let (s4, questions1, _) =
            call_questions(&state, actor_a.clone(), &conv.to_string(), "").await;
        assert_eq!(
            (s1, s2, s3, s4),
            (
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK,
                StatusCode::OK
            )
        );

        let (_, chats2, _) = call_chats(&state, actor_a.clone(), &cid.to_string()).await;
        let (_, handoffs2, _) = call_handoffs(&state, actor_a.clone(), &conv.to_string(), "").await;
        let (_, receipts2, _) = call_receipts(&state, actor_a.clone(), &conv.to_string(), "").await;
        let (_, questions2, _) = call_questions(&state, actor_a, &conv.to_string(), "").await;
        assert_eq!(chats1, chats2);
        assert_eq!(handoffs1, handoffs2);
        assert_eq!(receipts1, receipts2);
        assert_eq!(questions1, questions2);

        let after = (
            count_rows(&state, "SELECT COUNT(*) FROM issue_read_states").await,
            count_rows(&state, "SELECT COUNT(*) FROM activity_log").await,
            count_rows(&state, "SELECT COUNT(*) FROM issue_thread_interactions").await,
            count_rows(&state, "SELECT COUNT(*) FROM issue_comments").await,
        );
        assert_eq!(snapshot, after);
        let conv_updated: String = sqlx::query_scalar("SELECT updated_at FROM issues WHERE id = ?")
            .bind(conv.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("conv row");
        assert_eq!(conv_updated, "2026-01-09T00:00:00.000Z");
    }
}
