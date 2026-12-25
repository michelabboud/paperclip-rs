//! Company overview routes (P08): cross-company agent/issue
//! counts (`GET /api/companies/stats`), the malformed-path
//! guard (`GET /api/companies/issues`), and the company work
//! timeline (`GET /api/companies/{cid}/timeline`) filtered by
//! per-issue readability, mirroring upstream
//! `workTimelineService` (services/work-timeline.ts).
//!
//! Stats and timeline are board-only (`require_board`); the
//! timeline then gates on company visibility without the
//! viewer write restriction so viewers may read. Issue counts
//! and timeline rows pass through the tree-control readability
//! rule (`readable_ids`, copied from P02), so private issues
//! and private-project issues stay hidden from plain members.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::task_giving::TASK_MADE;
use paperclip_db::{TimelineActivityRow, TimelineIssueRow, TimelineRunRow};
use paperclip_domain::appearance::Appearance;
use serde_json::{Value, json};
use time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/stats", get(get_company_stats))
        .route("/api/companies/issues", get(get_companies_issues))
        .route("/api/companies/{cid}/timeline", get(get_company_timeline))
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((
        status,
        [(header::CACHE_CONTROL, "private, no-store")],
        Json(value),
    )
        .into_response())
}

/// Canonical UTC-millis rendering matching the store's
/// `fmt_time` (window echo + receipt comparisons).
fn canonical_time(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

/// The subset of `ids` the actor may read in this company,
/// unchanged when empty. Shared with the tree-control rule for
/// private tasks and private projects (copied from P02).
async fn readable_ids(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    ids: BTreeSet<Uuid>,
) -> Result<BTreeSet<Uuid>, ApiError> {
    if ids.is_empty() {
        return Ok(ids);
    }
    let Some(reader) = crate::routes_tree_control::tree_board_actor(actor) else {
        return Ok(BTreeSet::new());
    };
    let readable = state
        .store
        .readable_tree_issues(company_id, &reader, &ids)
        .await
        .map_err(ApiError::from)?;
    Ok(readable)
}

async fn get_company_stats(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_board()?;
    let companies = state.store.list_companies().await?;
    let allowed: Vec<Uuid> = companies
        .iter()
        .filter(|company| actor.can_access_company(company.id))
        .map(|company| company.id)
        .collect();
    let stats = state.store.company_overview_stats(&allowed).await?;
    let mut out = serde_json::Map::new();
    for cid in &allowed {
        let agent_count = stats.agent_counts.get(cid).copied().unwrap_or(0);
        let issue_set: BTreeSet<Uuid> = stats
            .issue_ids_by_company
            .get(cid)
            .map(|ids| ids.iter().copied().collect())
            .unwrap_or_default();
        let issue_count = readable_ids(&state, &actor, *cid, issue_set).await?.len() as i64;
        if agent_count > 0 || issue_count > 0 {
            out.insert(
                cid.to_string(),
                json!({ "agentCount": agent_count, "issueCount": issue_count }),
            );
        }
    }
    json_response(StatusCode::OK, Value::Object(out))
}

/// Malformed-path guard: `/api/companies/issues` is what a
/// client hits when `{companyId}` is empty in
/// `/api/companies/{companyId}/issues`. Signed-out callers
/// still answer 401; every authenticated caller gets the pin.
async fn get_companies_issues(actor: Actor) -> HandlerResult {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    Err(ApiError::bad_request(
        "Missing companyId in path. Use /api/companies/{companyId}/issues.",
    ))
}

// -- timeline query ------------------------------------------------------------

struct TimelineQuery {
    from: Option<OffsetDateTime>,
    to: Option<OffsetDateTime>,
    user_id: Option<String>,
    goal_id: Option<Uuid>,
    project_id: Option<Uuid>,
    issue_id: Option<Uuid>,
    limit: i64,
    offset: i64,
}

fn parse_timeline_query(query: &HashMap<String, String>) -> Result<TimelineQuery, ApiError> {
    let bad = |field: &str| ApiError::bad_request(format!("Invalid {field} query value"));
    let parse_instant = |field: &str| -> Result<Option<OffsetDateTime>, ApiError> {
        match query.get(field) {
            None => Ok(None),
            Some(raw) if raw.trim().is_empty() => Ok(None),
            Some(raw) => OffsetDateTime::parse(raw.trim(), &Rfc3339)
                .map(Some)
                .map_err(|_| bad(field)),
        }
    };
    let parse_uuid_param = |field: &str| -> Result<Option<Uuid>, ApiError> {
        match query.get(field) {
            None => Ok(None),
            Some(raw) => Uuid::parse_str(raw.trim())
                .map(Some)
                .map_err(|_| bad(field)),
        }
    };
    let user_id = match query.get("userId") {
        None => None,
        Some(raw) if raw.trim().is_empty() => {
            return Err(bad("userId"));
        }
        Some(raw) => Some(raw.trim().to_owned()),
    };
    let parse_int = |field: &str| -> Result<Option<i64>, ApiError> {
        match query.get(field) {
            None => Ok(None),
            Some(raw) if raw.trim().is_empty() => Ok(None),
            Some(raw) => {
                let value: f64 = raw.trim().parse().map_err(|_| bad(field))?;
                if !value.is_finite() {
                    return Err(bad(field));
                }
                Ok(Some(value.floor() as i64))
            }
        }
    };
    let limit = parse_int("limit")?.unwrap_or(200).clamp(1, 500);
    let offset = parse_int("offset")?.unwrap_or(0).max(0);
    Ok(TimelineQuery {
        from: parse_instant("from")?,
        to: parse_instant("to")?,
        user_id,
        goal_id: parse_uuid_param("goalId")?,
        project_id: parse_uuid_param("projectId")?,
        issue_id: parse_uuid_param("issueId")?,
        limit,
        offset,
    })
}

// -- receipt projection ----------------------------------------------------------
//
// The ownership facts of one activity row, following upstream
// `timelineOwnershipProjection` (services/work-timeline.ts)
// rule for rule over the decoded `details` JSON.

struct ReceiptFacts {
    creation_recorded: bool,
    creation_agent: Option<String>,
    creation_user: Option<String>,
    creation_parent: Option<String>,
    recorded: bool,
    cleared: bool,
    agent_target: Option<String>,
    user_target: Option<String>,
}

fn string_value(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        _ => None,
    }
}

fn uuid_shaped(text: &str) -> Option<Uuid> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() != 36 {
        return None;
    }
    if ![8usize, 13, 18, 23].iter().all(|&i| chars[i] == '-') {
        return None;
    }
    if !chars
        .iter()
        .enumerate()
        .all(|(i, c)| [8, 13, 18, 23].contains(&i) || c.is_ascii_hexdigit())
    {
        return None;
    }
    Uuid::parse_str(text).ok()
}

