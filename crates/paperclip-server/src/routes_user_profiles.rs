//! Company-member profile route (P09):
//! `GET /api/companies/{cid}/users/{userSlug}/profile` —
//! identity, windowed stats, 14-day daily activity/spend,
//! recent issues/actions, and top agents/providers by
//! task-linked spend, mirroring upstream user-profiles.
//!
//! The caller reads through the visibility gate (viewers
//! included, as on the other P07+ GETs); task-derived numbers
//! additionally pass the tree-control readability rule via
//! `readable_ids` (copied from P02/P08), so private tasks
//! stay hidden from plain members and agent callers see no
//! task-linked detail at all.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{
    CompanyUserMembershipRow, UserProfileCostRow, UserProfileIssueRow, cost_spend_cents,
};
use serde_json::{Value, json};
use time::Duration;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new().route(
        "/api/companies/{cid}/users/{userSlug}/profile",
        get(get_user_profile),
    )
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

/// The subset of `ids` the actor may read in this company,
/// unchanged when empty (copied from P02/P08).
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

// -- slugs ---------------------------------------------------------------------

fn slugify_user_part(value: &str) -> Option<String> {
    let lowered = value.trim().to_lowercase();
    let mut slug = String::new();
    let mut pending_dash = false;
    for ch in lowered.chars() {
        if ch == '\'' || ch == '"' {
            continue;
        }
        if ch.is_ascii_alphanumeric() {
            if pending_dash && !slug.is_empty() {
                slug.push('-');
            }
            pending_dash = false;
            slug.push(ch);
        } else {
            pending_dash = true;
        }
    }
    (!slug.is_empty()).then_some(slug)
}

fn user_slug_candidates(row: &CompanyUserMembershipRow) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |candidate: Option<String>| {
        if let Some(slug) = candidate
            && !out.contains(&slug)
        {
            out.push(slug);
        }
    };
    push(row.name.as_deref().and_then(slugify_user_part));
    push(
        row.email
            .as_deref()
            .and_then(|email| email.split('@').next())
            .and_then(slugify_user_part),
    );
    push(row.email.as_deref().and_then(slugify_user_part));
    push(slugify_user_part(&row.principal_id));
    out
}

fn resolve_company_user<'a>(
    members: &'a [CompanyUserMembershipRow],
    raw_slug: &str,
) -> Option<(&'a CompanyUserMembershipRow, String, String)> {
    let slug = slugify_user_part(raw_slug)?;
    let row = members
        .iter()
        .find(|member| member.principal_id == raw_slug)
        .or_else(|| members.iter().find(|member| member.principal_id == slug))
        .or_else(|| {
            members.iter().find(|member| {
                user_slug_candidates(member)
                    .iter()
                    .any(|candidate| candidate == &slug)
            })
        })?;
    let user_id = row
        .user_id
        .as_deref()
        .unwrap_or(&row.principal_id)
        .to_owned();
    let canonical_slug = user_slug_candidates(row)
        .into_iter()
        .next()
        .unwrap_or_else(|| row.principal_id.clone());
    Some((row, user_id, canonical_slug))
}

// -- aggregation -----------------------------------------------------------------

const OPEN_STATUSES: [&str; 5] = ["backlog", "todo", "in_progress", "in_review", "blocked"];

#[allow(clippy::too_many_arguments)]
fn window_stats(
    issues: &[UserProfileIssueRow],
    comment_times: &[OffsetDateTime],
    activity_times: &[OffsetDateTime],
    costs: &[UserProfileCostRow],
    user_id: &str,
    key: &str,
    label: &str,
    from: Option<OffsetDateTime>,
) -> Value {
    let in_window = |at: OffsetDateTime| from.is_none_or(|f| at >= f);
    let touched = issues.iter().filter(|i| in_window(i.updated_at)).count();
    let created = issues
        .iter()
        .filter(|i| i.created_by_user_id.as_deref() == Some(user_id) && in_window(i.created_at))
        .count();
    let completed = issues
        .iter()
        .filter(|i| {
            i.status == "done" && from.is_none_or(|f| i.completed_at.is_some_and(|c| c >= f))
        })
        .count();
    let assigned_open = issues
        .iter()
        .filter(|i| {
            i.assignee_user_id.as_deref() == Some(user_id)
                && OPEN_STATUSES.contains(&i.status.as_str())
        })
        .count();
    let comment_count = comment_times.iter().filter(|t| in_window(**t)).count();
    let activity_count = activity_times.iter().filter(|t| in_window(**t)).count();
    let window_costs: Vec<&UserProfileCostRow> = costs
        .iter()
        .filter(|cost| in_window(cost.occurred_at))
        .collect();
    let sum = |pick: &dyn Fn(&UserProfileCostRow) -> i64| -> i64 {
        window_costs.iter().map(|c| pick(c)).sum()
    };
    json!({
        "key": key,
        "label": label,
        "touchedIssues": touched,
        "createdIssues": created,
        "completedIssues": completed,
        "assignedOpenIssues": assigned_open,
        "commentCount": comment_count,
        "activityCount": activity_count,
        "costCents": cost_spend_cents(sum(&|c| c.amount_sub_cents)),
        "inputTokens": sum(&|c| c.input_tokens),
        "cachedInputTokens": sum(&|c| c.cached_input_tokens),
        "outputTokens": sum(&|c| c.output_tokens),
        "costEventCount": window_costs.len(),
    })
}

