//! Issue summaries and blocked count (W2-01): a small ordered
//! summary batch and an unpaged blocked-attention count for
//! task views, plus the fixed hint on the unscoped address.
//! Read-only: these handlers never write.
//!
//! Threat sketch (plan): scope every read to the authorized
//! company; filter hidden/private issues, private projects
//! and personal conversations before projecting titles,
//! counts or hints; bound values are fixed SQL; navigation
//! uses the authenticated board identity.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::{Store, StoreError, StoreResult};
use paperclip_domain::redaction::redact_text;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_tree_control::tree_board_actor;
use crate::services::authorization::read_scope;
use crate::services::trust_preset::{
    PolicySource, ResolveCoreInput, TrustPresetResolution, is_issue_within_low_trust_boundary,
    is_low_trust_quarantined, resolve_core_trust_preset,
};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues", get(unscoped_issues_hint))
        .route("/api/companies/{cid}/issues/count", get(count_handler))
        .route(
            "/api/companies/{cid}/issues/summaries",
            get(summaries_handler),
        )
}

type HandlerResult = Result<Response, ApiError>;

fn pref_response(value: Value) -> HandlerResult {
    Ok((
        StatusCode::OK,
        [(axum::http::header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

/// Unscoped list address: fixed hint for every query, no
/// extractors, no store read (plan Step 3).
async fn unscoped_issues_hint() -> HandlerResult {
    Err(ApiError::bad_request(
        "Missing companyId in path. Use /api/companies/{companyId}/issues.".to_owned(),
    ))
}

/// Shared company gate: signed-in, UUID parse, company access,
/// existence — malformed/missing/inaccessible all collapse to
/// the uniform 404 `resource not found` after authentication.
async fn company_gate(state: &AppState, actor: &Actor, cid_raw: &str) -> Result<Uuid, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let company_id = Uuid::parse_str(cid_raw.trim()).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company_id)?;
    state
        .store
        .get_company(company_id)
        .await
        .map_err(ApiError::from)?;
    Ok(company_id)
}

/// Decode the raw query into ordered pairs (repeats preserved)
/// via a dummy-origin URL, never requested.
fn query_pairs(raw: &str) -> Vec<(String, String)> {
    let mut url = reqwest::Url::parse("http://paperclip.invalid/").expect("dummy origin parses");
    url.set_query(Some(raw));
    url.query_pairs()
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect()
}

fn values_of<'a>(pairs: &'a [(String, String)], key: &str) -> Vec<&'a str> {
    pairs
        .iter()
        .filter(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
        .collect()
}

/// Strict hyphenated UUID shape (8-4-4-4-12 hex).
fn parse_hyphenated_uuid(raw: &str) -> Option<Uuid> {
    let text = raw.trim();
    let parts: Vec<&str> = text.split('-').collect();
    if parts.len() != 5
        || parts[0].len() != 8
        || parts[1].len() != 4
        || parts[2].len() != 4
        || parts[3].len() != 4
        || parts[4].len() != 12
        || !text.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-')
    {
        return None;
    }
    Uuid::parse_str(text).ok()
}

const SUMMARIES_QUERY_ERROR: &str = "ids must contain one to 50 comma-separated UUIDs; navigation=true is the only optional parameter";

#[derive(Debug, Clone, PartialEq)]
struct SummariesQuery {
    ids: Vec<Uuid>,
    navigation: bool,
}

fn parse_summaries_query(pairs: &[(String, String)]) -> Result<SummariesQuery, ApiError> {
    let invalid = || ApiError::bad_request(SUMMARIES_QUERY_ERROR.to_owned());
    for (key, _) in pairs {
        if key != "ids" && key != "navigation" {
            return Err(invalid());
        }
    }
    let ids_values = values_of(pairs, "ids");
    if ids_values.len() != 1 {
        return Err(invalid());
    }
    let entries: Vec<&str> = ids_values[0].split(',').collect();
    if entries.is_empty() || entries.len() > 50 {
        return Err(invalid());
    }
    let mut ids: Vec<Uuid> = Vec::with_capacity(entries.len());
    let mut seen: HashSet<Uuid> = HashSet::new();
    for entry in entries {
        let parsed = parse_hyphenated_uuid(entry).ok_or_else(invalid)?;
        if seen.insert(parsed) {
            ids.push(parsed);
        }
    }
    if ids.is_empty() {
        return Err(invalid());
    }
    let navigation_values = values_of(pairs, "navigation");
    let navigation = match navigation_values.as_slice() {
        [] => false,
        ["true"] => true,
        _ => return Err(invalid()),
    };
    Ok(SummariesQuery { ids, navigation })
}

#[derive(Debug, Clone, PartialEq)]
enum AssigneeAgentFilter {
    Person(Uuid),
    Unassigned,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct CountQuery {
    descendant_ids: Option<Vec<Uuid>>,
    participant_agent_id: Option<Uuid>,
    project_id: Option<Uuid>,
    workspace_id: Option<Uuid>,
    execution_workspace_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    descendant_of: Option<Uuid>,
    created_from_issue_id: Option<Uuid>,
    label_id: Option<Uuid>,
    scopes: Vec<String>,
    statuses: Vec<String>,
    display_statuses: Vec<String>,
    origin_kind_prefix: Option<String>,
    origin_kind: Option<String>,
    origin_id: Option<String>,
    assignee_agent_id: Option<AssigneeAgentFilter>,
    assignee_user_id: Option<String>,
    q: Option<String>,
    has_plan_document: Option<bool>,
    include_routine_executions: bool,
    exclude_routine_executions: bool,
    include_plugin_operations: bool,
}

fn scalar_first<'a>(pairs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    values_of(pairs, key).first().copied()
}

fn scalar_trimmed(pairs: &[(String, String)], key: &str) -> Option<String> {
    scalar_first(pairs, key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn split_list_values(pairs: &[(String, String)], key: &str) -> Vec<String> {
    let mut out = Vec::new();
    for value in values_of(pairs, key) {
        for part in value.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn parse_count_uuid_field(pairs: &[(String, String)], key: &str) -> Result<Option<Uuid>, ApiError> {
    let values = values_of(pairs, key);
    match values.as_slice() {
        [] => Ok(None),
        [single] => {
            let trimmed = single.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            parse_hyphenated_uuid(trimmed)
                .map(Some)
                .ok_or_else(|| ApiError::validation(format!("{key} must be a UUID")))
        }
        _ => Err(ApiError::validation(format!("{key} must be a UUID"))),
    }
}

fn flag_enabled(pairs: &[(String, String)], key: &str) -> bool {
    matches!(scalar_first(pairs, key), Some("true" | "1"))
}

fn parse_count_query(pairs: &[(String, String)]) -> Result<CountQuery, ApiError> {
    let attention = values_of(pairs, "attention");
    if attention.as_slice() != ["blocked"] {
        return Err(ApiError::bad_request(
            "issues/count currently requires attention=blocked".to_owned(),
        ));
    }
    if !values_of(pairs, "limit").is_empty() || !values_of(pairs, "offset").is_empty() {
        return Err(ApiError::bad_request(
            "issues/count does not accept limit or offset".to_owned(),
        ));
    }
    let has_plan_values = values_of(pairs, "hasPlanDocument");
    let has_plan_document = match has_plan_values.as_slice() {
        [] => None,
        [single] => match *single {
            "true" | "1" => Some(true),
            "false" | "0" => Some(false),
            _ => {
                return Err(ApiError::bad_request(
                    "hasPlanDocument must be true or false when provided".to_owned(),
                ));
            }
        },
        _ => {
            return Err(ApiError::bad_request(
                "hasPlanDocument must be true or false when provided".to_owned(),
            ));
        }
    };

    let participant_agent_id = parse_count_uuid_field(pairs, "participantAgentId")?;
    let project_id = parse_count_uuid_field(pairs, "projectId")?;
    let workspace_id = parse_count_uuid_field(pairs, "workspaceId")?;
    let execution_workspace_id = parse_count_uuid_field(pairs, "executionWorkspaceId")?;
    let parent_id_raw = parse_count_uuid_field(pairs, "parentId")?;
    let parent_issue_id_raw = parse_count_uuid_field(pairs, "parentIssueId")?;
    let descendant_of = parse_count_uuid_field(pairs, "descendantOf")?;
    let created_from_issue_id = parse_count_uuid_field(pairs, "createdFromIssueId")?;
    let label_id = parse_count_uuid_field(pairs, "labelId")?;

    let scopes_raw = split_list_values(pairs, "scope");
    let mut scopes: Vec<String> = Vec::new();
    for scope in scopes_raw {
        if !matches!(scope.as_str(), "board" | "channel" | "agent" | "chat") {
            return Err(ApiError::bad_request(format!(
                "Invalid issue scope: {scope}"
            )));
        }
        if !scopes.contains(&scope) {
            scopes.push(scope);
        }
    }
    let statuses = split_list_values(pairs, "status");
    let display_statuses = split_list_values(pairs, "displayStatus");

    let origin_kind_prefix = {
        let values = values_of(pairs, "originKindPrefix");
        if values.is_empty() {
            None
        } else {
            let joined = values.join(",");
            if joined.is_empty() {
                None
            } else {
                Some(joined)
            }
        }
    };

    let assignee_agent_id = match scalar_first(pairs, "assigneeAgentId") {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.eq_ignore_ascii_case("null") {
                Some(AssigneeAgentFilter::Unassigned)
            } else {
                Some(AssigneeAgentFilter::Person(
                    parse_hyphenated_uuid(trimmed).ok_or_else(|| {
                        ApiError::validation("assigneeAgentId must be a UUID or 'null'".to_owned())
                    })?,
                ))
            }
        }
    };

    Ok(CountQuery {
        descendant_ids: None,
        participant_agent_id,
        project_id,
        workspace_id,
        execution_workspace_id,
        parent_id: parent_id_raw.or(parent_issue_id_raw),
        descendant_of,
        created_from_issue_id,
        label_id,
        scopes,
        statuses,
        display_statuses,
        origin_kind_prefix,
        origin_kind: scalar_trimmed(pairs, "originKind"),
        origin_id: scalar_trimmed(pairs, "originId"),
        assignee_agent_id,
        assignee_user_id: scalar_trimmed(pairs, "assigneeUserId"),
        q: scalar_trimmed(pairs, "q"),
        has_plan_document,
        include_routine_executions: flag_enabled(pairs, "includeRoutineExecutions"),
        exclude_routine_executions: flag_enabled(pairs, "excludeRoutineExecutions"),
        include_plugin_operations: flag_enabled(pairs, "includePluginOperations"),
    })
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
struct SummaryRow {
    id: String,
    company_id: String,
    title: String,
    identifier: Option<String>,
    status: String,
    updated_at: String,
    parent_id: Option<String>,
    project_id: Option<String>,
    assignee_agent_id: Option<String>,
    assignee_user_id: Option<String>,
    visibility: String,
    scope: Option<String>,
    created_by_user_id: Option<String>,
    created_by_agent_id: Option<String>,
    created_at: String,
    completed_at: Option<String>,
    execution_run_id: Option<String>,
    checkout_run_id: Option<String>,
    responsible_user_id: Option<String>,
    /// Only this person reads it, and its agent.
    personal_to: Option<String>,
    origin_kind: Option<String>,
    origin_id: Option<String>,
    origin_run_id: Option<String>,
    origin_issue_id: Option<String>,
    project_workspace_id: Option<String>,
    execution_workspace_id: Option<String>,
    description: Option<String>,
}

enum SummarySelection<'a> {
    Ids(&'a [Uuid]),
    Children(&'a [Uuid]),
    CountPage(&'a CountQuery, Option<Uuid>),
}

const SUMMARY_COLUMNS: &str = "id, company_id, title, identifier, status, updated_at, \
    parent_id, project_id, assignee_agent_id, assignee_user_id, visibility, scope, \
    created_by_user_id, created_by_agent_id, \
    created_at, completed_at, execution_run_id, checkout_run_id, responsible_user_id, \
    personal_to, origin_kind, origin_id, origin_run_id, origin_issue_id, project_workspace_id, \
    execution_workspace_id";

fn row_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<String> {
    Ok(row.try_get::<String, _>(name)?)
}

fn row_opt_text(row: &sqlx::any::AnyRow, name: &str) -> StoreResult<Option<String>> {
    Ok(row.try_get::<Option<String>, _>(name)?)
}

fn summary_row_from(
    row: &sqlx::any::AnyRow,
    description: Option<String>,
) -> StoreResult<SummaryRow> {
    Ok(SummaryRow {
        id: row_text(row, "id")?,
        company_id: row_text(row, "company_id")?,
        title: row_text(row, "title")?,
        identifier: row_opt_text(row, "identifier")?,
        status: row_text(row, "status")?,
        updated_at: row_text(row, "updated_at")?,
        parent_id: row_opt_text(row, "parent_id")?,
        project_id: row_opt_text(row, "project_id")?,
        assignee_agent_id: row_opt_text(row, "assignee_agent_id")?,
        assignee_user_id: row_opt_text(row, "assignee_user_id")?,
        visibility: row_text(row, "visibility")?,
        scope: row_opt_text(row, "scope")?,
        created_by_user_id: row_opt_text(row, "created_by_user_id")?,
        created_by_agent_id: row_opt_text(row, "created_by_agent_id")?,
        created_at: row_text(row, "created_at")?,
        completed_at: row_opt_text(row, "completed_at")?,
        execution_run_id: row_opt_text(row, "execution_run_id")?,
        checkout_run_id: row_opt_text(row, "checkout_run_id")?,
        responsible_user_id: row_opt_text(row, "responsible_user_id")?,
        personal_to: row_opt_text(row, "personal_to")?,
        origin_kind: row_opt_text(row, "origin_kind")?,
        origin_id: row_opt_text(row, "origin_id")?,
        origin_run_id: row_opt_text(row, "origin_run_id")?,
        origin_issue_id: row_opt_text(row, "origin_issue_id")?,
        project_workspace_id: row_opt_text(row, "project_workspace_id")?,
        execution_workspace_id: row_opt_text(row, "execution_workspace_id")?,
        description,
    })
}

fn escape_like_literal(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

async fn read_summary_rows(
    store: &Store,
    cid: Uuid,
    selected: SummarySelection<'_>,
) -> StoreResult<Vec<SummaryRow>> {
    let cid_text = cid.to_string();
    match selected {
        SummarySelection::Ids(ids) => {
            let mut out = Vec::new();
            for chunk in ids.chunks(200) {
                if chunk.is_empty() {
                    continue;
                }
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT {SUMMARY_COLUMNS} FROM issues \
                     WHERE company_id = ? AND hidden_at IS NULL AND id IN ({placeholders})"
                );
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
                for id in chunk {
                    query = query.bind(id.to_string());
                }
                let rows = query.fetch_all(store.pool()).await?;
                for row in &rows {
                    out.push(summary_row_from(row, None)?);
                }
            }
            Ok(out)
        }
        SummarySelection::Children(parent_ids) => {
            let mut out = Vec::new();
            for chunk in parent_ids.chunks(200) {
                if chunk.is_empty() {
                    continue;
                }
                let placeholders = vec!["?"; chunk.len()].join(", ");
                let sql = format!(
                    "SELECT {SUMMARY_COLUMNS} FROM issues \
                     WHERE company_id = ? AND hidden_at IS NULL \
                       AND parent_id IN ({placeholders}) \
                       AND conversation_agent_id IS NULL"
                );
                let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
                for id in chunk {
                    query = query.bind(id.to_string());
                }
                let rows = query.fetch_all(store.pool()).await?;
                for row in &rows {
                    out.push(summary_row_from(row, None)?);
                }
            }
            Ok(out)
        }
        SummarySelection::CountPage(count, cursor) => {
            let mut sql = format!(
                "SELECT {SUMMARY_COLUMNS}, description FROM issues \
                 WHERE company_id = ? AND hidden_at IS NULL \
                   AND status NOT IN ('done', 'cancelled')"
            );
            if cursor.is_some() {
                sql.push_str(" AND id > ?");
            }
            if count.project_id.is_some() {
                sql.push_str(" AND project_id = ?");
            }
            if count.workspace_id.is_some() {
                sql.push_str(" AND (project_workspace_id = ? OR execution_workspace_id = ?)");
            }
            if count.execution_workspace_id.is_some() {
                sql.push_str(" AND execution_workspace_id = ?");
            }
            if count.parent_id.is_some() {
                sql.push_str(" AND parent_id = ?");
            }
            if let Some(has_plan) = count.has_plan_document {
                if has_plan {
                    sql.push_str(
                        " AND EXISTS (SELECT 1 FROM issue_documents d \
                                     WHERE d.issue_id = issues.id AND d.key = 'plan')",
                    );
                } else {
                    sql.push_str(
                        " AND NOT EXISTS (SELECT 1 FROM issue_documents d \
                                          WHERE d.issue_id = issues.id AND d.key = 'plan')",
                    );
                }
            }
            if count.origin_kind.is_some() {
                sql.push_str(" AND origin_kind = ?");
            }
            if count.origin_id.is_some() {
                sql.push_str(" AND origin_id = ?");
            }
            if count.origin_kind_prefix.is_some() {
                sql.push_str(" AND origin_kind LIKE ? ESCAPE '\\'");
            }
            if !count.statuses.is_empty() {
                let placeholders = vec!["?"; count.statuses.len()].join(", ");
                sql.push_str(&format!(" AND status IN ({placeholders})"));
            }
            if !count.scopes.is_empty() {
                let placeholders = vec!["?"; count.scopes.len()].join(", ");
                sql.push_str(&format!(
                    " AND COALESCE(scope, 'board') IN ({placeholders})"
                ));
            } else if count.q.is_none() {
                sql.push_str(
                    " AND COALESCE(scope, 'board') NOT IN ('chat', 'channel') \
                     AND conversation_agent_id IS NULL",
                );
            }
            match &count.assignee_agent_id {
                Some(AssigneeAgentFilter::Person(_agent_id)) => {
                    sql.push_str(" AND assignee_agent_id = ?");
                }
                Some(AssigneeAgentFilter::Unassigned) => {
                    sql.push_str(" AND assignee_agent_id IS NULL AND assignee_user_id IS NULL");
                }
                None => {}
            }
            if count.assignee_user_id.is_some() {
                sql.push_str(" AND assignee_user_id = ?");
            }
            if count.participant_agent_id.is_some() {
                sql.push_str(
                    " AND (created_by_agent_id = ? OR assignee_agent_id = ? \
                          OR EXISTS (SELECT 1 FROM issue_comments c \
                                     WHERE c.company_id = ? AND c.issue_id = issues.id \
                                       AND c.author_agent_id = ?) \
                          OR EXISTS (SELECT 1 FROM activity_log al \
                                     WHERE al.company_id = ? AND al.entity_type = 'issue' \
                                       AND al.entity_id = issues.id AND al.agent_id = ?))",
                );
            }
            if count.created_from_issue_id.is_some() {
                sql.push_str(
                    " AND (origin_issue_id = ? \
                          OR origin_run_id IN (SELECT id FROM heartbeat_runs \
                                               WHERE company_id = ? AND issue_id = ?) \
                          OR (origin_issue_id IS NULL AND origin_run_id IS NULL \
                              AND EXISTS (SELECT 1 FROM activity_log al \
                                          JOIN heartbeat_runs r ON r.id = al.run_id \
                                          WHERE al.company_id = ? AND r.company_id = ? \
                                            AND r.issue_id = ? \
                                            AND al.entity_type = 'issue' \
                                            AND al.entity_id = issues.id \
                                            AND al.action IN ('issue.created', 'issue.child_created'))))",
                );
            }
            let plugin_excluded = !(count.include_plugin_operations
                || count.origin_kind.is_some()
                || count.origin_kind_prefix.is_some()
                || count.origin_id.is_some()
                || count.project_id.is_some());
            if plugin_excluded {
                sql.push_str(
                    " AND (origin_kind IS NULL OR NOT (\
                        origin_kind LIKE 'plugin:%:operation' ESCAPE '\\' \
                        OR origin_kind LIKE 'plugin:%:operation:%' ESCAPE '\\' \
                        OR origin_kind IN ('plugin:paperclipai.content-machine:case', \
                                           'plugin:paperclipai.content-machine:evaluation', \
                                           'plugin:paperclipai.content-machine:source-sync')))",
                );
            }
            if count.exclude_routine_executions
                && count.origin_kind.is_none()
                && count.origin_id.is_none()
            {
                sql.push_str(" AND COALESCE(origin_kind, '') <> 'routine_execution'");
            }
            sql.push_str(" ORDER BY id ASC LIMIT 200");

            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
            if let Some(cursor) = cursor {
                query = query.bind(cursor.to_string());
            }
            if let Some(project_id) = count.project_id {
                query = query.bind(project_id.to_string());
            }
            if let Some(workspace_id) = count.workspace_id {
                query = query
                    .bind(workspace_id.to_string())
                    .bind(workspace_id.to_string());
            }
            if let Some(workspace_id) = count.execution_workspace_id {
                query = query.bind(workspace_id.to_string());
            }
            if let Some(parent_id) = count.parent_id {
                query = query.bind(parent_id.to_string());
            }
            if let Some(origin_kind) = &count.origin_kind {
                query = query.bind(origin_kind);
            }
            if let Some(origin_id) = &count.origin_id {
                query = query.bind(origin_id);
            }
            if let Some(prefix) = &count.origin_kind_prefix {
                query = query.bind(format!("{}%", escape_like_literal(prefix)));
            }
            for status in &count.statuses {
                query = query.bind(status);
            }
            for scope in &count.scopes {
                query = query.bind(scope);
            }
            if let Some(AssigneeAgentFilter::Person(agent_id)) = &count.assignee_agent_id {
                query = query.bind(agent_id.to_string());
            }
            if let Some(assignee_user_id) = &count.assignee_user_id {
                query = query.bind(assignee_user_id);
            }
            if let Some(participant) = count.participant_agent_id {
                let participant_text = participant.to_string();
                query = query
                    .bind(&participant_text)
                    .bind(&participant_text)
                    .bind(&cid_text)
                    .bind(&participant_text)
                    .bind(&cid_text)
                    .bind(&participant_text);
            }
            if let Some(anchor) = count.created_from_issue_id {
                let anchor_text = anchor.to_string();
                query = query
                    .bind(&anchor_text)
                    .bind(&cid_text)
                    .bind(&anchor_text)
                    .bind(&cid_text)
                    .bind(&cid_text)
                    .bind(&anchor_text);
            }
            let rows = query.fetch_all(store.pool()).await?;
            let mut out = Vec::with_capacity(rows.len());
            for row in &rows {
                out.push(summary_row_from(row, row_opt_text(row, "description")?)?);
            }
            Ok(out)
        }
    }
}

const DASHBOARD_ORIGINS: [&str; 5] = [
    "responsibility_dashboard",
    "responsibility_bar",
    "responsibility_status_update",
    "automation_conversation",
    "onboarding_chat",
];

async fn delegated_readable_set(
    state: &AppState,
    cid: Uuid,
    user_id: &str,
    ids: &BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    state
        .store
        .readable_tree_issues(
            cid,
            &paperclip_db::tree_control::TreeControlActor {
                user_id: user_id.to_owned(),
                instance_admin: false,
            },
            ids,
        )
        .await
        .map_err(ApiError::from)
}

async fn readable_summary_ids(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    rows: &[SummaryRow],
) -> Result<BTreeSet<Uuid>, ApiError> {
    let mut id_set: BTreeSet<Uuid> = BTreeSet::new();
    for row in rows {
        if let Ok(id) = Uuid::parse_str(&row.id) {
            id_set.insert(id);
        }
    }
    let mut delegated_cache: HashMap<String, BTreeSet<Uuid>> = HashMap::new();
    let board_user = board_user_id(actor);
    match actor {
        Actor::Board { .. } => {
            let tree_actor = tree_board_actor(actor)
                .ok_or_else(|| ApiError::internal("board actor expected"))?;
            let base = state
                .store
                .readable_tree_issues(cid, &tree_actor, &id_set)
                .await
                .map_err(ApiError::from)?;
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
                if is_dashboard {
                    let owner = row.personal_to.as_ref();
                    let owner = owner.or(row.responsible_user_id.as_ref());
                    if owner != Some(&board_user) {
                        out.remove(&id);
                        continue;
                    }
                }
                if let Some(delegated) = &row.responsible_user_id
                    && delegated != "local-board"
                {
                    let set = match delegated_cache.get(delegated) {
                        Some(set) => set.clone(),
                        None => {
                            let set =
                                delegated_readable_set(state, cid, delegated, &id_set).await?;
                            delegated_cache.insert(delegated.clone(), set.clone());
                            set
                        }
                    };
                    if !set.contains(&id) {
                        out.remove(&id);
                    }
                }
            }
            Ok(out)
        }
        Actor::Agent { agent_id, .. } => {
            let scope = read_scope(actor).ok_or_else(internal_error)?;
            let base = state
                .store
                .readable_issue_ids(cid, &scope, &id_set)
                .await
                .map_err(ApiError::from)?;
            let mut out = BTreeSet::new();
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
                if is_dashboard
                    && row.assignee_agent_id.as_deref() != Some(agent_id.to_string().as_str())
                {
                    continue;
                }
                out.insert(id);
            }
            Ok(out)
        }
        Actor::None => Ok(BTreeSet::new()),
    }
}

fn internal_error() -> ApiError {
    ApiError::internal("internal server error")
}

/// The part of the company an agent is kept to, if any. One without trust
/// that has none is refused.
pub(crate) async fn read_agent_boundary(
    store: &Store,
    actor: &Actor,
    cid: Uuid,
) -> Result<Option<Value>, ApiError> {
    let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    else {
        return Ok(None);
    };
    let agent_source = match store.get_agent(*agent_id).await {
        Ok(agent) if agent.company_id == cid => {
            let permissions = store
                .get_agent_permissions(*agent_id)
                .await
                .map_err(|_| internal_error())?;
            Some(PolicySource {
                company_id: Some(agent.company_id),
                policy: Some(permissions),
            })
        }
        Ok(_) => None,
        Err(StoreError::NotFound(_)) => None,
        Err(_) => return Err(internal_error()),
    };
    let mut run_source: Option<PolicySource> = None;
    if let Some(run_id) = run_id {
        match store.get_run(*run_id).await {
            Ok(run) if run.company_id == cid && run.agent_id == *agent_id => {
                let snapshot = store
                    .get_run_context_snapshot(*run_id)
                    .await
                    .map_err(|_| internal_error())?;
                let run_policy = snapshot
                    .as_ref()
                    .and_then(|snap| snap.get("executionPolicy"))
                    .filter(|value| value.is_object())
                    .cloned();
                run_source = Some(PolicySource {
                    company_id: Some(cid),
                    policy: run_policy,
                });
            }
            Ok(_) => {
                return Err(ApiError::forbidden(
                    "Agent run is outside this company".to_owned(),
                ));
            }
            Err(StoreError::NotFound(_)) => {
                return Err(ApiError::forbidden(
                    "Agent run is outside this company".to_owned(),
                ));
            }
            Err(_) => return Err(internal_error()),
        }
    }
    let resolution = resolve_core_trust_preset(&ResolveCoreInput {
        company_id: cid,
        agent: agent_source,
        project: None,
        workspace_source_project: None,
        issue: None,
        run: run_source,
    });
    match resolution {
        TrustPresetResolution::Standard { .. } => Ok(None),
        TrustPresetResolution::LowTrustReview { boundary, .. } => Ok(Some(boundary)),
        TrustPresetResolution::Denied { detail, .. } => Err(ApiError::forbidden(detail)),
    }
}

#[derive(Debug, Clone, Default)]
struct SummarySignals {
    live_work: bool,
    scheduled_retry: bool,
    pending_interaction: bool,
    pending_approval: bool,
    external: Option<ExternalConversation>,
}

#[derive(Debug, Clone)]
struct ExternalConversation {
    state: String,
    provider: String,
    endpoint_id: String,
}

async fn read_summary_signals(
    store: &Store,
    cid: Uuid,
    ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, SummarySignals>> {
    let mut out: BTreeMap<Uuid, SummarySignals> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let live_sql = format!(
            "SELECT issue_id, status FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id IN ({placeholders}) \
               AND status IN ('queued', 'running', 'scheduled_retry')"
        );
        let rows = bind_issue_ids(
            sqlx::query(sqlx::AssertSqlSafe(live_sql)).bind(&cid_text),
            chunk,
        )
        .fetch_all(store.pool())
        .await?;
        for row in &rows {
            let issue_id = row_text(row, "issue_id")?;
            let status = row_text(row, "status")?;
            let entry = out.entry(parse_issue_uuid(&issue_id)?).or_default();
            if status == "scheduled_retry" {
                entry.scheduled_retry = true;
            } else {
                entry.live_work = true;
            }
        }
        let wake_sql = format!(
            "SELECT payload FROM agent_wakeup_requests \
             WHERE company_id = ? AND status = 'deferred_issue_execution' \
               AND json_extract(payload, '$.issueId') IN ({placeholders})"
        );
        let wake_rows = bind_issue_ids(
            sqlx::query(sqlx::AssertSqlSafe(wake_sql)).bind(&cid_text),
            chunk,
        )
        .fetch_all(store.pool())
        .await?;
        for row in &wake_rows {
            let payload_text = row_opt_text(row, "payload")?.unwrap_or_default();
            let payload: Value = serde_json::from_str(&payload_text).unwrap_or(Value::Null);
            if let Some(issue_text) = payload.get("issueId").and_then(Value::as_str)
                && let Ok(issue_id) = Uuid::parse_str(issue_text)
            {
                out.entry(issue_id).or_default().scheduled_retry = true;
            }
        }
        let interaction_sql = format!(
            "SELECT issue_id FROM issue_thread_interactions \
             WHERE company_id = ? AND issue_id IN ({placeholders}) AND status = 'pending' \
               AND kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
                 'propose_automation', 'propose_dashboard_changes')"
        );
        let rows = bind_issue_ids(
            sqlx::query(sqlx::AssertSqlSafe(interaction_sql)).bind(&cid_text),
            chunk,
        )
        .fetch_all(store.pool())
        .await?;
        for row in &rows {
            out.entry(parse_issue_uuid(&row_text(row, "issue_id")?)?)
                .or_default()
                .pending_interaction = true;
        }
        let approval_sql = format!(
            "SELECT ia.issue_id FROM issue_approvals ia \
             JOIN approvals a ON a.id = ia.approval_id \
             WHERE ia.company_id = ? AND a.company_id = ? \
               AND ia.issue_id IN ({placeholders}) \
               AND a.status IN ('pending', 'revision_requested')"
        );
        let rows = bind_issue_ids(
            sqlx::query(sqlx::AssertSqlSafe(approval_sql))
                .bind(&cid_text)
                .bind(&cid_text),
            chunk,
        )
        .fetch_all(store.pool())
        .await?;
        for row in &rows {
            out.entry(parse_issue_uuid(&row_text(row, "issue_id")?)?)
                .or_default()
                .pending_approval = true;
        }
    }

    for id in ids {
        let rows = sqlx::query(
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
        if let Some(row) = rows.first() {
            out.entry(*id).or_default().external = Some(ExternalConversation {
                state: row_text(row, "state")?,
                provider: row_text(row, "provider")?,
                endpoint_id: row_text(row, "endpoint_id")?,
            });
        }
    }
    Ok(out)
}

fn parse_issue_uuid(text: &str) -> StoreResult<Uuid> {
    Uuid::parse_str(text)
        .map_err(|_| StoreError::InvalidData("issue_id".to_owned(), text.to_owned()))
}

async fn read_summary_edges(
    store: &Store,
    cid: Uuid,
    blocked_ids: &[Uuid],
) -> StoreResult<BTreeMap<Uuid, Vec<Uuid>>> {
    let mut out: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in blocked_ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT related_issue_id AS issue_id, issue_id AS blocker_id \
             FROM issue_relations \
             WHERE company_id = ? AND type = 'blocks' \
               AND related_issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let issue_id = parse_issue_uuid(&row_text(row, "issue_id")?)?;
            let blocker_id = parse_issue_uuid(&row_text(row, "blocker_id")?)?;
            out.entry(issue_id).or_default().push(blocker_id);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BranchClass {
    Covered,
    Stalled,
    Attention,
}

#[derive(Debug, Clone)]
struct BlockerGlyph {
    state: &'static str,
    reason: Option<&'static str>,
    unresolved: u64,
    covered: u64,
    stalled: u64,
    attention: u64,
    sample: Option<String>,
    sample_stalled: Option<String>,
    /// The task at the end of the way that decided the state.
    ends_at: Option<Uuid>,
}

impl BlockerGlyph {
    fn to_json(&self) -> Value {
        json!({
            "state": self.state,
            "reason": self.reason,
            "unresolvedBlockerCount": self.unresolved,
            "coveredBlockerCount": self.covered,
            "stalledBlockerCount": self.stalled,
            "attentionBlockerCount": self.attention,
            "sampleBlockerIdentifier": self.sample,
            "sampleStalledBlockerIdentifier": self.sample_stalled,
        })
    }
}

struct GlyphContext<'a> {
    rows: &'a BTreeMap<Uuid, SummaryRow>,
    edges: &'a BTreeMap<Uuid, Vec<Uuid>>,
    children: &'a BTreeMap<Uuid, Vec<Uuid>>,
    signals: &'a BTreeMap<Uuid, SummarySignals>,
    readable: &'a BTreeSet<Uuid>,
}

impl GlyphContext<'_> {
    fn visible(&self, id: Uuid) -> bool {
        self.readable.contains(&id) && self.rows.contains_key(&id)
    }

    fn covered_self(&self, id: Uuid) -> bool {
        if let Some(sig) = self.signals.get(&id)
            && (sig.live_work
                || sig.scheduled_retry
                || sig.pending_interaction
                || sig.pending_approval)
        {
            return true;
        }
        self.rows
            .get(&id)
            .and_then(|row| row.assignee_user_id.as_deref())
            .is_some()
    }

    fn root_live(&self, id: Uuid) -> bool {
        self.signals.get(&id).is_some_and(|sig| {
            sig.live_work || sig.scheduled_retry || sig.pending_interaction || sig.pending_approval
        })
    }

    fn open_children(&self, id: Uuid) -> Vec<Uuid> {
        self.children
            .get(&id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|child| {
                self.visible(*child)
                    && !matches!(self.rows[child].status.as_str(), "done" | "cancelled")
            })
            .collect()
    }

    fn visible_blockers(&self, id: Uuid) -> Vec<Uuid> {
        self.edges
            .get(&id)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|blocker| self.visible(*blocker) && self.rows[blocker].status != "done")
            .collect()
    }

    fn find_cover(&self, node: Uuid, path: &[Uuid], budget: &mut usize) -> Option<Uuid> {
        if *budget == 0 || path.contains(&node) || !self.visible(node) {
            return None;
        }
        *budget -= 1;
        let row = self.rows.get(&node)?;
        if row.status == "cancelled" {
            return None;
        }
        if self.covered_self(node) {
            return Some(node);
        }
        let mut next: Vec<Uuid> = path.to_vec();
        next.push(node);
        for child in self.open_children(node) {
            if let Some(cover) = self.find_cover(child, &next, budget) {
                return Some(cover);
            }
        }
        for sub in self.visible_blockers(node) {
            if let Some(cover) = self.find_cover(sub, &next, budget) {
                return Some(cover);
            }
        }
        None
    }

    fn classify(
        &self,
        node: Uuid,
        path: &mut Vec<Uuid>,
        budget: &mut usize,
    ) -> (BranchClass, Uuid, bool) {
        if *budget == 0 || path.contains(&node) {
            return (BranchClass::Attention, node, false);
        }
        *budget -= 1;
        let Some(row) = self.rows.get(&node) else {
            return (BranchClass::Attention, node, false);
        };
        if row.status == "cancelled" {
            return (BranchClass::Attention, node, true);
        }
        if self.covered_self(node) {
            return (BranchClass::Covered, node, true);
        }
        path.push(node);
        for child in self.open_children(node) {
            if let Some(cover) = self.find_cover(child, path, budget) {
                path.pop();
                return (BranchClass::Covered, cover, false);
            }
        }
        let mut results: Vec<(Uuid, BranchClass, Uuid, bool)> = Vec::new();
        for sub in self.visible_blockers(node) {
            let (class, terminal, direct) = self.classify(sub, path, budget);
            results.push((sub, class, terminal, direct));
        }
        path.pop();
        if let Some(hit) = results
            .iter()
            .filter(|hit| hit.1 == BranchClass::Attention)
            .min_by_key(|hit| hit.0)
        {
            return (BranchClass::Attention, hit.2, false);
        }
        if let Some(hit) = results
            .iter()
            .filter(|hit| hit.1 == BranchClass::Stalled)
            .min_by_key(|hit| hit.0)
        {
            return (BranchClass::Stalled, hit.2, false);
        }
        if !results.is_empty() {
            let hit = results.iter().min_by_key(|hit| hit.0).expect("nonempty");
            return (BranchClass::Covered, hit.2, false);
        }
        if self.rows[&node].status == "in_review" {
            (BranchClass::Stalled, node, false)
        } else {
            (BranchClass::Attention, node, false)
        }
    }
}

fn build_glyph(root: &SummaryRow, ctx: &GlyphContext<'_>) -> Option<BlockerGlyph> {
    if root.status != "blocked" {
        return None;
    }
    let root_id = Uuid::parse_str(&root.id).ok()?;
    let tops = ctx.visible_blockers(root_id);
    if tops.is_empty() {
        return Some(BlockerGlyph {
            state: if ctx.root_live(root_id) {
                "covered"
            } else {
                "stalled"
            },
            reason: None,
            unresolved: 0,
            covered: 0,
            stalled: 0,
            attention: 0,
            sample: None,
            sample_stalled: None,
            ends_at: None,
        });
    }
    let mut covered = 0u64;
    let mut stalled = 0u64;
    let mut attention = 0u64;
    let mut outcomes: Vec<(Uuid, BranchClass, Uuid, bool)> = Vec::new();
    for top in &tops {
        let mut path: Vec<Uuid> = vec![root_id];
        let mut budget = 200usize;
        let (class, terminal, direct) = ctx.classify(*top, &mut path, &mut budget);
        match class {
            BranchClass::Covered => covered += 1,
            BranchClass::Stalled => stalled += 1,
            BranchClass::Attention => attention += 1,
        }
        outcomes.push((*top, class, terminal, direct));
    }
    let unresolved = covered + stalled + attention;
    let (state, reason, winning) = if attention > 0 {
        (
            "needs_attention",
            Some("attention_required"),
            BranchClass::Attention,
        )
    } else if stalled > 0 {
        ("stalled", Some("stalled_review"), BranchClass::Stalled)
    } else {
        let every_direct = outcomes
            .iter()
            .filter(|hit| hit.1 == BranchClass::Covered)
            .all(|hit| hit.3);
        (
            "covered",
            Some(if every_direct {
                "active_child"
            } else {
                "active_dependency"
            }),
            BranchClass::Covered,
        )
    };
    let ends_at = outcomes
        .iter()
        .filter(|hit| hit.1 == winning)
        .min_by_key(|hit| hit.0)
        .map(|hit| hit.2);
    let sample = ends_at
        .and_then(|id| ctx.rows.get(&id))
        .and_then(|row| row.identifier.clone());
    let sample_stalled = if winning == BranchClass::Stalled {
        sample.clone()
    } else {
        None
    };
    Some(BlockerGlyph {
        state,
        reason,
        unresolved,
        covered,
        stalled,
        attention,
        sample,
        sample_stalled,
        ends_at,
    })
}

/// A blocked task that nothing moves any more.
pub(crate) struct StuckTask {
    pub root: Uuid,
    /// The task where it hangs, which can be the blocked one.
    pub ends_at: Uuid,
    /// `stalled` or `needs_attention`.
    pub state: &'static str,
}

/// Which of these blocked tasks are stuck, as far as the reader may see what
/// blocks them.
pub(crate) async fn stuck_tasks(
    store: &Store,
    cid: Uuid,
    scope: &ReadScope,
    blocked: &[Uuid],
) -> StoreResult<Vec<StuckTask>> {
    let roots = read_summary_rows(store, cid, SummarySelection::Ids(blocked)).await?;
    let (rows, edges, children) = fetch_glyph_universe(store, cid, &roots).await?;
    let ids: Vec<Uuid> = rows.keys().copied().collect();
    let signals = read_summary_signals(store, cid, &ids).await?;
    let all = ids.into_iter().collect();
    let readable = store.readable_issue_ids(cid, scope, &all).await?;
    let ctx = GlyphContext {
        rows: &rows,
        edges: &edges,
        children: &children,
        signals: &signals,
        readable: &readable,
    };
    let mut stuck = Vec::new();
    for row in &roots {
        let root = parse_issue_uuid(&row.id)?;
        if let Some(glyph) = build_glyph(row, &ctx)
            && glyph.state != "covered"
        {
            stuck.push(StuckTask {
                root,
                ends_at: glyph.ends_at.unwrap_or(root),
                state: glyph.state,
            });
        }
    }
    Ok(stuck)
}

/// Those of these tasks where something goes on: a run, a question, an
/// approval, or a talk elsewhere.
pub(crate) async fn tasks_going_on(
    store: &Store,
    cid: Uuid,
    ids: &[Uuid],
) -> StoreResult<BTreeSet<Uuid>> {
    Ok(read_summary_signals(store, cid, ids)
        .await?
        .into_keys()
        .collect())
}

fn children_map(rows: &BTreeMap<Uuid, SummaryRow>) -> BTreeMap<Uuid, Vec<Uuid>> {
    let mut children: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    for row in rows.values() {
        if let (Ok(id), Some(parent)) = (
            Uuid::parse_str(&row.id),
            row.parent_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok()),
        ) {
            children.entry(parent).or_default().push(id);
        }
    }
    children
}

async fn fetch_glyph_universe(
    store: &Store,
    cid: Uuid,
    roots: &[SummaryRow],
) -> StoreResult<(
    BTreeMap<Uuid, SummaryRow>,
    BTreeMap<Uuid, Vec<Uuid>>,
    BTreeMap<Uuid, Vec<Uuid>>,
)> {
    let mut rows: BTreeMap<Uuid, SummaryRow> = BTreeMap::new();
    for row in roots {
        if let Ok(id) = Uuid::parse_str(&row.id) {
            rows.insert(id, row.clone());
        }
    }
    let mut frontier: Vec<Uuid> = rows.keys().copied().collect();
    let mut seen: BTreeSet<Uuid> = frontier.iter().copied().collect();
    let cap = 200 * frontier.len().max(1);
    let mut edges: BTreeMap<Uuid, Vec<Uuid>> = BTreeMap::new();
    while !frontier.is_empty() && seen.len() < cap {
        let level_edges = read_summary_edges(store, cid, &frontier).await?;
        for (key, values) in level_edges {
            edges.entry(key).or_default().extend(values);
        }
        let child_rows =
            read_summary_rows(store, cid, SummarySelection::Children(&frontier)).await?;
        let mut discover: Vec<Uuid> = Vec::new();
        for row in &child_rows {
            if let Ok(id) = Uuid::parse_str(&row.id) {
                rows.entry(id).or_insert_with(|| row.clone());
                if seen.insert(id) {
                    discover.push(id);
                }
            }
        }
        for blockers in edges.values() {
            for blocker in blockers {
                if seen.insert(*blocker) {
                    discover.push(*blocker);
                }
            }
        }
        let missing: Vec<Uuid> = discover
            .iter()
            .copied()
            .filter(|id| !rows.contains_key(id))
            .collect();
        if !missing.is_empty() {
            let fetched = read_summary_rows(store, cid, SummarySelection::Ids(&missing)).await?;
            for row in fetched {
                if let Ok(id) = Uuid::parse_str(&row.id) {
                    rows.insert(id, row);
                }
            }
        }
        frontier = discover
            .into_iter()
            .filter(|id| rows.contains_key(id))
            .collect();
    }
    let children = children_map(&rows);
    Ok((rows, edges, children))
}

fn row_within_boundary(boundary: Option<&Value>, cid: Uuid, row: &SummaryRow) -> bool {
    match boundary {
        None => true,
        Some(boundary) => {
            let Ok(issue_id) = Uuid::parse_str(&row.id) else {
                return false;
            };
            let company_id = Uuid::parse_str(&row.company_id).unwrap_or(cid);
            let project_id = row
                .project_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok());
            is_issue_within_low_trust_boundary(boundary, company_id, issue_id, project_id)
        }
    }
}

fn display_status_of(row: &SummaryRow, signal: Option<&SummarySignals>) -> String {
    if row.status == "in_progress"
        && row.assignee_agent_id.is_some()
        && row.assignee_user_id.is_none()
    {
        return match signal {
            Some(sig) if sig.live_work => "in_progress".to_owned(),
            Some(sig) if sig.pending_interaction => "in_review".to_owned(),
            _ => "todo".to_owned(),
        };
    }
    row.status.clone()
}

fn external_conversation_state(
    row: &SummaryRow,
    signal: Option<&SummarySignals>,
    display: &str,
    glyph: Option<&BlockerGlyph>,
) -> Value {
    let Some(external) = signal.and_then(|sig| sig.external.as_ref()) else {
        return Value::Null;
    };
    let provider_ok = external.provider == "slack"
        || (external.provider == "speko"
            && row.origin_id.as_deref() == Some(external.endpoint_id.as_str()));
    if !provider_ok {
        return Value::Null;
    }
    let unresolved = glyph.map_or(0, |glyph| glyph.unresolved);
    let waiting = external.state == "waiting"
        && display == "in_review"
        && row.execution_run_id.is_none()
        && !signal.is_some_and(|sig| sig.pending_interaction)
        && !signal.is_some_and(|sig| sig.pending_approval)
        && !signal.is_some_and(|sig| sig.live_work)
        && unresolved == 0;
    if waiting {
        Value::String("waiting".to_owned())
    } else {
        Value::String("active".to_owned())
    }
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

fn activity_participates(action: &str, details_text: Option<&str>) -> bool {
    let Some(suffix) = action.strip_prefix("issue.") else {
        return false;
    };
    if !ISSUE_ACTIVITY_SUFFIXES.contains(&suffix) {
        return false;
    }
    if let Some(text) = details_text
        && let Ok(details) = serde_json::from_str::<Value>(text)
    {
        let source = details
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let trigger = details
            .get("trigger")
            .and_then(Value::as_str)
            .unwrap_or_default();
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

#[derive(Debug, Clone, Default)]
struct SummaryNavigationInfo {
    participant: bool,
    recent: bool,
    unread: bool,
    archived: bool,
}

fn max_time<'a>(a: Option<&'a str>, b: Option<&'a str>) -> Option<&'a str> {
    match (a, b) {
        (Some(left), Some(right)) => Some(if left >= right { left } else { right }),
        (Some(left), None) => Some(left),
        (None, Some(right)) => Some(right),
        (None, None) => None,
    }
}

fn time_after(candidate: Option<&str>, threshold: Option<&str>) -> bool {
    match (candidate, threshold) {
        (Some(candidate), Some(threshold)) => candidate > threshold,
        (Some(_), None) => true,
        _ => false,
    }
}

async fn read_summary_navigation(
    store: &Store,
    cid: Uuid,
    user: &str,
    rows: &[SummaryRow],
) -> StoreResult<BTreeMap<Uuid, SummaryNavigationInfo>> {
    let ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok())
        .collect();
    let mut out: BTreeMap<Uuid, SummaryNavigationInfo> = BTreeMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    let cid_text = cid.to_string();
    let placeholders = vec!["?"; ids.len()].join(", ");
    let mut read_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let read_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT issue_id, last_read_at FROM issue_read_states \
             WHERE company_id = ? AND user_id = ? AND issue_id IN ({placeholders})"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &read_rows {
        read_at.insert(
            parse_issue_uuid(&row_text(row, "issue_id")?)?,
            row_text(row, "last_read_at")?,
        );
    }

    let mut archived_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let archive_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT issue_id, archived_at FROM issue_inbox_archives \
             WHERE company_id = ? AND user_id = ? AND issue_id IN ({placeholders})"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &archive_rows {
        archived_at.insert(
            parse_issue_uuid(&row_text(row, "issue_id")?)?,
            row_text(row, "archived_at")?,
        );
    }

    let mut own_comment_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let own_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT issue_id, MAX(created_at) AS at FROM issue_comments \
             WHERE company_id = ? AND author_user_id = ? AND author_agent_id IS NULL \
               AND created_by_run_id IS NULL AND deleted_at IS NULL \
               AND issue_id IN ({placeholders}) GROUP BY issue_id"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &own_rows {
        if let Some(at) = row_opt_text(row, "at")? {
            own_comment_at.insert(parse_issue_uuid(&row_text(row, "issue_id")?)?, at);
        }
    }

    let mut pending_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let pending_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT issue_id, created_at, kind FROM issue_thread_interactions \
             WHERE company_id = ? AND addressee_user_id = ? \
               AND addressee_agent_id IS NULL AND status = 'pending' \
               AND issue_id IN ({placeholders})"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &pending_rows {
        let kind = row_text(row, "kind")?;
        if matches!(
            kind.as_str(),
            "suggest_routine"
                | "propose_responsibility_bar"
                | "propose_automation"
                | "propose_dashboard_changes"
        ) {
            continue;
        }
        let issue_id = parse_issue_uuid(&row_text(row, "issue_id")?)?;
        let at = row_text(row, "created_at")?;
        let entry = pending_at.entry(issue_id).or_insert_with(|| at.clone());
        if at > *entry {
            *entry = at;
        }
    }

    let mut activity_issues: BTreeSet<Uuid> = BTreeSet::new();
    let activity_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT entity_id, action, details FROM activity_log \
             WHERE company_id = ? AND entity_type = 'issue' \
               AND actor_type = 'user' AND actor_id = ? \
               AND entity_id IN ({placeholders})"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &activity_rows {
        let action = row_text(row, "action")?;
        let details = row_opt_text(row, "details")?;
        if activity_participates(&action, details.as_deref())
            && let Ok(issue_id) = parse_issue_uuid(&row_text(row, "entity_id")?)
        {
            activity_issues.insert(issue_id);
        }
    }

    let mut manual_routine: BTreeSet<Uuid> = BTreeSet::new();
    let routine_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT linked_issue_id FROM routine_runs \
             WHERE company_id = ? AND source = 'manual' \
               AND linked_issue_id IN ({placeholders})"
        )))
        .bind(&cid_text),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &routine_rows {
        if let Ok(issue_id) = parse_issue_uuid(&row_text(row, "linked_issue_id")?) {
            manual_routine.insert(issue_id);
        }
    }

    let mut receipt_at: BTreeMap<Uuid, String> = BTreeMap::new();
    let receipt_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT entity_id, created_at FROM activity_log \
             WHERE company_id = ? AND entity_type = 'issue' \
               AND json_extract(details, '$.handledForUserId') = ? \
               AND json_extract(details, '$.receipt.outcome') = 'withdrawn' \
               AND json_extract(details, '$.receipt.issueId') IN ({placeholders})"
        )))
        .bind(&cid_text)
        .bind(user),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &receipt_rows {
        // Anyone who may write can file an entry, with any ID in it.
        if let Ok(issue_id) = parse_issue_uuid(&row_text(row, "entity_id")?) {
            receipt_at.insert(issue_id, row_text(row, "created_at")?);
        }
    }

    #[derive(Clone)]
    struct CommentFact {
        author_user_id: Option<String>,
        created_at: String,
        body: String,
    }
    let mut comments: BTreeMap<Uuid, Vec<CommentFact>> = BTreeMap::new();
    let comment_rows = bind_issue_ids(
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT issue_id, author_user_id, created_at, body FROM issue_comments \
             WHERE company_id = ? AND deleted_at IS NULL \
               AND issue_id IN ({placeholders})"
        )))
        .bind(&cid_text),
        &ids,
    )
    .fetch_all(store.pool())
    .await?;
    for row in &comment_rows {
        comments
            .entry(parse_issue_uuid(&row_text(row, "issue_id")?)?)
            .or_default()
            .push(CommentFact {
                author_user_id: row_opt_text(row, "author_user_id")?,
                created_at: row_text(row, "created_at")?,
                body: row_text(row, "body")?,
            });
    }

    let mention_marker = format!("](user://{user})");
    for row in rows {
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        let own_created =
            row.created_by_user_id.as_deref() == Some(user) && row.created_by_agent_id.is_none();
        let own_comment = own_comment_at.get(&id).map(String::as_str);
        let read = read_at.get(&id).map(String::as_str);
        let participant = own_created
            || row.assignee_user_id.as_deref() == Some(user)
            || own_comment.is_some()
            || pending_at.contains_key(&id)
            || activity_issues.contains(&id);
        let recent = read.is_some() || (own_created && manual_routine.contains(&id));
        let threshold_unread = max_time(
            max_time(own_comment, read),
            if own_created {
                Some(row.created_at.as_str())
            } else {
                None
            },
        );
        let threshold_pending = max_time(own_comment, read);
        let facts = comments.get(&id).cloned().unwrap_or_default();
        let other_after = facts.iter().any(|fact| {
            fact.author_user_id.as_deref() != Some(user)
                && time_after(Some(fact.created_at.as_str()), threshold_unread)
        });
        let pending_after = time_after(pending_at.get(&id).map(String::as_str), threshold_pending);
        let receipt_after = time_after(receipt_at.get(&id).map(String::as_str), threshold_pending);
        let unread = participant && (other_after || pending_after || receipt_after);
        let archived = match archived_at.get(&id) {
            None => false,
            Some(archived) => {
                let archived_ref = archived.as_str();
                let human_after = facts.iter().any(|fact| {
                    fact.author_user_id.is_some()
                        && fact.author_user_id.as_deref() != Some(user)
                        && fact.created_at.as_str() > archived_ref
                });
                let mention_after = facts.iter().any(|fact| {
                    fact.created_at.as_str() > archived_ref && fact.body.contains(&mention_marker)
                });
                let pending_lift =
                    time_after(pending_at.get(&id).map(String::as_str), Some(archived_ref));
                let status_lift = matches!(row.status.as_str(), "in_review" | "blocked" | "done")
                    && row.updated_at.as_str() > archived_ref;
                !(human_after || mention_after || pending_lift || status_lift)
            }
        };
        out.insert(
            id,
            SummaryNavigationInfo {
                participant,
                recent,
                unread,
                archived,
            },
        );
    }
    Ok(out)
}

