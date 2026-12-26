//! Personal inbox snapshot (W2-03): the board user's first Mine
//! page, parent captions and latest-failure context in one
//! response, by company ID or by company prefix. Read-only.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use axum::Json;
use axum::extract::{Path, Query, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{Store, StoreError, StoreResult};
use serde_json::Value;
use sqlx::Row;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_issues::{board_user_id, show_labels};
use crate::services::authorization::{
    names_readable_project, readable_projects, redact_issue_references, require_read_scope,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{cid}/inbox/mine", get(mine_by_id))
        .route(
            "/api/companies/by-prefix/{companyPrefix}/inbox/mine",
            get(mine_by_prefix),
        )
        .route("/api/agents/me/inbox/mine", get(mine_for_agent))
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

fn opt_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<Option<String>> {
    Ok(row.try_get::<Option<String>, _>(name)?)
}

fn req_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<String> {
    Ok(row.try_get::<String, _>(name)?)
}

fn parse_uuid_text(text: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(text).map_err(|_| StoreError::InvalidData("issue_id".into(), text.to_owned()))
}

/// Board identity gate shared by both addresses. Returns the
/// board user string (`local-board` for the local implicit board).
fn mine_board_user(actor: &Actor) -> Result<String, ApiError> {
    actor.require_board()?;
    if let Actor::Board {
        user_id, source, ..
    } = actor
        && *source != BoardSource::LocalImplicit
        && user_id.is_nil()
    {
        return Err(ApiError::unauthorized("A signed-in board user is required"));
    }
    Ok(board_user_id(actor))
}

fn reject_query(raw_query: &Option<String>) -> Result<(), ApiError> {
    match raw_query {
        None => Ok(()),
        Some(raw) if raw.is_empty() => Ok(()),
        Some(_) => Err(ApiError::bad_request(
            "The Mine snapshot does not accept query parameters",
        )),
    }
}

fn mine_buckets() -> &'static Mutex<HashMap<(Uuid, String), usize>> {
    static BUCKETS: OnceLock<Mutex<HashMap<(Uuid, String), usize>>> = OnceLock::new();
    BUCKETS.get_or_init(|| Mutex::new(HashMap::new()))
}

struct MineAdmission {
    company_id: Uuid,
    user_id: String,
}

impl Drop for MineAdmission {
    fn drop(&mut self) {
        if let Ok(mut buckets) = mine_buckets().lock() {
            let key = (self.company_id, self.user_id.clone());
            if let Some(count) = buckets.get_mut(&key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    buckets.remove(&key);
                }
            }
        }
    }
}

fn enter_mine(company_id: Uuid, user_id: &str) -> Result<Option<MineAdmission>, ApiError> {
    let mut buckets = mine_buckets().lock().map_err(|_| internal_error())?;
    let key = (company_id, user_id.to_owned());
    let count = buckets.entry(key.clone()).or_insert(0);
    if *count >= 8 {
        return Ok(None);
    }
    *count += 1;
    Ok(Some(MineAdmission {
        company_id,
        user_id: user_id.to_owned(),
    }))
}

fn too_many_mine_response() -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::RETRY_AFTER,
        HeaderValue::from_static("1"),
    );
    (
        StatusCode::TOO_MANY_REQUESTS,
        headers,
        Json(serde_json::json!({
            "error": "Too many concurrent issue-list requests for this actor/client",
            "retryAfterSeconds": 1,
        })),
    )
        .into_response()
}

fn snapshot_response(value: Value) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    (StatusCode::OK, headers, Json(value)).into_response()
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct MineIssue {
    id: String,
    company_id: String,
    project_id: Option<String>,
    project_workspace_id: Option<String>,
    goal_id: Option<String>,
    parent_id: Option<String>,
    visibility: String,
    scope: Option<String>,
    title: String,
    description: Option<String>,
    status: String,
    work_mode: Option<String>,
    priority: String,
    assignee_agent_id: Option<String>,
    assignee_user_id: Option<String>,
    checkout_run_id: Option<String>,
    execution_run_id: Option<String>,
    execution_locked_at: Option<String>,
    created_by_agent_id: Option<String>,
    created_by_user_id: Option<String>,
    issue_number: Option<i64>,
    identifier: Option<String>,
    origin_kind: Option<String>,
    origin_id: Option<String>,
    origin_run_id: Option<String>,
    billing_code: Option<String>,
    execution_workspace_id: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    cancelled_at: Option<String>,
    created_at: String,
    updated_at: String,
    responsible_user_id: Option<String>,
    /// Only this person reads it, and its agent.
    personal_to: Option<String>,
}

const MINE_ISSUE_COLUMNS: &str = "id, company_id, project_id, project_workspace_id, goal_id, \
    parent_id, visibility, scope, title, description, status, work_mode, priority, \
    assignee_agent_id, assignee_user_id, checkout_run_id, execution_run_id, \
    execution_locked_at, created_by_agent_id, created_by_user_id, issue_number, identifier, \
    origin_kind, origin_id, origin_run_id, billing_code, execution_workspace_id, started_at, \
    completed_at, cancelled_at, created_at, updated_at, responsible_user_id, personal_to";

fn mine_issue_from(row: &sqlx::any::AnyRow) -> StoreResult<MineIssue> {
    Ok(MineIssue {
        id: req_text(row, "id")?,
        company_id: req_text(row, "company_id")?,
        project_id: opt_text(row, "project_id")?,
        project_workspace_id: opt_text(row, "project_workspace_id")?,
        goal_id: opt_text(row, "goal_id")?,
        parent_id: opt_text(row, "parent_id")?,
        visibility: req_text(row, "visibility")?,
        scope: opt_text(row, "scope")?,
        title: req_text(row, "title")?,
        description: opt_text(row, "description")?,
        status: req_text(row, "status")?,
        work_mode: opt_text(row, "work_mode")?,
        priority: req_text(row, "priority")?,
        assignee_agent_id: opt_text(row, "assignee_agent_id")?,
        assignee_user_id: opt_text(row, "assignee_user_id")?,
        checkout_run_id: opt_text(row, "checkout_run_id")?,
        execution_run_id: opt_text(row, "execution_run_id")?,
        execution_locked_at: opt_text(row, "execution_locked_at")?,
        created_by_agent_id: opt_text(row, "created_by_agent_id")?,
        created_by_user_id: opt_text(row, "created_by_user_id")?,
        issue_number: row.try_get::<Option<i64>, _>("issue_number")?,
        identifier: opt_text(row, "identifier")?,
        origin_kind: opt_text(row, "origin_kind")?,
        origin_id: opt_text(row, "origin_id")?,
        origin_run_id: opt_text(row, "origin_run_id")?,
        billing_code: opt_text(row, "billing_code")?,
        execution_workspace_id: opt_text(row, "execution_workspace_id")?,
        started_at: opt_text(row, "started_at")?,
        completed_at: opt_text(row, "completed_at")?,
        cancelled_at: opt_text(row, "cancelled_at")?,
        created_at: req_text(row, "created_at")?,
        updated_at: req_text(row, "updated_at")?,
        responsible_user_id: opt_text(row, "responsible_user_id")?,
        personal_to: opt_text(row, "personal_to")?,
    })
}

async fn company_id_by_prefix(store: &Store, prefix: &str) -> StoreResult<Option<Uuid>> {
    let rows =
        sqlx::query("SELECT id FROM companies WHERE UPPER(issue_prefix) = ? ORDER BY id LIMIT 2")
            .bind(prefix)
            .fetch_all(store.pool())
            .await?;
    if rows.len() != 1 {
        return Ok(None);
    }
    Ok(Some(parse_uuid_text(&req_text(&rows[0], "id")?)?))
}

fn plugin_excluded_sql() -> &'static str {
    " AND (origin_kind IS NULL OR NOT (\
        origin_kind LIKE 'plugin:%:operation' ESCAPE '\\' \
        OR origin_kind LIKE 'plugin:%:operation:%' ESCAPE '\\' \
        OR origin_kind IN ('plugin:paperclipai.content-machine:case', \
                           'plugin:paperclipai.content-machine:evaluation', \
                           'plugin:paperclipai.content-machine:source-sync')))"
}

async fn read_mine_candidates(
    store: &Store,
    cid: Uuid,
    uid: &str,
    statuses: &[String],
    after_id: Option<Uuid>,
) -> StoreResult<Vec<MineIssue>> {
    if statuses.is_empty() {
        return Ok(Vec::new());
    }
    let mut sql = format!(
        "SELECT {MINE_ISSUE_COLUMNS} FROM issues \
         WHERE company_id = ? AND hidden_at IS NULL \
           AND status IN ({}) \
           AND COALESCE(scope, 'board') <> 'chat' \
           AND conversation_agent_id IS NULL",
        vec!["?"; statuses.len()].join(", ")
    );
    sql.push_str(plugin_excluded_sql());
    if after_id.is_some() {
        sql.push_str(" AND id > ?");
    }
    sql.push_str(
        " AND (created_by_user_id = ? OR assignee_user_id = ? \
                OR EXISTS (SELECT 1 FROM issue_comments c \
                           WHERE c.company_id = issues.company_id AND c.issue_id = issues.id \
                             AND c.author_user_id = ?) \
                OR EXISTS (SELECT 1 FROM activity_log a \
                           WHERE a.company_id = issues.company_id \
                             AND a.entity_type = 'issue' AND a.entity_id = issues.id \
                             AND a.actor_type = 'user' AND a.actor_id = ?) \
                OR EXISTS (SELECT 1 FROM issue_thread_interactions t \
                           WHERE t.company_id = issues.company_id AND t.issue_id = issues.id \
                             AND t.addressee_user_id = ? AND t.status = 'pending')) \
         ORDER BY id ASC LIMIT 200",
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
    for status in statuses {
        query = query.bind(status.clone());
    }
    if let Some(after_id) = after_id {
        query = query.bind(after_id.to_string());
    }
    let uid_text = uid.to_owned();
    query = query
        .bind(&uid_text)
        .bind(&uid_text)
        .bind(&uid_text)
        .bind(&uid_text)
        .bind(&uid_text);
    let rows = query.fetch_all(store.pool()).await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(mine_issue_from(row)?);
    }
    Ok(out)
}

async fn read_mine_context(
    store: &Store,
    cid: Uuid,
    issue_ids: &[Uuid],
) -> StoreResult<Vec<MineIssue>> {
    let mut out = Vec::new();
    for chunk in issue_ids.chunks(100) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT {MINE_ISSUE_COLUMNS} FROM issues \
             WHERE company_id = ? AND hidden_at IS NULL \
               AND id IN ({placeholders}) ORDER BY id ASC"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.push(mine_issue_from(row)?);
        }
    }
    Ok(out)
}

async fn read_mine_children(
    store: &Store,
    cid: Uuid,
    parent_ids: &[Uuid],
) -> StoreResult<Vec<MineIssue>> {
    let mut out = Vec::new();
    for chunk in parent_ids.chunks(100) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT {MINE_ISSUE_COLUMNS} FROM issues \
             WHERE company_id = ? AND hidden_at IS NULL \
               AND parent_id IN ({placeholders}) ORDER BY id ASC"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            out.push(mine_issue_from(row)?);
        }
    }
    Ok(out)
}

const DASHBOARD_ORIGINS: [&str; 5] = [
    "responsibility_dashboard",
    "responsibility_bar",
    "responsibility_status_update",
    "automation_conversation",
    "onboarding_chat",
];

fn dashboard_owner(row: &MineIssue) -> Option<&str> {
    let owner = row.personal_to.as_ref();
    owner
        .or(row.responsible_user_id.as_ref())
        .map(String::as_str)
}