fn daily_buckets(
    issues: &[UserProfileIssueRow],
    activity_times: &[OffsetDateTime],
    costs: &[UserProfileCostRow],
    now: OffsetDateTime,
) -> Value {
    let fmt = time::macros::format_description!("[year]-[month]-[day]");
    let today = now.date();
    let days: Vec<Value> = (0..14)
        .map(|days_ago| today - Duration::days(13 - days_ago))
        .map(|date| {
            let key = date.format(&fmt).expect("date formats");
            let activity_count = activity_times.iter().filter(|t| t.date() == date).count();
            let completed = issues
                .iter()
                .filter(|i| i.status == "done" && i.completed_at.is_some_and(|c| c.date() == date))
                .count();
            let day_costs: Vec<&UserProfileCostRow> = costs
                .iter()
                .filter(|c| c.occurred_at.date() == date)
                .collect();
            json!({
                "date": key,
                "activityCount": activity_count,
                "completedIssues": completed,
                "costCents": cost_spend_cents(
                    day_costs.iter().map(|c| c.amount_sub_cents).sum(),
                ),
                "inputTokens": day_costs.iter().map(|c| c.input_tokens).sum::<i64>(),
                "cachedInputTokens": day_costs.iter().map(|c| c.cached_input_tokens).sum::<i64>(),
                "outputTokens": day_costs.iter().map(|c| c.output_tokens).sum::<i64>(),
            })
        })
        .collect();
    Value::Array(days)
}

