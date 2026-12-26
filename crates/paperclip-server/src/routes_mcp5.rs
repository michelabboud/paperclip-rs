//! Phase 8 S1 read routes (contract section 3): heartbeat-context
//! (E1), company skills list (F1), execution-workspace read (G3).
//!
//! Wired by INT in `lib.rs` (`pub mod routes_mcp5;`, `app()` merge,
//! `ROUTE_CATALOG` rows) over migrations `0014_company_skills.sql` /
//! `0015_execution_workspaces.sql` (Lane D). All handlers are
//! read-only this phase: workspace runtime COMMAND execution stays
//! deferred (the MCP control tool answers a loud error), and no
//! skills write route exists.
//!
//! Auth: every handler loads its company-bound resource first, then
//! `actor.require_company(...)` — cross-company answers 404, never
//! 403; malformed UUIDs answer 404 (skills company segment answers
//! 400 per the environments precedent). The heartbeat-context
//! read-model is tier-1 (contract 3.2): domain-absent keys are
//! omitted, deferred contexts are pinned null/empty shapes, and the
//! handler never feeds relations/comments into any prompt path.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_domain::{Goal, Issue, Project};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::authorization::{read_scope, redact_issue_references, retain_readable_issues};

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/heartbeat-context",
            get(get_heartbeat_context),
        )
        .route("/api/companies/{cid}/skills", get(list_skills))
        .route(
            "/api/execution-workspaces/{id}",
            get(get_execution_workspace),
        )
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