async fn readable_mine_ids(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    rows: &[MineIssue],
) -> Result<BTreeSet<Uuid>, ApiError> {
    let mut id_set: BTreeSet<Uuid> = BTreeSet::new();
    for row in rows {
        if let Ok(id) = Uuid::parse_str(&row.id) {
            id_set.insert(id);
        }
    }
    let store = &state.store;
    let (base, reader) = match actor {
        Actor::Agent {
            responsible_user_id,
            ..
        } => {
            let scope = require_read_scope(actor)?;
            let base = store.readable_issue_ids(cid, &scope, &id_set).await?;
            (base, responsible_user_id.clone())
        }
        _ => {
            let Some(tree_actor) = crate::routes_tree_control::tree_board_actor(actor) else {
                return Err(internal_error());
            };
            let base = store.readable_tree_issues(cid, &tree_actor, &id_set);
            (base.await?, board_user_id(actor))
        }
    };
    let mut out = base.clone();
    for row in rows {
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        if !base.contains(&id) {
            continue;
        }
        let is_dashboard = row
            .origin_kind
            .as_deref()
            .is_some_and(|kind| DASHBOARD_ORIGINS.contains(&kind));
        if is_dashboard && dashboard_owner(row) != Some(reader.as_str()) {
            out.remove(&id);
        }
    }
    Ok(out)
}

const ISSUE_ACTIVITY_SUFFIXES: &[&str] = &[
    "accepted_plan_decomposition_updated",
    "admin_force_release",
    "approval_linked",
    "approval_unlinked",
    "approvers_updated",
    "assigned",
    "attachment_added",
    "attachment_removed",
    "blockers.updated",
    "blockers_updated",
    "checked_out",
    "checkout",
    "child_created",
    "comment_cancelled",
    "document_annotation_comment_added",
    "document_annotation_comment_reaction_added",
    "document_annotation_comment_reaction_removed",
    "document_annotation_remapped",
    "document_annotation_thread_created",
    "document_annotation_thread_resolved",
    "document_deleted",
    "document_locked",
    "document_restored",
    "document_unlocked",
    "document_updated",
    "document_upserted",
    "feedback_vote_saved",
    "inbox_touched",
    "low_trust_output_promoted",
    "monitor_cleared",
    "monitor_scheduled",
    "recovery_action_resolved",
    "relations.updated",
    "released",
    "reviewers_updated",
    "scheduled_retry_retry_now",
    "successful_run_handoff_resolved",
    "task_watchdog_fingerprint_reviewed",
    "thread_interaction_accepted",
    "thread_interaction_answered",
    "thread_interaction_cancelled",
    "thread_interaction_created",
    "thread_interaction_item_verdicts_submitted",
    "thread_interaction_withdrawn",
    "tree_cancel_status_updated",
    "tree_hold_created",
    "tree_hold_released",
    "tree_restore_status_updated",
    "updated",
    "watchdog_created",
    "watchdog_removed",
    "work_product_created",
    "work_product_deleted",
    "work_product_updated",
];

fn activity_details(text: &Option<String>) -> Option<Value> {
    text.as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
}

fn activity_participates(action: &str, details: Option<&Value>) -> bool {
    let Some(suffix) = action.strip_prefix("issue.") else {
        return false;
    };
    if !ISSUE_ACTIVITY_SUFFIXES.contains(&suffix) {
        return false;
    }
    if let Some(details) = details {
        let source = details
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let trigger = details
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
        // Handing on the tasks of a member who left is not taking part in
        // them.
        if ["needs_you_responsibility_repair", "member_archived"].contains(&source) {
            return false;
        }
        if suffix == "inbox_touched" && source == "manual_routine_run" {
            return false;
        }
        if suffix == "recovery_action_resolved"
            && source == "source_revalidation"
            && trigger == "read_projection"
        {
            return false;
        }
    }
    true
}

fn audit_excluded(action: &str, details: Option<&Value>) -> bool {
    if let Some(details) = details {
        let source = details
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let trigger = details
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if source == "needs_you_responsibility_repair" || source == "read_projection" {
            return true;
        }
        if source == "source_revalidation" && trigger == "read_projection" {
            return true;
        }
    }
    let suffix = action.strip_prefix("issue.").unwrap_or(action);
    suffix.contains("archiv") || suffix == "read" || suffix.ends_with("_read")
}

fn metadata_is_direct_human(metadata: &Option<String>) -> bool {
    let Some(text) = metadata.as_deref().filter(|raw| !raw.trim().is_empty()) else {
        return true;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    if let Some(channel) = value.get("sourceChannel").and_then(Value::as_str)
        && !channel.is_empty()
    {
        return false;
    }
    !metadata_has_provider_section(&value)
}

fn subtree_labels_provider_id(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            if map.contains_key("Provider ID") {
                return true;
            }
            map.values().any(subtree_labels_provider_id)
                || map.values().any(|entry| {
                    entry.get("label").and_then(Value::as_str) == Some("Provider ID")
                        || entry.get("key").and_then(Value::as_str) == Some("Provider ID")
                        || entry.get("name").and_then(Value::as_str) == Some("Provider ID")
                })
        }
        Value::Array(items) => items.iter().any(subtree_labels_provider_id),
        _ => false,
    }
}

fn metadata_has_provider_section(value: &Value) -> bool {
    match value {
        Value::Object(map) => {
            let is_sender_section = map
                .get("title")
                .and_then(Value::as_str)
                .is_some_and(|title| title.ends_with(" sender"));
            if is_sender_section && subtree_labels_provider_id(value) {
                return true;
            }
            map.values().any(metadata_has_provider_section)
        }
        Value::Array(items) => items.iter().any(metadata_has_provider_section),
        _ => false,
    }
}

#[derive(Debug, Clone, Default)]
struct MineFacts {
    read_at: Option<String>,
    archived_at: Option<String>,
    own_direct_at: Option<String>,
    last_external_at: Option<String>,
    last_comment_at: Option<String>,
    last_audit_at: Option<String>,
    last_touch_at: Option<String>,
    participates: bool,
    unread: bool,
    archived_effective: bool,
    pending_request: bool,
}

fn time_gt(candidate: Option<&str>, threshold: Option<&str>) -> bool {
    match (candidate, threshold) {
        (Some(candidate), Some(threshold)) => {
            match (parse_rfc3339(candidate), parse_rfc3339(threshold)) {
                (Some(a), Some(b)) => a > b,
                _ => candidate > threshold,
            }
        }
        (Some(_), None) => true,
        _ => false,
    }
}