fn receipt_facts(
    row: &TimelineActivityRow,
    agent_ids: &HashSet<Uuid>,
    user_ids: &HashSet<String>,
) -> ReceiptFacts {
    let empty = serde_json::Map::new();
    let details: &serde_json::Map<String, Value> = match &row.details {
        Some(Value::Object(map)) => map,
        _ => &empty,
    };
    fn as_object<'a>(
        value: Option<&'a Value>,
        empty: &'a serde_json::Map<String, Value>,
    ) -> &'a serde_json::Map<String, Value> {
        match value {
            Some(Value::Object(map)) => map,
            _ => empty,
        }
    }
    let previous = as_object(details.get("_previous"), &empty);
    let changes_raw = details.get("changes");
    let changes = as_object(changes_raw, &empty);
    let canonical = row.action == "issue.updated" && changes_raw.is_some_and(Value::is_object);

    let changed = |key: &str| -> bool {
        if canonical {
            let change = as_object(changes.get(key), &empty);
            change.contains_key("from")
                && change.contains_key("to")
                && change.get("from") != change.get("to")
        } else {
            details.contains_key(key)
                && (!previous.contains_key(key) || details.get(key) != previous.get(key))
        }
    };
    let changed_agent = changed("assigneeAgentId");
    let changed_user = changed("assigneeUserId");

    let target_value = |key: &str, legacy: &str| -> Option<&Value> {
        if canonical {
            changes.get(key).and_then(|change| change.get("to"))
        } else if details.contains_key(key) {
            details.get(key)
        } else {
            details.get(legacy)
        }
    };
    let agent_target = string_value(target_value("assigneeAgentId", "toAgentId"));
    let user_target = string_value(target_value("assigneeUserId", "toUserId"));
    let cleared_for = |key: &str, legacy: &str, did_change: bool| -> bool {
        let cond = if canonical || details.contains_key(key) {
            did_change
        } else {
            details.contains_key(legacy)
        };
        cond && matches!(target_value(key, legacy), Some(Value::Null))
    };
    let cleared = cleared_for("assigneeAgentId", "toAgentId", changed_agent)
        || cleared_for("assigneeUserId", "toUserId", changed_user);
    let recorded = row.action.contains("assign")
        || (row.action == "issue.updated" && (changed_agent || changed_user));

    let same_company_agent =
        |id: &str| -> bool { uuid_shaped(id).is_some_and(|uuid| agent_ids.contains(&uuid)) };
    let known_user = |id: &str| user_ids.contains(id);
    let creation_agent = string_value(details.get("assigneeAgentId"));
    let creation_user = string_value(details.get("assigneeUserId"));
    let action_cond = row.action == "issue.created"
        || row.action == "channel.post_created"
        || (row.action == "issue.child_created"
            && details.get("createdByRequest") == Some(&Value::Bool(true)));
    let type_ok = |value: Option<&Value>| -> bool {
        matches!(value, Some(Value::String(_)) | Some(Value::Null))
    };
    let owner_types =
        type_ok(details.get("assigneeAgentId")) && type_ok(details.get("assigneeUserId"));
    let exactly_one = (creation_agent.is_some()
        && creation_user.is_none()
        && creation_agent.as_deref().is_some_and(same_company_agent))
        || (creation_user.is_some()
            && creation_agent.is_none()
            && creation_user.as_deref().is_some_and(known_user));
    let actor_valid = (row.actor_type == "agent" && same_company_agent(&row.actor_id))
        || (row.actor_type == "user" && known_user(&row.actor_id));
    let creation_recorded = action_cond && owner_types && exactly_one && actor_valid;

    ReceiptFacts {
        creation_recorded,
        creation_agent,
        creation_user,
        creation_parent: string_value(details.get("parentId")),
        recorded,
        cleared,
        agent_target,
        user_target,
    }
}

fn usage_json(usage: Option<&Value>) -> Value {
    let Some(Value::Object(source)) = usage else {
        return Value::Null;
    };
    let token = |keys: &[&str]| -> i64 {
        for key in keys {
            let value = match source.get(*key) {
                Some(Value::Number(number)) => number.as_f64(),
                Some(Value::String(text)) if !text.trim().is_empty() => {
                    text.trim().parse::<f64>().ok()
                }
                _ => None,
            };
            if let Some(value) = value.filter(|v| v.is_finite()) {
                return value.floor().max(0.0) as i64;
            }
        }
        0
    };
    let input = token(&[
        "inputTokens",
        "input_tokens",
        "rawInputTokens",
        "raw_input_tokens",
    ]);
    let cached = token(&[
        "cachedInputTokens",
        "cached_input_tokens",
        "cacheReadInputTokens",
        "cache_read_input_tokens",
    ]);
    let output = token(&[
        "outputTokens",
        "output_tokens",
        "rawOutputTokens",
        "raw_output_tokens",
    ]);
    let total = input + cached + output;
    if total > 0 {
        json!({
            "inputTokens": input,
            "cachedInputTokens": cached,
            "outputTokens": output,
            "totalTokens": total,
        })
    } else {
        Value::Null
    }
}

fn context_issue_id(run: &TimelineRunRow) -> Option<Uuid> {
    run.issue_id.or_else(|| {
        run.context_snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.get("issueId"))
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok())
    })
}