async fn compute_descendant_ids(store: &Store, cid: Uuid, anchor: Uuid) -> StoreResult<Vec<Uuid>> {
    let mut result: Vec<Uuid> = Vec::new();
    let mut seen: BTreeSet<Uuid> = BTreeSet::new();
    seen.insert(anchor);
    let mut frontier: Vec<Uuid> = vec![anchor];
    while !frontier.is_empty() {
        let mut current: Vec<Uuid> = Vec::new();
        for chunk in frontier.chunks(200) {
            if chunk.is_empty() {
                continue;
            }
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id FROM issues WHERE company_id = ? \
                   AND parent_id IN ({placeholders})"
            );
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(cid.to_string());
            for id in chunk {
                query = query.bind(id.to_string());
            }
            let rows = query.fetch_all(store.pool()).await?;
            for row in &rows {
                let child = parse_issue_uuid(&row_text(row, "id")?)?;
                if seen.insert(child) {
                    result.push(child);
                    current.push(child);
                }
            }
        }
        frontier = current;
    }
    Ok(result)
}

fn external_owner_action(description: Option<&str>) -> Option<(String, String)> {
    let text = description?;
    let mut owner: Option<String> = None;
    let mut action: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("external owner:")
            && !value.trim().is_empty()
        {
            owner = Some(value.trim().to_owned());
        } else if let Some(value) = trimmed.strip_prefix("external action:")
            && !value.trim().is_empty()
        {
            action = Some(value.trim().to_owned());
        }
    }
    match (owner, action) {
        (Some(owner), Some(action)) => Some((owner, action)),
        _ => None,
    }
}