fn max_time_str<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a, b) {
        (Some(left), Some(right)) => {
            let later = match (parse_rfc3339(left), parse_rfc3339(right)) {
                (Some(a), Some(b)) => {
                    if a >= b {
                        left
                    } else {
                        right
                    }
                }
                _ => {
                    if left >= right {
                        left
                    } else {
                        right
                    }
                }
            };
            Some(later)
        }
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

fn bump_max(slot: &mut Option<String>, candidate: &str) {
    if max_time_str(slot.as_deref(), Some(candidate)) == Some(candidate) {
        *slot = Some(candidate.to_owned());
    }
}

async fn read_mine_facts(
    store: &Store,
    cid: Uuid,
    uid: &str,
    issue_ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, MineFacts>> {
    let mut out: BTreeMap<Uuid, MineFacts> = BTreeMap::new();
    if issue_ids.is_empty() {
        return Ok(out);
    }
    let cid_text = cid.to_string();
    let permitted: BTreeSet<Uuid> = issue_ids.iter().copied().collect();

    #[derive(Clone)]
    struct MinimalIssue {
        status: String,
        created_by_user_id: Option<String>,
        created_by_agent_id: Option<String>,
        origin_kind: Option<String>,
        assignee_user_id: Option<String>,
        created_at: String,
        completed_at: Option<String>,
    }
    let mut minimal: BTreeMap<Uuid, MinimalIssue> = BTreeMap::new();
    for chunk in issue_ids.chunks(200) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id, status, created_by_user_id, created_by_agent_id, origin_kind, \
                    assignee_user_id, created_at, completed_at FROM issues \
             WHERE company_id = ? AND id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            minimal.insert(
                parse_uuid_text(&req_text(row, "id")?)?,
                MinimalIssue {
                    status: req_text(row, "status")?,
                    created_by_user_id: opt_text(row, "created_by_user_id")?,
                    created_by_agent_id: opt_text(row, "created_by_agent_id")?,
                    origin_kind: opt_text(row, "origin_kind")?,
                    assignee_user_id: opt_text(row, "assignee_user_id")?,
                    created_at: req_text(row, "created_at")?,
                    completed_at: opt_text(row, "completed_at")?,
                },
            );
        }
    }
    for id in issue_ids {
        out.entry(*id).or_default();
    }

    for chunk in issue_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let read_sql = format!(
            "SELECT issue_id, last_read_at FROM issue_read_states \
             WHERE company_id = ? AND user_id = ? AND issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(read_sql))
            .bind(&cid_text)
            .bind(uid);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            let issue_id = parse_uuid_text(&req_text(&row, "issue_id")?)?;
            out.entry(issue_id).or_default().read_at = opt_text(&row, "last_read_at")?;
        }
        let archive_sql = format!(
            "SELECT issue_id, archived_at FROM issue_inbox_archives \
             WHERE company_id = ? AND user_id = ? AND issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(archive_sql))
            .bind(&cid_text)
            .bind(uid);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            let issue_id = parse_uuid_text(&req_text(&row, "issue_id")?)?;
            out.entry(issue_id).or_default().archived_at = opt_text(&row, "archived_at")?;
        }
    }

    #[derive(Clone)]
    struct CommentRow {
        id: String,
        issue_id: Uuid,
        author_user_id: Option<String>,
        author_agent_id: Option<String>,
        author_type: Option<String>,
        created_by_run_id: Option<String>,
        metadata: Option<String>,
        body: String,
        deleted_at: Option<String>,
        created_at: String,
    }
    let mut all_comments: Vec<CommentRow> = Vec::new();
    for chunk in issue_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id, issue_id, author_user_id, author_agent_id, author_type, \
                    created_by_run_id, metadata, body, deleted_at, created_at \
             FROM issue_comments WHERE company_id = ? AND issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            all_comments.push(CommentRow {
                id: req_text(&row, "id")?,
                issue_id: parse_uuid_text(&req_text(&row, "issue_id")?)?,
                author_user_id: opt_text(&row, "author_user_id")?,
                author_agent_id: opt_text(&row, "author_agent_id")?,
                author_type: opt_text(&row, "author_type")?,
                created_by_run_id: opt_text(&row, "created_by_run_id")?,
                metadata: opt_text(&row, "metadata")?,
                body: req_text(&row, "body")?,
                deleted_at: opt_text(&row, "deleted_at")?,
                created_at: req_text(&row, "created_at")?,
            });
        }
    }
    let mut inbound_comment_ids: HashSet<String> = HashSet::new();
    if !all_comments.is_empty() {
        let comment_ids: Vec<String> = all_comments.iter().map(|c| c.id.clone()).collect();
        let issue_of: BTreeMap<String, Uuid> = all_comments
            .iter()
            .map(|c| (c.id.clone(), c.issue_id))
            .collect();
        for chunk in comment_ids.chunks(200) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT l.comment_id AS comment_id, c.issue_id AS conv_issue_id \
                 FROM chat_message_links l \
                 JOIN chat_conversations c \
                   ON c.id = l.conversation_id AND c.company_id = l.company_id \
                 WHERE l.company_id = ? AND l.comment_id IN ({placeholders})"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
            for id in chunk {
                query = query.bind(id);
            }
            for row in query.fetch_all(store.pool()).await? {
                let comment_id = req_text(&row, "comment_id")?;
                let conv_issue = opt_text(&row, "conv_issue_id")?;
                if let (Some(owner), Some(conv)) = (
                    issue_of.get(&comment_id),
                    conv_issue.as_deref().and_then(|t| Uuid::parse_str(t).ok()),
                ) && *owner == conv
                {
                    inbound_comment_ids.insert(comment_id);
                }
            }
        }
    }

    #[derive(Clone)]
    struct InteractionRow {
        issue_id: Uuid,
        kind: String,
        status: String,
        addressee_user_id: Option<String>,
        addressee_agent_id: Option<String>,
        created_by_user_id: Option<String>,
        created_at: String,
    }
    let mut interactions: Vec<InteractionRow> = Vec::new();
    for chunk in issue_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT issue_id, kind, status, addressee_user_id, addressee_agent_id, \
                    created_by_user_id, created_at \
             FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            interactions.push(InteractionRow {
                issue_id: parse_uuid_text(&req_text(&row, "issue_id")?)?,
                kind: req_text(&row, "kind")?,
                status: req_text(&row, "status")?,
                addressee_user_id: opt_text(&row, "addressee_user_id")?,
                addressee_agent_id: opt_text(&row, "addressee_agent_id")?,
                created_by_user_id: opt_text(&row, "created_by_user_id")?,
                created_at: req_text(&row, "created_at")?,
            });
        }
    }

    #[derive(Clone)]
    struct ActivityRow {
        entity_id: Uuid,
        actor_type: Option<String>,
        actor_id: Option<String>,
        action: String,
        details: Option<String>,
        created_at: String,
    }
    let mut activities: Vec<ActivityRow> = Vec::new();
    for chunk in issue_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT entity_id, actor_type, actor_id, action, details, created_at \
             FROM activity_log \
             WHERE company_id = ? AND entity_type = 'issue' \
               AND entity_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            activities.push(ActivityRow {
                entity_id: parse_uuid_text(&req_text(&row, "entity_id")?)?,
                actor_type: opt_text(&row, "actor_type")?,
                actor_id: opt_text(&row, "actor_id")?,
                action: req_text(&row, "action")?,
                details: opt_text(&row, "details")?,
                created_at: req_text(&row, "created_at")?,
            });
        }
    }

    let mut receipt_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let rows = sqlx::query(
        "SELECT CAST(json_extract(details, '$.receipt.issueId') AS TEXT) AS target, created_at \
         FROM activity_log WHERE company_id = ? \
           AND json_extract(details, '$.handledForUserId') = ? \
           AND json_extract(details, '$.receipt.outcome') = 'withdrawn'",
    )
    .bind(&cid_text)
    .bind(uid.to_owned())
    .fetch_all(store.pool())
    .await?;
    for row in &rows {
        let target = opt_text(row, "target")?;
        let Some(target) = target.and_then(|text| Uuid::parse_str(&text).ok()) else {
            continue;
        };
        if !permitted.contains(&target) {
            continue;
        }
        let at = req_text(row, "created_at")?;
        let entry = receipt_at.entry(target).or_insert_with(|| at.clone());
        if at > *entry {
            *entry = at;
        }
    }

    let terminal = ["done", "cancelled"];
    for (issue_id, facts) in out.iter_mut() {
        let Some(min) = minimal.get(issue_id) else {
            continue;
        };
        let nonterminal = !terminal.contains(&min.status.as_str());
        let own_created = min.created_by_user_id.as_deref() == Some(uid)
            && min.created_by_agent_id.is_none()
            && matches!(
                min.origin_kind.as_deref(),
                Some("manual" | "onboarding_first_task")
            );
        let assigned = min.assignee_user_id.as_deref() == Some(uid);

        let mut direct_comment = false;
        let mut human_other_lift = false;
        let mut mention_lift = false;
        for comment in all_comments.iter().filter(|c| c.issue_id == *issue_id) {
            bump_max(&mut facts.last_comment_at, &comment.created_at);
            if comment.deleted_at.is_some() {
                continue;
            }
            let inbound = inbound_comment_ids.contains(&comment.id);
            let is_direct = comment.author_user_id.as_deref() == Some(uid)
                && comment.author_agent_id.is_none()
                && comment.created_by_run_id.is_none()
                && matches!(comment.author_type.as_deref(), None | Some("user"))
                && !inbound
                && metadata_is_direct_human(&comment.metadata);
            if is_direct {
                direct_comment = true;
                bump_max(&mut facts.own_direct_at, &comment.created_at);
            }
            if comment.author_user_id.as_deref() != Some(uid) {
                bump_max(&mut facts.last_external_at, &comment.created_at);
            }
            if let Some(archived) = &facts.archived_at {
                if comment.author_user_id.is_some()
                    && comment.author_user_id.as_deref() != Some(uid)
                    && comment.author_agent_id.is_none()
                    && comment.created_by_run_id.is_none()
                    && !inbound
                    && time_gt(Some(&comment.created_at), Some(archived))
                {
                    human_other_lift = true;
                }
                if comment.body.contains(&format!("](user://{uid})"))
                    && time_gt(Some(&comment.created_at), Some(archived))
                {
                    mention_lift = true;
                }
            }
        }

        let mut pending_at: Option<String> = None;
        let mut interaction_lift = false;
        for interaction in interactions.iter().filter(|i| i.issue_id == *issue_id) {
            let excluded_kind = matches!(
                interaction.kind.as_str(),
                "suggest_routine"
                    | "propose_responsibility_bar"
                    | "propose_automation"
                    | "propose_dashboard_changes"
            );
            let not_creator_excluded = interaction.kind == "not_creator"
                && interaction.created_by_user_id.as_deref() == Some(uid);
            let eligible_pending = nonterminal
                && interaction.status == "pending"
                && interaction.addressee_user_id.as_deref() == Some(uid)
                && interaction.addressee_agent_id.is_none()
                && !excluded_kind
                && !not_creator_excluded;
            if eligible_pending {
                facts.pending_request = true;
                match &pending_at {
                    None => pending_at = Some(interaction.created_at.clone()),
                    Some(current) if interaction.created_at > *current => {
                        pending_at = Some(interaction.created_at.clone());
                    }
                    _ => {}
                }
            }
            if let Some(archived) = &facts.archived_at
                && matches!(
                    interaction.kind.as_str(),
                    "suggest_tasks" | "ask_user_questions" | "request_confirmation"
                )
                && time_gt(Some(&interaction.created_at), Some(archived))
            {
                interaction_lift = true;
            }
        }

        let mut own_activity = false;
        let mut status_lift = false;
        for activity in activities.iter().filter(|a| a.entity_id == *issue_id) {
            let details = activity_details(&activity.details);
            if activity.actor_type.as_deref() == Some("user")
                && activity.actor_id.as_deref() == Some(uid)
                && activity_participates(&activity.action, details.as_ref())
            {
                own_activity = true;
            }
            if !audit_excluded(&activity.action, details.as_ref()) {
                bump_max(&mut facts.last_audit_at, &activity.created_at);
            }
            let moves_on = [
                "issue.updated",
                "issue.completed",
                "issue.claim_poison_blocked",
            ];
            if moves_on.contains(&activity.action.as_str())
                && let Some(details) = &details
                && let Some(archived) = &facts.archived_at
                && time_gt(Some(&activity.created_at), Some(archived))
            {
                let new_status = details.get("status").and_then(Value::as_str);
                let prev_status = details
                    .get("_previous")
                    .and_then(|prev| prev.get("status"))
                    .and_then(Value::as_str);
                if matches!(new_status, Some("in_review" | "blocked" | "done"))
                    && prev_status != new_status
                {
                    if new_status == Some("done") {
                        let completed_ok = match &min.completed_at {
                            None => true,
                            Some(completed) => time_gt(Some(completed), Some(archived)),
                        };
                        if completed_ok {
                            status_lift = true;
                        }
                    } else {
                        status_lift = true;
                    }
                }
            }
        }
        let _ = status_lift;

        facts.participates =
            own_created || assigned || direct_comment || facts.pending_request || own_activity;

        let touch = max_time_str(
            max_time_str(facts.own_direct_at.as_deref(), facts.read_at.as_deref()),
            if min.created_by_user_id.as_deref() == Some(uid) || assigned {
                Some(min.created_at.as_str())
            } else {
                None
            },
        );
        facts.last_touch_at = touch.map(str::to_owned);

        let pending_or_receipt_threshold =
            max_time_str(facts.own_direct_at.as_deref(), facts.read_at.as_deref());
        let receipt_time = receipt_at.get(issue_id).map(String::as_str);
        facts.unread = facts.participates
            && (time_gt(
                facts.last_external_at.as_deref(),
                facts.last_touch_at.as_deref(),
            ) || time_gt(pending_at.as_deref(), pending_or_receipt_threshold)
                || time_gt(receipt_time, pending_or_receipt_threshold));

        facts.archived_effective = facts.archived_at.is_some()
            && !human_other_lift
            && !mention_lift
            && !interaction_lift
            && !status_lift
            && !time_gt(pending_at.as_deref(), facts.archived_at.as_deref());
    }
    let _ = minimal;
    Ok(out)
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct MineRun {
    id: String,
    company_id: String,
    agent_id: String,
    scope_kind: Option<String>,
    issue_id: Option<String>,
    invocation_source: Option<String>,
    status: String,
    responsible_user_id: Option<String>,
    started_at: Option<String>,
    finished_at: Option<String>,
    created_at: String,
    updated_at: String,
    error: Option<String>,
    error_code: Option<String>,
    exit_code: Option<i64>,
    signal: Option<String>,
    context_snapshot: Option<String>,
    usage_json: Option<String>,
    result_json: Option<String>,
    agent_name: Option<String>,
    adapter_type: String,
}

const MINE_RUN_COLUMNS: &str = "r.id, r.company_id, r.agent_id, r.scope_kind, r.issue_id, \
    r.invocation_source, r.status, r.responsible_user_id, r.started_at, r.finished_at, \
    r.created_at, r.updated_at, r.error, r.error_code, r.exit_code, r.signal, \
    r.context_snapshot, r.usage_json, r.result_json, a.name AS agent_name, \
    a.adapter_type AS adapter_type";

async fn read_mine_failure_runs(store: &Store, cid: Uuid) -> StoreResult<Vec<MineRun>> {
    let sql = format!(
        "SELECT {MINE_RUN_COLUMNS} \
         FROM ( \
           SELECT t.*, ROW_NUMBER() OVER ( \
             PARTITION BY t.agent_id ORDER BY t.created_at DESC, t.id DESC) AS rn \
           FROM ( \
             SELECT * FROM heartbeat_runs WHERE company_id = ? \
             ORDER BY created_at DESC, id DESC LIMIT 200 \
           ) t \
         ) ranked \
         JOIN heartbeat_runs r ON r.id = ranked.id \
         JOIN agents a ON a.id = r.agent_id AND a.company_id = r.company_id \
         WHERE ranked.rn = 1 AND ranked.status IN ('failed', 'timed_out') \
         ORDER BY ranked.created_at DESC, ranked.id DESC"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(cid.to_string())
        .fetch_all(store.pool())
        .await?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(MineRun {
            id: req_text(row, "id")?,
            company_id: req_text(row, "company_id")?,
            agent_id: req_text(row, "agent_id")?,
            scope_kind: opt_text(row, "scope_kind")?,
            issue_id: opt_text(row, "issue_id")?,
            invocation_source: opt_text(row, "invocation_source")?,
            status: req_text(row, "status")?,
            responsible_user_id: opt_text(row, "responsible_user_id")?,
            started_at: opt_text(row, "started_at")?,
            finished_at: opt_text(row, "finished_at")?,
            created_at: req_text(row, "created_at")?,
            updated_at: req_text(row, "updated_at")?,
            error: opt_text(row, "error")?,
            error_code: opt_text(row, "error_code")?,
            exit_code: row.try_get::<Option<i64>, _>("exit_code")?,
            signal: opt_text(row, "signal")?,
            context_snapshot: opt_text(row, "context_snapshot")?,
            usage_json: opt_text(row, "usage_json")?,
            result_json: opt_text(row, "result_json")?,
            agent_name: opt_text(row, "agent_name")?,
            adapter_type: req_text(row, "adapter_type")?,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone)]
struct PrimaryRow {
    issue: MineIssue,
    facts: MineFacts,
    last_activity_at: String,
    external: Option<String>,
    live_descendants: u64,
    running_descendants: u64,
}

#[derive(Debug, Default)]
struct PrimaryData {
    rows: Vec<PrimaryRow>,
}

#[derive(Debug, Clone)]
struct ContextRowData {
    issue: MineIssue,
    external: Option<String>,
}

#[derive(Debug, Default)]
struct ContextBranchData {
    rows: Vec<ContextRowData>,
}

#[derive(Debug, Default)]
struct FailureContextData {
    rows: Vec<ContextRowData>,
    interruptions: BTreeMap<Uuid, Value>,
}

#[derive(Debug, Default)]
struct RunsData {
    runs: Vec<Value>,
    failure_issue_ids: Vec<Uuid>,
    disclosed_by_issue: BTreeMap<Uuid, Vec<String>>,
    run_statuses: BTreeMap<String, String>,
}

async fn read_external_states(
    store: &Store,
    cid: Uuid,
    rows: &[MineIssue],
) -> StoreResult<BTreeMap<Uuid, Option<String>>> {
    let mut out: BTreeMap<Uuid, Option<String>> = BTreeMap::new();
    if rows.is_empty() {
        return Ok(out);
    }
    let cid_text = cid.to_string();
    let ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok())
        .collect();
    let mut live: BTreeSet<Uuid> = BTreeSet::new();
    let mut pending: BTreeSet<Uuid> = BTreeSet::new();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let live_sql = format!(
            "SELECT issue_id FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id IN ({placeholders}) \
               AND status IN ('queued', 'running')"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(live_sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            live.insert(parse_uuid_text(&req_text(&row, "issue_id")?)?);
        }
        let pending_sql = format!(
            "SELECT issue_id FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id IN ({placeholders}) AND status = 'pending' \
               AND kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
                 'propose_automation', 'propose_dashboard_changes')"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(pending_sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        for row in query.fetch_all(store.pool()).await? {
            pending.insert(parse_uuid_text(&req_text(&row, "issue_id")?)?);
        }
    }
    for row in rows {
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        let found = sqlx::query(
            "SELECT c.state AS state, e.provider AS provider, e.id AS endpoint_id \
             FROM chat_conversations c \
             JOIN chat_endpoints e ON e.id = c.endpoint_id \
             JOIN issues i ON i.id = c.issue_id \
             WHERE c.company_id = ? AND c.issue_id = ? AND e.company_id = ? \
               AND e.assigned_agent_id = i.assignee_agent_id \
               AND e.status IN ('active', 'verifying') \
               AND c.state IN ('active', 'waiting') \
             ORDER BY c.created_at DESC, c.id DESC LIMIT 1",
        )
        .bind(&cid_text)
        .bind(id.to_string())
        .bind(&cid_text)
        .fetch_all(store.pool())
        .await?;
        let state = found.first().and_then(|conv| {
            let provider = opt_text(conv, "provider").ok().flatten()?;
            let endpoint_id = opt_text(conv, "endpoint_id").ok().flatten()?;
            let conv_state = opt_text(conv, "state").ok().flatten()?;
            let provider_ok = provider == "slack"
                || (provider == "speko" && row.origin_id.as_deref() == Some(endpoint_id.as_str()));
            if !provider_ok {
                return None;
            }
            let waiting = conv_state == "waiting"
                && row.status == "in_review"
                && row.execution_run_id.is_none()
                && !live.contains(&id)
                && !pending.contains(&id);
            Some(if waiting { "waiting" } else { "active" }.to_owned())
        });
        out.insert(id, state);
    }
    Ok(out)
}