/// Path UUIDs: anything unparseable is 404 (no shape oracle).
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn fmt_time(value: OffsetDateTime) -> String {
    // Canonical store form (UTC, millisecond width, trailing Z).
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

// -- E1 heartbeat-context ----------------------------------------------------

/// `GET /api/issues/{id}/heartbeat-context[?wakeCommentId=...]`
/// (contract 3.2 tier-1). Sub-reads are all read-only store ops;
/// every node is company-bound (ancestors/relations suppress
/// cross-company nodes in SQL; project/goal company-checked here).
async fn get_heartbeat_context(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let issue_id = path_uuid(&id)?;
    let issue = state
        .store
        .get_issue(issue_id)
        .await
        .map_err(ApiError::from)?;
    let issue =
        crate::services::authorization::require_readable_issue(&state.store, &actor, issue).await?;
    // sourceTrust exposure (Phase 11 S1.4): denied readers 403;
    // standard/unverified agent readers redact quarantined
    // wake/continuation bodies (body-only; continuation title
    // kept) (`sourceTrust` projections per S1.6.5/6).
    let exposure = crate::services::trust_preset::reader_exposure(
        &state.store,
        &actor,
        &crate::services::trust_preset::IssueTrustContext {
            issue_id: issue.id,
            company_id: issue.company_id,
            project_id: issue.project_id,
        },
    )
    .await
    .map_err(|deny| ApiError::forbidden(deny.detail))?;
    let redact_bodies = exposure == crate::services::trust_preset::Exposure::Redact;

    let ancestors = state
        .store
        .list_issue_ancestors(issue.id)
        .await
        .map_err(ApiError::from)?;
    let visible = async |rows: Vec<Value>| {
        retain_readable_issues(&state.store, &actor, issue.company_id, "id", rows).await
    };
    let ancestors = visible(ancestors).await?;
    let comment_cursor = state
        .store
        .get_comment_cursor(issue.id)
        .await
        .map_err(ApiError::from)?;
    let relations = state
        .store
        .get_issue_relation_summaries(issue.id)
        .await
        .map_err(ApiError::from)?;
    let edges = |key: &str| relations[key].as_array().cloned().unwrap_or_default();
    let blocked_by = Value::Array(visible(edges("blockedBy")).await?);
    let blocks = Value::Array(visible(edges("blocks")).await?);

    // Wake comment: single-comment op + issue-match guard; a
    // mismatched (or malformed) id is omitted, never leaked.
    let wake_comment: Value = match query.get("wakeCommentId") {
        Some(raw) if !raw.trim().is_empty() => match Uuid::parse_str(raw.trim()).ok() {
            Some(comment_id) => {
                let found = state
                    .store
                    .get_issue_comment(comment_id)
                    .await
                    .map_err(ApiError::from)?;
                match found {
                    Some(comment)
                        if comment.get("issueId").and_then(Value::as_str)
                            == Some(issue.id.to_string().as_str()) =>
                    {
                        comment
                    }
                    _ => Value::Null,
                }
            }
            None => Value::Null,
        },
        _ => Value::Null,
    };

    let wake_comment = if redact_bodies {
        crate::services::trust_preset::redact_quarantined_body(&wake_comment)
    } else {
        wake_comment
    };

    let continuation_summary = state
        .store
        .get_issue_document_by_key(issue.id, "continuation-summary")
        .await
        .map_err(ApiError::from)?
        .unwrap_or(Value::Null);
    let continuation_summary = if redact_bodies {
        crate::services::trust_preset::redact_quarantined_body(&continuation_summary)
    } else {
        continuation_summary
    };

    let mut subset = [issue_subset(&issue, blocked_by, blocks)];
    redact_issue_references(&state.store, &actor, issue.company_id, &mut subset).await?;
    let [mut subset] = subset;
    let data = state.store.data_of_tasks(&[issue.id]).await?;
    if let Some(data) = data.get(&issue.id) {
        subset["titleNeedsGeneration"] = data["titleNeedsGeneration"].clone();
    }
    // This answer always carries both keys.
    if let Some(fields) = subset.as_object_mut() {
        for key in ["parentId", "projectId"] {
            fields.entry(key).or_insert(Value::Null);
        }
    }
    // A task does not open its project: without that, neither the
    // project nor the workspace it runs in is described.
    let project_hidden = issue.project_id.is_some() && subset["projectId"].is_null();
    let current_execution_workspace = match state
        .store
        .get_execution_workspace_for_issue(issue.id)
        .await
        .map_err(ApiError::from)?
    {
        Some(workspace)
            if workspace_readable(&state, &actor, issue.company_id, &workspace).await? =>
        {
            crate::routes_execution_workspaces::shown_to_run(workspace)
        }
        _ => Value::Null,
    };
    let project = if project_hidden {
        Value::Null
    } else {
        resolve_project(&state, &issue).await?
    };
    let goal = resolve_goal(&state, &issue).await?;

    ok(json!({
        "issue": subset,
        "ancestors": ancestors,
        "project": project,
        "goal": goal,
        "commentCursor": comment_cursor,
        "wakeComment": wake_comment,
        "attachments": [],
        "continuationSummary": continuation_summary,
        "planReviewContext": Value::Null,
        "documentReviewContext": Value::Null,
        "taskQuestionContext": json!({}),
        "currentExecutionWorkspace": current_execution_workspace,
    }))
}

/// Tier-1 issue subset (contract 3.2): domain-absent keys
/// (`workMode`, `channelId`, `channelPath`,
/// `kvLabels`, `resultSchemaRef`, `schemaBlocks`) and optional
/// upstream keys (`blockerAttention`, `reviewAttention`,
/// `scheduledRetry`) are omitted; `activeRecoveryAction` is null.
fn issue_subset(issue: &Issue, blocked_by: Value, blocks: Value) -> Value {
    json!({
        "id": issue.id,
        "identifier": issue.identifier,
        "title": issue.title,
        "description": issue.description,
        "status": issue.status.as_str(),
        "priority": issue.priority.as_str(),
        "projectId": issue.project_id,
        "goalId": issue.goal_id,
        "parentId": issue.parent_id,
        "blockedBy": blocked_by,
        "blocks": blocks,
        "assigneeAgentId": issue.assignee_agent_id,
        "assigneeUserId": issue.assignee_user_id,
        "activeRecoveryAction": Value::Null,
        "updatedAt": fmt_time(issue.updated_at),
    })
}

async fn resolve_project(state: &AppState, issue: &Issue) -> Result<Value, ApiError> {
    let Some(project_id) = issue.project_id else {
        return Ok(Value::Null);
    };
    match state.store.get_project(project_id).await {
        Ok(project) if project.company_id == issue.company_id => Ok(project_subset(&project)),
        Ok(_) => Ok(Value::Null),
        Err(paperclip_db::StoreError::NotFound(_)) => Ok(Value::Null),
        Err(err) => Err(ApiError::from(err)),
    }
}

fn project_subset(project: &Project) -> Value {
    json!({
        "id": project.id,
        "name": project.name,
        "status": project.status.as_str(),
        "targetDate": Value::Null,
    })
}

/// Issue goal, falling back to the company's default goal
/// (contract 3.2 pinned deviation; op body is the definition).
async fn resolve_goal(state: &AppState, issue: &Issue) -> Result<Value, ApiError> {
    if let Some(goal_id) = issue.goal_id
        && let Ok(goal) = state.store.get_goal(goal_id).await
        && goal.company_id == issue.company_id
    {
        return Ok(goal_subset(&goal));
    }
    let fallback = state
        .store
        .get_default_company_goal(issue.company_id)
        .await
        .map_err(ApiError::from)?;
    Ok(fallback
        .filter(|goal| goal.company_id == issue.company_id)
        .map(|goal| goal_subset(&goal))
        .unwrap_or(Value::Null))
}

fn goal_subset(goal: &Goal) -> Value {
    json!({
        "id": goal.id,
        "title": goal.title,
        "status": goal.status.as_str(),
        "level": goal.level.as_str(),
        "parentId": goal.parent_id,
    })
}

// -- F1 skills ---------------------------------------------------------------

/// `GET /api/companies/{cid}/skills[?q=...]` (contract 3.3): a
/// non-UUID company segment answers 400 (environments precedent);
/// the company gate answers 404 cross-company / 401 anonymous.
async fn list_skills(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let company_id = match Uuid::parse_str(&cid) {
        Ok(company_id) => company_id,
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "company id must be a UUID" })),
            )
                .into_response();
        }
    };
    match list_skills_inner(&state, &actor, company_id, &query).await {
        Ok(response) => response.into_response(),
        Err(err) => err.into_response(),
    }
}

