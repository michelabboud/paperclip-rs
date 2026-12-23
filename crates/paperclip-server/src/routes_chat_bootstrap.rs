//! Task chat bootstrap (W2-08): one combined read per task
//! (issue, documents, work products, comments, facts,
//! activity, runs, interactions, live presence). Authorized
//! once per issue through the W2-05 exposure rule; sections
//! reuse the existing recent-read projections. Attachments
//! stay `[]` until W2-07 binds its reader.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{OriginalUri, Path, Query, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_domain::Issue;
use paperclip_domain::redaction::redact_value;
use serde::Deserialize;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::{
    read_issue_comment_input_facts, read_issue_recent_activity, read_issue_recent_comments,
};
use crate::routes_mcp4::{read_issue_documents, read_issue_interactions};
use crate::routes_work_products::{read_work_products, work_product_read_exposure};
use crate::services::trust_preset::{Exposure, is_low_trust_quarantined};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/issues/chat-bootstrap",
            get(batch_bootstrap),
        )
        .route("/api/issues/{ref}/chat-bootstrap", get(single_bootstrap))
}

const ISSUE_DTOS: &[&str] = &[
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
];

const ACTIVITY_KEYS: &[&str] = &[
    "id",
    "companyId",
    "actorType",
    "actorId",
    "actorName",
    "action",
    "entityType",
    "entityId",
    "agentId",
    "runId",
    "details",
    "createdAt",
];

fn internal_error() -> ApiError {
    ApiError::internal("internal server error")
}

fn issue_not_found() -> ApiError {
    ApiError::not_found("Issue not found")
}

fn internalize(err: ApiError) -> ApiError {
    if err.status() == StatusCode::INTERNAL_SERVER_ERROR {
        err
    } else {
        internal_error()
    }
}

fn json_no_store(value: Value) -> Response {
    let mut response = Json(value).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    response
}

fn is_hyphenated_uuid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// Normalize one requested reference (W2-08): hyphenated UUID
/// lowercased, else uppercase identifier
/// `LETTER[LETTER|DIGIT]*-DIGITS`.
fn normalize_ref(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    if is_hyphenated_uuid(text) {
        return Some(text.to_ascii_lowercase());
    }
    let upper = text.to_ascii_uppercase();
    let (prefix, number) = upper.split_once('-')?;
    if prefix.is_empty()
        || !prefix.as_bytes()[0].is_ascii_alphabetic()
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric())
        || number.is_empty()
        || !number.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(upper)
}

async fn resolve_ref_issue(state: &AppState, normalized: &str) -> Result<Issue, ApiError> {
    state
        .store
        .get_issue_by_ref(normalized)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => issue_not_found(),
            _ => internal_error(),
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BootstrapQuery {
    ids: String,
}

fn bad_ids() -> ApiError {
    ApiError::bad_request(
        "ids must be the only query parameter and contain one to ten comma-separated task UUIDs or identifiers",
    )
}

/// Authorize one resolved issue and build its item, or
/// `Ok(None)` when exposure denies it (batch omission).
async fn authorized_item(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    reference: &str,
) -> Result<Option<Value>, ApiError> {
    // Run-identity D10: the converged `issue:read` rule gates
    // the whole bundle conjunctively with the existing
    // work-product exposure gate; batch omission (200 with
    // the item left out) is preserved on deny.
    match crate::routes_issues::issue_read_allowed(state, actor, issue).await {
        Ok(true) => {}
        Ok(false) => return Ok(None),
        Err(err) if err.status() == StatusCode::INTERNAL_SERVER_ERROR => return Err(err),
        Err(_) => return Ok(None),
    }
    let exposure = match work_product_read_exposure(state, actor, issue).await {
        Ok(exposure) => exposure,
        Err(err) if err.status() == StatusCode::INTERNAL_SERVER_ERROR => return Err(err),
        Err(_) => return Ok(None),
    };
    let item = read_chat_bootstrap_item(state, actor, issue, exposure, reference).await?;
    Ok(Some(item))
}

/// `GET /api/companies/{cid}/issues/chat-bootstrap?ids=…`
async fn batch_bootstrap(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    OriginalUri(uri): OriginalUri,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let concealed = || ApiError::not_found("resource not found");
    let company_id = Uuid::parse_str(&cid).map_err(|_| concealed())?;
    state
        .store
        .get_company(company_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => concealed(),
            _ => internal_error(),
        })?;
    if !actor.can_access_company(company_id) {
        return Err(concealed());
    }
    let query = Query::<BootstrapQuery>::try_from_uri(&uri).map_err(|_| bad_ids())?;
    let mut normalized_refs: Vec<String> = Vec::new();
    let mut seen_refs: HashSet<String> = HashSet::new();
    for part in query.0.ids.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let normalized = normalize_ref(trimmed).ok_or_else(bad_ids)?;
        if seen_refs.insert(normalized.clone()) {
            normalized_refs.push(normalized);
        }
    }
    if normalized_refs.is_empty() || normalized_refs.len() > 10 {
        return Err(bad_ids());
    }
    let mut items: Vec<Value> = Vec::new();
    let mut by_issue: HashMap<Uuid, Option<Value>> = HashMap::new();
    for reference in &normalized_refs {
        let issue = match resolve_ref_issue(&state, reference).await {
            Ok(issue) => issue,
            Err(err) if err.status() == StatusCode::NOT_FOUND => continue,
            Err(err) => return Err(err),
        };
        if issue.company_id != company_id {
            continue;
        }
        if let Some(cached) = by_issue.get(&issue.id) {
            if let Some(item) = cached {
                let mut alias_item = item.clone();
                if let Some(obj) = alias_item.as_object_mut() {
                    obj.insert("ref".to_owned(), Value::String(reference.clone()));
                }
                items.push(alias_item);
            }
            continue;
        }
        match authorized_item(&state, &actor, &issue, reference).await? {
            Some(item) => {
                by_issue.insert(issue.id, Some(item.clone()));
                items.push(item);
            }
            None => {
                by_issue.insert(issue.id, None);
            }
        }
    }
    Ok(json_no_store(
        serde_json::json!({ "items": Value::Array(items) }),
    ))
}