async fn descendant_counts(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    root_id: Uuid,
) -> Result<(u64, u64), ApiError> {
    let store = &state.store;
    let mut visited: BTreeSet<Uuid> = BTreeSet::new();
    visited.insert(root_id);
    let mut frontier: Vec<Uuid> = vec![root_id];
    let mut live = 0u64;
    let mut running = 0u64;
    loop {
        let children = read_mine_children(store, cid, &frontier)
            .await
            .map_err(|_| internal_error())?;
        if children.is_empty() {
            break;
        }
        let readable = readable_mine_ids(state, actor, cid, &children).await?;
        let mut next: Vec<Uuid> = Vec::new();
        let mut level_ids: Vec<Uuid> = Vec::new();
        for child in &children {
            let Ok(child_id) = Uuid::parse_str(&child.id) else {
                continue;
            };
            if !readable.contains(&child_id) || !visited.insert(child_id) {
                continue;
            }
            if matches!(child.status.as_str(), "done" | "cancelled") {
                continue;
            }
            next.push(child_id);
            level_ids.push(child_id);
        }
        if !level_ids.is_empty() {
            let placeholders = vec!["?"; level_ids.len()].join(", ");
            let sql = format!(
                "SELECT issue_id, status FROM heartbeat_runs \
                 WHERE company_id = ? AND issue_id IN ({placeholders}) \
                   AND status IN ('queued', 'running')"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
            for id in &level_ids {
                query = query.bind(id.to_string());
            }
            let rows = query
                .fetch_all(store.pool())
                .await
                .map_err(|_| internal_error())?;
            let mut per_issue: BTreeMap<Uuid, (bool, bool)> = BTreeMap::new();
            for row in &rows {
                let issue_id =
                    parse_uuid_text(&req_text(row, "issue_id").map_err(|_| internal_error())?)
                        .map_err(|_| internal_error())?;
                let entry = per_issue.entry(issue_id).or_insert((false, false));
                if req_text(row, "status").map_err(|_| internal_error())? == "running" {
                    entry.1 = true;
                }
                entry.0 = true;
            }
            for (has_live, has_running) in per_issue.values() {
                if *has_live {
                    live += 1;
                }
                if *has_running {
                    running += 1;
                }
            }
        }
        if next.is_empty() {
            break;
        }
        frontier = next;
    }
    Ok((live, running))
}

/// The tasks that this person has to do with and did not put away, those with
/// the latest activity first, as far as the caller may read them.
async fn ranked(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    uid: &str,
    statuses: &[String],
) -> Result<Vec<PrimaryRow>, ApiError> {
    let store = &state.store;
    let mut best: Vec<PrimaryRow> = Vec::new();
    let mut cursor: Option<Uuid> = None;
    loop {
        let page = read_mine_candidates(store, cid, uid, statuses, cursor)
            .await
            .map_err(|_| internal_error())?;
        if page.is_empty() {
            break;
        }
        let page_len = page.len();
        cursor = page.last().and_then(|row| Uuid::parse_str(&row.id).ok());
        let readable = readable_mine_ids(state, actor, cid, &page).await?;
        let approved: Vec<MineIssue> = page
            .into_iter()
            .filter(|row| Uuid::parse_str(&row.id).is_ok_and(|id| readable.contains(&id)))
            .collect();
        let approved_ids: Vec<Uuid> = approved
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        let facts = read_mine_facts(store, cid, uid, &approved_ids)
            .await
            .map_err(|_| internal_error())?;
        for row in &approved {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                continue;
            };
            let Some(fact) = facts.get(&id) else {
                continue;
            };
            if !fact.participates || fact.archived_effective {
                continue;
            }
            if row.scope.as_deref() == Some("channel")
                && row.assignee_user_id.as_deref() != Some(uid)
                && !fact.pending_request
            {
                continue;
            }
            let last_activity = max_time_str(
                max_time_str(
                    Some(row.updated_at.as_str()),
                    fact.last_comment_at.as_deref(),
                ),
                fact.last_audit_at.as_deref(),
            )
            .unwrap_or(row.updated_at.as_str())
            .to_owned();
            best.push(PrimaryRow {
                issue: row.clone(),
                facts: fact.clone(),
                last_activity_at: last_activity,
                external: None,
                live_descendants: 0,
                running_descendants: 0,
            });
        }
        best.sort_by(primary_sort);
        best.truncate(100);
        if page_len < 200 || cursor.is_none() {
            break;
        }
    }
    Ok(best)
}

/// All in which something waits for its person.
fn usual_statuses() -> Vec<String> {
    let all = [
        "backlog",
        "todo",
        "in_progress",
        "in_review",
        "blocked",
        "done",
    ];
    all.map(str::to_owned).to_vec()
}

/// The tasks of the first page in which this person has not read the last.
pub(crate) async fn unread_ids(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    uid: &str,
) -> Result<Vec<String>, ApiError> {
    let rows = ranked(state, actor, cid, uid, &usual_statuses()).await?;
    let unread = rows.into_iter().filter(|row| row.facts.unread);
    Ok(unread.map(|row| row.issue.id).collect())
}

async fn load_primary(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    uid: &str,
    statuses: &[String],
) -> Result<PrimaryData, ApiError> {
    let store = &state.store;
    let mut best = ranked(state, actor, cid, uid, statuses).await?;
    let page_issues: Vec<MineIssue> = best.iter().map(|row| row.issue.clone()).collect();
    let external = read_external_states(store, cid, &page_issues)
        .await
        .map_err(|_| internal_error())?;
    for row in &mut best {
        if let Ok(id) = Uuid::parse_str(&row.issue.id) {
            row.external = external.get(&id).cloned().unwrap_or(None);
            let (live, running) = descendant_counts(state, actor, cid, id).await?;
            row.live_descendants = live;
            row.running_descendants = running;
        }
    }
    Ok(PrimaryData { rows: best })
}

fn primary_sort(left: &PrimaryRow, right: &PrimaryRow) -> std::cmp::Ordering {
    let by_activity = match (
        parse_rfc3339(&right.last_activity_at),
        parse_rfc3339(&left.last_activity_at),
    ) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => right.last_activity_at.cmp(&left.last_activity_at),
    };
    by_activity
        .then_with(|| {
            match (
                parse_rfc3339(&right.issue.updated_at),
                parse_rfc3339(&left.issue.updated_at),
            ) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => right.issue.updated_at.cmp(&left.issue.updated_at),
            }
        })
        .then_with(|| right.issue.id.cmp(&left.issue.id))
}

fn json_number(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        serde_json::json!(value as i64)
    } else {
        serde_json::json!(value)
    }
}

fn numeric_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|v| v.is_finite() && *v >= 0.0),
        Value::String(text) => text
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|v| v.is_finite() && *v >= 0.0),
        _ => None,
    }
}

fn pick_cost(run: &MineRun) -> Option<f64> {
    for source in [&run.result_json, &run.usage_json] {
        let Some(text) = source.as_deref() else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(text) else {
            continue;
        };
        for key in ["costUsd", "cost_usd", "total_cost_usd"] {
            if let Some(found) = value.get(key).and_then(numeric_value) {
                return Some(found);
            }
        }
    }
    None
}

fn project_usage(run: &MineRun) -> Value {
    let Some(text) = run.usage_json.as_deref() else {
        return Value::Null;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return Value::Null;
    };
    if !value.is_object() {
        return Value::Null;
    }
    let pick = |camel: &str, snake: &str| -> Value {
        value
            .get(camel)
            .or_else(|| value.get(snake))
            .and_then(numeric_value)
            .map(json_number)
            .unwrap_or(Value::Null)
    };
    serde_json::json!({
        "inputTokens": pick("inputTokens", "input_tokens"),
        "cachedInputTokens": pick("cachedInputTokens", "cached_input_tokens"),
        "outputTokens": pick("outputTokens", "output_tokens"),
        "totalTokens": pick("totalTokens", "total_tokens"),
    })
}

fn run_duration_ms(run: &MineRun) -> Option<i64> {
    let start = run.started_at.as_deref().and_then(parse_rfc3339)?;
    let finish = run.finished_at.as_deref().and_then(parse_rfc3339)?;
    let millis = (finish - start).whole_milliseconds();
    i64::try_from(millis).ok().filter(|v| *v >= 0)
}