fn scrub_external_lines(description: &str) -> String {
    let pair = external_owner_action(Some(description));
    let mut kept: Vec<String> = Vec::new();
    for line in description.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("external owner:") || trimmed.starts_with("external action:") {
            continue;
        }
        let mut cleaned = line.to_owned();
        if let Some((owner, action)) = &pair {
            cleaned = cleaned.replace(owner.as_str(), "");
            cleaned = cleaned.replace(action.as_str(), "");
        }
        kept.push(cleaned);
    }
    kept.join("\n")
}

async fn read_searchable_comments(
    store: &Store,
    cid: Uuid,
    ids: &[Uuid],
    skip_quarantined: bool,
) -> StoreResult<BTreeMap<Uuid, Vec<String>>> {
    let mut out: BTreeMap<Uuid, Vec<String>> = BTreeMap::new();
    let cid_text = cid.to_string();
    for chunk in ids.chunks(200) {
        if chunk.is_empty() {
            continue;
        }
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT issue_id, body, source_trust FROM issue_comments \
             WHERE company_id = ? AND deleted_at IS NULL \
               AND issue_id IN ({placeholders})"
        );
        let mut query = sqlx::query(sqlx::AssertSqlSafe(sql)).bind(&cid_text);
        for id in chunk {
            query = query.bind(id.to_string());
        }
        let rows = query.fetch_all(store.pool()).await?;
        for row in &rows {
            let issue_id = parse_issue_uuid(&row_text(row, "issue_id")?)?;
            if skip_quarantined {
                let trust_text = row_opt_text(row, "source_trust")?;
                let trust_value = trust_text
                    .as_deref()
                    .and_then(|text| serde_json::from_str::<Value>(text).ok());
                if trust_value
                    .as_ref()
                    .is_some_and(|value| is_low_trust_quarantined(Some(value)))
                {
                    continue;
                }
            }
            let body = redact_text(&row_text(row, "body")?);
            out.entry(issue_id).or_default().push(body);
        }
    }
    Ok(out)
}