/// `GET /api/issues/{ref}/chat-bootstrap`: unauthorized
/// access answers 401 before ref validation (plan pin);
/// query parameters are ignored.
async fn single_bootstrap(
    State(state): State<AppState>,
    actor: Actor,
    Path(reference): Path<String>,
) -> Result<Response, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let normalized = normalize_ref(&reference).ok_or_else(issue_not_found)?;
    let issue = resolve_ref_issue(&state, &normalized).await?;
    // Run-identity D10: converged `issue:read` gate
    // conjunctive with the exposure gate below; deny is the
    // same concealed 404 as every other unauthorized read.
    if !crate::routes_issues::issue_read_allowed(&state, &actor, &issue).await? {
        return Err(issue_not_found());
    }
    let exposure = work_product_read_exposure(&state, &actor, &issue)
        .await
        .map_err(|err| {
            if err.status() == StatusCode::INTERNAL_SERVER_ERROR {
                err
            } else {
                issue_not_found()
            }
        })?;
    let item = read_chat_bootstrap_item(&state, &actor, &issue, exposure, &normalized).await?;
    // Re-assert the literal normalized ref on the single item.
    let mut item = item;
    if let Some(obj) = item.as_object_mut() {
        obj.insert("ref".to_owned(), Value::String(normalized));
    }
    Ok(json_no_store(item))
}

fn legacy_plan_document(description: Option<&str>) -> Value {
    let Some(description) = description else {
        return Value::Null;
    };
    let lower = description.to_lowercase();
    let mut search_from = 0usize;
    loop {
        let Some(open_rel) = lower[search_from..].find("<plan>") else {
            return Value::Null;
        };
        let open = search_from + open_rel + "<plan>".len();
        let Some(close_rel) = lower[open..].find("</plan>") else {
            return Value::Null;
        };
        let close = open + close_rel;
        let inner = description[open..close].trim();
        if !inner.is_empty() {
            return serde_json::json!({
                "key": "plan",
                "body": inner,
                "source": "issue_description",
            });
        }
        search_from = close + "</plan>".len();
    }
}

fn ensure_activity_keys(row: &mut Value, company_id: Uuid) {
    if let Some(obj) = row.as_object_mut() {
        if !obj.contains_key("companyId") {
            obj.insert(
                "companyId".to_owned(),
                Value::String(company_id.to_string()),
            );
        }
        for key in ACTIVITY_KEYS {
            obj.entry(*key).or_insert(Value::Null);
        }
    }
}

fn mask_activity_rows(rows: Vec<Value>, company_id: Uuid, exposure: Exposure) -> Vec<Value> {
    rows.into_iter()
        .map(|mut row| {
            ensure_activity_keys(&mut row, company_id);
            let mut row = redact_value(&row);
            if exposure == Exposure::Redact
                && let Some(obj) = row.as_object_mut()
            {
                obj.insert("details".to_owned(), Value::Null);
            }
            row
        })
        .collect()
}

/// Scoped recent runs (W2-08): drop union rows not bound to
/// this issue; rerun wide once when filtering discarded a
/// row, then take two. Redacted readers lose `error`.
async fn read_recent_runs(
    state: &AppState,
    issue: &Issue,
    exposure: Exposure,
) -> Result<Vec<Value>, ApiError> {
    let issue_text = issue.id.to_string();
    let scoped = |rows: Vec<Value>| -> Vec<Value> {
        rows.into_iter()
            .filter(|row| row.get("issueId").and_then(Value::as_str) == Some(issue_text.as_str()))
            .collect()
    };
    let first = state
        .store
        .runs_for_issue(issue.company_id, issue.id, &ReadScope::System, 2, &[])
        .await
        .map_err(|_| internal_error())?;
    let kept = scoped(first.clone());
    let rows = if kept.len() < first.len() {
        let wide = state
            .store
            .runs_for_issue(issue.company_id, issue.id, &ReadScope::System, 200, &[])
            .await
            .map_err(|_| internal_error())?;
        scoped(wide).into_iter().take(2).collect::<Vec<Value>>()
    } else {
        kept
    };
    Ok(rows
        .into_iter()
        .map(|row| {
            let mut row = redact_value(&row);
            if exposure == Exposure::Redact
                && let Some(obj) = row.as_object_mut()
            {
                obj.insert("error".to_owned(), Value::Null);
            }
            row
        })
        .collect())
}