fn project_run(run: &MineRun, allowed: bool, linked_issue_id: Option<Uuid>) -> Value {
    let agent_name = run
        .agent_name
        .as_deref()
        .map(paperclip_domain::redaction::redact_text);
    let base = serde_json::json!({
        "id": run.id,
        "companyId": run.company_id,
        "agentId": run.agent_id,
        "agentName": agent_name,
        "adapterType": run.adapter_type,
        "invocationSource": run.invocation_source,
        "status": run.status,
        "startedAt": run.started_at.as_deref().map(rfc3339_json),
        "finishedAt": run.finished_at.as_deref().map(rfc3339_json),
        "createdAt": rfc3339_json(&run.created_at),
        "updatedAt": rfc3339_json(&run.updated_at),
        "durationMs": run_duration_ms(run),
        "costUsd": pick_cost(run).map(json_number),
        "usageJson": project_usage(run),
        "redacted": !allowed,
    });
    let mut object = base.as_object().cloned().unwrap_or_default();
    if allowed {
        object.insert(
            "scopeKind".to_owned(),
            run.scope_kind
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        object.insert(
            "issueId".to_owned(),
            linked_issue_id
                .map(|id| Value::String(id.to_string()))
                .unwrap_or(Value::Null),
        );
        let snapshot = linked_issue_id
            .map(|id| serde_json::json!({"issueId": id.to_string()}))
            .unwrap_or(Value::Null);
        object.insert("contextSnapshot".to_owned(), snapshot);
        object.insert(
            "responsibleUserId".to_owned(),
            run.responsible_user_id
                .clone()
                .map(Value::String)
                .unwrap_or(Value::Null),
        );
        object.insert(
            "error".to_owned(),
            run.error
                .as_deref()
                .map(|text| Value::String(paperclip_domain::redaction::redact_text(text)))
                .unwrap_or(Value::Null),
        );
        object.insert(
            "errorCode".to_owned(),
            run.error_code
                .as_deref()
                .map(|text| Value::String(paperclip_domain::redaction::redact_text(text)))
                .unwrap_or(Value::Null),
        );
        object.insert(
            "exitCode".to_owned(),
            run.exit_code
                .map(|code| serde_json::json!(code))
                .unwrap_or(Value::Null),
        );
        object.insert(
            "signal".to_owned(),
            run.signal.clone().map(Value::String).unwrap_or(Value::Null),
        );
    } else {
        for key in [
            "scopeKind",
            "issueId",
            "contextSnapshot",
            "responsibleUserId",
            "error",
            "errorCode",
            "exitCode",
            "signal",
        ] {
            object.insert(key.to_owned(), Value::Null);
        }
    }
    Value::Object(object)
}

struct RunLink {
    linked: Option<Uuid>,
    locked: bool,
}

fn resolve_run_link(run: &MineRun) -> RunLink {
    let mut refs: Vec<Uuid> = Vec::new();
    let mut locked = false;
    if let Some(native) = run
        .issue_id
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        match Uuid::parse_str(native) {
            Ok(id) => refs.push(id),
            Err(_) => locked = true,
        }
    }
    if let Some(snapshot_text) = run
        .context_snapshot
        .as_deref()
        .filter(|t| !t.trim().is_empty())
    {
        match serde_json::from_str::<Value>(snapshot_text) {
            Ok(snapshot) => {
                for key in ["issueId", "taskId"] {
                    if let Some(raw) = snapshot.get(key) {
                        match raw.as_str().and_then(|text| Uuid::parse_str(text).ok()) {
                            Some(id) => refs.push(id),
                            None => locked = true,
                        }
                    }
                }
            }
            Err(_) => locked = true,
        }
    }
    refs.dedup();
    if refs.len() > 1 {
        locked = true;
    }
    RunLink {
        linked: refs.first().copied(),
        locked,
    }
}

async fn load_failure_branch(state: &AppState, actor: &Actor, cid: Uuid) -> Result<RunsData, ()> {
    let store = &state.store;
    let runs = read_mine_failure_runs(store, cid).await.map_err(|_| ())?;
    let links: Vec<RunLink> = runs.iter().map(resolve_run_link).collect();
    let linked_ids: Vec<Uuid> = links.iter().filter_map(|link| link.linked).collect();
    let readable = if linked_ids.is_empty() {
        BTreeSet::new()
    } else {
        let context_rows = read_mine_context(store, cid, &linked_ids)
            .await
            .map_err(|_| ())?;
        readable_mine_ids(state, actor, cid, &context_rows)
            .await
            .map_err(|_| ())?
    };
    let mut data = RunsData::default();
    for (run, link) in runs.iter().zip(links.iter()) {
        data.run_statuses.insert(run.id.clone(), run.status.clone());
        let allowed = !link.locked
            && match link.linked {
                Some(id) => readable.contains(&id),
                None => true,
            };
        data.runs.push(project_run(run, allowed, link.linked));
        if allowed && let Some(id) = link.linked {
            data.disclosed_by_issue
                .entry(id)
                .or_default()
                .push(run.id.clone());
        }
    }
    let mut failure_ids: Vec<Uuid> = data.disclosed_by_issue.keys().copied().collect();
    failure_ids.sort();
    failure_ids.dedup();
    data.failure_issue_ids = failure_ids;
    Ok(data)
}

async fn load_context_rows(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    ids: &[Uuid],
) -> Result<Vec<ContextRowData>, ()> {
    let store = &state.store;
    let rows = read_mine_context(store, cid, ids).await.map_err(|_| ())?;
    let readable = readable_mine_ids(state, actor, cid, &rows)
        .await
        .map_err(|_| ())?;
    let approved: Vec<MineIssue> = rows
        .into_iter()
        .filter(|row| Uuid::parse_str(&row.id).is_ok_and(|id| readable.contains(&id)))
        .collect();
    let external = read_external_states(store, cid, &approved)
        .await
        .map_err(|_| ())?;
    Ok(approved
        .into_iter()
        .map(|issue| {
            let external = Uuid::parse_str(&issue.id)
                .ok()
                .and_then(|id| external.get(&id).cloned())
                .unwrap_or(None);
            ContextRowData { issue, external }
        })
        .collect())
}

async fn load_failure_context(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    failure_ids: &[Uuid],
    disclosed_by_issue: &BTreeMap<Uuid, Vec<String>>,
    run_statuses: &BTreeMap<String, String>,
) -> Result<FailureContextData, ()> {
    let rows = load_context_rows(state, actor, cid, failure_ids).await?;
    let store = &state.store;
    let mut latest_native: BTreeMap<Uuid, (String, String, Option<String>)> = BTreeMap::new();
    if !failure_ids.is_empty() {
        let placeholders = vec!["?"; failure_ids.len()].join(", ");
        let sql = format!(
            "SELECT id, issue_id, status, scheduled_retry_at FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id IN ({placeholders}) \
             ORDER BY created_at DESC, id DESC"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
        for id in failure_ids {
            query = query.bind(id.to_string());
        }
        let fetched = query.fetch_all(store.pool()).await.map_err(|_| ())?;
        for row in &fetched {
            let Ok(issue_id) = req_text(row, "issue_id").map_err(|_| ()) else {
                continue;
            };
            let Ok(issue_uuid) = Uuid::parse_str(&issue_id) else {
                continue;
            };
            latest_native.entry(issue_uuid).or_insert_with(|| {
                (
                    req_text(row, "id").unwrap_or_default(),
                    req_text(row, "status").unwrap_or_default(),
                    opt_text(row, "scheduled_retry_at").ok().flatten(),
                )
            });
        }
    }
    let mut interruptions: BTreeMap<Uuid, Value> = BTreeMap::new();
    for row in &rows {
        let Ok(issue_uuid) = Uuid::parse_str(&row.issue.id) else {
            continue;
        };
        let Some(source_run_ids) = disclosed_by_issue.get(&issue_uuid) else {
            continue;
        };
        let terminal_task = matches!(row.issue.status.as_str(), "done" | "cancelled");
        let (state, observed_id, observed_status, next_retry) =
            match (terminal_task, latest_native.get(&issue_uuid)) {
                (true, Some((native_id, native_status, _))) => {
                    ("resolved", native_id.clone(), native_status.clone(), None)
                }
                (true, None) => {
                    let fallback = source_run_ids
                        .iter()
                        .find_map(|run_id| {
                            run_statuses
                                .get(run_id)
                                .map(|status| (run_id.clone(), status.clone()))
                        })
                        .unwrap_or_default();
                    (
                        "resolved",
                        fallback.0,
                        if fallback.1.is_empty() {
                            "failed".to_owned()
                        } else {
                            fallback.1
                        },
                        None,
                    )
                }
                (false, Some((native_id, native_status, retry_at))) => {
                    let state = match native_status.as_str() {
                        "queued" | "running" => "working",
                        "scheduled_retry" => "retry_scheduled",
                        "succeeded" => "resolved",
                        "failed" | "timed_out" => "failed",
                        _ => "failed",
                    };
                    let next_retry = if state == "retry_scheduled" {
                        retry_at.as_deref().map(rfc3339_json)
                    } else {
                        None
                    };
                    (state, native_id.clone(), native_status.clone(), next_retry)
                }
                (false, None) => {
                    let fallback = source_run_ids
                        .iter()
                        .find_map(|run_id| {
                            run_statuses
                                .get(run_id)
                                .map(|status| (run_id.clone(), status.clone()))
                        })
                        .unwrap_or_default();
                    (
                        "failed",
                        fallback.0,
                        if fallback.1.is_empty() {
                            "failed".to_owned()
                        } else {
                            fallback.1
                        },
                        None,
                    )
                }
            };
        interruptions.insert(
            issue_uuid,
            serde_json::json!({
                "intentId": null,
                "responsibility": "system",
                "state": state,
                "nextRetryAt": next_retry,
                "canRetry": false,
                "userAction": null,
                "sourceRunIds": source_run_ids,
                "observedRunId": observed_id,
                "observedRunStatus": observed_status,
            }),
        );
    }
    Ok(FailureContextData {
        rows,
        interruptions,
    })
}

fn render_mine_issue(
    row: &MineIssue,
    parent_id: Option<String>,
    external: Option<&str>,
    primary: Option<&PrimaryRow>,
    interruption: Option<Value>,
    list_projection: &str,
) -> Value {
    let description = row.description.as_ref().map(|text| {
        let redacted = paperclip_domain::redaction::redact_text(text);
        redacted.chars().take(1200).collect::<String>()
    });
    let time_or_null = |value: &Option<String>| -> Value {
        value.as_deref().map(rfc3339_json).unwrap_or(Value::Null)
    };
    let opt_string = |value: &Option<String>| -> Value {
        value.clone().map(Value::String).unwrap_or(Value::Null)
    };
    let mut map = serde_json::Map::new();
    let mut put = |key: &str, value: Value| {
        map.insert(key.to_owned(), value);
    };
    put("id", Value::String(row.id.clone()));
    put("companyId", Value::String(row.company_id.clone()));
    put("projectId", opt_string(&row.project_id));
    put("projectWorkspaceId", opt_string(&row.project_workspace_id));
    put("goalId", opt_string(&row.goal_id));
    put(
        "parentId",
        parent_id.map(Value::String).unwrap_or(Value::Null),
    );
    put("visibility", Value::String(row.visibility.clone()));
    put("privacyRootIssueId", Value::Null);
    put(
        "title",
        Value::String(paperclip_domain::redaction::redact_text(&row.title)),
    );
    put(
        "description",
        description.map(Value::String).unwrap_or(Value::Null),
    );
    put("status", Value::String(row.status.clone()));
    put("scope", opt_string(&row.scope));
    put("workMode", opt_string(&row.work_mode));
    put("priority", Value::String(row.priority.clone()));
    put("reviewPolicy", Value::Null);
    put("assigneeAgentId", opt_string(&row.assignee_agent_id));
    put("assigneeUserId", opt_string(&row.assignee_user_id));
    put("checkoutRunId", opt_string(&row.checkout_run_id));
    put("executionRunId", opt_string(&row.execution_run_id));
    put("executionAgentNameKey", Value::Null);
    put("executionLockedAt", time_or_null(&row.execution_locked_at));
    put("createdByAgentId", opt_string(&row.created_by_agent_id));
    put("createdByUserId", opt_string(&row.created_by_user_id));
    put(
        "issueNumber",
        row.issue_number
            .map(|n| serde_json::json!(n))
            .unwrap_or(Value::Null),
    );
    put("identifier", opt_string(&row.identifier));
    put("originKind", opt_string(&row.origin_kind));
    put("originId", opt_string(&row.origin_id));
    put("originRunId", opt_string(&row.origin_run_id));
    put("requestDepth", Value::Null);
    put("billingCode", opt_string(&row.billing_code));
    put(
        "executionWorkspaceId",
        opt_string(&row.execution_workspace_id),
    );
    put("startedAt", time_or_null(&row.started_at));
    put("completedAt", time_or_null(&row.completed_at));
    put("cancelledAt", time_or_null(&row.cancelled_at));
    put("createdAt", rfc3339_json(&row.created_at));
    put("updatedAt", rfc3339_json(&row.updated_at));
    put(
        "externalConversationState",
        external
            .map(|text| Value::String(text.to_owned()))
            .unwrap_or(Value::Null),
    );
    put("labelIds", Value::Array(Vec::new()));
    put("labels", Value::Array(Vec::new()));
    put("blockedBy", Value::Null);
    put("blockerAttention", Value::Null);
    put("reviewAttention", Value::Null);
    put("blockedInboxAttention", Value::Null);
    put("scheduledRetry", Value::Null);
    put(
        "liveDescendantCount",
        primary
            .map(|p| serde_json::json!(p.live_descendants))
            .unwrap_or(Value::Null),
    );
    put(
        "runningDescendantCount",
        primary
            .map(|p| serde_json::json!(p.running_descendants))
            .unwrap_or(Value::Null),
    );
    put(
        "myLastTouchAt",
        primary
            .and_then(|p| p.facts.last_touch_at.as_deref())
            .map(rfc3339_json)
            .unwrap_or(Value::Null),
    );
    put(
        "lastExternalCommentAt",
        primary
            .and_then(|p| p.facts.last_external_at.as_deref())
            .map(rfc3339_json)
            .unwrap_or(Value::Null),
    );
    put(
        "lastActivityAt",
        primary
            .map(|p| rfc3339_json(&p.last_activity_at))
            .unwrap_or(Value::Null),
    );
    put(
        "isUnreadForMe",
        primary
            .map(|p| Value::Bool(p.facts.unread))
            .unwrap_or(Value::Null),
    );
    put(
        "isArchivedForMe",
        primary.map(|_| Value::Bool(false)).unwrap_or(Value::Null),
    );
    put("activeRecoveryAction", Value::Null);
    put("interruption", interruption.unwrap_or(Value::Null));
    put("successfulRunHandoff", Value::Null);
    put("listProjection", Value::String(list_projection.to_owned()));
    Value::Object(map)
}

fn compose_snapshot(
    cid: Uuid,
    uid: &str,
    primary: Result<PrimaryData, ApiError>,
    runs: Result<RunsData, ()>,
    parents: Result<ContextBranchData, ()>,
    failure_ctx: Result<FailureContextData, ()>,
) -> Result<Value, ApiError> {
    let primary = primary?;
    let parents_failed = parents.is_err();
    let failure_ctx_failed = failure_ctx.is_err();
    let mut failure_error: Option<Value> = None;
    let mut context_error: Option<Value> = None;
    let runs_data = match runs {
        Ok(data) => data,
        Err(()) => {
            failure_error = Some(serde_json::json!({
                "status": 503,
                "message": "Could not load failed runs",
            }));
            RunsData::default()
        }
    };
    let parent_rows = match parents {
        Ok(data) => data.rows,
        Err(()) => Vec::new(),
    };
    let (failure_rows, interruptions) = match failure_ctx {
        Ok(data) => (data.rows, data.interruptions),
        Err(()) => (Vec::new(), BTreeMap::new()),
    };
    if parents_failed || failure_ctx_failed {
        context_error = Some(serde_json::json!({
            "status": 503,
            "message": "Could not load task context",
        }));
    }
    let parents_ok = !parents_failed;
    let primary_ids: BTreeSet<Uuid> = primary
        .rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.issue.id).ok())
        .collect();
    let parent_context_ids: BTreeSet<Uuid> = parent_rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.issue.id).ok())
        .collect();

    let mut issues: Vec<Value> = Vec::with_capacity(primary.rows.len());
    for row in &primary.rows {
        let parent_id = row
            .issue
            .parent_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok())
            .filter(|parent| {
                primary_ids.contains(parent) || (parents_ok && parent_context_ids.contains(parent))
            })
            .map(|parent| parent.to_string());
        issues.push(render_mine_issue(
            &row.issue,
            parent_id,
            row.external.as_deref(),
            Some(row),
            None,
            "rows",
        ));
    }

    let mut context_issues: Vec<Value> = Vec::new();
    let mut positions: BTreeMap<Uuid, usize> = BTreeMap::new();
    let mut sorted_parents = parent_rows;
    sorted_parents.sort_by(|a, b| a.issue.id.cmp(&b.issue.id));
    for row in &sorted_parents {
        if let Ok(id) = Uuid::parse_str(&row.issue.id) {
            positions.insert(id, context_issues.len());
        }
        context_issues.push(render_mine_issue(
            &row.issue,
            None,
            row.external.as_deref(),
            None,
            None,
            "index",
        ));
    }
    let mut sorted_failure = failure_rows;
    sorted_failure.sort_by(|a, b| a.issue.id.cmp(&b.issue.id));
    for row in &sorted_failure {
        let Ok(id) = Uuid::parse_str(&row.issue.id) else {
            continue;
        };
        let interruption = interruptions.get(&id).cloned().unwrap_or(Value::Null);
        let rendered = render_mine_issue(
            &row.issue,
            None,
            row.external.as_deref(),
            None,
            Some(interruption),
            "rows",
        );
        if let Some(position) = positions.get(&id).copied() {
            context_issues[position] = rendered;
        } else {
            positions.insert(id, context_issues.len());
            context_issues.push(rendered);
        }
    }

    let failure_issue_ids: Vec<String> = if failure_ctx_failed {
        Vec::new()
    } else {
        runs_data
            .failure_issue_ids
            .iter()
            .map(|id| id.to_string())
            .collect()
    };

    Ok(serde_json::json!({
        "companyId": cid.to_string(),
        "userId": uid,
        "issues": issues,
        "contextIssues": context_issues,
        "failureRuns": runs_data.runs,
        "failureIssueIds": failure_issue_ids,
        "failureError": failure_error,
        "contextError": context_error,
    }))
}