fn bind_issue_ids<'q>(
    mut query: sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments>,
    ids: &[Uuid],
) -> sqlx::query::Query<'q, sqlx::Any, sqlx::any::AnyArguments> {
    for id in ids {
        query = query.bind(id.to_string());
    }
    query
}

fn parse_rfc3339(text: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
}

fn format_rfc3339_millis(value: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .unwrap_or_default()
}

fn rfc3339_opt_instant(text: &str) -> Value {
    match parse_rfc3339(text) {
        Some(instant) => json!(format_rfc3339_millis(instant)),
        None => Value::String(text.to_owned()),
    }
}

#[allow(clippy::too_many_arguments)]
fn summary_json(
    row: &SummaryRow,
    display: &str,
    external_state: Value,
    parent_id: Option<String>,
    navigation: Option<&SummaryNavigationInfo>,
    subtasks: Option<(u64, u64)>,
    glyph: Option<&BlockerGlyph>,
) -> Value {
    let (participant, recent, unread, archived) = match navigation {
        Some(info) => (
            Value::Bool(info.participant),
            Value::Bool(info.recent),
            Value::Bool(info.unread),
            Value::Bool(info.archived),
        ),
        None => (Value::Null, Value::Null, Value::Null, Value::Null),
    };
    let (subtask_count, unread_subtask_count) = match subtasks {
        Some((total, unread)) => (json!(total), json!(unread)),
        None => (Value::Null, Value::Null),
    };
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "title": row.title,
        "identifier": row.identifier,
        "status": row.status,
        "displayStatus": display,
        "updatedAt": rfc3339_opt_instant(&row.updated_at),
        "externalConversationState": external_state,
        "parentId": parent_id,
        "isParticipantForMe": participant,
        "isRecentEligibleForMe": recent,
        "isUnreadForMe": unread,
        "isArchivedForMe": archived,
        "subtaskCount": subtask_count,
        "unreadSubtaskCount": unread_subtask_count,
        "blockerAttention": glyph.map(BlockerGlyph::to_json),
    })
}