async fn list_skills_inner(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    query: &HashMap<String, String>,
) -> JsonResult {
    actor.require_company(company_id)?;
    let q = query
        .get("q")
        .map(|raw| raw.trim())
        .filter(|trimmed| !trimmed.is_empty());
    let rows = state
        .store
        .list_company_skills(company_id, q)
        .await
        .map_err(ApiError::from)?;
    // Visibility filter (Phase 35 E35-5.1): post-filter by
    // `skill_visibility(Some(&actor))` — upstream
    // conditioned getters (`skill-access.ts` `condition`).
    // `DenyAll` is unreachable post-`require_company` for a
    // same-company board/agent; the arm stays total.
    let visibility =
        crate::services::skill_access::skill_visibility(&state.store, Some(actor), company_id)
            .await
            .map_err(ApiError::from)?;
    let mut rows = crate::services::skill_access::filter_visible_skills(rows, &visibility);
    crate::services::skill_access::hide_private_projects(state, actor, company_id, &mut rows)
        .await?;
    ok(Value::Array(rows))
}

// -- G3 workspace read -------------------------------------------------------

/// `GET /api/execution-workspaces/{id}` (contract 3.4 read tier):
/// company-bound via the workspace row; cross-company answers 404.
/// A workspace value without a readable company fails closed (404).
async fn get_execution_workspace(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let (_, _, workspace) = readable_workspace(&state, &actor, &id).await?;
    ok(crate::routes_execution_workspaces::shown(workspace))
}

/// Its id, its company, and all of it, for who may read it.
pub(crate) async fn readable_workspace(
    state: &AppState,
    actor: &Actor,
    id: &str,
) -> Result<(Uuid, Uuid, Value), ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let workspace_id = path_uuid(id)?;
    let workspace = state
        .store
        .get_execution_workspace(workspace_id, true)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(ApiError::resource_not_found)?;
    let company_id = workspace
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(ApiError::resource_not_found)?;
    if !actor.can_access_company(company_id)
        || !workspace_readable(state, actor, company_id, &workspace).await?
    {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(company_id)?;
    crate::routes_execution_workspaces::require_trust(state, actor, company_id).await?;
    Ok((workspace_id, company_id, workspace))
}