async fn build_snapshot(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    uid: &str,
) -> Result<Value, ApiError> {
    let statuses = usual_statuses();
    let (primary, runs) = tokio::join!(
        load_primary(state, actor, cid, uid, &statuses),
        load_failure_branch(state, actor, cid),
    );
    let primary_data = match primary {
        Ok(data) => data,
        Err(err) => return Err(err),
    };
    let primary_ids: BTreeSet<Uuid> = primary_data
        .rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.issue.id).ok())
        .collect();
    let mut parent_id_set: BTreeSet<Uuid> = BTreeSet::new();
    for row in &primary_data.rows {
        if let Some(parent) = row
            .issue
            .parent_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok())
            && !primary_ids.contains(&parent)
        {
            parent_id_set.insert(parent);
        }
    }
    let parent_ids: Vec<Uuid> = parent_id_set.iter().copied().collect();
    let (failure_ids, disclosed, run_statuses) = match &runs {
        Ok(data) => (
            data.failure_issue_ids.clone(),
            data.disclosed_by_issue.clone(),
            data.run_statuses.clone(),
        ),
        Err(()) => (Vec::new(), BTreeMap::new(), BTreeMap::new()),
    };
    let (parents, failure_ctx) = tokio::join!(
        load_context_rows(state, actor, cid, &parent_ids),
        load_failure_context(state, actor, cid, &failure_ids, &disclosed, &run_statuses),
    );
    let parents_result = parents.map(|rows| ContextBranchData { rows });
    let failure_result = failure_ctx;
    let mut snapshot = compose_snapshot(
        cid,
        uid,
        Ok(primary_data),
        runs,
        parents_result,
        failure_result,
    )?;
    // Reading a task does not grant its project (D75).
    let projects = readable_projects(&state.store, actor, cid).await?;
    for list in ["issues", "contextIssues"] {
        for row in snapshot[list].as_array_mut().into_iter().flatten() {
            if !names_readable_project(&projects, row["projectId"].as_str()) {
                row["projectId"] = Value::Null;
                row["projectWorkspaceId"] = Value::Null;
            }
        }
        if let Some(rows) = snapshot[list].as_array_mut() {
            label_rows(state, rows).await?;
        }
    }
    Ok(snapshot)
}

/// Tell the labels of each of these tasks.
async fn label_rows(state: &AppState, rows: &mut [Value]) -> Result<(), ApiError> {
    fn id_of(row: &Value) -> Option<Uuid> {
        Uuid::parse_str(row["id"].as_str()?).ok()
    }
    let ids: Vec<Uuid> = rows.iter().filter_map(id_of).collect();
    let labels = state.store.labels_of_tasks(&ids).await?;
    for row in rows {
        let of = id_of(row).and_then(|id| labels.get(&id));
        show_labels(row, of);
    }
    Ok(())
}

async fn mine_by_id(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let uid = mine_board_user(&actor)?;
    let cid = Uuid::parse_str(cid_raw.trim()).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(cid)?;
    state.store.get_company(cid).await.map_err(ApiError::from)?;
    reject_query(&raw_query)?;
    let Some(_guard) = enter_mine(cid, &uid)? else {
        return Ok(too_many_mine_response());
    };
    let value = build_snapshot(&state, &actor, cid, &uid).await?;
    Ok(snapshot_response(value))
}

/// What an agent may read of the inbox of a person (TS
/// `GET /agents/me/inbox/mine`).
async fn mine_for_agent(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let Actor::Agent { company_id, .. } = &actor else {
        return Err(ApiError::unauthorized("Agent authentication required"));
    };
    let said = |key: &str| query.get(key).map(|text| text.trim());
    let Some(person) = said("userId").filter(|person| !person.is_empty()) else {
        return Err(ApiError::bad_request("userId is required"));
    };
    let statuses = match said("status") {
        None => usual_statuses(),
        Some("") => return Err(ApiError::bad_request("status must not be empty")),
        Some(status) => {
            let all = status.split(',').map(str::trim);
            all.filter(|one| !one.is_empty())
                .map(str::to_owned)
                .collect()
        }
    };
    let cid = *company_id;
    let mine = load_primary(&state, &actor, cid, person, &statuses).await?;
    let mut rows: Vec<Value> = Vec::with_capacity(mine.rows.len());
    for row in &mine.rows {
        let (issue, external) = (&row.issue, row.external.as_deref());
        let parent = issue.parent_id.clone();
        rows.push(render_mine_issue(
            issue,
            parent,
            external,
            Some(row),
            None,
            "rows",
        ));
    }
    label_rows(&state, &mut rows).await?;
    redact_issue_references(&state.store, &actor, cid, &mut rows).await?;
    for row in &mut rows {
        for key in ["parentId", "projectId"] {
            if row.get(key).is_none() {
                row[key] = Value::Null;
            }
        }
    }
    Ok(Json(Value::Array(rows)))
}

fn company_not_found() -> ApiError {
    ApiError::not_found("Company not found")
}