/// One bootstrap item for an already-authorized issue.
/// Section store errors normalize to 500 `internal server
/// error` (plan step 1).
async fn read_chat_bootstrap_item(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    exposure: Exposure,
    reference: &str,
) -> Result<Value, ApiError> {
    let quarantined = is_low_trust_quarantined(issue.source_trust.as_ref());
    // Issue DTO with explicit nulls + document/product sections.
    let mut issue_value = serde_json::to_value(issue).map_err(|_| internal_error())?;
    crate::services::authorization::redact_issue_references(
        &state.store,
        actor,
        issue.company_id,
        std::slice::from_mut(&mut issue_value),
    )
    .await
    .map_err(internalize)?;
    let Some(issue_obj) = issue_value.as_object_mut() else {
        return Err(internal_error());
    };
    for key in ISSUE_DTOS {
        issue_obj.entry(*key).or_insert(Value::Null);
    }
    if quarantined {
        issue_obj.insert("title".to_owned(), Value::Null);
        issue_obj.insert("description".to_owned(), Value::Null);
    }
    let documents = read_issue_documents(state, issue, exposure, false)
        .await
        .map_err(internalize)?;
    let plan_document = documents
        .iter()
        .find(|doc| doc.get("key").and_then(Value::as_str) == Some("plan"))
        .cloned()
        .unwrap_or(Value::Null);
    let summaries: Vec<Value> = documents
        .iter()
        .map(|doc| {
            let mut summary = doc.clone();
            if let Some(obj) = summary.as_object_mut() {
                obj.insert("body".to_owned(), Value::Null);
            }
            summary
        })
        .collect();
    let legacy = if plan_document.is_null() && !quarantined {
        legacy_plan_document(issue.description.as_deref())
    } else {
        Value::Null
    };
    let products = read_work_products(state, actor, issue, exposure)
        .await
        .map_err(internalize)?;
    issue_obj.insert("planDocument".to_owned(), plan_document);
    issue_obj.insert("documentSummaries".to_owned(), Value::Array(summaries));
    issue_obj.insert("legacyPlanDocument".to_owned(), legacy);
    issue_obj.insert("workProducts".to_owned(), Value::Array(products));
    issue_obj.insert("channelPath".to_owned(), Value::Null);

    // Recent comments (+ bootstrap-only null insertions).
    let mut recent_comments = read_issue_recent_comments(state, issue, exposure)
        .await
        .map_err(internalize)?;
    if let Some(obj) = recent_comments.as_object_mut() {
        obj.entry("oldestCommentId").or_insert(Value::Null);
        if let Some(comments) = obj.get_mut("comments").and_then(Value::as_array_mut) {
            for comment in comments.iter_mut() {
                if let Some(comment_obj) = comment.as_object_mut() {
                    comment_obj.entry("presentation").or_insert(Value::Null);
                    comment_obj.entry("metadata").or_insert(Value::Null);
                }
            }
        }
    }

    // Comment-input facts over sorted distinct comment ids.
    let mut fact_ids: Vec<Uuid> = Vec::new();
    if let Some(comments) = recent_comments.get("comments").and_then(Value::as_array) {
        let mut seen: HashSet<Uuid> = HashSet::new();
        let mut parsed: Vec<Uuid> = comments
            .iter()
            .filter_map(|comment| {
                comment
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|text| Uuid::parse_str(text).ok())
            })
            .filter(|id| seen.insert(*id))
            .collect();
        parsed.sort_by_key(|id| id.to_string());
        fact_ids = parsed;
    }
    let fact_rows = read_issue_comment_input_facts(state, issue, &fact_ids)
        .await
        .map_err(internalize)?;
    let comment_input_facts = mask_activity_rows(fact_rows, issue.company_id, exposure);

    // Recent activity (latest 50).
    let activity_rows = read_issue_recent_activity(state, actor, issue, 50)
        .await
        .map_err(internalize)?;
    let recent_activity = mask_activity_rows(activity_rows, issue.company_id, exposure);

    // Recent runs (scoped, top two).
    let recent_runs = read_recent_runs(state, issue, exposure).await?;

    // Interactions (redacted readers get none).
    let interactions: Vec<Value> = if exposure == Exposure::Redact {
        Vec::new()
    } else {
        let rows = read_issue_interactions(state, issue)
            .await
            .map_err(internalize)?;
        rows.iter().map(redact_value).collect()
    };

    // Live presence + active run selection.
    let mut live_runs = state
        .store
        .list_issue_live_runs(issue.company_id, issue.id)
        .await
        .map_err(|_| internal_error())?;
    let active_run = select_active_run(issue, &live_runs).cloned();
    if exposure == Exposure::Redact {
        for run in live_runs.iter_mut() {
            if let Some(obj) = run.as_object_mut() {
                obj.insert("triggerDetail".to_owned(), Value::Null);
                obj.insert("wakeupRequestId".to_owned(), Value::Null);
            }
        }
    }
    let active_run = active_run.map(|mut run| {
        if exposure == Exposure::Redact
            && let Some(obj) = run.as_object_mut()
        {
            obj.insert("triggerDetail".to_owned(), Value::Null);
            obj.insert("wakeupRequestId".to_owned(), Value::Null);
        }
        run
    });

    let mut item = Map::new();
    item.insert("ref".to_owned(), Value::String(reference.to_owned()));
    item.insert("issue".to_owned(), issue_value);
    item.insert("recentComments".to_owned(), recent_comments);
    item.insert(
        "commentInputFacts".to_owned(),
        Value::Array(comment_input_facts),
    );
    item.insert("recentActivity".to_owned(), Value::Array(recent_activity));
    item.insert("recentRuns".to_owned(), Value::Array(recent_runs));
    item.insert("interactions".to_owned(), Value::Array(interactions));
    item.insert("attachments".to_owned(), Value::Array(Vec::new()));
    item.insert("liveRuns".to_owned(), Value::Array(live_runs));
    item.insert("activeRun".to_owned(), active_run.unwrap_or(Value::Null));
    Ok(Value::Object(item))
}