async fn workspace_readable(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    workspace: &Value,
) -> Result<bool, ApiError> {
    let id = workspace["id"]
        .as_str()
        .and_then(|raw| Uuid::parse_str(raw).ok());
    let (Some(scope), Some(id)) = (read_scope(actor), id) else {
        return Ok(false);
    };
    state
        .store
        .execution_workspace_readable(company_id, &scope, id)
        .await
        .map_err(ApiError::from)
}

// -- tests -------------------------------------------------------------------
//
// Direct router assembly (no lib.rs wiring needed): in-memory
// SQLite via the registered migrations (0014/0015 included), board
// via the local_trusted loopback-peer seam, agents via Bearer keys.
// Ports: none bound (oneshot).

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::hash_agent_key;
    use crate::config::Config;

    struct Seed {
        company_a: Uuid,
        issue_a: Uuid,
        parent_a: Uuid,
        comment_a: Uuid,
        comment_b_issue: Uuid,
    }

    async fn make_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("agent key");
        agent.id
    }

    async fn make_issue(
        store: &paperclip_db::Store,
        company_id: Uuid,
        title: &str,
        parent_id: Option<Uuid>,
        assignee: Option<Uuid>,
    ) -> Uuid {
        store
            .create_issue(
                company_id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn setup() -> (axum::Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
        let agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
        let parent_a = make_issue(&store, company_a.id, "Parent", None, None).await;
        let issue_a = make_issue(
            &store,
            company_a.id,
            "Issue A",
            Some(parent_a),
            Some(agent_a),
        )
        .await;
        let issue_b = make_issue(&store, company_b.id, "Issue B", None, None).await;
        let comment_a = store
            .create_comment(
                company_a.id,
                issue_a,
                Some(agent_a),
                None,
                None,
                "first note",
                None,
                None,
            )
            .await
            .expect("comment a");
        let comment_b_issue = store
            .create_comment(
                company_b.id,
                issue_b,
                Some(agent_b),
                None,
                None,
                "other company note",
                None,
                None,
            )
            .await
            .expect("comment b");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let seed = Seed {
            company_a: company_a.id,
            issue_a,
            parent_a,
            comment_a,
            comment_b_issue,
        };
        (routes().with_state(state), store, seed)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    fn board_request(method: Method, uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request")
    }

    fn anon_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request")
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn heartbeat_context_tier1_shape_and_guards() {
        let (router, _store, seed) = setup().await;
        let uri = format!("/api/issues/{}/heartbeat-context", seed.issue_a);

        // Board happy path: tier-1 shape pins.
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let issue = &body["issue"];
        assert_eq!(issue["id"], json!(seed.issue_a.to_string()));
        assert_eq!(issue["title"], json!("Issue A"));
        assert_eq!(issue["status"], json!("todo"));
        assert_eq!(issue["blockedBy"], json!([]));
        assert_eq!(issue["blocks"], json!([]));
        assert_eq!(issue["activeRecoveryAction"], Value::Null);
        assert_eq!(issue["titleNeedsGeneration"], json!(false));
        for omitted in [
            "workMode",
            "channelId",
            "channelPath",
            "kvLabels",
            "resultSchemaRef",
            "schemaBlocks",
            "blockerAttention",
            "reviewAttention",
            "scheduledRetry",
        ] {
            assert!(
                issue.get(omitted).is_none(),
                "{omitted} must be omitted: {issue}"
            );
        }
        assert_eq!(body["attachments"], json!([]));
        assert_eq!(body["planReviewContext"], Value::Null);
        assert_eq!(body["documentReviewContext"], Value::Null);
        assert_eq!(body["taskQuestionContext"], json!({}));
        assert_eq!(body["continuationSummary"], Value::Null);
        assert_eq!(body["currentExecutionWorkspace"], Value::Null);
        assert_eq!(body["project"], Value::Null);
        assert_eq!(body["goal"], Value::Null);
        assert_eq!(body["wakeComment"], Value::Null);
        // Ancestors root-first, excluding self.
        let ancestors = body["ancestors"].as_array().expect("ancestors array");
        assert_eq!(ancestors.len(), 1, "{body}");
        assert_eq!(ancestors[0]["id"], json!(seed.parent_a.to_string()));
        // Cursor over live comments.
        assert_eq!(body["commentCursor"]["totalComments"], json!(1));
        assert_eq!(
            body["commentCursor"]["latestCommentId"],
            json!(seed.comment_a.to_string())
        );

        // Matching wake comment is returned.
        let wake_uri = format!("{uri}?wakeCommentId={}", seed.comment_a);
        let (status, body) = send(router.clone(), board_request(Method::GET, &wake_uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["wakeComment"]["id"], json!(seed.comment_a.to_string()));
        assert_eq!(
            body["wakeComment"]["issueId"],
            json!(seed.issue_a.to_string())
        );

        // A wake comment from another issue/company is omitted.
        let foreign_uri = format!("{uri}?wakeCommentId={}", seed.comment_b_issue);
        let (status, body) = send(router.clone(), board_request(Method::GET, &foreign_uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["wakeComment"], Value::Null);

        // Cross-company agent: 404 (no existence oracle).
        let (status, _) = send(router.clone(), agent_request(Method::GET, &uri, "key-b")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Anonymous (no peer info): 401.
        let (status, _) = send(router.clone(), anon_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Malformed issue id: 404.
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/issues/not-a-uuid/heartbeat-context"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn skills_list_gate_and_query() {
        let (router, store, seed) = setup().await;
        store
            .insert_company_skill(seed.company_a, "notes", "Notes Helper", "# notes")
            .await
            .expect("skill notes");
        store
            .insert_company_skill(seed.company_a, "deploy", "Deploy Helper", "# deploy")
            .await
            .expect("skill deploy");

        let uri = format!("/api/companies/{}/skills", seed.company_a);
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<&str> = body
            .as_array()
            .expect("skills array")
            .iter()
            .map(|row| row["name"].as_str().expect("skill name"))
            .collect();
        assert_eq!(names, vec!["Deploy Helper", "Notes Helper"]);

        // q filter narrows by name/key substring.
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &format!("{uri}?q=notes")),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body.as_array().expect("skills array");
        assert_eq!(rows.len(), 1, "{body}");
        assert_eq!(rows[0]["key"], json!("notes"));

        // Agent of company A may read its own company list.
        let (status, _) = send(router.clone(), agent_request(Method::GET, &uri, "key-a")).await;
        assert_eq!(status, StatusCode::OK);

        // Cross-company agent: 404.
        let (status, _) = send(router.clone(), agent_request(Method::GET, &uri, "key-b")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Anonymous: 401.
        let (status, _) = send(router.clone(), anon_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Non-UUID company segment: 400 (environments precedent).
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/companies/nope/skills"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("company id must be a UUID"));
    }

    #[tokio::test]
    async fn workspace_read_and_company_gate() {
        let (router, store, seed) = setup().await;
        let workspace_id = Uuid::new_v4();
        let stamp = fmt_time(paperclip_domain::now());
        sqlx::query(
            "INSERT INTO execution_workspaces (id, company_id, name, created_at, updated_at) \
             VALUES (?, ?, 'ws-a', ?, ?)",
        )
        .bind(workspace_id.to_string())
        .bind(seed.company_a.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("workspace row");
        sqlx::query(
            "INSERT INTO workspace_runtime_services \
             (id, company_id, execution_workspace_id, scope_type, service_name, status, lifecycle, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', 'dev-server', 'running', 'reusable', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(seed.company_a.to_string())
        .bind(workspace_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("runtime service row");
        sqlx::query("UPDATE issues SET execution_workspace_id = ? WHERE id = ?")
            .bind(workspace_id.to_string())
            .bind(seed.issue_a.to_string())
            .execute(store.pool())
            .await
            .expect("link workspace to issue");

        // Board read: workspace + runtime services included.
        let uri = format!("/api/execution-workspaces/{workspace_id}");
        let (status, body) = send(router.clone(), board_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], json!(workspace_id.to_string()));
        assert_eq!(body["companyId"], json!(seed.company_a.to_string()));
        let services = body["runtimeServices"].as_array().expect("runtimeServices");
        assert_eq!(services.len(), 1, "{body}");
        assert_eq!(services[0]["serviceName"], json!("dev-server"));
        assert_eq!(services[0]["status"], json!("running"));

        // Heartbeat-context carries the linked workspace (G3 read).
        let hb_uri = format!("/api/issues/{}/heartbeat-context", seed.issue_a);
        let (status, body) = send(router.clone(), board_request(Method::GET, &hb_uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["currentExecutionWorkspace"]["id"],
            json!(workspace_id.to_string())
        );
        assert_eq!(
            body["currentExecutionWorkspace"]["runtimeServices"][0]["serviceName"],
            json!("dev-server")
        );

        // Cross-company agent: 404. Own-company agent: 200.
        let (status, _) = send(router.clone(), agent_request(Method::GET, &uri, "key-b")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(router.clone(), agent_request(Method::GET, &uri, "key-a")).await;
        assert_eq!(status, StatusCode::OK);

        // Anonymous: 401. Malformed id and missing workspace: 404.
        let (status, _) = send(router.clone(), anon_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let (status, _) = send(
            router.clone(),
            board_request(Method::GET, "/api/execution-workspaces/nope"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/execution-workspaces/{}", Uuid::new_v4()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn s1_heartbeat_context_redacts_quarantined_for_standard_reader() {
        let (router, store, seed) = setup().await;
        let stamp = json!({
            "preset": "low_trust_review",
            "disposition": "quarantined",
            "sourceIssueId": seed.issue_a.to_string(),
            "sourceRunId": null,
            "sourceAgentId": null,
        });
        // Quarantined continuation-summary document (direct fixture).
        let doc_id = Uuid::new_v4();
        let now_text = "2026-12-09T00:00:00.000Z";
        sqlx::query(
            "INSERT INTO documents (id, company_id, title, format, latest_body, \
             latest_revision_id, latest_revision_number, source_trust, created_at, updated_at) \
             VALUES (?, ?, 'Cont Title', 'markdown', 'secret continuation', NULL, 1, ?, ?, ?)",
        )
        .bind(doc_id.to_string())
        .bind(seed.company_a.to_string())
        .bind(stamp.to_string())
        .bind(now_text)
        .bind(now_text)
        .execute(store.pool())
        .await
        .expect("continuation doc");
        sqlx::query(
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'continuation-summary', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(seed.company_a.to_string())
        .bind(seed.issue_a.to_string())
        .bind(doc_id.to_string())
        .bind(now_text)
        .bind(now_text)
        .execute(store.pool())
        .await
        .expect("continuation link");
        let wake_id = store
            .create_comment(
                seed.company_a,
                seed.issue_a,
                None,
                Some("user-1"),
                None,
                "wake secret",
                None,
                Some(&stamp),
            )
            .await
            .expect("wake comment");
        let uri = format!(
            "/api/issues/{}/heartbeat-context?wakeCommentId={wake_id}",
            seed.issue_a
        );

        let (status, body) = send(router.clone(), board_request(Method::GET, &uri)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["continuationSummary"]["body"],
            json!("secret continuation")
        );
        assert_eq!(body["wakeComment"]["body"], json!("wake secret"));

        let (status, body) = send(router.clone(), agent_request(Method::GET, &uri, "key-a")).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let placeholder = crate::services::trust_preset::LOW_TRUST_QUARANTINED_BODY;
        assert_eq!(body["continuationSummary"]["body"], json!(placeholder));
        assert_eq!(body["continuationSummary"]["title"], json!("Cont Title"));
        assert_eq!(body["wakeComment"]["body"], json!(placeholder));
    }
}