async fn summaries_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let pairs = query_pairs(raw_query.as_deref().unwrap_or_default());
    let query = parse_summaries_query(&pairs)?;
    if query.navigation && matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden(
            "Navigation summaries require board authentication".to_owned(),
        ));
    }
    let boundary = read_agent_boundary(&state.store, &actor, cid).await?;

    let fetched = read_summary_rows(&state.store, cid, SummarySelection::Ids(&query.ids))
        .await
        .map_err(|_| internal_error())?;
    let readable = readable_summary_ids(&state, &actor, cid, &fetched).await?;
    let by_id: BTreeMap<Uuid, SummaryRow> = fetched
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok().map(|id| (id, row.clone())))
        .collect();
    let rows: Vec<SummaryRow> = query
        .ids
        .iter()
        .filter_map(|id| by_id.get(id))
        .filter(|row| {
            Uuid::parse_str(&row.id).is_ok_and(|id| readable.contains(&id))
                && row_within_boundary(boundary.as_ref(), cid, row)
        })
        .cloned()
        .collect();

    let visible_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok())
        .collect();
    let signals = read_summary_signals(&state.store, cid, &visible_ids)
        .await
        .map_err(|_| internal_error())?;

    let (mut universe_rows, edges, _children) = fetch_glyph_universe(&state.store, cid, &rows)
        .await
        .map_err(|_| internal_error())?;
    universe_rows.retain(|_, row| row_within_boundary(boundary.as_ref(), cid, row));
    let universe_vec: Vec<SummaryRow> = universe_rows.values().cloned().collect();
    let universe_readable = readable_summary_ids(&state, &actor, cid, &universe_vec).await?;
    let universe_ids: Vec<Uuid> = universe_rows.keys().copied().collect();
    let universe_signals = read_summary_signals(&state.store, cid, &universe_ids)
        .await
        .map_err(|_| internal_error())?;
    let children = children_map(&universe_rows);
    let ctx = GlyphContext {
        rows: &universe_rows,
        edges: &edges,
        children: &children,
        signals: &universe_signals,
        readable: &universe_readable,
    };

    let parent_ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| {
            row.parent_id
                .as_deref()
                .and_then(|text| Uuid::parse_str(text).ok())
        })
        .collect();
    let readable_parents: BTreeSet<Uuid> = if parent_ids.is_empty() {
        BTreeSet::new()
    } else {
        let parent_rows = read_summary_rows(&state.store, cid, SummarySelection::Ids(&parent_ids))
            .await
            .map_err(|_| internal_error())?;
        let parent_readable = readable_summary_ids(&state, &actor, cid, &parent_rows).await?;
        parent_rows
            .iter()
            .filter(|row| {
                Uuid::parse_str(&row.id).is_ok_and(|id| parent_readable.contains(&id))
                    && row_within_boundary(boundary.as_ref(), cid, row)
            })
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect()
    };

    let navigation_info: BTreeMap<Uuid, SummaryNavigationInfo> = if query.navigation {
        let nav_user = board_user_id(&actor);
        let mut combined: Vec<SummaryRow> = rows.clone();
        for id in &universe_ids {
            if !visible_ids.contains(id)
                && let Some(row) = universe_rows.get(id)
            {
                combined.push(row.clone());
            }
        }
        read_summary_navigation(&state.store, cid, &nav_user, &combined)
            .await
            .map_err(|_| internal_error())?
    } else {
        BTreeMap::new()
    };

    let mut items: Vec<Value> = Vec::with_capacity(rows.len());
    for row in &rows {
        let id = Uuid::parse_str(&row.id).unwrap_or(Uuid::nil());
        let glyph = build_glyph(row, &ctx);
        let display = display_status_of(row, signals.get(&id));
        let external = external_conversation_state(row, signals.get(&id), &display, glyph.as_ref());
        let parent_id = row
            .parent_id
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok())
            .filter(|parent| readable_parents.contains(parent))
            .map(|parent| parent.to_string());
        let nav = if query.navigation {
            navigation_info.get(&id)
        } else {
            None
        };
        let subtasks = if query.navigation {
            let kids: Vec<Uuid> = children
                .get(&id)
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|kid| {
                    universe_readable.contains(kid)
                        && matches!(universe_rows.get(kid), Some(kid_row) if row_within_boundary(boundary.as_ref(), cid, kid_row))
                })
                .collect();
            let unread_kids = kids
                .iter()
                .filter(|kid| navigation_info.get(*kid).is_some_and(|info| info.unread))
                .count();
            Some((kids.len() as u64, unread_kids as u64))
        } else {
            None
        };
        items.push(summary_json(
            row,
            &display,
            external,
            parent_id,
            nav,
            subtasks,
            glyph.as_ref(),
        ));
    }
    pref_response(Value::Array(items))
}