fn select_active_run<'a>(issue: &Issue, live_runs: &'a [Value]) -> Option<&'a Value> {
    if let Some(execution_run_id) = issue.execution_run_id {
        let wanted = execution_run_id.to_string();
        if let Some(found) = live_runs
            .iter()
            .find(|run| run.get("id").and_then(Value::as_str) == Some(wanted.as_str()))
        {
            return Some(found);
        }
        // Stale pointer: fall through to the assignee fallback.
    }
    let in_progress = serde_json::to_value(issue.status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        == Some("in_progress".to_owned());
    if !in_progress {
        return None;
    }
    let assignee = issue.assignee_agent_id?;
    let wanted = assignee.to_string();
    live_runs
        .iter()
        .find(|run| run.get("agentId").and_then(Value::as_str) == Some(wanted.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::{ConnectInfo, OriginalUri};
    use axum::http::{HeaderMap, Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-chat-bootstrap-test-{}-{}",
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

    fn viewer_actor(user_id: Uuid, cid: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: crate::auth::BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![cid],
            read_only_companies: vec![cid],
            read_only: true,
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

    async fn seed_issue_full(
        state: &AppState,
        cid: Uuid,
        title: &str,
        description: Option<&str>,
        assignee: Option<Uuid>,
        status: &str,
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
                    description: description.map(str::to_owned),
                    priority: IssuePriority::Medium,
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sql_exec(
            state,
            "UPDATE issues SET created_at = ?, updated_at = ?, visibility = 'open', status = ? WHERE id = ?",
            vec![
                at.to_owned(),
                at.to_owned(),
                status.to_owned(),
                issue.id.to_string(),
            ],
        )
        .await;
        issue.id
    }

    async fn mark_conversation_for_test(
        state: &AppState,
        issue_id: Uuid,
        agent_id: Uuid,
        user_id: &str,
    ) {
        sql_exec(
            state,
            "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = ? WHERE id = ?",
            vec![
                agent_id.to_string(),
                user_id.to_owned(),
                issue_id.to_string(),
            ],
        )
        .await;
    }

    async fn seed_comment(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        author_agent: Option<Uuid>,
        author_user: Option<&str>,
        body: &str,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, author_agent_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(issue_id.to_string());
        query = query.bind(author_user.map(str::to_owned));
        query = query.bind(author_agent.map(|v| v.to_string()));
        query = query.bind(body.to_owned());
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("comment");
        id
    }

    async fn seed_activity(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        action: &str,
        details: &str,
        run_id: Option<Uuid>,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO activity_log \
                 (id, company_id, actor_type, actor_id, action, entity_type, entity_id, run_id, details, created_at) \
             VALUES (?, ?, 'system', 'system', ?, 'issue', ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(action.to_owned());
        query = query.bind(issue_id.to_string());
        query = query.bind(run_id.map(|v| v.to_string()));
        query = query.bind(details.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("activity");
        id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        status: &str,
        error: Option<&str>,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, invocation_source, error, started_at, finished_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, 'manual', ?, ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(agent_id.to_string());
        query = query.bind(issue_id.map(|v| v.to_string()));
        query = query.bind(status.to_owned());
        query = query.bind(error.map(str::to_owned));
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("run");
        id
    }

    async fn seed_document(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        key: &str,
        title: &str,
        body: &str,
        at: &str,
    ) -> Uuid {
        let doc_id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO documents \
                 (id, company_id, title, format, latest_body, latest_revision_id, latest_revision_number, created_at, updated_at) \
             VALUES (?, ?, ?, 'markdown', ?, NULL, 1, ?, ?)",
            vec![
                doc_id.to_string(),
                cid.to_string(),
                title.to_owned(),
                body.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
        sql_exec(
            state,
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                doc_id.to_string(),
                key.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
        doc_id
    }

    async fn seed_work_product(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        metadata: &str,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_work_products \
                 (id, company_id, issue_id, type, provider, title, status, review_state, is_primary, health_status, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, 'artifact', 'paperclip', 'Deliverable', 'active', 'none', 0, 'unknown', ?, ?, ?)",
            vec![
                id.to_string(),
                cid.to_string(),
                issue_id.to_string(),
                metadata.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
        id
    }

    async fn seed_interaction(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        payload: &str,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO issue_thread_interactions \
                 (id, company_id, issue_id, kind, status, payload, created_at, updated_at) \
             VALUES (?, ?, ?, 'ask_user_questions', 'pending', ?, ?, ?)",
            vec![
                id.to_string(),
                cid.to_string(),
                issue_id.to_string(),
                payload.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
        id
    }

    async fn decode(result: Result<Response, ApiError>) -> (StatusCode, HeaderMap, Value, String) {
        let response = match result {
            Ok(resp) => resp,
            Err(err) => err.into_response(),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, headers, value, text)
    }

    fn uri_for(target: &str) -> OriginalUri {
        OriginalUri(target.parse::<axum::http::Uri>().expect("uri"))
    }

    async fn call_single(
        state: &AppState,
        actor: Actor,
        reference: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        decode(single_bootstrap(State(state.clone()), actor, Path(reference.to_owned())).await)
            .await
    }

    async fn call_batch(
        state: &AppState,
        actor: Actor,
        cid: &str,
        query: &str,
    ) -> (StatusCode, HeaderMap, Value, String) {
        let target = format!("/api/companies/{cid}/issues/chat-bootstrap{query}");
        decode(
            batch_bootstrap(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                uri_for(&target),
            )
            .await,
        )
        .await
    }

    async fn identifier_of(state: &AppState, issue_id: Uuid) -> String {
        state
            .store
            .get_issue(issue_id)
            .await
            .expect("issue")
            .identifier
            .expect("identifier")
    }

    async fn activity_count(state: &AppState) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity_log")
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn batch_normalizes_order_and_aliases() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue1 = seed_issue_full(&state, cid, "One", None, Some(agent), "todo", base).await;
        let issue2 = seed_issue_full(&state, cid, "Two", None, Some(agent), "todo", base).await;
        let ident1 = identifier_of(&state, issue1).await;
        let ident2 = identifier_of(&state, issue2).await;

        // Mixed case, blanks, repeats, UUID+identifier alias.
        let query = format!(
            "?ids=%20{},{},{}%20,,%20{},{}",
            issue1.to_string().to_uppercase(),
            ident1.to_lowercase(),
            issue1,
            ident2.to_lowercase(),
            issue2.to_string().to_uppercase(),
        );
        let (status, headers, body, _) =
            call_batch(&state, actor_a.clone(), &cid.to_string(), &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let items = body["items"].as_array().expect("items");
        assert_eq!(items.len(), 4, "{body}");
        assert_eq!(items[0]["ref"], issue1.to_string());
        assert_eq!(items[1]["ref"], ident1);
        assert_eq!(items[2]["ref"], ident2);
        assert_eq!(items[3]["ref"], issue2.to_string());
        assert_eq!(items[0]["issue"]["id"], issue1.to_string());
        assert_eq!(items[1]["issue"]["id"], issue1.to_string());
        let mut alias0 = items[0].clone();
        let mut alias1 = items[1].clone();
        alias0.as_object_mut().expect("obj").remove("ref");
        alias1.as_object_mut().expect("obj").remove("ref");
        assert_eq!(alias0, alias1);

        // Ten unique refs pass.
        let mut refs: Vec<String> = Vec::new();
        for index in 0..10 {
            let id = seed_issue_full(
                &state,
                cid,
                &format!("Bulk {index}"),
                None,
                Some(agent),
                "todo",
                base,
            )
            .await;
            refs.push(id.to_string());
        }
        let query = format!("?ids={}", refs.join(","));
        let (status, _, body, _) = call_batch(&state, actor_a, &cid.to_string(), &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["items"].as_array().expect("items").len(), 10);
    }

    #[tokio::test]
    async fn bootstrap_query_rejects_invalid_input() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue_full(
            &state,
            cid,
            "Task",
            None,
            Some(agent),
            "todo",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let cid_text = cid.to_string();
        let expected = "ids must be the only query parameter and contain one to ten comma-separated task UUIDs or identifiers";

        let eleven: Vec<String> = (0..11).map(|_| Uuid::new_v4().to_string()).collect();
        let cases: Vec<String> = vec![
            "".to_owned(),
            "?ids=".to_owned(),
            format!("?ids={}", eleven.join(",")),
            format!("?ids={}&ids={}", issue, issue),
            format!("?ids={}&extra=1", issue),
            "?ids=1bad-1".to_owned(),
            "?ids=AC-".to_owned(),
            "?ids=-12".to_owned(),
        ];
        for query in &cases {
            let (status, _, body, _) = call_batch(&state, actor_a.clone(), &cid_text, query).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}");
            assert_eq!(body["error"], expected, "{query}");
        }

        for reference in ["!!!", "1bad-1", "AC-", "-9", ""] {
            let (status, _, body, _) = call_single(&state, actor_a.clone(), reference).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{reference} {body}");
            assert_eq!(body["error"], "Issue not found", "{reference}");
        }

        // Anonymous single answers 401 before ref validation.
        let (status, _, body, _) = call_single(&state, Actor::None, "!!!").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        // Single ignores query params (direct call has none).
        let (status, _, body, _) = call_single(&state, actor_a, &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ref"], issue.to_string());
    }

    #[tokio::test]
    async fn bootstrap_respects_company_roles_and_private_chat_owner() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_full(&state, cid, "Task", None, Some(agent), "todo", base).await;
        let chat_a = seed_issue_full(&state, cid, "Chat A", None, Some(agent), "todo", base).await;
        mark_conversation_for_test(&state, chat_a, agent, &user_a.to_string()).await;
        let chat_local =
            seed_issue_full(&state, cid, "Chat local", None, Some(agent), "todo", base).await;
        mark_conversation_for_test(&state, chat_local, agent, "local-board").await;

        // Anonymous: 401 on both routes.
        let (status, _, body, _) = call_single(&state, Actor::None, &issue.to_string()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        let (status, _, body, _) =
            call_batch(&state, Actor::None, &cid.to_string(), "?ids=x").await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

        // Foreign agent: batch company concealed, single 404.
        let (status, _, body, _) = call_batch(
            &state,
            agent_actor(foreign_agent, other_cid),
            &cid.to_string(),
            &format!("?ids={issue}"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");
        let (status, _, body, _) = call_single(
            &state,
            agent_actor(foreign_agent, other_cid),
            &issue.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Issue not found");

        // Same-company agent reads the task.
        let (status, _, body, _) =
            call_single(&state, agent_actor(agent, cid), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Viewer and member read; admin reads tasks.
        let viewer = viewer_actor(user_b, cid);
        let (status, _, body, _) = call_single(&state, viewer, &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, body, _) = call_single(&state, admin.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        // Private chats: owner only.
        let (status, _, body, _) = call_single(&state, actor_b.clone(), &chat_a.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, _, body, _) = call_single(&state, admin.clone(), &chat_a.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        let (status, _, body, _) = call_single(&state, actor_a.clone(), &chat_a.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, body, _) =
            call_single(&state, local_board_actor(), &chat_local.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, _, body, _) =
            call_single(&state, local_board_actor(), &chat_a.to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        // Batch omits the hidden chat for B.
        let query = format!("?ids={issue},{chat_a},{chat_local}");
        let (status, _, body, _) = call_batch(&state, actor_b, &cid.to_string(), &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let refs: Vec<String> = body["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|item| item["ref"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(refs, vec![issue.to_string()]);
    }

    #[tokio::test]
    async fn bootstrap_auth_rejects_unrecognized_bearer() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue_full(
            &state,
            cid,
            "Task",
            None,
            Some(agent),
            "todo",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let app = crate::app(state);
        for uri in [
            format!("/api/companies/{cid}/issues/chat-bootstrap?ids={issue}"),
            format!("/api/issues/{issue}/chat-bootstrap"),
        ] {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(uri.as_str())
                .header("host", "localhost")
                .header("authorization", "Bearer definitely-not-a-key")
                .body(Body::empty())
                .expect("request");
            req.extensions_mut().insert(ConnectInfo(peer(13)));
            let response = app.clone().oneshot(req).await.expect("oneshot");
            assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "{uri}");
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .expect("bytes");
            let text = String::from_utf8_lossy(&bytes).into_owned();
            assert!(text.contains("invalid key"), "{uri} {text}");
        }
    }

    #[tokio::test]
    async fn bootstrap_matches_existing_recent_projections() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";

        // Ordinary task: blank description, first+latest human,
        // seven agent comments (take 4), facts, 51 activity
        // events, 3 completed direct runs + 1 unbound newest.
        let issue = seed_issue_full(
            &state,
            cid,
            "Ordinary",
            None,
            Some(agent),
            "in_progress",
            base,
        )
        .await;
        let first_human = seed_comment(
            &state,
            cid,
            issue,
            None,
            Some(&user_a.to_string()),
            "first",
            "2026-01-01T01:00:00.000Z",
        )
        .await;
        let mut agent_comment_ids: Vec<Uuid> = Vec::new();
        for index in 0..7 {
            let id = seed_comment(
                &state,
                cid,
                issue,
                Some(agent),
                None,
                &format!("agent {index}"),
                &format!("2026-01-02T0{index}:00:00.000Z"),
            )
            .await;
            agent_comment_ids.push(id);
        }
        let latest_human = seed_comment(
            &state,
            cid,
            issue,
            None,
            Some(&user_a.to_string()),
            "latest human",
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        seed_activity(
            &state,
            cid,
            issue,
            "issue.comment_added",
            &format!(r#"{{"commentId":"{first_human}","duplicate":true}}"#),
            None,
            "2026-01-01T00:30:00.000Z",
        )
        .await;
        seed_activity(
            &state,
            cid,
            issue,
            "issue.comment_added",
            &format!(r#"{{"commentId":"{first_human}"}}"#),
            None,
            "2026-01-01T02:00:00.000Z",
        )
        .await;
        seed_activity(
            &state,
            cid,
            issue,
            "issue.comment_added",
            &format!(r#"{{"commentId":"{first_human}"}}"#),
            None,
            "2026-01-01T03:00:00.000Z",
        )
        .await;
        for index in 0..48 {
            seed_activity(
                &state,
                cid,
                issue,
                "issue.updated",
                "{}",
                None,
                &format!("2026-02-01T00:{index:02}:00.000Z"),
            )
            .await;
        }
        let run_old = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "succeeded",
            None,
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let run_mid = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "failed",
            Some("boom"),
            "2026-01-06T00:00:00.000Z",
        )
        .await;
        let run_new = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "succeeded",
            None,
            "2026-01-07T00:00:00.000Z",
        )
        .await;
        let unbound_newest = seed_run(
            &state,
            cid,
            agent,
            None,
            "failed",
            Some("unbound"),
            "2026-01-08T00:00:00.000Z",
        )
        .await;
        seed_activity(
            &state,
            cid,
            issue,
            "issue.updated",
            "{}",
            Some(unbound_newest),
            "2026-01-08T01:00:00.000Z",
        )
        .await;
        seed_document(&state, cid, issue, "plan", "Plan", "# Plan body", base).await;
        seed_document(&state, cid, issue, "notes", "Notes", "notes body", base).await;
        seed_document(
            &state,
            cid,
            issue,
            "continuation-summary",
            "Sys",
            "sys",
            base,
        )
        .await;
        seed_work_product(&state, cid, issue, r#"{"attachmentId":"x"}"#, base).await;

        let (status, _, item, _) = call_single(&state, actor_a.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        for key in [
            "ref",
            "issue",
            "recentComments",
            "commentInputFacts",
            "recentActivity",
            "recentRuns",
            "interactions",
            "attachments",
            "liveRuns",
            "activeRun",
        ] {
            assert!(item.get(key).is_some(), "missing {key}: {item}");
        }
        let comments = item["recentComments"]["comments"]
            .as_array()
            .expect("comments");
        // Existing ordinary-branch projection: [first,
        // latest-human, newest agent comments].
        assert_eq!(comments.len(), 5, "{item}");
        assert_eq!(comments[0]["id"], first_human.to_string());
        assert_eq!(comments[1]["id"], latest_human.to_string());
        assert_eq!(comments[2]["id"], agent_comment_ids[6].to_string());
        assert_eq!(
            item["recentComments"]["latestCommentId"],
            latest_human.to_string()
        );
        assert_eq!(item["recentComments"]["oldestCommentId"], Value::Null);
        assert_eq!(comments[0]["presentation"], Value::Null);
        assert_eq!(comments[0]["metadata"], Value::Null);

        let facts = item["commentInputFacts"].as_array().expect("facts");
        assert_eq!(facts.len(), 1, "{item}");
        assert_eq!(facts[0]["createdAt"], "2026-01-01T02:00:00.000Z");
        assert_eq!(facts[0]["companyId"], cid.to_string());
        assert_eq!(facts[0]["actorName"], Value::Null);

        assert_eq!(
            item["recentActivity"].as_array().expect("activity").len(),
            50
        );
        let runs = item["recentRuns"].as_array().expect("runs");
        assert_eq!(runs.len(), 2, "{item}");
        assert_eq!(runs[0]["id"], run_new.to_string());
        assert_eq!(runs[1]["id"], run_mid.to_string());
        assert!(
            runs.iter()
                .all(|run| run["id"] != unbound_newest.to_string())
        );
        assert!(!item.to_string().contains(&run_old.to_string()));

        assert_eq!(item["issue"]["planDocument"]["body"], "# Plan body");
        let summaries = item["issue"]["documentSummaries"]
            .as_array()
            .expect("summaries");
        assert_eq!(summaries.len(), 2, "{item}");
        assert!(summaries.iter().all(|doc| doc["body"] == Value::Null));
        assert_eq!(item["issue"]["legacyPlanDocument"], Value::Null);
        assert_eq!(
            item["issue"]["workProducts"]
                .as_array()
                .expect("products")
                .len(),
            1
        );
        assert_eq!(item["issue"]["channelPath"], Value::Null);
        assert_eq!(item["attachments"], serde_json::json!([]));

        // Conversation: 21 comments -> newest 20, oldest set.
        let chat = seed_issue_full(&state, cid, "Chat", None, Some(agent), "todo", base).await;
        mark_conversation_for_test(&state, chat, agent, &user_a.to_string()).await;
        let mut chat_ids: Vec<Uuid> = Vec::new();
        for index in 0..21 {
            chat_ids.push(
                seed_comment(
                    &state,
                    cid,
                    chat,
                    Some(agent),
                    None,
                    &format!("chat {index}"),
                    &format!("2026-03-01T00:{index:02}:00.000Z"),
                )
                .await,
            );
        }
        let (status, _, item, _) = call_single(&state, actor_a, &chat.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        let comments = item["recentComments"]["comments"]
            .as_array()
            .expect("comments");
        assert_eq!(comments.len(), 20, "{item}");
        assert_eq!(item["recentComments"]["hasMore"], true);
        assert_eq!(
            item["recentComments"]["oldestCommentId"],
            chat_ids[1].to_string()
        );
        assert_eq!(
            item["recentComments"]["latestCommentId"],
            chat_ids[20].to_string()
        );
    }

    #[tokio::test]
    async fn bootstrap_live_presence_ignores_foreign_or_old_runs() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "assignee").await;
        let other_agent = seed_agent(&state, cid, "other").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue =
            seed_issue_full(&state, cid, "Live", None, Some(agent), "in_progress", base).await;
        let other_issue =
            seed_issue_full(&state, cid, "Other", None, Some(other_agent), "todo", base).await;
        let queued = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "queued",
            None,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let running = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "running",
            None,
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        let foreign = seed_run(
            &state,
            cid,
            other_agent,
            Some(other_issue),
            "running",
            None,
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        let completed = seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "succeeded",
            None,
            "2026-01-05T00:00:00.000Z",
        )
        .await;

        // Stale execution pointer (completed run): assignee
        // fallback picks the newest scoped live row.
        sql_exec(
            &state,
            "UPDATE issues SET execution_run_id = ? WHERE id = ?",
            vec![completed.to_string(), issue.to_string()],
        )
        .await;
        let (status, _, item, _) = call_single(&state, actor_a.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        let live = item["liveRuns"].as_array().expect("live");
        assert_eq!(live.len(), 2, "{item}");
        assert_eq!(live[0]["id"], running.to_string());
        assert_eq!(live[1]["id"], queued.to_string());
        assert_eq!(live[0]["agentName"], "assignee");
        assert_eq!(live[0]["runtimeMode"], Value::Null);
        assert_eq!(live[0]["execution"], Value::Null);
        assert_eq!(item["activeRun"]["id"], running.to_string());
        assert!(!item.to_string().contains(&foreign.to_string()));

        // Valid execution pointer wins over the fallback.
        sql_exec(
            &state,
            "UPDATE issues SET execution_run_id = ? WHERE id = ?",
            vec![queued.to_string(), issue.to_string()],
        )
        .await;
        let (status, _, item, _) = call_single(&state, actor_a.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item["activeRun"]["id"], queued.to_string());

        // Not in progress + no execution pointer: null active.
        sql_exec(
            &state,
            "UPDATE issues SET execution_run_id = NULL, status = 'todo' WHERE id = ?",
            vec![issue.to_string()],
        )
        .await;
        let (status, _, item, _) = call_single(&state, actor_a, &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item["activeRun"], Value::Null);
        assert_eq!(item["liveRuns"].as_array().expect("live").len(), 2);
    }

    #[tokio::test]
    async fn bootstrap_preserves_reader_trust_boundaries() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let base = "2026-01-01T00:00:00.000Z";
        let issue = seed_issue_full(
            &state,
            cid,
            "SecretTitle",
            Some("body <plan>hidden plan</plan> tail"),
            Some(agent),
            "todo",
            base,
        )
        .await;
        sql_exec(
            &state,
            "UPDATE issues SET source_trust = ? WHERE id = ?",
            vec![
                r#"{"preset":"low_trust_review","disposition":"quarantined"}"#.to_owned(),
                issue.to_string(),
            ],
        )
        .await;
        seed_interaction(&state, cid, issue, r#"{"secret":"CANARYSECRET"}"#, base).await;
        seed_activity(
            &state,
            cid,
            issue,
            "issue.updated",
            r#"{"note":"CANARYACT"}"#,
            None,
            base,
        )
        .await;
        seed_run(
            &state,
            cid,
            agent,
            Some(issue),
            "failed",
            Some("CANARYERR"),
            base,
        )
        .await;

        // Board (raw exposure): quarantined issue fields are
        // nulled and no legacy plan is derived.
        let (status, _, item, text) =
            call_single(&state, actor_a.clone(), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item["issue"]["title"], Value::Null);
        assert_eq!(item["issue"]["description"], Value::Null);
        assert_eq!(item["issue"]["legacyPlanDocument"], Value::Null);
        assert!(!text.contains("SecretTitle"), "{text}");
        assert!(text.contains("***REDACTED***"), "{text}");
        assert!(!text.contains("CANARYSECRET"), "{text}");

        // Standard agent (redacted): interactions withheld,
        // activity details and run errors nulled.
        let (status, _, item, text) =
            call_single(&state, agent_actor(agent, cid), &issue.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{item}");
        assert_eq!(item["interactions"], serde_json::json!([]));
        assert!(!text.contains("CANARYSECRET"), "{text}");
        assert!(!text.contains("CANARYACT"), "{text}");
        assert!(!text.contains("CANARYERR"), "{text}");
        for row in item["recentActivity"].as_array().expect("activity") {
            assert_eq!(row["details"], Value::Null);
        }
        for row in item["recentRuns"].as_array().expect("runs") {
            assert_eq!(row["error"], Value::Null);
        }
        let _ = user_a;
    }

    #[tokio::test]
    async fn bootstrap_emits_empty_attachments_before_w2_07() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue_full(
            &state,
            cid,
            "Task",
            None,
            Some(agent),
            "todo",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_work_product(
            &state, cid, issue,
            r#"{"attachmentId":"11111111-1111-1111-1111-111111111111","contentPath":"/api/attachments/x/content"}"#,
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let before = activity_count(&state).await;

        for _ in 0..2 {
            let (status, _, item, _) =
                call_single(&state, actor_a.clone(), &issue.to_string()).await;
            assert_eq!(status, StatusCode::OK, "{item}");
            assert_eq!(item["attachments"], serde_json::json!([]));
            assert!(
                !item["issue"]["workProducts"]
                    .as_array()
                    .expect("products")
                    .is_empty()
            );
            let (status, _, batch, _) = call_batch(
                &state,
                actor_a.clone(),
                &cid.to_string(),
                &format!("?ids={issue}"),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{batch}");
            assert_eq!(batch["items"][0]["attachments"], serde_json::json!([]));
        }
        assert_eq!(activity_count(&state).await, before);
    }

    #[tokio::test]
    async fn bootstrap_no_store_never_returns_304() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let agent = seed_agent(&state, cid, "worker").await;
        let issue = seed_issue_full(
            &state,
            cid,
            "Task",
            None,
            Some(agent),
            "todo",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let before = activity_count(&state).await;
        let app = crate::app(state.clone());
        for uri in [
            format!("/api/issues/{issue}/chat-bootstrap"),
            format!("/api/companies/{cid}/issues/chat-bootstrap?ids={issue}"),
        ] {
            for if_none_match in [None, Some("\"anything\"")] {
                let mut builder = Request::builder()
                    .method(Method::GET)
                    .uri(uri.as_str())
                    .header("host", "localhost");
                if let Some(value) = if_none_match {
                    builder = builder.header("if-none-match", value);
                }
                let mut req = builder.body(Body::empty()).expect("request");
                req.extensions_mut().insert(ConnectInfo(peer(17)));
                let response = app.clone().oneshot(req).await.expect("oneshot");
                assert_eq!(response.status(), StatusCode::OK, "{uri}");
                let headers = response.headers().clone();
                assert_eq!(
                    headers
                        .get(axum::http::header::CACHE_CONTROL)
                        .and_then(|v| v.to_str().ok()),
                    Some("private, no-store"),
                    "{uri}"
                );
                assert!(headers.get(axum::http::header::ETAG).is_none(), "{uri}");
            }
        }
        assert_eq!(activity_count(&state).await, before);
    }
}