async fn get_company_timeline(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    actor.require_board()?;
    let company_id = Uuid::parse_str(&cid).map_err(|_| ApiError::not_found("company not found"))?;
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    state.store.get_company(company_id).await?;
    let query = parse_timeline_query(&query)?;

    // Window normalization (upstream `normalizeWindow`).
    let now = paperclip_domain::now();
    let to = query.to.unwrap_or(now).min(now);
    let mut from = query.from.unwrap_or(to - Duration::days(7));
    let mut capped = false;
    if to - from > Duration::days(31) {
        from = to - Duration::days(31);
        capped = true;
    }
    if from > to {
        from = to - Duration::days(7);
        capped = true;
    }

    let loaded = state
        .store
        .collect_timeline_issues(
            company_id,
            from,
            to,
            query.goal_id,
            query.project_id,
            query.issue_id,
        )
        .await?;

    // Optional user lens: the user's own touched issues plus
    // descendants of every selected issue (loaded rows only).
    let loaded: Vec<TimelineIssueRow> = match &query.user_id {
        None => loaded,
        Some(user_id) => {
            let mut selected = state
                .store
                .filter_timeline_user_issue_ids(company_id, user_id, from, to)
                .await?;
            for issue in &loaded {
                if issue.created_by_user_id.as_deref() == Some(user_id.as_str())
                    || issue.assignee_user_id.as_deref() == Some(user_id.as_str())
                {
                    selected.insert(issue.id);
                }
            }
            loop {
                let mut grew = false;
                for issue in &loaded {
                    if let Some(parent_id) = issue.parent_id
                        && selected.contains(&parent_id)
                        && selected.insert(issue.id)
                    {
                        grew = true;
                    }
                }
                if !grew {
                    break;
                }
            }
            loaded
                .into_iter()
                .filter(|issue| selected.contains(&issue.id))
                .collect()
        }
    };

    let all_ids: BTreeSet<Uuid> = loaded.iter().map(|issue| issue.id).collect();
    let readable = readable_ids(&state, &actor, company_id, all_ids).await?;
    let mut sorted: Vec<&TimelineIssueRow> = loaded
        .iter()
        .filter(|issue| readable.contains(&issue.id))
        .collect();
    sorted.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    let total = sorted.len() as i64;
    let offset = query.offset.max(0) as usize;
    let limit = query.limit.max(0) as usize;
    let page: Vec<&TimelineIssueRow> = sorted.iter().copied().skip(offset).take(limit).collect();

    let window = json!({
        "from": canonical_time(from),
        "to": canonical_time(to),
        "capped": capped,
    });
    let pagination = json!({
        "limit": query.limit,
        "offset": query.offset,
        "total": total,
    });
    if page.is_empty() {
        return json_response(
            StatusCode::OK,
            json!({
                "actors": [],
                "spans": [],
                "events": [],
                "edges": [],
                "pagination": pagination,
                "window": window,
            }),
        );
    }

    let page_ids: Vec<Uuid> = page.iter().map(|issue| issue.id).collect();
    let scope = crate::services::authorization::require_read_scope(&actor)?;
    let details = state
        .store
        .load_timeline_details(company_id, &page_ids, from, to, &scope)
        .await?;
    let issue_by_id: HashMap<Uuid, &TimelineIssueRow> =
        sorted.iter().map(|issue| (issue.id, *issue)).collect();
    let company_agents = details.company_agents.iter();
    let agent_names: HashMap<Uuid, (&str, &Appearance)> = company_agents
        .map(|(id, name, appearance)| (*id, (name.as_str(), appearance)))
        .collect();
    let agent_ids: HashSet<Uuid> = agent_names.keys().copied().collect();
    let user_rows: HashMap<&str, &paperclip_db::TimelineUserRow> = details
        .active_users
        .iter()
        .map(|user| (user.id.as_str(), user))
        .collect();
    let user_ids: HashSet<String> = details
        .active_users
        .iter()
        .map(|user| user.id.clone())
        .collect();

    // Spans: context runs first, then activity-joined runs,
    // deduplicated by run id.
    let mut seen_runs: HashSet<Uuid> = HashSet::new();
    let mut spans: Vec<Value> = Vec::new();
    let mut push_span = |run: &TimelineRunRow, issue_id: Uuid| {
        let Some(issue) = issue_by_id.get(&issue_id) else {
            return;
        };
        if !seen_runs.insert(run.id) {
            return;
        }
        spans.push(json!({
            "actorId": format!("agent:{}", run.agent_id),
            "laneHint": run.invocation_source,
            "runId": run.id.to_string(),
            "issueId": issue_id.to_string(),
            "issueIdentifier": issue.identifier,
            "issueTitle": issue.title,
            "start": run.started_at.clone().unwrap_or_else(|| run.created_at.clone()),
            "end": run.finished_at,
            "status": run.status,
            "retryOfRunId": run.retry_of_run_id.map(|id| id.to_string()),
            "continuationAttempt": Value::Null,
            "invocationSource": run.invocation_source,
            "usage": usage_json(run.usage_json.as_ref()),
        }));
    };
    for run in &details.runs_by_context {
        if let Some(issue_id) = context_issue_id(run) {
            push_span(run, issue_id);
        }
    }
    for (issue_id, run) in &details.runs_by_activity {
        push_span(run, *issue_id);
    }

    // Events: creations, then comments/approvals/interactions
    // actor chains (logs join during the receipt pass below).
    let mut events: Vec<Value> = Vec::new();
    for issue in &page {
        let actor_id = match (issue.created_by_agent_id, &issue.created_by_user_id) {
            (Some(agent_id), _) => format!("agent:{agent_id}"),
            (None, Some(user_id)) => format!("user:{user_id}"),
            (None, None) => "system:system".to_owned(),
        };
        events.push(json!({
            "actorId": actor_id,
            "kind": "created",
            "issueId": issue.id.to_string(),
            "at": issue.created_at,
        }));
    }
    for comment in &details.comments {
        let actor_id = match (comment.author_agent_id, &comment.author_user_id) {
            (Some(agent_id), _) => format!("agent:{agent_id}"),
            (None, Some(user_id)) => format!("user:{user_id}"),
            (None, None) => "system:system".to_owned(),
        };
        events.push(json!({
            "actorId": actor_id,
            "kind": "commented",
            "issueId": comment.issue_id.to_string(),
            "at": comment.created_at,
        }));
    }
    for approval in &details.approvals {
        let decided = approval.decided_by_user_id.as_ref().map(|user_id| {
            json!({
                "actorId": format!("user:{user_id}"),
                "kind": "approved",
                "issueId": approval.issue_id.to_string(),
                "at": approval.decided_at,
            })
        });
        let requested = match (
            approval.requested_by_agent_id,
            &approval.requested_by_user_id,
        ) {
            (Some(agent_id), _) => Some(format!("agent:{agent_id}")),
            (None, Some(user_id)) => Some(format!("user:{user_id}")),
            (None, None) => None,
        }
        .map(|actor_id| {
            json!({
                "actorId": actor_id,
                "kind": "approval_requested",
                "issueId": approval.issue_id.to_string(),
                "at": approval.created_at,
            })
        });
        if let Some(event) = decided {
            events.push(event);
        }
        if let Some(event) = requested {
            events.push(event);
        }
    }
    for interaction in &details.interactions {
        let resolved = interaction
            .resolved_by_agent_id
            .map(|agent_id| format!("agent:{agent_id}"))
            .or_else(|| {
                interaction
                    .resolved_by_user_id
                    .as_ref()
                    .map(|user_id| format!("user:{user_id}"))
            })
            .map(|actor_id| {
                json!({
                    "actorId": actor_id,
                    "kind": "interaction_resolved",
                    "issueId": interaction.issue_id.to_string(),
                    "at": interaction.resolved_at,
                })
            });
        let created = match (
            interaction.created_by_agent_id,
            &interaction.created_by_user_id,
        ) {
            (Some(agent_id), _) => Some(format!("agent:{agent_id}")),
            (None, Some(user_id)) => Some(format!("user:{user_id}")),
            (None, None) => None,
        }
        .map(|actor_id| {
            json!({
                "actorId": actor_id,
                "kind": "interaction_created",
                "issueId": interaction.issue_id.to_string(),
                "at": interaction.created_at,
            })
        });
        if let Some(event) = resolved {
            events.push(event);
        }
        if let Some(event) = created {
            events.push(event);
        }
    }

    // Receipts: earliest creation receipt per issue only, then
    // recorded assignment changes as assigned/unassigned.
    let mut creation_first: HashMap<Uuid, Uuid> = HashMap::new();
    for row in &details.activities {
        if TASK_MADE.contains(&row.action.as_str()) {
            creation_first.entry(row.issue_id).or_insert(row.id);
        }
    }
    let mut actor_ids: HashSet<String> = HashSet::new();
    let mut edges: Vec<Value> = Vec::new();
    for row in &details.activities {
        let log_actor_type = match row.actor_type.as_str() {
            "agent" | "user" | "plugin" => row.actor_type.as_str(),
            _ => "system",
        };
        let from_actor = format!("{log_actor_type}:{}", row.actor_id);
        let facts = receipt_facts(row, &agent_ids, &user_ids);
        if TASK_MADE.contains(&row.action.as_str()) {
            let Some(issue) = issue_by_id.get(&row.issue_id) else {
                continue;
            };
            if creation_first.get(&row.issue_id) != Some(&row.id) || !facts.creation_recorded {
                continue;
            }
            let created_in_window = OffsetDateTime::parse(&issue.created_at, &Rfc3339)
                .is_ok_and(|created| created >= from && created <= to);
            if !created_in_window {
                continue;
            }
            let to_actor = if let Some(agent) = &facts.creation_agent {
                format!("agent:{agent}")
            } else if let Some(user) = &facts.creation_user {
                format!("user:{user}")
            } else {
                continue;
            };
            actor_ids.insert(from_actor.clone());
            actor_ids.insert(to_actor.clone());
            edges.push(json!({
                "fromActorId": from_actor,
                "toActorId": to_actor,
                "issueId": row.issue_id.to_string(),
                "at": row.created_at,
                "kind": "assignment",
            }));
            if log_actor_type == "agent"
                && let Some(parent) = &facts.creation_parent
                && let Some(parent_id) = uuid_shaped(parent)
                && parent_id != row.issue_id
                && issue_by_id.contains_key(&parent_id)
                && from_actor != to_actor
            {
                edges.push(json!({
                    "fromActorId": from_actor,
                    "toActorId": to_actor,
                    "issueId": row.issue_id.to_string(),
                    "at": row.created_at,
                    "kind": "delegation",
                }));
                events.push(json!({
                    "actorId": from_actor,
                    "kind": "delegated",
                    "issueId": row.issue_id.to_string(),
                    "at": row.created_at,
                }));
            }
            continue;
        }
        if !facts.recorded {
            continue;
        }
        let to_actor = facts
            .agent_target
            .as_ref()
            .map(|agent| format!("agent:{agent}"))
            .or_else(|| {
                facts
                    .user_target
                    .as_ref()
                    .map(|user| format!("user:{user}"))
            });
        if to_actor.is_none() && !facts.cleared {
            continue;
        }
        actor_ids.insert(from_actor.clone());
        events.push(json!({
            "actorId": from_actor,
            "kind": if to_actor.is_some() { "assigned" } else { "unassigned" },
            "issueId": row.issue_id.to_string(),
            "at": row.created_at,
        }));
        if let Some(to_actor) = to_actor {
            actor_ids.insert(to_actor.clone());
            edges.push(json!({
                "fromActorId": from_actor,
                "toActorId": to_actor,
                "issueId": row.issue_id.to_string(),
                "at": row.created_at,
                "kind": "assignment",
            }));
        }
    }

    // Public-actor filtering (upstream `isPublicTimelineActor`).
    let is_public = |actor_id: &str| -> bool {
        if let Some(raw) = actor_id.strip_prefix("agent:") {
            Uuid::parse_str(raw).is_ok_and(|id| agent_names.contains_key(&id))
        } else if let Some(raw) = actor_id.strip_prefix("user:") {
            user_rows.contains_key(raw)
        } else {
            true
        }
    };
    spans.retain(|span| span["actorId"].as_str().is_some_and(&is_public));
    events.retain(|event| event["actorId"].as_str().is_some_and(&is_public));
    edges.retain(|edge| {
        edge["fromActorId"].as_str().is_some_and(&is_public)
            && edge["toActorId"].as_str().is_some_and(&is_public)
    });

    // Referenced actors from spans/events/edges, sorted by id.
    let mut referenced: BTreeSet<String> = BTreeSet::new();
    for span in &spans {
        if let Some(actor_id) = span["actorId"].as_str() {
            referenced.insert(actor_id.to_owned());
        }
    }
    for event in &events {
        if let Some(actor_id) = event["actorId"].as_str() {
            referenced.insert(actor_id.to_owned());
        }
    }
    for edge in &edges {
        for key in ["fromActorId", "toActorId"] {
            if let Some(actor_id) = edge[key].as_str() {
                referenced.insert(actor_id.to_owned());
            }
        }
    }
    referenced.extend(actor_ids);
    let actors: Vec<Value> = referenced
        .iter()
        .filter(|&actor_id| is_public(actor_id))
        .map(|actor_id| {
            let (actor_type, raw) = actor_id.split_once(':').unwrap_or((actor_id.as_str(), ""));
            match actor_type {
                "agent" => {
                    let agent = Uuid::parse_str(raw).ok();
                    let agent = agent.and_then(|id| agent_names.get(&id));
                    let picture = agent.map(|(_, appearance)| appearance.avatar_url());
                    json!({
                        "id": actor_id,
                        "type": "agent",
                        "name": agent.map_or("Unknown agent", |(name, _)| *name),
                        "avatar": picture,
                        "appearance": agent.map(|(_, appearance)| *appearance),
                        "avatarUrl": picture,
                    })
                }
                "user" => {
                    let (name, image) = match user_rows.get(raw) {
                        Some(user) => (user.name.clone(), user.image.clone()),
                        None => (raw.to_owned(), None),
                    };
                    json!({
                        "id": actor_id,
                        "type": "user",
                        "name": name,
                        "avatar": image,
                    })
                }
                "plugin" => json!({
                    "id": actor_id,
                    "type": "plugin",
                    "name": raw,
                    "avatar": Value::Null,
                }),
                _ => json!({
                    "id": actor_id,
                    "type": "system",
                    "name": "System",
                    "avatar": Value::Null,
                }),
            }
        })
        .collect();

    spans.sort_by(|a, b| a["start"].as_str().cmp(&b["start"].as_str()));
    events.sort_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()));
    edges.sort_by(|a, b| a["at"].as_str().cmp(&b["at"].as_str()));

    json_response(
        StatusCode::OK,
        json!({
            "actors": actors,
            "spans": spans,
            "events": events,
            "edges": edges,
            "pagination": pagination,
            "window": window,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use paperclip_db::NewIssue;
    use paperclip_domain::IssuePriority;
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
            "paperclip-overview-route-test-{}-{}",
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

    fn agent_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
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

    async fn finish(result: HandlerResult) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(IntoResponse::into_response);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn create_company(router: &Router, prefix: &str) -> String {
        let (status, company) = send(
            router.clone(),
            board_request(
                Method::POST,
                "/api/companies",
                Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        company["id"].as_str().expect("company id").to_owned()
    }

    async fn make_agent(router: &Router, cid: &str, name: &str) -> Uuid {
        let (status, agent) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": name })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("agent uuid")
    }

    async fn agent_key(router: &Router, agent_id: Uuid) -> String {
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

    fn session_board(
        user_id: Uuid,
        memberships: Vec<Uuid>,
        read_only_companies: Vec<Uuid>,
    ) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies,
            read_only: false,
            restricted_key: false,
        }
    }

    fn admin_board(user_id: Uuid) -> Actor {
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

    async fn seed_issue(
        state: &AppState,
        company_id: Uuid,
        title: &str,
        project_id: Option<Uuid>,
        parent_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
    ) -> Uuid {
        let issue = state
            .store
            .create_issue(
                company_id,
                NewIssue {
                    project_id,
                    goal_id: None,
                    parent_id,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id,
                    assignee_user_id: assignee_user_id.map(str::to_owned),
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        issue.id
    }

    async fn seed_user(state: &AppState, name: &str) -> String {
        let email = format!("{}@test.dev", Uuid::new_v4().simple());
        state
            .store
            .create_user(name, &email, None)
            .await
            .expect("user")
            .id
            .to_string()
    }

    async fn add_membership(state: &AppState, company_id: Uuid, user_id: &str, status: &str) {
        sqlx::query(
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(user_id)
        .bind(status)
        .execute(state.store.pool())
        .await
        .expect("membership");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_activity(
        state: &AppState,
        company_id: Uuid,
        actor_type: &str,
        actor_id: &str,
        action: &str,
        entity_id: Uuid,
        run_id: Option<Uuid>,
        details: Option<Value>,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO activity_log \
                 (id, company_id, actor_type, actor_id, action, entity_type, entity_id, run_id, details, created_at) \
             VALUES (?, ?, ?, ?, ?, 'issue', ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(actor_type)
        .bind(actor_id)
        .bind(action)
        .bind(entity_id.to_string())
        .bind(run_id.map(|id| id.to_string()))
        .bind(details.map(|value| value.to_string()))
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("activity");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_run(
        state: &AppState,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Option<Uuid>,
        context_issue_id: Option<Uuid>,
        started_at: &str,
        finished_at: Option<&str>,
        usage: Option<Value>,
        created_at: &str,
    ) -> Uuid {
        let id = Uuid::new_v4();
        let scope_kind = if issue_id.is_some() {
            "issue"
        } else {
            "company"
        };
        let context =
            context_issue_id.map(|issue| json!({ "issueId": issue.to_string() }).to_string());
        sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, scope_kind, issue_id, invocation_source, status, started_at, finished_at, usage_json, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'on_demand', 'succeeded', ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(scope_kind)
        .bind(issue_id.map(|u| u.to_string()))
        .bind(started_at)
        .bind(finished_at)
        .bind(usage.map(|value| value.to_string()))
        .bind(context)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("run");
        id
    }

    async fn seed_comment(
        state: &AppState,
        company_id: Uuid,
        issue_id: Uuid,
        author_agent_id: Option<Uuid>,
        author_user_id: Option<&str>,
        deleted: bool,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_agent_id, author_user_id, body, deleted_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'note', ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(author_agent_id.map(|id| id.to_string()))
        .bind(author_user_id)
        .bind(deleted.then_some(created_at))
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("comment");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_approval(
        state: &AppState,
        company_id: Uuid,
        issue_id: Uuid,
        requested_by_agent_id: Option<Uuid>,
        requested_by_user_id: Option<&str>,
        decided_by_user_id: Option<&str>,
        decided_at: Option<&str>,
        created_at: &str,
    ) {
        let approval_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO approvals \
                 (id, company_id, type, requested_by_agent_id, requested_by_user_id, decided_by_user_id, decided_at, created_at, updated_at) \
             VALUES (?, ?, 'manual', ?, ?, ?, ?, ?, ?)",
        )
        .bind(approval_id.to_string())
        .bind(company_id.to_string())
        .bind(requested_by_agent_id.map(|id| id.to_string()))
        .bind(requested_by_user_id)
        .bind(decided_by_user_id)
        .bind(decided_at)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("approval");
        sqlx::query(
            "INSERT INTO issue_approvals (issue_id, approval_id, company_id, created_at) \
             VALUES (?, ?, ?, ?)",
        )
        .bind(issue_id.to_string())
        .bind(approval_id.to_string())
        .bind(company_id.to_string())
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("issue approval link");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_interaction(
        state: &AppState,
        company_id: Uuid,
        issue_id: Uuid,
        created_by_agent_id: Option<Uuid>,
        resolved_by_user_id: Option<&str>,
        resolved_at: Option<&str>,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO issue_thread_interactions \
                 (id, company_id, issue_id, kind, payload, created_by_agent_id, resolved_by_user_id, resolved_at, created_at, updated_at) \
             VALUES (?, ?, ?, 'ask_user_question', '{}', ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(created_by_agent_id.map(|id| id.to_string()))
        .bind(resolved_by_user_id)
        .bind(resolved_at)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("interaction");
    }

    async fn call_timeline(
        state: &AppState,
        actor: Actor,
        cid: &str,
        query: &str,
    ) -> (StatusCode, Value) {
        let params: HashMap<String, String> = query
            .trim_start_matches('?')
            .split('&')
            .filter(|pair| !pair.is_empty())
            .filter_map(|pair| {
                let (key, value) = pair.split_once('=')?;
                Some((key.to_owned(), value.to_owned()))
            })
            .collect();
        finish(
            get_company_timeline(
                State(state.clone()),
                actor,
                Path(cid.to_owned()),
                Query(params),
            )
            .await,
        )
        .await
    }

    fn events_of<'a>(body: &'a Value, kind: &str) -> Vec<&'a Value> {
        body["events"]
            .as_array()
            .expect("events")
            .iter()
            .filter(|event| event["kind"] == kind)
            .collect()
    }

    #[tokio::test]
    async fn company_stats_counts_agents_and_readable_issues() {
        let (router, state) = local_router().await;
        let cid_a = create_company(&router, "STA").await;
        let cid_b = create_company(&router, "STB").await;
        let cid_c = create_company(&router, "STC").await;
        let company_a = Uuid::parse_str(&cid_a).expect("cid a");

        make_agent(&router, &cid_a, "Alpha").await;
        make_agent(&router, &cid_a, "Beta").await;
        make_agent(&router, &cid_b, "Solo").await;
        for i in 0..3 {
            seed_issue(
                &state,
                company_a,
                &format!("Task {i}"),
                None,
                None,
                None,
                None,
            )
            .await;
        }

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/stats", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body[cid_a.as_str()],
            json!({"agentCount": 2, "issueCount": 3})
        );
        assert_eq!(
            body[cid_b.as_str()],
            json!({"agentCount": 1, "issueCount": 0})
        );
        assert!(body.get(cid_c.as_str()).is_none(), "{body}");

        // Agents are refused with the board gate; signed-out too.
        let agent = make_agent(&router, &cid_a, "Peek").await;
        let key = agent_key(&router, agent).await;
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, "/api/companies/stats", &key),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");
        let (status, _) = send(
            router.clone(),
            anonymous_request(Method::GET, "/api/companies/stats"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn company_stats_filters_private_issues_by_actor() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PRV").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        make_agent(&router, &cid, "Only").await;

        seed_issue(&state, company_id, "Open One", None, None, None, None).await;
        seed_issue(&state, company_id, "Open Two", None, None, None, None).await;
        let private_issue = seed_issue(&state, company_id, "Secret", None, None, None, None).await;
        sqlx::query("UPDATE issues SET visibility = 'private' WHERE id = ?")
            .bind(private_issue.to_string())
            .execute(state.store.pool())
            .await
            .expect("make private");

        let project = state
            .store
            .create_project(company_id, None, "Secret Project", None)
            .await
            .expect("project");
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("make project private");
        seed_issue(
            &state,
            company_id,
            "Project Secret Task",
            Some(project.id),
            None,
            None,
            None,
        )
        .await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/stats", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[cid.as_str()]["issueCount"], 4, "{body}");

        let member = session_board(Uuid::new_v4(), vec![company_id], vec![]);
        let (status, body) = finish(get_company_stats(State(state.clone()), member).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[cid.as_str()]["issueCount"], 2, "{body}");
        assert_eq!(body[cid.as_str()]["agentCount"], 1, "{body}");

        let admin = admin_board(Uuid::new_v4());
        let (status, body) = finish(get_company_stats(State(state.clone()), admin).await).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body[cid.as_str()]["issueCount"], 4, "{body}");
    }

    #[tokio::test]
    async fn missing_company_path_guard() {
        let (router, _state) = local_router().await;
        let cid = create_company(&router, "GRD").await;
        let agent = make_agent(&router, &cid, "Guarded").await;
        let key = agent_key(&router, agent).await;

        let (status, _) = send(
            router.clone(),
            anonymous_request(Method::GET, "/api/companies/issues"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/issues", None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Missing companyId in path. Use /api/companies/{companyId}/issues."
        );

        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, "/api/companies/issues", &key),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Missing companyId in path. Use /api/companies/{companyId}/issues."
        );
    }

    #[tokio::test]
    async fn timeline_rights_and_window_rules() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "WIN").await;
        let other_cid = create_company(&router, "WN2").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        seed_issue(&state, company_id, "Windowed", None, None, None, None).await;
        let uri = format!("/api/companies/{cid}/timeline");

        let (status, _) = send(router.clone(), anonymous_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let agent = make_agent(&router, &cid, "Timer").await;
        let key = agent_key(&router, agent).await;
        let (status, body) = send(router.clone(), agent_request(Method::GET, &uri, &key)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required");

        // Viewer may read; non-member and unknown company 404.
        let viewer = session_board(Uuid::new_v4(), vec![company_id], vec![company_id]);
        let (status, body) = call_timeline(&state, viewer, &cid, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 1);

        let outsider = session_board(Uuid::new_v4(), vec![], vec![]);
        let (status, _) = call_timeline(&state, outsider, &other_cid, "").await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/companies/{}/timeline", Uuid::new_v4()),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/not-a-uuid/timeline", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let now = paperclip_domain::now();
        let parse = |text: &str| OffsetDateTime::parse(text, &Rfc3339).expect("window timestamp");

        // >31d span caps to exactly 31 days.
        let qs = format!(
            "?from={}&to={}",
            canonical_time(now - Duration::days(40)),
            canonical_time(now)
        );
        let (status, body) = call_timeline(&state, admin_board(Uuid::new_v4()), &cid, &qs).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["window"]["capped"], true);
        let from = parse(body["window"]["from"].as_str().expect("from"));
        let to = parse(body["window"]["to"].as_str().expect("to"));
        assert_eq!(to - from, Duration::days(31));

        // from > to resets to a 7-day window ending at `to`.
        let qs = format!(
            "?from={}&to={}",
            canonical_time(now - Duration::hours(1)),
            canonical_time(now - Duration::hours(2))
        );
        let (status, body) = call_timeline(&state, admin_board(Uuid::new_v4()), &cid, &qs).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["window"]["capped"], true);
        let from = parse(body["window"]["from"].as_str().expect("from"));
        let to = parse(body["window"]["to"].as_str().expect("to"));
        assert_eq!(to - from, Duration::days(7));

        // limit/offset clamps and bad values.
        for (qs, limit, offset) in [
            ("?limit=0", 1, 0),
            ("?limit=9999", 500, 0),
            ("?offset=-5", 200, 0),
            ("?limit=3.9&offset=1.9", 3, 1),
            ("?limit=&offset=", 200, 0),
        ] {
            let (status, body) = call_timeline(&state, admin_board(Uuid::new_v4()), &cid, qs).await;
            assert_eq!(status, StatusCode::OK, "{qs} {body}");
            assert_eq!(body["pagination"]["limit"], limit, "{qs}");
            assert_eq!(body["pagination"]["offset"], offset, "{qs}");
        }
        for qs in [
            "?limit=abc",
            "?offset=abc",
            "?from=garbage",
            "?to=garbage",
            "?userId=",
            "?goalId=not-a-uuid",
            "?projectId=not-a-uuid",
            "?issueId=not-a-uuid",
        ] {
            let (status, body) = call_timeline(&state, admin_board(Uuid::new_v4()), &cid, qs).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{qs} {body}");
        }
    }

    #[tokio::test]
    async fn timeline_paginates_sorted_issues() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "PAG").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let base = paperclip_domain::now() - Duration::hours(3);
        let mut ids: Vec<Uuid> = Vec::new();
        for (i, minutes) in [0_i64, 10, 20].iter().enumerate() {
            let id = seed_issue(
                &state,
                company_id,
                &format!("Paged {i}"),
                None,
                None,
                None,
                None,
            )
            .await;
            let stamp = canonical_time(base + Duration::minutes(*minutes));
            sqlx::query("UPDATE issues SET created_at = ?, updated_at = ? WHERE id = ?")
                .bind(&stamp)
                .bind(&stamp)
                .bind(id.to_string())
                .execute(state.store.pool())
                .await
                .expect("set creation time");
            ids.push(id);
        }
        let qs = format!(
            "?from={}&to={}",
            canonical_time(base - Duration::hours(1)),
            canonical_time(paperclip_domain::now())
        );

        // Page 1: newest two (desc), total counts all three.
        let (status, body) = call_timeline(
            &state,
            admin_board(Uuid::new_v4()),
            &cid,
            &format!("{qs}&limit=2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["pagination"],
            json!({"limit": 2, "offset": 0, "total": 3})
        );
        let created = events_of(&body, "created");
        assert_eq!(created.len(), 2, "{body}");
        let paged: Vec<&str> = created
            .iter()
            .map(|event| event["issueId"].as_str().expect("issue id"))
            .collect();
        assert!(paged.contains(&ids[2].to_string().as_str()), "{paged:?}");
        assert!(paged.contains(&ids[1].to_string().as_str()), "{paged:?}");
        assert!(!paged.contains(&ids[0].to_string().as_str()), "{paged:?}");

        // Page 2: the oldest issue only.
        let (status, body) = call_timeline(
            &state,
            admin_board(Uuid::new_v4()),
            &cid,
            &format!("{qs}&limit=2&offset=2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 3);
        let created = events_of(&body, "created");
        assert_eq!(created.len(), 1, "{body}");
        assert_eq!(created[0]["issueId"], ids[0].to_string());

        // Beyond the end: empty page, real total.
        let (status, body) = call_timeline(
            &state,
            admin_board(Uuid::new_v4()),
            &cid,
            &format!("{qs}&offset=99"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 3);
        assert_eq!(body["spans"], json!([]));
        assert_eq!(body["events"], json!([]));
        assert_eq!(body["edges"], json!([]));
        assert_eq!(body["actors"], json!([]));
    }

    #[tokio::test]
    async fn timeline_aggregates_spans_events_and_receipts() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "AGG").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let ceo = make_agent(&router, &cid, "Ceo").await;
        let worker = make_agent(&router, &cid, "Worker").await;
        let lead = make_agent(&router, &cid, "Lead").await;
        let boss = seed_user(&state, "Boss").await;
        add_membership(&state, company_id, &boss, "active").await;

        let base = paperclip_domain::now() - Duration::hours(3);
        let at = |minutes: i64| canonical_time(base + Duration::minutes(minutes));

        let parent = seed_issue(
            &state,
            company_id,
            "Parent Task",
            None,
            None,
            Some(worker),
            None,
        )
        .await;
        sqlx::query(
            "UPDATE issues SET created_by_agent_id = ?, assignee_agent_id = ? WHERE id = ?",
        )
        .bind(ceo.to_string())
        .bind(worker.to_string())
        .bind(parent.to_string())
        .execute(state.store.pool())
        .await
        .expect("parent creator");
        let child = seed_issue(
            &state,
            company_id,
            "Child Task",
            None,
            Some(parent),
            Some(lead),
            None,
        )
        .await;
        sqlx::query("UPDATE issues SET created_by_agent_id = ? WHERE id = ?")
            .bind(worker.to_string())
            .bind(child.to_string())
            .execute(state.store.pool())
            .await
            .expect("child creator");
        let quiet = seed_issue(&state, company_id, "Quiet Task", None, None, None, None).await;

        // Receipts over the parent/child (see TS ownership rules).
        seed_activity(
            &state,
            company_id,
            "agent",
            &ceo.to_string(),
            "issue.created",
            parent,
            None,
            Some(json!({
                "assigneeAgentId": worker.to_string(),
                "assigneeUserId": Value::Null,
            })),
            &at(1),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "agent",
            &worker.to_string(),
            "issue.child_created",
            child,
            None,
            Some(json!({
                "assigneeAgentId": lead.to_string(),
                "assigneeUserId": Value::Null,
                "parentId": parent.to_string(),
                "createdByRequest": true,
            })),
            &at(2),
        )
        .await;
        seed_activity(
            &state, company_id, "user", &boss, "issue.updated", parent, None,
            Some(json!({
                "changes": { "assigneeAgentId": { "from": worker.to_string(), "to": lead.to_string() } },
            })),
            &at(3),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "user",
            &boss,
            "issue.updated",
            parent,
            None,
            Some(json!({
                "_previous": { "assigneeAgentId": lead.to_string() },
                "assigneeAgentId": Value::Null,
                "assigneeUserId": Value::Null,
            })),
            &at(4),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "user",
            &boss,
            "issue.updated",
            parent,
            None,
            Some(json!({ "title": "Renamed" })),
            &at(5),
        )
        .await;
        // Invalid first creation receipt poisons the quiet issue.
        seed_activity(
            &state,
            company_id,
            "agent",
            &ceo.to_string(),
            "issue.created",
            quiet,
            None,
            Some(json!({
                "assigneeAgentId": "not-a-uuid",
                "assigneeUserId": Value::Null,
            })),
            &at(6),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "agent",
            &ceo.to_string(),
            "issue.created",
            quiet,
            None,
            Some(json!({
                "assigneeAgentId": worker.to_string(),
                "assigneeUserId": Value::Null,
            })),
            &at(7),
        )
        .await;
        // Unknown-agent assignment: recorded, then actor-filtered.
        let stranger = Uuid::new_v4();
        seed_activity(
            &state,
            company_id,
            "agent",
            &stranger.to_string(),
            "issue.assigned",
            parent,
            None,
            Some(json!({ "assigneeAgentId": worker.to_string() })),
            &at(8),
        )
        .await;

        // Runs: context, activity-joined, and both (deduped).
        let run1 = seed_run(
            &state,
            company_id,
            worker,
            None,
            Some(parent),
            &at(10),
            Some(&at(20)),
            Some(json!({ "inputTokens": 10, "outputTokens": 5 })),
            &at(10),
        )
        .await;
        let run2 = seed_run(
            &state,
            company_id,
            lead,
            Some(parent),
            None,
            &at(30),
            None,
            None,
            &at(30),
        )
        .await;
        let run3 = seed_run(
            &state,
            company_id,
            worker,
            None,
            Some(parent),
            &at(40),
            Some(&at(45)),
            Some(json!({ "input_tokens": 7 })),
            &at(40),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "agent",
            &lead.to_string(),
            "run.started",
            parent,
            Some(run2),
            None,
            &at(30),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "agent",
            &worker.to_string(),
            "run.note",
            parent,
            Some(run3),
            None,
            &at(40),
        )
        .await;

        seed_comment(
            &state,
            company_id,
            parent,
            Some(worker),
            None,
            false,
            &at(15),
        )
        .await;
        seed_comment(
            &state,
            company_id,
            parent,
            None,
            Some(&boss),
            false,
            &at(16),
        )
        .await;
        seed_comment(
            &state,
            company_id,
            parent,
            Some(worker),
            None,
            true,
            &at(17),
        )
        .await;
        seed_comment(
            &state,
            company_id,
            parent,
            Some(worker),
            None,
            false,
            &at(-120),
        )
        .await;
        seed_approval(
            &state,
            company_id,
            parent,
            Some(ceo),
            None,
            Some(&boss),
            Some(&at(19)),
            &at(18),
        )
        .await;
        seed_interaction(
            &state,
            company_id,
            parent,
            Some(worker),
            Some(&boss),
            Some(&at(22)),
            &at(21),
        )
        .await;

        let qs = format!(
            "?from={}&to={}",
            at(-60),
            canonical_time(paperclip_domain::now())
        );
        let (status, body) = call_timeline(&state, admin_board(Uuid::new_v4()), &cid, &qs).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 3, "{body}");

        // Spans: context run, activity run, deduped both-run.
        let spans = body["spans"].as_array().expect("spans");
        assert_eq!(spans.len(), 3, "{body}");
        let span_of = |run_id: Uuid| {
            spans
                .iter()
                .find(|span| span["runId"] == run_id.to_string())
                .unwrap_or_else(|| panic!("span for {run_id}"))
        };
        let span1 = span_of(run1);
        assert_eq!(span1["actorId"], format!("agent:{worker}"));
        assert_eq!(span1["issueTitle"], "Parent Task");
        assert!(span1["issueIdentifier"].is_string(), "{span1}");
        assert_eq!(span1["start"], at(10));
        assert_eq!(span1["end"], at(20));
        assert_eq!(span1["status"], "succeeded");
        assert_eq!(span1["retryOfRunId"], Value::Null);
        assert_eq!(span1["continuationAttempt"], Value::Null);
        assert_eq!(span1["invocationSource"], "on_demand");
        assert_eq!(span1["laneHint"], "on_demand");
        assert_eq!(span1["usage"]["inputTokens"], 10);
        assert_eq!(span1["usage"]["cachedInputTokens"], 0);
        assert_eq!(span1["usage"]["outputTokens"], 5);
        assert_eq!(span1["usage"]["totalTokens"], 15);
        let span2 = span_of(run2);
        assert_eq!(span2["end"], Value::Null);
        assert_eq!(span2["usage"], Value::Null);
        let span3 = span_of(run3);
        assert_eq!(span3["usage"]["inputTokens"], 7);
        assert_eq!(span3["usage"]["totalTokens"], 7);
        // Spans sorted ascending by start.
        let starts: Vec<&str> = spans
            .iter()
            .map(|span| span["start"].as_str().expect("start"))
            .collect();
        assert_eq!(
            starts,
            vec![at(10).as_str(), at(30).as_str(), at(40).as_str()]
        );

        // Events.
        let has_event = |kind: &str, actor: &str, issue: Uuid, at_value: &str| {
            body["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| {
                    event["kind"] == kind
                        && event["actorId"] == actor
                        && event["issueId"] == issue.to_string()
                        && event["at"] == at_value
                })
        };
        assert!(
            events_of(&body, "created")
                .iter()
                .any(|e| e["actorId"] == format!("agent:{ceo}")
                    && e["issueId"] == parent.to_string()),
            "{body}"
        );
        assert!(
            events_of(&body, "created")
                .iter()
                .any(|e| e["actorId"] == format!("agent:{worker}")
                    && e["issueId"] == child.to_string()),
            "{body}"
        );
        assert_eq!(events_of(&body, "commented").len(), 2, "{body}");
        assert!(
            has_event("commented", &format!("agent:{worker}"), parent, &at(15)),
            "{body}"
        );
        assert!(
            has_event("commented", &format!("user:{boss}"), parent, &at(16)),
            "{body}"
        );
        assert!(
            has_event(
                "approval_requested",
                &format!("agent:{ceo}"),
                parent,
                &at(18)
            ),
            "{body}"
        );
        assert!(
            has_event("approved", &format!("user:{boss}"), parent, &at(19)),
            "{body}"
        );
        assert!(
            has_event(
                "interaction_created",
                &format!("agent:{worker}"),
                parent,
                &at(21)
            ),
            "{body}"
        );
        assert!(
            has_event(
                "interaction_resolved",
                &format!("user:{boss}"),
                parent,
                &at(22)
            ),
            "{body}"
        );
        assert!(
            has_event("assigned", &format!("user:{boss}"), parent, &at(3)),
            "{body}"
        );
        assert!(
            has_event("unassigned", &format!("user:{boss}"), parent, &at(4)),
            "{body}"
        );
        assert!(
            has_event("delegated", &format!("agent:{worker}"), child, &at(2)),
            "{body}"
        );
        assert!(
            !body["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| event["actorId"] == format!("agent:{stranger}")),
            "{body}"
        );

        // Edges: creation assignment, delegation, canonical
        // reassignment; nothing for the quiet issue.
        let edges = body["edges"].as_array().expect("edges");
        let has_edge = |from: String, to: String, issue: Uuid, kind: &str, at_value: &str| {
            edges.iter().any(|edge| {
                edge["fromActorId"] == from
                    && edge["toActorId"] == to
                    && edge["issueId"] == issue.to_string()
                    && edge["kind"] == kind
                    && edge["at"] == at_value
            })
        };
        assert!(
            has_edge(
                format!("agent:{ceo}"),
                format!("agent:{worker}"),
                parent,
                "assignment",
                &at(1)
            ),
            "{body}"
        );
        assert!(
            has_edge(
                format!("agent:{worker}"),
                format!("agent:{lead}"),
                child,
                "assignment",
                &at(2)
            ),
            "{body}"
        );
        assert!(
            has_edge(
                format!("agent:{worker}"),
                format!("agent:{lead}"),
                child,
                "delegation",
                &at(2)
            ),
            "{body}"
        );
        assert!(
            has_edge(
                format!("user:{boss}"),
                format!("agent:{lead}"),
                parent,
                "assignment",
                &at(3)
            ),
            "{body}"
        );
        assert_eq!(edges.len(), 4, "{body}");
        assert!(
            !edges
                .iter()
                .any(|edge| edge["issueId"] == quiet.to_string()),
            "{body}"
        );

        // Actors: public rows only.
        let actors = body["actors"].as_array().expect("actors");
        let actor_of = |id: String| {
            actors
                .iter()
                .find(|actor| actor["id"] == id)
                .unwrap_or_else(|| panic!("actor {id}"))
        };
        let ceo_actor = actor_of(format!("agent:{ceo}"));
        assert_eq!(ceo_actor["name"], "Ceo");
        assert_eq!(ceo_actor["avatar"], ceo_actor["avatarUrl"]);
        let palette = ceo_actor["appearance"]["paletteId"].as_str().unwrap();
        let picture = ceo_actor["avatarUrl"].as_str().unwrap();
        assert!(
            picture.contains(&format!("/{palette}/rest.png")),
            "{picture}"
        );
        let boss_actor = actor_of(format!("user:{boss}"));
        assert_eq!(boss_actor["name"], "Boss");
        assert_eq!(boss_actor["avatar"], Value::Null);
        assert!(
            !actors
                .iter()
                .any(|actor| actor["id"] == format!("agent:{stranger}")),
            "{body}"
        );
        // Actors sorted by id.
        let actor_ids: Vec<&str> = actors
            .iter()
            .map(|actor| actor["id"].as_str().expect("actor id"))
            .collect();
        let mut sorted_ids = actor_ids.clone();
        sorted_ids.sort_unstable();
        assert_eq!(actor_ids, sorted_ids);
    }

    #[tokio::test]
    async fn timeline_user_lens_includes_descendants_and_own_activity() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "LNS").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let lens_user = seed_user(&state, "Lens").await;
        let other_user = seed_user(&state, "Other").await;
        add_membership(&state, company_id, &lens_user, "active").await;
        add_membership(&state, company_id, &other_user, "active").await;

        let parent = seed_issue(
            &state,
            company_id,
            "Lens Parent",
            None,
            None,
            None,
            Some(&lens_user),
        )
        .await;
        let child = seed_issue(
            &state,
            company_id,
            "Lens Child",
            None,
            Some(parent),
            None,
            None,
        )
        .await;
        let grandchild = seed_issue(
            &state,
            company_id,
            "Lens Grandchild",
            None,
            Some(child),
            None,
            None,
        )
        .await;
        let unrelated =
            seed_issue(&state, company_id, "Lens Unrelated", None, None, None, None).await;
        for issue_id in [parent, child, grandchild, unrelated] {
            sqlx::query("UPDATE issues SET created_by_user_id = ? WHERE id = ?")
                .bind(&other_user)
                .bind(issue_id.to_string())
                .execute(state.store.pool())
                .await
                .expect("creator");
        }
        let now_text = canonical_time(paperclip_domain::now());
        seed_activity(
            &state,
            company_id,
            "user",
            &lens_user,
            "issue.updated",
            unrelated,
            None,
            Some(json!({ "title": "touched" })),
            &now_text,
        )
        .await;

        let (status, body) = call_timeline(
            &state,
            admin_board(Uuid::new_v4()),
            &cid,
            &format!("?userId={lens_user}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 4, "{body}");
        let mut got: Vec<String> = events_of(&body, "created")
            .iter()
            .map(|event| event["issueId"].as_str().expect("issue id").to_owned())
            .collect();
        got.sort();
        let mut want = vec![
            parent.to_string(),
            child.to_string(),
            grandchild.to_string(),
            unrelated.to_string(),
        ];
        want.sort();
        assert_eq!(got, want, "{body}");

        let (status, body) = call_timeline(
            &state,
            admin_board(Uuid::new_v4()),
            &cid,
            &format!("?userId={}", Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 0, "{body}");
        assert_eq!(body["events"], json!([]));
        assert_eq!(body["spans"], json!([]));
        assert_eq!(body["edges"], json!([]));
        assert_eq!(body["actors"], json!([]));
    }

    #[tokio::test]
    async fn timeline_hides_unreadable_actors_and_issues() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "HID").await;
        let foreign_cid = create_company(&router, "FOR").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let real = make_agent(&router, &cid, "Real").await;
        let foreign = make_agent(&router, &foreign_cid, "Foreign").await;
        let active_user = seed_user(&state, "Active").await;
        let ghost_user = seed_user(&state, "Ghost").await;
        add_membership(&state, company_id, &active_user, "active").await;

        let public_issue = seed_issue(&state, company_id, "Public", None, None, None, None).await;
        sqlx::query("UPDATE issues SET created_by_agent_id = ? WHERE id = ?")
            .bind(real.to_string())
            .bind(public_issue.to_string())
            .execute(state.store.pool())
            .await
            .expect("creator");
        let private_issue = seed_issue(&state, company_id, "Private", None, None, None, None).await;
        sqlx::query("UPDATE issues SET visibility = 'private' WHERE id = ?")
            .bind(private_issue.to_string())
            .execute(state.store.pool())
            .await
            .expect("make private");

        let now = paperclip_domain::now();
        let now_text = canonical_time(now);
        let earlier = canonical_time(now - Duration::minutes(10));
        seed_comment(
            &state,
            company_id,
            public_issue,
            None,
            Some(&ghost_user),
            false,
            &earlier,
        )
        .await;
        seed_comment(
            &state,
            company_id,
            public_issue,
            None,
            Some(&active_user),
            false,
            &earlier,
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "user",
            &ghost_user,
            "issue.assigned",
            public_issue,
            None,
            Some(json!({ "assigneeUserId": active_user })),
            &now_text,
        )
        .await;
        seed_activity(
            &state,
            company_id,
            "user",
            &active_user,
            "issue.assigned",
            public_issue,
            None,
            Some(json!({ "assigneeAgentId": real.to_string() })),
            &now_text,
        )
        .await;
        seed_run(
            &state,
            company_id,
            foreign,
            None,
            Some(public_issue),
            &earlier,
            None,
            None,
            &earlier,
        )
        .await;

        // Local board sees both issues.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("/api/companies/{cid}/timeline"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 2, "{body}");

        // Plain member: private issue and ghost/foreign actors gone.
        let member_id = Uuid::parse_str(&active_user).expect("member uuid");
        let member = session_board(member_id, vec![company_id], vec![]);
        let (status, body) = call_timeline(&state, member, &cid, "").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pagination"]["total"], 1, "{body}");
        assert!(
            !body["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| event["issueId"] == private_issue.to_string()),
            "{body}"
        );
        assert!(
            !body["events"]
                .as_array()
                .expect("events")
                .iter()
                .any(|event| event["actorId"] == format!("user:{ghost_user}")),
            "{body}"
        );
        assert!(
            !body["edges"]
                .as_array()
                .expect("edges")
                .iter()
                .any(|edge| edge.to_string().contains(&ghost_user)),
            "{body}"
        );
        assert_eq!(body["spans"], json!([]), "{body}");
        let commented = events_of(&body, "commented");
        assert_eq!(commented.len(), 1, "{body}");
        assert!(
            events_of(&body, "assigned")
                .iter()
                .any(|event| { event["actorId"] == format!("user:{active_user}") }),
            "{body}"
        );
        let actors = body["actors"].as_array().expect("actors");
        assert!(
            actors.iter().any(|actor| {
                actor["id"] == format!("user:{active_user}") && actor["name"] == "Active"
            }),
            "{body}"
        );
        assert!(
            !actors
                .iter()
                .any(|actor| actor["id"] == format!("user:{ghost_user}")),
            "{body}"
        );
        assert!(
            !actors
                .iter()
                .any(|actor| actor["id"] == format!("agent:{foreign}")),
            "{body}"
        );
    }
}