async fn mine_by_prefix(
    State(state): State<AppState>,
    actor: Actor,
    Path(prefix_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let uid = mine_board_user(&actor)?;
    reject_query(&raw_query)?;
    let folded = prefix_raw.trim().to_ascii_uppercase();
    if folded.is_empty() || folded.encode_utf16().count() > 32 {
        return Err(company_not_found());
    }
    let Some(cid) = company_id_by_prefix(&state.store, &folded)
        .await
        .map_err(|_| internal_error())?
    else {
        return Err(company_not_found());
    };
    if !actor.can_access_company(cid) {
        return Err(company_not_found());
    }
    let Some(_guard) = enter_mine(cid, &uid)? else {
        return Ok(too_many_mine_response());
    };
    let value = build_snapshot(&state, &actor, cid, &uid).await?;
    Ok(snapshot_response(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-inbox-mine-test-{}-{}",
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
            source: BoardSource::Session,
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
            source: BoardSource::Session,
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
            source: BoardSource::LocalImplicit,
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

    async fn call_mine_id(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: Option<&str>,
    ) -> (StatusCode, Value, String) {
        decode(
            mine_by_id(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                RawQuery(query.map(str::to_owned)),
            )
            .await,
        )
        .await
    }

    async fn call_mine_prefix(
        state: &AppState,
        actor: Actor,
        prefix: &str,
        query: Option<&str>,
    ) -> (StatusCode, Value, String) {
        decode(
            mine_by_prefix(
                State(state.clone()),
                actor,
                Path(prefix.to_owned()),
                RawQuery(query.map(str::to_owned)),
            )
            .await,
        )
        .await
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

    #[allow(clippy::too_many_arguments)]
    async fn seed_issue_in(
        state: &AppState,
        cid: Uuid,
        title: &str,
        parent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
        at: &str,
    ) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: assignee_user_id.map(str::to_owned),
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        sql_exec(
            state,
            "UPDATE issues SET created_at = ?, updated_at = ? WHERE id = ?",
            vec![at.to_owned(), at.to_owned(), issue.id.to_string()],
        )
        .await;
        issue.id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str) -> Uuid {
        seed_issue_in(state, cid, title, None, None, "2026-01-01T00:00:00.000Z").await
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_comment(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        author_user_id: Option<&str>,
        body: &str,
        metadata: Option<&str>,
        at: &str,
    ) {
        sql_exec(
            state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, body, metadata, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                author_user_id.unwrap_or_default().to_owned(),
                body.to_owned(),
                metadata.unwrap_or_default().to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        status: &str,
        at: &str,
        snapshot: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut query = sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, ?, ?, ?)",
        );
        query = query.bind(id.to_string());
        query = query.bind(cid.to_string());
        query = query.bind(agent_id.to_string());
        query = query.bind(issue_id.map(|v| v.to_string()));
        query = query.bind(status.to_owned());
        query = query.bind(snapshot.unwrap_or_default().to_owned());
        query = query.bind(at.to_owned());
        query = query.bind(at.to_owned());
        query.execute(state.store.pool()).await.expect("run insert");
        id
    }

    async fn seed_run_missing_issue(
        state: &AppState,
        cid: Uuid,
        agent_id: Uuid,
        missing_issue_id: Uuid,
        status: &str,
        at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let mut conn = state.store.pool().acquire().await.expect("pool connection");
        sqlx::query("PRAGMA foreign_keys = OFF")
            .execute(&mut *conn)
            .await
            .expect("fk off");
        sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, NULL, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(missing_issue_id.to_string())
        .bind(status.to_owned())
        .bind(at.to_owned())
        .bind(at.to_owned())
        .execute(&mut *conn)
        .await
        .expect("missing run insert");
        sqlx::query("PRAGMA foreign_keys = ON")
            .execute(&mut *conn)
            .await
            .expect("fk on");
        id
    }

    async fn seed_archive(state: &AppState, cid: Uuid, issue_id: Uuid, user_id: &str, at: &str) {
        sql_exec(
            state,
            "INSERT INTO issue_inbox_archives \
                 (id, company_id, issue_id, user_id, archived_at, created_at, updated_at) \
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

    // One argument per inserted column. A seed struct would only rename the same list.
    #[allow(clippy::too_many_arguments)]
    async fn seed_activity(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        actor_type: &str,
        actor_id: &str,
        action: &str,
        details: &str,
        at: &str,
    ) {
        sql_exec(
            state,
            "INSERT INTO activity_log \
                 (id, company_id, actor_type, actor_id, action, entity_type, entity_id, details, created_at) \
             VALUES (?, ?, ?, ?, ?, 'issue', ?, ?, ?)",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                actor_type.to_owned(),
                actor_id.to_owned(),
                action.to_owned(),
                issue_id.to_string(),
                details.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
    }

    fn issue_ids(body: &Value, key: &str) -> Vec<String> {
        body[key]
            .as_array()
            .expect("array")
            .iter()
            .filter_map(|item| item["id"].as_str().map(str::to_owned))
            .collect()
    }

    #[tokio::test]
    async fn mine_rights_and_prefix_are_uniform() {
        let state = memory_state().await;
        let cid = seed_company(&state, "ACME").await;
        let other_cid = seed_company(&state, "OT").await;
        seed_company(&state, "AMB").await;
        seed_company(&state, "amb").await;
        let own_agent = seed_agent(&state, cid, "own").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let (_viewer_id, viewer) = seeded_board_actor(&state, cid).await;
        let (_member_id, member) = seeded_board_actor(&state, cid).await;
        let admin = seeded_admin_actor(&state).await;
        seed_issue(&state, cid, "Mine task").await;

        let actors: Vec<(Actor, StatusCode, Option<&str>)> = vec![
            (
                Actor::None,
                StatusCode::UNAUTHORIZED,
                Some("authentication required"),
            ),
            (
                agent_actor(own_agent, cid),
                StatusCode::FORBIDDEN,
                Some("board access required"),
            ),
            (
                agent_actor(foreign_agent, other_cid),
                StatusCode::FORBIDDEN,
                Some("board access required"),
            ),
            (viewer.clone(), StatusCode::OK, None),
            (member, StatusCode::OK, None),
            (admin.clone(), StatusCode::OK, None),
            (local_board_actor(), StatusCode::OK, None),
        ];
        for (actor, expected_status, expected_error) in &actors {
            let (status, body, _) = call_mine_id(&state, actor.clone(), cid, None).await;
            assert_eq!(status, *expected_status, "id path {body}");
            if let Some(error) = expected_error {
                assert_eq!(body["error"], *error);
            }
            let (status, body, _) = call_mine_prefix(&state, actor.clone(), "acme", None).await;
            assert_eq!(status, *expected_status, "prefix path {body}");
            if let Some(error) = expected_error {
                assert_eq!(body["error"], *error);
            }
        }

        let (status, body, _) = call_mine_prefix(&state, viewer.clone(), "ACME", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = call_mine_prefix(&state, viewer.clone(), "  acme  ", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body, _) = call_mine_prefix(&state, viewer.clone(), "ZZZZ", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Company not found");

        let (status, body, _) = call_mine_prefix(&state, admin.clone(), "amb", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Company not found");

        let (status, body, _) = call_mine_prefix(&state, viewer.clone(), "OT", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Company not found");

        let (status, body, _) = call_mine_id(&state, admin, Uuid::new_v4(), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        let (status, by_id, _) = call_mine_id(&state, viewer.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK);
        let (status, by_prefix, _) = call_mine_prefix(&state, viewer, "acme", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(by_id, by_prefix);

        let app = crate::app(state.clone());
        for uri in [
            format!("/api/companies/{cid}/inbox/mine"),
            "/api/companies/by-prefix/acme/inbox/mine".to_owned(),
        ] {
            let mut req = Request::builder()
                .method(Method::GET)
                .uri(uri.as_str())
                .header("host", "localhost")
                .body(Body::empty())
                .expect("request");
            req.extensions_mut().insert(ConnectInfo(peer(7)));
            let response = app.clone().oneshot(req).await.expect("oneshot");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn mine_rejects_any_query() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        for query in ["userId=someone", "limit=1", "view=mine", "foo=bar"] {
            let (status, body, _) = call_mine_id(&state, actor.clone(), cid, Some(query)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}");
            assert_eq!(
                body["error"],
                "The Mine snapshot does not accept query parameters"
            );
            let (status, body, _) =
                call_mine_prefix(&state, actor.clone(), "AC", Some(query)).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query} {body}");
            assert_eq!(
                body["error"],
                "The Mine snapshot does not accept query parameters"
            );
        }
        let (status, body, _) = call_mine_id(&state, actor, cid, Some("")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn mine_is_personal_and_archive_reactivates() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let (user_b, actor_b) = seeded_board_actor(&state, cid).await;
        let at = "2026-01-01T00:00:00.000Z";

        let issue1 =
            seed_issue_in(&state, cid, "Task one", None, Some(&user_a.to_string()), at).await;
        let issue2 = seed_issue(&state, cid, "Task two").await;
        let issue3 = seed_issue(&state, cid, "Task three").await;
        let issue4 = seed_issue_in(
            &state,
            cid,
            "Task four",
            None,
            Some(&user_a.to_string()),
            at,
        )
        .await;
        let issue5 = seed_issue_in(
            &state,
            cid,
            "Task five",
            None,
            Some(&user_a.to_string()),
            at,
        )
        .await;

        seed_comment(
            &state,
            cid,
            issue1,
            Some(&user_b.to_string()),
            "b reply",
            None,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        seed_comment(
            &state,
            cid,
            issue2,
            Some(&user_a.to_string()),
            "a note",
            None,
            "2026-01-01T01:00:00.000Z",
        )
        .await;
        seed_comment(
            &state,
            cid,
            issue2,
            Some(&user_b.to_string()),
            "b reply two",
            None,
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        seed_comment(
            &state,
            cid,
            issue3,
            Some(&user_a.to_string()),
            "chat note",
            Some(r#"{"sourceChannel":"chat"}"#),
            "2026-01-01T02:00:00.000Z",
        )
        .await;

        let (status, body, _) = call_mine_id(&state, actor_a.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let a_ids = issue_ids(&body, "issues");
        assert!(a_ids.contains(&issue1.to_string()), "{a_ids:?}");
        assert!(a_ids.contains(&issue2.to_string()), "{a_ids:?}");
        assert!(!a_ids.contains(&issue3.to_string()), "{a_ids:?}");
        let issue1_row = body["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .find(|row| row["id"] == issue1.to_string())
            .expect("issue1 row");
        assert_eq!(issue1_row["isUnreadForMe"], true);
        assert_eq!(issue1_row["isArchivedForMe"], false);

        let (status, body, _) = call_mine_id(&state, actor_b.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let b_ids = issue_ids(&body, "issues");
        assert!(b_ids.contains(&issue1.to_string()), "{b_ids:?}");
        assert!(b_ids.contains(&issue2.to_string()), "{b_ids:?}");
        assert!(!b_ids.contains(&issue3.to_string()), "{b_ids:?}");
        let issue2_row_b = body["issues"]
            .as_array()
            .expect("issues")
            .iter()
            .find(|row| row["id"] == issue2.to_string())
            .expect("issue2 row");
        assert_eq!(issue2_row_b["isUnreadForMe"], false);

        seed_archive(
            &state,
            cid,
            issue4,
            &user_a.to_string(),
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let (status, body, _) = call_mine_id(&state, actor_a.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!issue_ids(&body, "issues").contains(&issue4.to_string()));

        seed_comment(
            &state,
            cid,
            issue4,
            Some(&user_b.to_string()),
            &format!("ping ](user://{user_a})"),
            None,
            "2026-01-06T00:00:00.000Z",
        )
        .await;
        let (status, body, _) = call_mine_id(&state, actor_a.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(issue_ids(&body, "issues").contains(&issue4.to_string()));

        seed_archive(
            &state,
            cid,
            issue5,
            &user_a.to_string(),
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let (status, body, _) = call_mine_id(&state, actor_a.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!issue_ids(&body, "issues").contains(&issue5.to_string()));

        seed_activity(
            &state,
            cid,
            issue5,
            "system",
            "system",
            "issue.updated",
            r#"{"status":"in_review","_previous":{"status":"todo"}}"#,
            "2026-01-06T00:00:00.000Z",
        )
        .await;
        sql_exec(
            &state,
            "UPDATE issues SET status = 'in_review' WHERE id = ?",
            vec![issue5.to_string()],
        )
        .await;
        let (status, body, _) = call_mine_id(&state, actor_a, cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(issue_ids(&body, "issues").contains(&issue5.to_string()));
    }

    #[tokio::test]
    async fn mine_caps_and_sorts_before_projection() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;

        let mut task_ids: Vec<Uuid> = Vec::new();
        for index in 0..105 {
            let id = seed_issue_in(
                &state,
                cid,
                &format!("Task {index}"),
                None,
                Some(&user_a.to_string()),
                "2026-01-01T00:00:00.000Z",
            )
            .await;
            task_ids.push(id);
        }
        let boosted = task_ids[7];
        seed_activity(
            &state,
            cid,
            boosted,
            "system",
            "system",
            "issue.updated",
            r#"{"status":"todo"}"#,
            "2026-02-01T00:00:00.000Z",
        )
        .await;

        let child = seed_issue_in(
            &state,
            cid,
            "Child task",
            Some(boosted),
            None,
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let grandchild = seed_issue_in(
            &state,
            cid,
            "Grandchild task",
            Some(child),
            None,
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_run(
            &state,
            cid,
            agent,
            Some(child),
            "queued",
            "2026-01-02T00:00:00.000Z",
            None,
        )
        .await;
        seed_run(
            &state,
            cid,
            agent,
            Some(grandchild),
            "running",
            "2026-01-02T01:00:00.000Z",
            None,
        )
        .await;

        let suppressed_agent = seed_agent(&state, cid, "suppressed").await;
        let present_agent = seed_agent(&state, cid, "present").await;
        let base = parse_rfc3339("2026-03-01T00:00:00.000Z").expect("base time");
        let mut present_run_id = Uuid::nil();
        for position in 0..205usize {
            let at =
                format_rfc3339_millis(base + time::Duration::minutes((204 - position) as i64 * 10));
            let (run_agent, status) = if position == 0 {
                (suppressed_agent, "succeeded")
            } else if position == 1 {
                (suppressed_agent, "failed")
            } else if position == 150 {
                (present_agent, "failed")
            } else {
                let filler = seed_agent(&state, cid, &format!("filler-{position}")).await;
                (filler, "succeeded")
            };
            let run_id = seed_run(&state, cid, run_agent, None, status, &at, None).await;
            if position == 150 {
                present_run_id = run_id;
            }
        }

        let (status, body, _) = call_mine_id(&state, actor_a, cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let issues = body["issues"].as_array().expect("issues");
        assert_eq!(issues.len(), 100);
        assert_eq!(issues[0]["id"], boosted.to_string());
        assert_eq!(issues[0]["liveDescendantCount"], 2);
        assert_eq!(issues[0]["runningDescendantCount"], 1);
        let unique: std::collections::HashSet<String> = issues
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(unique.len(), 100);
        let failure_runs = body["failureRuns"].as_array().expect("failureRuns");
        assert_eq!(failure_runs.len(), 1);
        assert_eq!(failure_runs[0]["id"], present_run_id.to_string());
        assert_eq!(failure_runs[0]["status"], "failed");
    }

    #[tokio::test]
    async fn mine_loads_visible_archived_parents_and_rich_failure_context() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor_a) = seeded_board_actor(&state, cid).await;
        let agent1 = seed_agent(&state, cid, "agent-one").await;
        let agent2 = seed_agent(&state, cid, "agent-two").await;

        let parent = seed_issue_in(
            &state,
            cid,
            "Archived parent",
            None,
            Some(&user_a.to_string()),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_archive(
            &state,
            cid,
            parent,
            &user_a.to_string(),
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let child = seed_issue_in(
            &state,
            cid,
            "Child task",
            Some(parent),
            Some(&user_a.to_string()),
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let failure_parent = seed_issue(&state, cid, "Failure parent").await;
        let child2 = seed_issue_in(
            &state,
            cid,
            "Second child",
            Some(failure_parent),
            Some(&user_a.to_string()),
            "2026-01-01T00:00:00.000Z",
        )
        .await;

        let failed_run = seed_run(
            &state,
            cid,
            agent1,
            Some(failure_parent),
            "failed",
            "2026-01-02T00:00:00.000Z",
            None,
        )
        .await;
        seed_run(
            &state,
            cid,
            agent2,
            Some(failure_parent),
            "succeeded",
            "2026-01-03T00:00:00.000Z",
            None,
        )
        .await;

        let (status, body, _) = call_mine_id(&state, actor_a, cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let primary = issue_ids(&body, "issues");
        assert!(primary.contains(&child.to_string()), "{primary:?}");
        assert!(primary.contains(&child2.to_string()), "{primary:?}");
        assert!(!primary.contains(&parent.to_string()), "{primary:?}");

        let context = body["contextIssues"].as_array().expect("contextIssues");
        let context_ids: Vec<String> = context
            .iter()
            .filter_map(|row| row["id"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            context_ids
                .iter()
                .filter(|id| **id == parent.to_string())
                .count(),
            1
        );
        assert_eq!(
            context_ids
                .iter()
                .filter(|id| **id == failure_parent.to_string())
                .count(),
            1
        );
        let parent_row = context
            .iter()
            .find(|row| row["id"] == parent.to_string())
            .expect("parent context row");
        assert_eq!(parent_row["listProjection"], "index");
        assert_eq!(parent_row["isArchivedForMe"], Value::Null);
        assert_eq!(parent_row["interruption"], Value::Null);
        let failure_row = context
            .iter()
            .find(|row| row["id"] == failure_parent.to_string())
            .expect("failure context row");
        assert_eq!(failure_row["listProjection"], "rows");
        assert_eq!(failure_row["interruption"]["state"], "resolved");
        assert_eq!(
            failure_row["interruption"]["sourceRunIds"][0],
            failed_run.to_string()
        );

        let failure_runs = body["failureRuns"].as_array().expect("failureRuns");
        assert!(
            failure_runs
                .iter()
                .any(|run| run["id"] == failed_run.to_string()),
            "{failure_runs:?}"
        );
        assert_eq!(body["failureIssueIds"][0], failure_parent.to_string());
        assert_eq!(body["failureError"], Value::Null);
        assert_eq!(body["contextError"], Value::Null);
    }

    #[tokio::test]
    async fn mine_locks_private_missing_foreign_and_conflicting_run_links() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let other_cid = seed_company(&state, "OT").await;
        let (_user, actor) = seeded_board_actor(&state, cid).await;
        let agent = seed_agent(&state, cid, "worker").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;

        let private_issue = seed_issue(&state, cid, "CANARYTITLE").await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            vec![private_issue.to_string()],
        )
        .await;
        let readable_x = seed_issue(&state, cid, "Readable X").await;
        let readable_y = seed_issue(&state, cid, "Readable Y").await;
        let missing_id = Uuid::new_v4();

        let private_run = seed_run(
            &state,
            cid,
            agent,
            Some(private_issue),
            "failed",
            "2026-01-04T00:00:00.000Z",
            None,
        )
        .await;
        let missing_run = seed_run_missing_issue(
            &state,
            cid,
            agent,
            missing_id,
            "failed",
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        let conflict_run = seed_run(
            &state,
            cid,
            agent,
            Some(readable_x),
            "failed",
            "2026-01-02T00:00:00.000Z",
            Some(&format!(r#"{{"issueId":"{readable_y}"}}"#)),
        )
        .await;
        let foreign_run = seed_run(
            &state,
            other_cid,
            foreign_agent,
            None,
            "failed",
            "2026-01-05T00:00:00.000Z",
            None,
        )
        .await;

        let (status, body, text) = call_mine_id(&state, actor, cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!text.contains("CANARYTITLE"), "{text}");
        assert!(!text.contains(&private_issue.to_string()), "{text}");
        assert!(!text.contains(&missing_id.to_string()), "{text}");
        assert!(!text.contains(&foreign_run.to_string()), "{text}");

        let failure_runs = body["failureRuns"].as_array().expect("failureRuns");
        assert_eq!(failure_runs.len(), 1);
        let run = &failure_runs[0];
        assert_eq!(run["id"], private_run.to_string());
        assert_eq!(run["redacted"], true);
        assert_eq!(run["scopeKind"], Value::Null);
        assert_eq!(run["issueId"], Value::Null);
        assert_eq!(run["contextSnapshot"], Value::Null);
        assert_eq!(run["responsibleUserId"], Value::Null);
        assert_eq!(run["error"], Value::Null);
        assert_eq!(run["errorCode"], Value::Null);
        assert_eq!(run["exitCode"], Value::Null);
        assert_eq!(run["signal"], Value::Null);
        let all_run_ids: Vec<&str> = failure_runs
            .iter()
            .filter_map(|run| run["id"].as_str())
            .collect();
        assert!(!all_run_ids.contains(&missing_run.to_string().as_str()));
        assert!(!all_run_ids.contains(&conflict_run.to_string().as_str()));
        assert_eq!(body["failureIssueIds"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn mine_optional_sources_fail_independently() {
        let cid = Uuid::new_v4();
        let primary_err = compose_snapshot(
            cid,
            "user-x",
            Err(internal_error()),
            Ok(RunsData::default()),
            Ok(ContextBranchData::default()),
            Ok(FailureContextData::default()),
        );
        assert!(primary_err.is_err());
        assert_eq!(
            primary_err.unwrap_err().status(),
            StatusCode::INTERNAL_SERVER_ERROR
        );

        let value = compose_snapshot(
            cid,
            "user-x",
            Ok(PrimaryData::default()),
            Err(()),
            Ok(ContextBranchData::default()),
            Ok(FailureContextData::default()),
        )
        .expect("runs failure still composes");
        assert_eq!(value["failureError"]["status"], 503);
        assert_eq!(
            value["failureError"]["message"],
            "Could not load failed runs"
        );
        assert_eq!(value["failureRuns"], serde_json::json!([]));
        assert_eq!(value["contextError"], Value::Null);

        let value = compose_snapshot(
            cid,
            "user-x",
            Ok(PrimaryData::default()),
            Ok(RunsData::default()),
            Err(()),
            Ok(FailureContextData::default()),
        )
        .expect("parent failure still composes");
        assert_eq!(value["contextError"]["status"], 503);
        assert_eq!(
            value["contextError"]["message"],
            "Could not load task context"
        );

        let mut runs_data = RunsData::default();
        let linked = Uuid::new_v4();
        runs_data.failure_issue_ids = vec![linked];
        let value = compose_snapshot(
            cid,
            "user-x",
            Ok(PrimaryData::default()),
            Ok(runs_data),
            Ok(ContextBranchData::default()),
            Err(()),
        )
        .expect("failure context failure still composes");
        assert_eq!(value["contextError"]["status"], 503);
        assert_eq!(value["failureIssueIds"], serde_json::json!([]));
    }

    #[tokio::test]
    async fn mine_repeats_without_caching_or_writing() {
        let state = memory_state().await;
        let cid = seed_company(&state, "AC").await;
        let (user_a, actor) = seeded_board_actor(&state, cid).await;
        let issue = seed_issue_in(
            &state,
            cid,
            "Repeat task",
            None,
            Some(&user_a.to_string()),
            "2026-01-01T00:00:00.000Z",
        )
        .await;

        let count_comments = |state: AppState| async move {
            let row = sqlx::query("SELECT COUNT(*) AS n FROM issue_comments")
                .fetch_one(state.store.pool())
                .await
                .expect("count");
            row.try_get::<i64, _>("n").expect("n")
        };
        let comments_before = count_comments(state.clone()).await;

        let (status, body1, _) = call_mine_id(&state, actor.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body1}");
        let (status, body2, _) = call_mine_id(&state, actor.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(body1, body2);
        assert_eq!(count_comments(state.clone()).await, comments_before);
        let row = sqlx::query("SELECT updated_at FROM issues WHERE id = ?")
            .bind(issue.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("issue row");
        assert_eq!(
            row.try_get::<String, _>("updated_at").expect("updated_at"),
            "2026-01-01T00:00:00.000Z"
        );

        seed_archive(
            &state,
            cid,
            issue,
            &user_a.to_string(),
            "2026-01-05T00:00:00.000Z",
        )
        .await;
        let (status, body3, _) = call_mine_id(&state, actor.clone(), cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body3}");
        assert!(!issue_ids(&body3, "issues").contains(&issue.to_string()));

        let uid = user_a.to_string();
        let mut guards: Vec<MineAdmission> = Vec::new();
        for _ in 0..8 {
            let guard = enter_mine(cid, &uid)
                .expect("admission result")
                .expect("guard granted");
            guards.push(guard);
        }
        let response = mine_by_id(
            State(state.clone()),
            actor.clone(),
            Path(cid.to_string()),
            RawQuery(None),
        )
        .await;
        let (status, _body, text) = decode(response).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert!(text.contains("Too many concurrent issue-list requests for this actor/client"));
        guards.pop();
        let (status, body, _) = call_mine_id(&state, actor, cid, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn an_agent_sees_of_an_inbox_what_it_may_read() {
        use crate::routes_summary_slots::tests::{World, status_of};
        let w = World::new().await;
        let ann = board_user_id(&w.ann);
        let open = w.task("Open", "todo", &w.ann, false).await;
        let off = w.task("Off", "cancelled", &w.ann, false).await;
        w.task("Own", "todo", &w.ann, true).await;
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            responsible_user_id: board_user_id(&w.ben),
            run_id: None,
            relayed_human_user_id: None,
        };
        let mine = async |by: &Actor, said: &[(&str, &str)]| {
            let said = said
                .iter()
                .map(|(key, text)| (key.to_string(), text.to_string()));
            let query = Query(said.collect::<HashMap<_, _>>());
            mine_for_agent(State(w.state.clone()), by.clone(), query).await
        };
        let ids = |rows: Json<Value>| -> Vec<Value> {
            let rows = rows.0.as_array().unwrap().iter();
            rows.map(|row| row["id"].clone()).collect()
        };
        let of_ann = ("userId", ann.as_str());
        let seen = mine(&agent, &[of_ann]).await.unwrap();
        assert_eq!(ids(seen), [serde_json::json!(open)]);
        let seen = mine(&agent, &[of_ann, ("status", "cancelled,done")]).await;
        assert_eq!(ids(seen.unwrap()), [serde_json::json!(off)]);
        assert_eq!(status_of(mine(&agent, &[]).await), 400);
        assert_eq!(status_of(mine(&agent, &[("userId", " ")]).await), 400);
        assert_eq!(status_of(mine(&w.ann, &[of_ann]).await), 401);
    }
}