async fn anchor_is_readable(
    state: &AppState,
    actor: &Actor,
    cid: Uuid,
    boundary: Option<&Value>,
    anchor: Uuid,
) -> Result<bool, ApiError> {
    let rows = read_summary_rows(state_store(state), cid, SummarySelection::Ids(&[anchor]))
        .await
        .map_err(|_| internal_error())?;
    let Some(row) = rows.first() else {
        return Ok(false);
    };
    if !row_within_boundary(boundary, cid, row) {
        return Ok(false);
    }
    let readable = readable_summary_ids(state, actor, cid, &rows).await?;
    Ok(readable.contains(&anchor))
}

fn state_store(state: &AppState) -> &Store {
    &state.store
}

async fn count_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid_raw): Path<String>,
    RawQuery(raw_query): RawQuery,
) -> Result<Response, ApiError> {
    let cid = company_gate(&state, &actor, &cid_raw).await?;
    let pairs = query_pairs(raw_query.as_deref().unwrap_or_default());
    let count = parse_count_query(&pairs)?;
    let boundary = read_agent_boundary(&state.store, &actor, cid).await?;

    if count.label_id.is_some() {
        return pref_response(json!({ "count": 0 }));
    }
    for anchor in [
        count.parent_id,
        count.descendant_of,
        count.created_from_issue_id,
    ]
    .into_iter()
    .flatten()
    {
        if !anchor_is_readable(&state, &actor, cid, boundary.as_ref(), anchor).await? {
            return pref_response(json!({ "count": 0 }));
        }
    }
    let descendant_set: Option<BTreeSet<Uuid>> = match count.descendant_of {
        Some(anchor) => Some(
            compute_descendant_ids(&state.store, cid, anchor)
                .await
                .map_err(|_| internal_error())?
                .into_iter()
                .collect(),
        ),
        None => None,
    };

    let mut collected: Vec<SummaryRow> = Vec::new();
    let mut cursor: Option<Uuid> = None;
    loop {
        let page = read_summary_rows(
            &state.store,
            cid,
            SummarySelection::CountPage(&count, cursor),
        )
        .await
        .map_err(|_| internal_error())?;
        let page_len = page.len();
        collected.extend(page);
        if page_len < 200 {
            break;
        }
        cursor = collected
            .last()
            .and_then(|row| Uuid::parse_str(&row.id).ok());
        if cursor.is_none() {
            break;
        }
    }

    let readable = readable_summary_ids(&state, &actor, cid, &collected).await?;
    let mut seen: BTreeSet<Uuid> = BTreeSet::new();
    let mut rows: Vec<SummaryRow> = Vec::new();
    for row in collected {
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        if !readable.contains(&id) || !seen.insert(id) {
            continue;
        }
        if !row_within_boundary(boundary.as_ref(), cid, &row) {
            continue;
        }
        if let Some(set) = &descendant_set
            && !set.contains(&id)
        {
            continue;
        }
        rows.push(row);
    }

    let ids: Vec<Uuid> = rows
        .iter()
        .filter_map(|row| Uuid::parse_str(&row.id).ok())
        .collect();
    let signals = read_summary_signals(&state.store, cid, &ids)
        .await
        .map_err(|_| internal_error())?;

    if !count.display_statuses.is_empty() {
        rows.retain(|row| {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                return false;
            };
            count
                .display_statuses
                .contains(&display_status_of(row, signals.get(&id)))
        });
    }

    if count.q.is_some() {
        let needle = count.q.as_deref().unwrap_or_default().to_lowercase();
        let search_ids: Vec<Uuid> = rows
            .iter()
            .filter_map(|row| Uuid::parse_str(&row.id).ok())
            .collect();
        let comments = read_searchable_comments(
            &state.store,
            cid,
            &search_ids,
            matches!(actor, Actor::Agent { .. }),
        )
        .await
        .map_err(|_| internal_error())?;
        rows.retain(|row| {
            let Ok(id) = Uuid::parse_str(&row.id) else {
                return false;
            };
            let scrubbed = scrub_external_lines(row.description.as_deref().unwrap_or_default());
            if row
                .identifier
                .as_deref()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&needle)
                || row.title.to_lowercase().contains(&needle)
                || scrubbed.to_lowercase().contains(&needle)
            {
                return true;
            }
            comments.get(&id).is_some_and(|bodies| {
                bodies
                    .iter()
                    .any(|body| body.to_lowercase().contains(&needle))
            })
        });
    }

    let blocked_roots: Vec<SummaryRow> = rows
        .iter()
        .filter(|row| row.status == "blocked")
        .cloned()
        .collect();
    let glyphs: BTreeMap<Uuid, Option<BlockerGlyph>> = if blocked_roots.is_empty() {
        BTreeMap::new()
    } else {
        let (mut universe_rows, edges, _children) =
            fetch_glyph_universe(&state.store, cid, &blocked_roots)
                .await
                .map_err(|_| internal_error())?;
        universe_rows.retain(|_, row| row_within_boundary(boundary.as_ref(), cid, row));
        let universe_vec: Vec<SummaryRow> = universe_rows.values().cloned().collect();
        let universe_readable = readable_summary_ids(&state, &actor, cid, &universe_vec).await?;
        let universe_ids: Vec<Uuid> = universe_rows.keys().copied().collect();
        let universe_signals = read_summary_signals(&state.store, cid, &universe_ids)
            .await
            .map_err(|_| internal_error())?;
        let children = children_map(&universe_rows);
        let ctx = GlyphContext {
            rows: &universe_rows,
            edges: &edges,
            children: &children,
            signals: &universe_signals,
            readable: &universe_readable,
        };
        let mut map: BTreeMap<Uuid, Option<BlockerGlyph>> = BTreeMap::new();
        for root in &blocked_roots {
            if let Ok(id) = Uuid::parse_str(&root.id) {
                map.insert(id, build_glyph(root, &ctx));
            }
        }
        map
    };

    let mut total: u64 = 0;
    for row in &rows {
        let Ok(id) = Uuid::parse_str(&row.id) else {
            continue;
        };
        let sig = signals.get(&id);
        let candidate = sig.is_some_and(|sig| sig.pending_interaction || sig.pending_approval)
            || matches!(
                row.origin_kind.as_deref(),
                Some("harness_liveness_escalation" | "stranded_issue_recovery")
            )
            || glyphs
                .get(&id)
                .and_then(|glyph| glyph.as_ref())
                .is_some_and(|glyph| glyph.state == "stalled" || glyph.state == "needs_attention")
            || (row.status == "blocked"
                && external_owner_action(row.description.as_deref()).is_some());
        if candidate {
            total += 1;
        }
    }
    pref_response(json!({ "count": total }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use crate::auth::BoardSource;
    use crate::services::trust_preset::MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-issue-summaries-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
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

    fn admin_actor(user_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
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

    async fn call_summaries(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            summaries_handler(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                RawQuery(Some(query.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_count(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        query: &str,
    ) -> (StatusCode, Value, String) {
        decode(
            count_handler(
                State(state.clone()),
                actor,
                Path(cid.to_string()),
                RawQuery(Some(query.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_app(app: &Router, method: Method, uri: &str) -> (StatusCode, Value, String) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(5)));
        let response = app.clone().oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body bytes");
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, value, text)
    }

    async fn seed_company(state: &AppState) -> Uuid {
        static PREFIX_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = PREFIX_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let prefix = format!("P{:03}", n % 1000);
        state
            .store
            .create_company("Acme", &prefix)
            .await
            .expect("company")
            .id
    }

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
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
        project_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
        blocked_by: Vec<Uuid>,
    ) -> Uuid {
        let issue = state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id,
                    goal_id: None,
                    parent_id,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id,
                    assignee_user_id: assignee_user_id.map(str::to_owned),
                    blocked_by_issue_ids: blocked_by,
                },
            )
            .await
            .expect("issue");
        issue.id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, title: &str) -> Uuid {
        seed_issue_in(state, cid, title, None, None, None, None, vec![]).await
    }

    async fn sql_exec(state: &AppState, sql: &'static str, binds: Vec<String>) {
        let mut query = sqlx::query(sql);
        for bind in &binds {
            query = query.bind(bind);
        }
        query.execute(state.store.pool()).await.expect("sql exec");
    }

    async fn set_status(state: &AppState, issue_id: Uuid, status: &str) {
        sql_exec(
            state,
            "UPDATE issues SET status = ? WHERE id = ?",
            vec![status.to_owned(), issue_id.to_string()],
        )
        .await;
    }

    async fn seed_run(state: &AppState, cid: Uuid, agent_id: Uuid, issue_id: Uuid, status: &str) {
        sql_exec(
            state,
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                agent_id.to_string(),
                issue_id.to_string(),
                status.to_owned(),
            ],
        )
        .await;
    }

    async fn seed_pending_interaction(state: &AppState, cid: Uuid, issue_id: Uuid) {
        sql_exec(
            state,
            "INSERT INTO issue_thread_interactions \
                 (id, company_id, issue_id, kind, status, payload, created_at, updated_at) \
             VALUES (?, ?, ?, 'request_confirmation', 'pending', '{}', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
            ],
        )
        .await;
    }

    async fn seed_comment_at(
        state: &AppState,
        cid: Uuid,
        issue_id: Uuid,
        author_user_id: &str,
        body: &str,
        at: &str,
    ) {
        sql_exec(
            state,
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?)",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                author_user_id.to_owned(),
                body.to_owned(),
                at.to_owned(),
                at.to_owned(),
            ],
        )
        .await;
    }

    fn summaries_error() -> &'static str {
        "ids must contain one to 50 comma-separated UUIDs; navigation=true is the only optional parameter"
    }

    #[tokio::test]
    async fn unscoped_list_is_always_the_hint() {
        let state = memory_state().await;
        let app = crate::app(state);
        for uri in ["/api/issues", "/api/issues?companyId=abc"] {
            let (status, body, _) = call_app(&app, Method::GET, uri).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(
                body["error"],
                "Missing companyId in path. Use /api/companies/{companyId}/issues."
            );
        }
    }

    #[tokio::test]
    async fn summaries_validate_and_preserve_order() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let actor = board_actor(Uuid::new_v4(), cid);
        let first = seed_issue(&state, cid, "First").await;
        let second = seed_issue(&state, cid, "Second").await;

        let query = format!(
            "ids=%20{},{} ,{}",
            first.to_string().to_uppercase(),
            second,
            first
        );
        let (status, body, _) = call_summaries(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array body");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["id"], first.to_string());
        assert_eq!(items[1]["id"], second.to_string());
        assert_eq!(items[0]["companyId"], cid.to_string());
        assert_eq!(items[0]["blockerAttention"], Value::Null);
        assert_eq!(items[0]["isParticipantForMe"], Value::Null);
        assert_eq!(items[0]["subtaskCount"], Value::Null);
        assert_eq!(items[0]["displayStatus"], items[0]["status"]);

        let fifty_one = (0..51)
            .map(|_| Uuid::new_v4().to_string())
            .collect::<Vec<_>>()
            .join(",");
        let bad_queries: Vec<String> = vec![
            "ids=".to_owned(),
            format!("ids={first}&ids={second}"),
            format!("navigation=false&ids={first}"),
            "ids=not-a-uuid".to_owned(),
            format!("ids={first}&extra=1"),
            format!("ids={fifty_one}"),
        ];
        for bad in bad_queries {
            let (status, body, _) = call_summaries(&state, actor.clone(), cid, &bad).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{bad} -> {body}");
            assert_eq!(body["error"], summaries_error(), "{bad}");
        }
    }

    #[tokio::test]
    async fn company_gates_apply_to_both_reads() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let other_cid = seed_company(&state).await;
        let own_agent = seed_agent(&state, cid, "own").await;
        let foreign_agent = seed_agent(&state, other_cid, "foreign").await;
        let issue = seed_issue(&state, cid, "Gated").await;
        let summaries_query = format!("ids={issue}");
        let count_query = "attention=blocked";

        let (status, body, _) = call_summaries(&state, Actor::None, cid, &summaries_query).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");
        let (status, body, _) = call_count(&state, Actor::None, cid, count_query).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "authentication required");

        let (status, body, _) =
            call_summaries(&state, agent_actor(own_agent, cid), cid, &summaries_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let nav_query = format!("ids={issue}&navigation=true");
        let (status, body, _) =
            call_summaries(&state, agent_actor(own_agent, cid), cid, &nav_query).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "Navigation summaries require board authentication"
        );

        let (status, body, _) = call_summaries(
            &state,
            agent_actor(foreign_agent, other_cid),
            cid,
            &summaries_query,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "resource not found");
        let (status, body, _) = call_count(
            &state,
            agent_actor(foreign_agent, other_cid),
            cid,
            count_query,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "resource not found");

        let viewer = board_actor(Uuid::new_v4(), cid);
        let (status, body, _) = call_summaries(&state, viewer.clone(), cid, &nav_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let (status, body, _) = call_count(&state, viewer, cid, count_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 0);

        let admin = admin_actor(Uuid::new_v4());
        let (status, body, _) = call_summaries(&state, admin.clone(), cid, &summaries_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let (status, body, _) =
            call_summaries(&state, local_board_actor(), cid, &summaries_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");

        let missing = Uuid::new_v4();
        let (status, body, _) = call_summaries(&state, admin, missing, &summaries_query).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "resource not found");

        let app = crate::app(state.clone());
        let uri = format!("/api/companies/{cid}/issues/count?attention=blocked");
        let (status, body, _) = call_app(&app, Method::GET, &uri).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 0);
    }

    #[tokio::test]
    async fn private_rows_and_graph_data_do_not_leak() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let person = Uuid::new_v4();
        let actor = board_actor(person, cid);

        let visible = seed_issue(&state, cid, "Visible root").await;
        let hidden = seed_issue(&state, cid, "Hidden").await;
        sql_exec(
            &state,
            "UPDATE issues SET hidden_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
            vec![hidden.to_string()],
        )
        .await;
        let private = seed_issue(&state, cid, "Private parent").await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private' WHERE id = ?",
            vec![private.to_string()],
        )
        .await;
        let child = seed_issue_in(
            &state,
            cid,
            "Child of private",
            Some(private),
            None,
            None,
            None,
            vec![],
        )
        .await;

        let private_blocker = seed_issue(&state, cid, "CANARYTITLE").await;
        sql_exec(
            &state,
            "UPDATE issues SET visibility = 'private', identifier = 'SEC-9' WHERE id = ?",
            vec![private_blocker.to_string()],
        )
        .await;
        let blocked_root = seed_issue_in(
            &state,
            cid,
            "Blocked root",
            None,
            None,
            None,
            None,
            vec![private_blocker],
        )
        .await;
        set_status(&state, blocked_root, "blocked").await;

        let project = state
            .store
            .create_project(cid, None, "Secret project", None)
            .await
            .expect("project");
        sql_exec(
            &state,
            "UPDATE projects SET visibility = 'private' WHERE id = ?",
            vec![project.id.to_string()],
        )
        .await;
        seed_issue_in(
            &state,
            cid,
            "Private project child",
            Some(visible),
            Some(project.id),
            None,
            None,
            vec![],
        )
        .await;

        let query = format!("ids={visible},{hidden},{private},{blocked_root}&navigation=true");
        let (status, body, text) = call_summaries(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array body");
        let ids: Vec<&str> = items
            .iter()
            .filter_map(|item| item["id"].as_str())
            .collect();
        assert_eq!(
            ids,
            vec![
                visible.to_string().as_str(),
                blocked_root.to_string().as_str()
            ]
        );
        assert!(!text.contains("CANARYTITLE"), "{text}");
        assert!(!text.contains("SEC-9"), "{text}");
        assert!(!text.contains("Private project child"), "{text}");
        let root_item = &items[1];
        assert_eq!(
            root_item["blockerAttention"]["sampleBlockerIdentifier"],
            Value::Null
        );
        let visible_item = &items[0];
        assert_eq!(visible_item["subtaskCount"], 0);

        // Work under a private task is hidden with it; its own creator
        // sees it, without what is above it.
        let child_query = format!("ids={child}");
        let (status, body, _) = call_summaries(&state, actor.clone(), cid, &child_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
        sql_exec(
            &state,
            "UPDATE issues SET created_by_user_id = ? WHERE id = ?",
            vec![person.to_string(), child.to_string()],
        )
        .await;
        let (status, body, _) = call_summaries(&state, actor, cid, &child_query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array body");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["parentId"], Value::Null);
    }

    #[tokio::test]
    async fn navigation_is_for_the_caller() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let user_a = Uuid::new_v4();
        let user_b = Uuid::new_v4();
        let actor_a = board_actor(user_a, cid);
        let actor_b = board_actor(user_b, cid);

        let parent = seed_issue(&state, cid, "Parent").await;
        let child =
            seed_issue_in(&state, cid, "Child", Some(parent), None, None, None, vec![]).await;
        seed_comment_at(
            &state,
            cid,
            parent,
            &user_a.to_string(),
            "a on parent",
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        seed_comment_at(
            &state,
            cid,
            child,
            &user_a.to_string(),
            "a on child",
            "2026-01-01T01:00:00.000Z",
        )
        .await;
        seed_comment_at(
            &state,
            cid,
            parent,
            &user_b.to_string(),
            "b on parent",
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        seed_comment_at(
            &state,
            cid,
            child,
            &user_b.to_string(),
            "b on child",
            "2026-01-02T01:00:00.000Z",
        )
        .await;

        let query = format!("ids={parent}&navigation=true");
        let (status, body, _) = call_summaries(&state, actor_a.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item = &body.as_array().expect("array")[0];
        assert_eq!(item["isParticipantForMe"], true);
        assert_eq!(item["isUnreadForMe"], true);
        assert_eq!(item["isRecentEligibleForMe"], false);
        assert_eq!(item["isArchivedForMe"], false);
        assert_eq!(item["subtaskCount"], 1);
        assert_eq!(item["unreadSubtaskCount"], 1);

        let (status, body, _) = call_summaries(&state, actor_b, cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item = &body.as_array().expect("array")[0];
        assert_eq!(item["isParticipantForMe"], true);
        assert_eq!(item["isUnreadForMe"], false);
        assert_eq!(item["subtaskCount"], 1);
        assert_eq!(item["unreadSubtaskCount"], 0);

        sql_exec(
            &state,
            "INSERT INTO issue_inbox_archives \
                 (id, company_id, issue_id, user_id, archived_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, '2026-01-03T00:00:00.000Z', \
                     '2026-01-03T00:00:00.000Z', '2026-01-03T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                parent.to_string(),
                user_a.to_string(),
            ],
        )
        .await;
        let (status, body, _) = call_summaries(&state, actor_a.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array")[0]["isArchivedForMe"], true);

        seed_comment_at(
            &state,
            cid,
            parent,
            &user_b.to_string(),
            &format!("ping ](user://{user_a})"),
            "2026-01-04T00:00:00.000Z",
        )
        .await;
        let (status, body, _) = call_summaries(&state, actor_a, cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let item = &body.as_array().expect("array")[0];
        assert_eq!(item["isArchivedForMe"], false);
        assert_eq!(item["isUnreadForMe"], true);
    }

    async fn seed_plan_document(state: &AppState, cid: Uuid, issue_id: Uuid) {
        let document_id = Uuid::new_v4();
        sql_exec(
            state,
            "INSERT INTO documents \
                 (id, company_id, latest_body, created_at, updated_at) \
             VALUES (?, ?, 'plan body', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![document_id.to_string(), cid.to_string()],
        )
        .await;
        sql_exec(
            state,
            "INSERT INTO issue_documents \
                 (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'plan', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
            vec![
                Uuid::new_v4().to_string(),
                cid.to_string(),
                issue_id.to_string(),
                document_id.to_string(),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn count_validates_before_scanning() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let actor = board_actor(Uuid::new_v4(), cid);

        let cases: Vec<(&str, StatusCode, &str)> = vec![
            (
                "",
                StatusCode::BAD_REQUEST,
                "issues/count currently requires attention=blocked",
            ),
            (
                "attention=blocked&limit=1",
                StatusCode::BAD_REQUEST,
                "issues/count does not accept limit or offset",
            ),
            (
                "attention=blocked&hasPlanDocument=banana",
                StatusCode::BAD_REQUEST,
                "hasPlanDocument must be true or false when provided",
            ),
            (
                "attention=blocked&projectId=banana",
                StatusCode::UNPROCESSABLE_ENTITY,
                "projectId must be a UUID",
            ),
            (
                "attention=blocked&scope=banana",
                StatusCode::BAD_REQUEST,
                "Invalid issue scope: banana",
            ),
        ];
        for (query, expected_status, expected_error) in cases {
            let (status, body, _) = call_count(&state, actor.clone(), cid, query).await;
            assert_eq!(status, expected_status, "{query} -> {body}");
            assert_eq!(body["error"], expected_error, "{query}");
        }

        let (status, body, _) = call_count(&state, actor, cid, "attention=blocked").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 0);
    }

    #[tokio::test]
    async fn count_uses_blocked_attention_and_filters() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let actor = board_actor(Uuid::new_v4(), cid);
        let agent = seed_agent(&state, cid, "worker").await;

        let pending = seed_issue(&state, cid, "Pending review").await;
        set_status(&state, pending, "in_review").await;
        seed_pending_interaction(&state, cid, pending).await;
        seed_plan_document(&state, cid, pending).await;

        let covered_blocker = seed_issue(&state, cid, "Covered blocker").await;
        let covered_child = seed_issue_in(
            &state,
            cid,
            "Live child",
            Some(covered_blocker),
            None,
            Some(agent),
            None,
            vec![],
        )
        .await;
        seed_run(&state, cid, agent, covered_child, "queued").await;
        let covered_root = seed_issue_in(
            &state,
            cid,
            "Covered root",
            None,
            None,
            None,
            None,
            vec![covered_blocker],
        )
        .await;
        set_status(&state, covered_root, "blocked").await;

        let stalled_blocker = seed_issue(&state, cid, "Stalled blocker").await;
        set_status(&state, stalled_blocker, "in_review").await;
        let stalled_root = seed_issue_in(
            &state,
            cid,
            "Stalled root",
            None,
            None,
            None,
            None,
            vec![stalled_blocker],
        )
        .await;
        set_status(&state, stalled_root, "blocked").await;

        let cancelled = seed_issue(&state, cid, "Cancelled").await;
        set_status(&state, cancelled, "cancelled").await;
        seed_pending_interaction(&state, cid, cancelled).await;

        let parent = seed_issue(&state, cid, "Parent").await;
        let pending_child = seed_issue_in(
            &state,
            cid,
            "Pending child",
            Some(parent),
            None,
            None,
            None,
            vec![],
        )
        .await;
        set_status(&state, pending_child, "in_review").await;
        seed_pending_interaction(&state, cid, pending_child).await;

        let recovery = seed_issue(&state, cid, "Recovery").await;
        sql_exec(
            &state,
            "UPDATE issues SET origin_kind = 'harness_liveness_escalation' WHERE id = ?",
            vec![recovery.to_string()],
        )
        .await;

        let (status, body, _) = call_count(&state, actor.clone(), cid, "attention=blocked").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 4);

        let (status, body, _) = call_count(
            &state,
            actor.clone(),
            cid,
            "attention=blocked&hasPlanDocument=true",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 1);

        let query = format!("attention=blocked&parentIssueId={parent}");
        let (status, body, _) = call_count(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 1);

        let query = format!(
            "attention=blocked&parentId={}&parentIssueId={parent}",
            Uuid::new_v4()
        );
        let (status, body, _) = call_count(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 0);

        let (status, body, _) = call_count(
            &state,
            actor.clone(),
            cid,
            "attention=blocked&originKindPrefix=harness_liveness",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 1);

        let (status, body, _) = call_count(
            &state,
            actor.clone(),
            cid,
            "attention=blocked&originKindPrefix=harness&originKindPrefix=stranded",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 0);

        let (status, body, _) = call_count(
            &state,
            actor,
            cid,
            "attention=blocked&displayStatus=in_review",
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 2);
    }

    #[tokio::test]
    async fn agent_boundary_covers_summaries_and_count() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let other_cid = seed_company(&state).await;
        let scoped = seed_agent(&state, cid, "scoped").await;
        let root = seed_issue(&state, cid, "In scope").await;
        let outside = seed_issue(&state, cid, "Out of scope").await;
        seed_pending_interaction(&state, cid, root).await;
        seed_pending_interaction(&state, cid, outside).await;
        let foreign = seed_issue(&state, other_cid, "Foreign").await;

        let policy = json!({
            "authorizationPolicy": {
                "trustPreset": "low_trust_review",
                "trustBoundary": {
                    "mode": "low_trust_review",
                    "companyId": cid.to_string(),
                    "rootIssueId": root.to_string(),
                },
            }
        });
        sql_exec(
            &state,
            "UPDATE agents SET permissions = ? WHERE id = ?",
            vec![policy.to_string(), scoped.to_string()],
        )
        .await;

        let scoped_actor = agent_actor(scoped, cid);
        let query = format!("ids={root},{outside},{foreign}");
        let (status, body, _) = call_summaries(&state, scoped_actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body.as_array().expect("array body");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], root.to_string());

        let (status, body, _) = call_count(&state, scoped_actor, cid, "attention=blocked").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["count"], 1);

        let denied_agent = seed_agent(&state, cid, "denied").await;
        let denied_policy = json!({
            "authorizationPolicy": { "trustPreset": "low_trust_review" }
        });
        sql_exec(
            &state,
            "UPDATE agents SET permissions = ? WHERE id = ?",
            vec![denied_policy.to_string(), denied_agent.to_string()],
        )
        .await;
        let (status, body, _) = call_summaries(
            &state,
            agent_actor(denied_agent, cid),
            cid,
            &format!("ids={root}"),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], MISSING_LOW_TRUST_BOUNDARY_SCOPE_DETAIL);
    }

    #[tokio::test]
    async fn repeated_reads_follow_current_state() {
        let state = memory_state().await;
        let cid = seed_company(&state).await;
        let actor = board_actor(Uuid::new_v4(), cid);
        let agent = seed_agent(&state, cid, "worker").await;

        let blocker = seed_issue(&state, cid, "Blocker").await;
        set_status(&state, blocker, "in_review").await;
        let root = seed_issue_in(&state, cid, "Root", None, None, None, None, vec![blocker]).await;
        set_status(&state, root, "blocked").await;

        let row = sqlx::query("SELECT updated_at FROM issues WHERE id = ?")
            .bind(root.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("root row");
        let updated_before: String = row.try_get("updated_at").expect("updated_at");

        let query = format!("ids={root}");
        let (status, body1, text1) = call_summaries(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body1}");
        let (status, body2, text2) = call_summaries(&state, actor.clone(), cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(text1, text2);
        assert_eq!(body1, body2);
        assert_eq!(
            body1.as_array().expect("array")[0]["blockerAttention"]["state"],
            "stalled"
        );

        seed_run(&state, cid, agent, blocker, "queued").await;
        let (status, body3, _) = call_summaries(&state, actor, cid, &query).await;
        assert_eq!(status, StatusCode::OK, "{body3}");
        assert_eq!(
            body3.as_array().expect("array")[0]["blockerAttention"]["state"],
            "covered"
        );

        let row = sqlx::query("SELECT updated_at FROM issues WHERE id = ?")
            .bind(root.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("root row after");
        let updated_after: String = row.try_get("updated_at").expect("updated_at");
        assert_eq!(updated_before, updated_after);
    }
}