#[allow(clippy::type_complexity)]
fn top_agents(costs: &[UserProfileCostRow]) -> Value {
    #[derive(Default)]
    struct Agg {
        amount: i64,
        input: i64,
        cached: i64,
        output: i64,
    }
    let mut groups: BTreeMap<(Option<String>, Option<String>), Agg> = BTreeMap::new();
    for cost in costs {
        let agg = groups
            .entry((cost.agent_id.clone(), cost.agent_name.clone()))
            .or_default();
        agg.amount += cost.amount_sub_cents;
        agg.input += cost.input_tokens;
        agg.cached += cost.cached_input_tokens;
        agg.output += cost.output_tokens;
    }
    let mut rows: Vec<((Option<String>, Option<String>), Agg)> = groups.into_iter().collect();
    rows.sort_by(|a, b| {
        b.1.amount
            .cmp(&a.1.amount)
            .then_with(|| match (&a.0.0, &b.0.0) {
                (Some(x), Some(y)) => x.cmp(y),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then_with(|| a.0.1.cmp(&b.0.1))
    });
    rows.truncate(5);
    Value::Array(
        rows.into_iter()
            .map(|((agent_id, agent_name), agg)| {
                json!({
                    "agentId": agent_id,
                    "agentName": agent_name,
                    "costCents": cost_spend_cents(agg.amount),
                    "inputTokens": agg.input,
                    "cachedInputTokens": agg.cached,
                    "outputTokens": agg.output,
                })
            })
            .collect(),
    )
}

fn top_providers(costs: &[UserProfileCostRow]) -> Value {
    #[derive(Default)]
    struct Agg {
        amount: i64,
        input: i64,
        cached: i64,
        output: i64,
    }
    let mut groups: BTreeMap<(String, String, String), Agg> = BTreeMap::new();
    for cost in costs {
        let agg = groups
            .entry((
                cost.provider.clone(),
                cost.biller.clone(),
                cost.model.clone(),
            ))
            .or_default();
        agg.amount += cost.amount_sub_cents;
        agg.input += cost.input_tokens;
        agg.cached += cost.cached_input_tokens;
        agg.output += cost.output_tokens;
    }
    let mut rows: Vec<((String, String, String), Agg)> = groups.into_iter().collect();
    rows.sort_by(|a, b| b.1.amount.cmp(&a.1.amount).then_with(|| a.0.cmp(&b.0)));
    rows.truncate(5);
    Value::Array(
        rows.into_iter()
            .map(|((provider, biller, model), agg)| {
                json!({
                    "provider": provider,
                    "biller": biller,
                    "model": model,
                    "costCents": cost_spend_cents(agg.amount),
                    "inputTokens": agg.input,
                    "cachedInputTokens": agg.cached,
                    "outputTokens": agg.output,
                })
            })
            .collect(),
    )
}

async fn get_user_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, user_slug)): Path<(String, String)>,
) -> HandlerResult {
    let company_id = Uuid::parse_str(&cid).map_err(|_| ApiError::not_found("company not found"))?;
    // Read gate (P09 rights): signed-out 401, unreachable 404;
    // viewers and same-company agents read, with task detail
    // additionally filtered by readability below.
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if !actor.can_access_company(company_id) {
        return Err(ApiError::resource_not_found());
    }
    state.store.get_company(company_id).await?;
    let members = state
        .store
        .list_company_user_memberships(company_id)
        .await?;
    let Some((row, user_id, canonical_slug)) = resolve_company_user(&members, &user_slug) else {
        return Err(ApiError::not_found("User not found"));
    };

    let issues = state
        .store
        .list_user_profile_issues(company_id, &user_id)
        .await?;
    let comments = state
        .store
        .list_user_profile_comments(company_id, &user_id)
        .await?;
    let costs = state
        .store
        .list_user_profile_costs(company_id, &user_id)
        .await?;
    let scope = crate::services::authorization::require_read_scope(&actor)?;
    let activity_times = state
        .store
        .list_user_profile_activity_times(company_id, &user_id, &scope)
        .await?;
    let recent_activity = state
        .store
        .list_user_profile_recent_activity(company_id, &user_id, &scope, 12)
        .await?;

    // One readability pass over every task-linked id.
    let mut readable_candidates: BTreeSet<Uuid> = BTreeSet::new();
    for issue in &issues {
        readable_candidates.insert(issue.id);
    }
    for comment in &comments {
        readable_candidates.insert(comment.issue_id);
    }
    for cost in &costs {
        readable_candidates.insert(cost.issue_id);
    }
    let readable = readable_ids(&state, &actor, company_id, readable_candidates).await?;
    let issues: Vec<UserProfileIssueRow> = issues
        .into_iter()
        .filter(|issue| readable.contains(&issue.id))
        .collect();
    let comment_times: Vec<OffsetDateTime> = comments
        .iter()
        .filter(|comment| readable.contains(&comment.issue_id))
        .map(|comment| comment.created_at)
        .collect();
    let costs: Vec<UserProfileCostRow> = costs
        .into_iter()
        .filter(|cost| readable.contains(&cost.issue_id))
        .collect();

    let now = paperclip_domain::now();
    let stats = Value::Array(vec![
        window_stats(
            &issues,
            &comment_times,
            &activity_times,
            &costs,
            &user_id,
            "last7",
            "Last 7 days",
            Some(now - Duration::days(7)),
        ),
        window_stats(
            &issues,
            &comment_times,
            &activity_times,
            &costs,
            &user_id,
            "last30",
            "Last 30 days",
            Some(now - Duration::days(30)),
        ),
        window_stats(
            &issues,
            &comment_times,
            &activity_times,
            &costs,
            &user_id,
            "all",
            "All time",
            None,
        ),
    ]);
    let daily = daily_buckets(&issues, &activity_times, &costs, now);
    let recent_issues: Vec<Value> = issues
        .iter()
        .take(8)
        .map(|issue| {
            json!({
                "id": issue.id.to_string(),
                "identifier": issue.identifier,
                "title": issue.title,
                "status": issue.status,
                "displayStatus": issue.status,
                "priority": issue.priority,
                "assigneeAgentId": issue.assignee_agent_id.map(|id| id.to_string()),
                "assigneeUserId": issue.assignee_user_id,
                "updatedAt": issue.updated_at_text,
                "completedAt": issue.completed_at_text,
            })
        })
        .collect();
    let recent_activity: Vec<Value> = recent_activity
        .iter()
        .map(|activity| {
            json!({
                "id": activity.id,
                "action": activity.action,
                "entityType": activity.entity_type,
                "entityId": activity.entity_id,
                // Changes to a tree name other tasks in it.
                "details": activity
                    .details
                    .as_ref()
                    .filter(|_| !activity.action.starts_with("issue.tree_")),
                "createdAt": activity.created_at,
            })
        })
        .collect();
    let mut recent_activity =
        crate::routes_issues::keep_visible_skills(&state, &actor, company_id, recent_activity)
            .await?;
    crate::routes_issues::redact_entry_places(&state, &actor, company_id, &mut recent_activity)
        .await?;

    json_response(
        StatusCode::OK,
        json!({
            "user": {
                "id": user_id,
                "slug": canonical_slug,
                "name": row.name,
                "email": row.email,
                "image": row.image,
                "membershipRole": row.membership_role,
                "membershipStatus": row.status,
                "joinedAt": row.created_at,
            },
            "stats": stats,
            "daily": daily,
            "recentIssues": recent_issues,
            "recentActivity": recent_activity,
            "topAgents": top_agents(&costs),
            "topProviders": top_providers(&costs),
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
            "paperclip-user-profile-test-{}-{}",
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

    fn profile_uri(cid: &str, slug: &str) -> String {
        format!("/api/companies/{cid}/users/{slug}/profile")
    }

    async fn seed_user(state: &AppState, name: &str, email: &str) -> String {
        state
            .store
            .create_user(name, email, None)
            .await
            .expect("user")
            .id
            .to_string()
    }

    async fn add_membership(state: &AppState, company_id: Uuid, principal_id: &str, status: &str) {
        sqlx::query(
            "INSERT INTO company_memberships \
                 (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, ?, 'member', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(principal_id)
        .bind(status)
        .execute(state.store.pool())
        .await
        .expect("membership");
    }

    async fn seed_issue(
        state: &AppState,
        company_id: Uuid,
        title: &str,
        project_id: Option<Uuid>,
        assignee_agent_id: Option<Uuid>,
        assignee_user_id: Option<&str>,
        created_by_user_id: Option<&str>,
    ) -> Uuid {
        let issue = state
            .store
            .create_issue(
                company_id,
                NewIssue {
                    project_id,
                    goal_id: None,
                    parent_id: None,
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
        if created_by_user_id.is_some() || assignee_user_id.is_some() {
            sqlx::query(
                "UPDATE issues SET created_by_user_id = COALESCE(?, created_by_user_id), \
                                    assignee_user_id = COALESCE(?, assignee_user_id) \
                 WHERE id = ?",
            )
            .bind(created_by_user_id)
            .bind(assignee_user_id)
            .bind(issue.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("issue actors");
        }
        issue.id
    }

    async fn set_issue_times(
        state: &AppState,
        issue_id: Uuid,
        created_at: &str,
        updated_at: &str,
        status: &str,
        completed_at: Option<&str>,
    ) {
        sqlx::query(
            "UPDATE issues SET created_at = ?, updated_at = ?, status = ?, completed_at = ? \
             WHERE id = ?",
        )
        .bind(created_at)
        .bind(updated_at)
        .bind(status)
        .bind(completed_at)
        .bind(issue_id.to_string())
        .execute(state.store.pool())
        .await
        .expect("issue times");
    }

    async fn seed_comment(
        state: &AppState,
        company_id: Uuid,
        issue_id: Uuid,
        author_user_id: &str,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO issue_comments \
                 (id, company_id, issue_id, author_user_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'note', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(issue_id.to_string())
        .bind(author_user_id)
        .bind(created_at)
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("comment");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_activity(
        state: &AppState,
        company_id: Uuid,
        actor_id: &str,
        action: &str,
        entity_type: &str,
        entity_id: &str,
        details: Option<Value>,
        created_at: &str,
    ) {
        sqlx::query(
            "INSERT INTO activity_log \
                 (id, company_id, actor_type, actor_id, action, entity_type, entity_id, details, created_at) \
             VALUES (?, ?, 'user', ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(actor_id)
        .bind(action)
        .bind(entity_type)
        .bind(entity_id)
        .bind(details.map(|value| value.to_string()))
        .bind(created_at)
        .execute(state.store.pool())
        .await
        .expect("activity");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_cost(
        state: &AppState,
        company_id: Uuid,
        issue_id: Uuid,
        agent_id: Option<Uuid>,
        provider: &str,
        biller: &str,
        model: &str,
        input_tokens: i64,
        cached_input_tokens: i64,
        output_tokens: i64,
        amount_sub_cents: i64,
        occurred_at: &str,
    ) {
        let usage_kind = if agent_id.is_some() {
            "agent"
        } else {
            "fast_response"
        };
        sqlx::query(
            "INSERT INTO cost_events \
                 (id, company_id, agent_id, issue_id, usage_kind, provider, biller, model, \
                  input_tokens, cached_input_tokens, output_tokens, amount_sub_cents, occurred_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(agent_id.map(|id| id.to_string()))
        .bind(issue_id.to_string())
        .bind(usage_kind)
        .bind(provider)
        .bind(biller)
        .bind(model)
        .bind(input_tokens)
        .bind(cached_input_tokens)
        .bind(output_tokens)
        .bind(amount_sub_cents)
        .bind(occurred_at)
        .bind(occurred_at)
        .execute(state.store.pool())
        .await
        .expect("cost event");
    }

    fn canonical_time(value: OffsetDateTime) -> String {
        let fmt = time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        );
        value
            .to_offset(time::UtcOffset::UTC)
            .format(&fmt)
            .expect("canonical time")
    }

    #[tokio::test]
    async fn resolves_user_by_name_email_and_principal_id() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "SLG").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let jane = seed_user(&state, "Jane O'Connor", "jane.doe@example.com").await;
        add_membership(&state, company_id, &jane, "active").await;
        // Company creation already enrolled the local board.

        for (slug, want_id, want_slug) in [
            ("jane-oconnor", jane.clone(), "jane-oconnor".to_owned()),
            ("jane-doe", jane.clone(), "jane-oconnor".to_owned()),
            (
                "jane-doe-example-com",
                jane.clone(),
                "jane-oconnor".to_owned(),
            ),
            (jane.as_str(), jane.clone(), "jane-oconnor".to_owned()),
            (
                "local-board",
                "local-board".to_owned(),
                "local-board".to_owned(),
            ),
        ] {
            let uri = profile_uri(&cid, slug);
            let (status, body) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
            assert_eq!(status, StatusCode::OK, "{slug} {body}");
            assert_eq!(body["user"]["id"], want_id, "{slug}");
            assert_eq!(body["user"]["slug"], want_slug, "{slug}");
        }

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri(&cid, "jane-oconnor"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["name"], "Jane O'Connor");
        assert_eq!(body["user"]["email"], "jane.doe@example.com");
        assert_eq!(body["user"]["membershipStatus"], "active");
    }

    #[tokio::test]
    async fn exact_principal_id_wins_and_suspended_members_still_resolve() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "SLX").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let alex_user = seed_user(&state, "alex", "alex@example.com").await;
        add_membership(&state, company_id, &alex_user, "active").await;
        // A second member whose principal id is literally "alex".
        add_membership(&state, company_id, "alex", "suspended").await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri(&cid, "alex"), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["id"], "alex", "{body}");
        assert_eq!(body["user"]["membershipStatus"], "suspended", "{body}");
    }

    #[tokio::test]
    async fn missing_and_punctuation_only_slugs_answer_404() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "SLN").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let jane = seed_user(&state, "Jane", "jane@example.com").await;
        add_membership(&state, company_id, &jane, "active").await;

        for slug in ["nobody", "%21%21%21", "%27%22"] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::GET, &profile_uri(&cid, slug), None),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{slug} {body}");
            assert_eq!(body, json!({"error": "User not found"}), "{slug}");
        }
    }

    #[tokio::test]
    async fn aggregates_window_stats_daily_recent_and_top_usage() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "AGG").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let agent_one = make_agent(&router, &cid, "Agent One").await;
        let agent_two = make_agent(&router, &cid, "Agent Two").await;
        let user = seed_user(&state, "Main User", "main@example.com").await;
        let other = seed_user(&state, "Other User", "other@example.com").await;
        add_membership(&state, company_id, &user, "active").await;
        add_membership(&state, company_id, &other, "active").await;

        // Anchor at UTC noon so hour-scale stamps stay on their
        // intended calendar dates regardless of run time.
        let base = OffsetDateTime::new_utc(
            paperclip_domain::now().date(),
            time::Time::from_hms(12, 0, 0).expect("noon"),
        );
        let days_ago = |days: i64| canonical_time(base - Duration::days(days));
        let hours_ago = |hours: i64| canonical_time(base - Duration::hours(hours));
        let now_text = canonical_time(base);

        // I1 done recently, I2 done 20d ago, I3 done 40d ago.
        let i1 = seed_issue(&state, company_id, "I1", None, None, None, Some(&user)).await;
        set_issue_times(
            &state,
            i1,
            &days_ago(2),
            &days_ago(1),
            "done",
            Some(&days_ago(1)),
        )
        .await;
        let i2 = seed_issue(&state, company_id, "I2", None, None, None, Some(&user)).await;
        set_issue_times(
            &state,
            i2,
            &days_ago(20),
            &days_ago(20),
            "done",
            Some(&days_ago(20)),
        )
        .await;
        let i3 = seed_issue(&state, company_id, "I3", None, None, None, Some(&user)).await;
        set_issue_times(
            &state,
            i3,
            &days_ago(40),
            &days_ago(40),
            "done",
            Some(&days_ago(40)),
        )
        .await;
        // I4 mine and assigned to me, open; I5 other's, assigned to me.
        let i4 = seed_issue(
            &state,
            company_id,
            "I4",
            None,
            None,
            Some(&user),
            Some(&user),
        )
        .await;
        set_issue_times(&state, i4, &now_text, &hours_ago(1), "in_progress", None).await;
        let i5 = seed_issue(
            &state,
            company_id,
            "I5",
            None,
            None,
            Some(&user),
            Some(&other),
        )
        .await;
        set_issue_times(&state, i5, &hours_ago(2), &now_text, "todo", None).await;
        // I6 other's, cancelled, only commented by me.
        let i6 = seed_issue(
            &state,
            company_id,
            "I6",
            None,
            Some(agent_one),
            None,
            Some(&other),
        )
        .await;
        set_issue_times(&state, i6, &days_ago(2), &hours_ago(2), "cancelled", None).await;
        // E1..E4 other's, older, commented by me (recent cap fodder).
        let mut extras: Vec<Uuid> = Vec::new();
        for (index, days) in [41_i64, 42, 43, 44].iter().enumerate() {
            let extra = seed_issue(
                &state,
                company_id,
                &format!("E{index}"),
                None,
                None,
                None,
                Some(&other),
            )
            .await;
            set_issue_times(
                &state,
                extra,
                &days_ago(*days),
                &days_ago(*days),
                "todo",
                None,
            )
            .await;
            seed_comment(&state, company_id, extra, &user, &days_ago(*days)).await;
            extras.push(extra);
        }
        // I7 entirely other's: its cost must never count for me.
        let i7 = seed_issue(&state, company_id, "I7", None, None, None, Some(&other)).await;

        seed_comment(&state, company_id, i1, &user, &days_ago(1)).await;
        seed_comment(&state, company_id, i6, &user, &days_ago(2)).await;
        seed_comment(&state, company_id, i3, &user, &days_ago(40)).await;

        seed_activity(
            &state,
            company_id,
            &user,
            "issue.created",
            "issue",
            &i1.to_string(),
            None,
            &now_text,
        )
        .await;
        seed_activity(
            &state,
            company_id,
            &user,
            "issue.updated",
            "issue",
            &i1.to_string(),
            None,
            &days_ago(1),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            &user,
            "issue.updated",
            "issue",
            &i2.to_string(),
            None,
            &days_ago(20),
        )
        .await;
        seed_activity(
            &state,
            company_id,
            &user,
            "issue.updated",
            "issue",
            &i3.to_string(),
            None,
            &days_ago(40),
        )
        .await;
        for hour in 1..=10_i64 {
            let details = if hour == 1 {
                Some(json!({ "apiKey": "sk-secret-token", "note": "visible" }))
            } else {
                None
            };
            seed_activity(
                &state,
                company_id,
                &user,
                "issue.updated",
                "issue",
                &i1.to_string(),
                details,
                &hours_ago(hour),
            )
            .await;
        }

        seed_cost(
            &state,
            company_id,
            i1,
            Some(agent_one),
            "anthropic",
            "direct",
            "m1",
            100,
            10,
            50,
            1_000_000,
            &days_ago(1),
        )
        .await;
        seed_cost(
            &state,
            company_id,
            i1,
            Some(agent_one),
            "anthropic",
            "direct",
            "m1",
            200,
            0,
            30,
            500_000,
            &days_ago(20),
        )
        .await;
        seed_cost(
            &state, company_id, i4, None, "openai", "direct", "m2", 40, 5, 20, 250_000, &now_text,
        )
        .await;
        seed_cost(
            &state,
            company_id,
            i6,
            Some(agent_two),
            "anthropic",
            "direct",
            "m1",
            60,
            0,
            10,
            100_000,
            &days_ago(40),
        )
        .await;
        seed_cost(
            &state,
            company_id,
            i7,
            Some(agent_one),
            "anthropic",
            "direct",
            "m1",
            999,
            0,
            999,
            999_000,
            &now_text,
        )
        .await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri(&cid, &user), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["id"], user);

        let spend = paperclip_db::cost_spend_cents;
        let stats = body["stats"].as_array().expect("stats");
        assert_eq!(stats.len(), 3);
        // last7
        let s = &stats[0];
        assert_eq!(s["key"], "last7");
        assert_eq!(s["label"], "Last 7 days");
        assert_eq!(s["touchedIssues"], 4, "{s}");
        assert_eq!(s["createdIssues"], 2, "{s}");
        assert_eq!(s["completedIssues"], 1, "{s}");
        assert_eq!(s["assignedOpenIssues"], 2, "{s}");
        assert_eq!(s["commentCount"], 2, "{s}");
        assert_eq!(s["activityCount"], 12, "{s}");
        assert_eq!(s["costCents"], spend(1_250_000), "{s}");
        assert_eq!(s["inputTokens"], 140, "{s}");
        assert_eq!(s["cachedInputTokens"], 15, "{s}");
        assert_eq!(s["outputTokens"], 70, "{s}");
        assert_eq!(s["costEventCount"], 2, "{s}");
        // last30
        let s = &stats[1];
        assert_eq!(s["key"], "last30");
        assert_eq!(s["touchedIssues"], 5, "{s}");
        assert_eq!(s["createdIssues"], 3, "{s}");
        assert_eq!(s["completedIssues"], 2, "{s}");
        assert_eq!(s["commentCount"], 2, "{s}");
        assert_eq!(s["activityCount"], 13, "{s}");
        assert_eq!(s["costCents"], spend(1_750_000), "{s}");
        assert_eq!(s["inputTokens"], 340, "{s}");
        assert_eq!(s["cachedInputTokens"], 15, "{s}");
        assert_eq!(s["outputTokens"], 100, "{s}");
        assert_eq!(s["costEventCount"], 3, "{s}");
        // all
        let s = &stats[2];
        assert_eq!(s["key"], "all");
        assert_eq!(s["label"], "All time");
        assert_eq!(s["touchedIssues"], 10, "{s}");
        assert_eq!(s["createdIssues"], 4, "{s}");
        assert_eq!(s["completedIssues"], 3, "{s}");
        assert_eq!(s["assignedOpenIssues"], 2, "{s}");
        assert_eq!(s["commentCount"], 7, "{s}");
        assert_eq!(s["activityCount"], 14, "{s}");
        assert_eq!(s["costCents"], spend(1_850_000), "{s}");
        assert_eq!(s["inputTokens"], 400, "{s}");
        assert_eq!(s["outputTokens"], 110, "{s}");
        assert_eq!(s["costEventCount"], 4, "{s}");

        // Daily buckets: 14 chronological days, today last.
        let daily = body["daily"].as_array().expect("daily");
        assert_eq!(daily.len(), 14, "{body}");
        let today = base.date();
        let fmt = time::macros::format_description!("[year]-[month]-[day]");
        assert_eq!(
            daily[13]["date"],
            today.format(&fmt).expect("today"),
            "{daily:?}"
        );
        assert_eq!(
            daily[0]["date"],
            (today - Duration::days(13)).format(&fmt).expect("first"),
            "{daily:?}"
        );
        let yesterday = &daily[12];
        assert_eq!(yesterday["activityCount"], 1, "{yesterday}");
        assert_eq!(yesterday["completedIssues"], 1, "{yesterday}");
        assert_eq!(yesterday["costCents"], spend(1_000_000), "{yesterday}");
        assert_eq!(yesterday["inputTokens"], 100, "{yesterday}");
        let today_bucket = &daily[13];
        assert_eq!(today_bucket["activityCount"], 11, "{today_bucket}");
        assert_eq!(today_bucket["completedIssues"], 0, "{today_bucket}");
        assert_eq!(today_bucket["costCents"], spend(250_000), "{today_bucket}");
        assert_eq!(today_bucket["inputTokens"], 40, "{today_bucket}");
        assert_eq!(daily[0]["activityCount"], 0, "{daily:?}");

        // Recent issues: newest-updated first, capped at 8.
        let recent = body["recentIssues"].as_array().expect("recentIssues");
        assert_eq!(recent.len(), 8, "{body}");
        let recent_ids: Vec<&str> = recent
            .iter()
            .map(|issue| issue["id"].as_str().expect("issue id"))
            .collect();
        assert_eq!(recent_ids[0], i5.to_string(), "{recent:?}");
        assert_eq!(recent_ids[1], i4.to_string(), "{recent:?}");
        assert_eq!(recent_ids[2], i6.to_string(), "{recent:?}");
        assert_eq!(recent_ids[3], i1.to_string(), "{recent:?}");
        assert_eq!(recent_ids[7], extras[1].to_string(), "{recent:?}");
        for issue in recent {
            assert_eq!(issue["displayStatus"], issue["status"], "{issue}");
        }

        // Recent activity: capped at 12, secret redacted.
        let activity = body["recentActivity"].as_array().expect("recentActivity");
        assert_eq!(activity.len(), 12, "{body}");
        assert_eq!(activity[0]["details"], Value::Null, "{activity:?}");
        let serialized = serde_json::to_string(&activity).expect("serialize");
        assert!(!serialized.contains("sk-secret-token"), "{serialized}");
        assert!(serialized.contains("visible"), "{serialized}");

        // Top agents/providers by spend.
        let top_agents = body["topAgents"].as_array().expect("topAgents");
        assert_eq!(top_agents.len(), 3, "{body}");
        assert_eq!(
            top_agents[0]["agentId"],
            agent_one.to_string(),
            "{top_agents:?}"
        );
        assert_eq!(top_agents[0]["agentName"], "Agent One");
        assert_eq!(top_agents[0]["costCents"], spend(1_500_000));
        assert_eq!(top_agents[0]["inputTokens"], 300);
        assert_eq!(top_agents[0]["outputTokens"], 80);
        assert_eq!(top_agents[1]["agentId"], Value::Null, "{top_agents:?}");
        assert_eq!(top_agents[1]["costCents"], spend(250_000));
        assert_eq!(top_agents[2]["agentId"], agent_two.to_string());
        let top_providers = body["topProviders"].as_array().expect("topProviders");
        assert_eq!(top_providers.len(), 2, "{body}");
        assert_eq!(top_providers[0]["provider"], "anthropic");
        assert_eq!(top_providers[0]["model"], "m1");
        assert_eq!(top_providers[0]["costCents"], spend(1_600_000));
        assert_eq!(top_providers[1]["provider"], "openai");
    }

    #[tokio::test]
    async fn other_person_data_is_isolated() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ISO").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let agent = make_agent(&router, &cid, "Solo Agent").await;
        let first = seed_user(&state, "First Person", "first@example.com").await;
        let second = seed_user(&state, "Second Person", "second@example.com").await;
        add_membership(&state, company_id, &first, "active").await;
        add_membership(&state, company_id, &second, "active").await;

        let now_text = canonical_time(paperclip_domain::now());
        let theirs = seed_issue(
            &state,
            company_id,
            "Theirs",
            None,
            None,
            Some(&second),
            Some(&second),
        )
        .await;
        seed_comment(&state, company_id, theirs, &second, &now_text).await;
        seed_activity(
            &state,
            company_id,
            &second,
            "issue.created",
            "issue",
            &theirs.to_string(),
            None,
            &now_text,
        )
        .await;
        seed_cost(
            &state,
            company_id,
            theirs,
            Some(agent),
            "anthropic",
            "direct",
            "m1",
            10,
            0,
            5,
            777_000,
            &now_text,
        )
        .await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri(&cid, &first), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["id"], first);
        for window in body["stats"].as_array().expect("stats") {
            assert_eq!(window["touchedIssues"], 0, "{window}");
            assert_eq!(window["createdIssues"], 0, "{window}");
            assert_eq!(window["commentCount"], 0, "{window}");
            assert_eq!(window["activityCount"], 0, "{window}");
            assert_eq!(window["costCents"], 0.0, "{window}");
            assert_eq!(window["costEventCount"], 0, "{window}");
        }
        assert_eq!(body["recentIssues"], json!([]), "{body}");
        assert_eq!(body["recentActivity"], json!([]), "{body}");
        assert_eq!(body["topAgents"], json!([]), "{body}");
        assert_eq!(body["topProviders"], json!([]), "{body}");
        for day in body["daily"].as_array().expect("daily") {
            assert_eq!(day["activityCount"], 0, "{day}");
            assert_eq!(day["costCents"], 0.0, "{day}");
        }
    }

    #[tokio::test]
    async fn hidden_and_private_tasks_are_excluded_for_non_admins() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "HID").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let user = seed_user(&state, "Owner", "owner@example.com").await;
        add_membership(&state, company_id, &user, "active").await;

        let open = seed_issue(&state, company_id, "Open", None, None, None, Some(&user)).await;
        let hidden = seed_issue(&state, company_id, "Hidden", None, None, None, Some(&user)).await;
        sqlx::query("UPDATE issues SET hidden_at = '2026-01-01T00:00:00.000Z' WHERE id = ?")
            .bind(hidden.to_string())
            .execute(state.store.pool())
            .await
            .expect("hide issue");
        let private =
            seed_issue(&state, company_id, "Private", None, None, None, Some(&user)).await;
        sqlx::query("UPDATE issues SET visibility = 'private' WHERE id = ?")
            .bind(private.to_string())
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
        let project_private = seed_issue(
            &state,
            company_id,
            "Project Private",
            Some(project.id),
            None,
            None,
            Some(&user),
        )
        .await;

        let touched = |body: &Value| body["stats"][2]["touchedIssues"].clone();
        let recent_ids = |body: &Value| -> Vec<String> {
            body["recentIssues"]
                .as_array()
                .expect("recentIssues")
                .iter()
                .map(|issue| issue["id"].as_str().expect("issue id").to_owned())
                .collect()
        };

        // Member and viewer: only the open task.
        let member = session_board(Uuid::new_v4(), vec![company_id], vec![]);
        let (status, body) = finish(
            get_user_profile(
                State(state.clone()),
                member,
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(touched(&body), 1, "{body}");
        assert_eq!(recent_ids(&body), vec![open.to_string()], "{body}");

        let viewer = session_board(Uuid::new_v4(), vec![company_id], vec![company_id]);
        let (status, body) = finish(
            get_user_profile(
                State(state.clone()),
                viewer,
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(touched(&body), 1, "{body}");

        // Instance admin and local board: private tasks visible,
        // the hidden task stays excluded.
        let (status, body) = finish(
            get_user_profile(
                State(state.clone()),
                admin_board(Uuid::new_v4()),
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(touched(&body), 3, "{body}");
        let ids = recent_ids(&body);
        assert!(ids.contains(&private.to_string()), "{ids:?}");
        assert!(ids.contains(&project_private.to_string()), "{ids:?}");
        assert!(!ids.contains(&hidden.to_string()), "{ids:?}");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri(&cid, &user), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(touched(&body), 3, "{body}");
    }

    #[tokio::test]
    async fn agent_of_company_reads_profile_without_task_details() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "AGT").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let agent = make_agent(&router, &cid, "Reader").await;
        let key = agent_key(&router, agent).await;
        let user = seed_user(&state, "Profiled", "profiled@example.com").await;
        add_membership(&state, company_id, &user, "active").await;

        let now_text = canonical_time(paperclip_domain::now());
        let issue = seed_issue(
            &state,
            company_id,
            "Task",
            None,
            Some(agent),
            None,
            Some(&user),
        )
        .await;
        seed_comment(&state, company_id, issue, &user, &now_text).await;
        seed_cost(
            &state,
            company_id,
            issue,
            Some(agent),
            "anthropic",
            "direct",
            "m1",
            10,
            0,
            5,
            42_000,
            &now_text,
        )
        .await;
        seed_activity(
            &state,
            company_id,
            &user,
            "issue.created",
            "issue",
            &issue.to_string(),
            None,
            &now_text,
        )
        .await;

        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &profile_uri(&cid, &user), &key),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["user"]["id"], user);
        assert_eq!(body["recentIssues"], json!([]), "{body}");
        assert_eq!(
            body["recentActivity"]
                .as_array()
                .expect("recentActivity")
                .len(),
            1,
            "{body}"
        );
        let all = &body["stats"][2];
        assert_eq!(all["touchedIssues"], 0, "{all}");
        assert_eq!(all["commentCount"], 0, "{all}");
        assert_eq!(all["costCents"], 0.0, "{all}");
        assert_eq!(all["activityCount"], 1, "{all}");
        assert_eq!(body["topAgents"], json!([]), "{body}");
        assert_eq!(body["topProviders"], json!([]), "{body}");
    }

    #[tokio::test]
    async fn viewers_and_repeated_calls_succeed_read_only() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "VIW").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let user = seed_user(&state, "Watched", "watched@example.com").await;
        add_membership(&state, company_id, &user, "active").await;
        seed_issue(
            &state,
            company_id,
            "Watched Task",
            None,
            None,
            None,
            Some(&user),
        )
        .await;

        async fn count_rows(state: &AppState) -> i64 {
            let mut total = 0_i64;
            for table in ["issues", "issue_comments", "cost_events", "activity_log"] {
                let sql = format!("SELECT COUNT(*) FROM {table}");
                let count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                    .fetch_one(state.store.pool())
                    .await
                    .expect("row count");
                total += count;
            }
            total
        }

        let before = count_rows(&state).await;
        let viewer = session_board(Uuid::new_v4(), vec![company_id], vec![company_id]);
        let (status1, first) = finish(
            get_user_profile(
                State(state.clone()),
                viewer.clone(),
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        let (status2, second) = finish(
            get_user_profile(
                State(state.clone()),
                viewer,
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status1, StatusCode::OK, "{first}");
        assert_eq!(status2, StatusCode::OK, "{second}");
        assert_eq!(first, second);
        assert_eq!(count_rows(&state).await, before);
    }

    #[tokio::test]
    async fn other_company_and_unauthorized_callers_are_refused() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "REF").await;
        let other_cid = create_company(&router, "RF2").await;
        let company_id = Uuid::parse_str(&cid).expect("cid");
        let other_company_id = Uuid::parse_str(&other_cid).expect("other cid");
        let user = seed_user(&state, "Target", "target@example.com").await;
        add_membership(&state, company_id, &user, "active").await;

        let (status, _) = send(
            router.clone(),
            anonymous_request(Method::GET, &profile_uri(&cid, &user)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let foreign_agent = make_agent(&router, &other_cid, "Foreign").await;
        let foreign_key = agent_key(&router, foreign_agent).await;
        let (status, _) = send(
            router.clone(),
            agent_request(Method::GET, &profile_uri(&cid, &user), &foreign_key),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = finish(
            get_user_profile(
                State(state.clone()),
                session_board(Uuid::new_v4(), vec![], vec![]),
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = finish(
            get_user_profile(
                State(state.clone()),
                session_board(Uuid::new_v4(), vec![other_company_id], vec![]),
                Path((cid.clone(), user.clone())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &profile_uri(&Uuid::new_v4().to_string(), &user),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, &profile_uri("not-a-uuid", &user), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
