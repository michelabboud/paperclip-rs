//! Phase 6 S2 approval-domain routes (contract section 5.1, slices
//! A+B): issue<->approval links and approval comments.
//!
//! Integration: wired by INT in `lib.rs` (`pub mod routes_mcp3;`,
//! `app()` merge, `ROUTE_CATALOG` rows) over migration
//! `0008_approval_links_comments.sql`. Handlers run only through
//! store ops (Phase 7 section 6.1 swap); inline tests assemble the
//! router directly.
//!
//! Auth (contract 5.1 + Phase 7 section 6.2): every handler fetches
//! the parent row first, then
//! `actor.require_company(parent.company_id)` — cross-tenant
//! answers 404, never 403. Link/unlink additionally require the
//! upstream-parity gate (`require_can_manage_approval_links`):
//! board, or an agent with role `ceo` or permission
//! `canCreateAgents`; everyone else 403 with no row written. The
//! issue and approval must share a company, else 404. Approval
//! comments stay open to same-company agents. Authorship
//! (`created_by_*` / `author_*`) is always derived from the
//! server-side `Actor`, never from request fields.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use paperclip_db::ApprovalCommentRow;
use paperclip_domain::{AgentRole, Approval, Issue};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/issues/{id}/approvals",
            get(list_issue_approvals).post(link_issue_approval),
        )
        .route(
            "/api/issues/{id}/approvals/{approvalId}",
            delete(unlink_issue_approval),
        )
        .route("/api/approvals/{id}/issues", get(list_approval_issues))
        .route(
            "/api/approvals/{id}/comments",
            get(list_approval_comments).post(add_approval_comment),
        )
}

// -- helpers ---------------------------------------------------------------

fn to_json<T: serde::Serialize>(value: &T) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|e| ApiError::internal(e.to_string()))
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> JsonResult {
    Ok((StatusCode::CREATED, Json(value)))
}

/// Path UUIDs: anything unparseable is 404 (no oracle about the shape).
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Server-derived authorship for writes: agents stamp their agent
/// id, board actors stamp their user id. Request-body author fields
/// are never consulted.
fn authorship(actor: &Actor) -> Result<(Option<Uuid>, Option<String>), ApiError> {
    match actor {
        Actor::Agent { agent_id, .. } => Ok((Some(*agent_id), None)),
        Actor::Board { .. } => Ok((None, Some(board_user_id(actor)))),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Best-effort activity write mirroring upstream `logActivity`
/// calls. The mutation is already committed when this runs, so a
/// failure is logged loudly and never converts success into an
/// error (a retry would duplicate the write).
async fn log_activity_best_effort(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    entity_type: &str,
    entity_id: Uuid,
    details: Value,
) {
    let (actor_type, actor_id, agent_id) = match actor {
        Actor::Agent { agent_id: own, .. } => ("agent", own.to_string(), Some(*own)),
        Actor::Board { .. } => ("user", board_user_id(actor), None),
        Actor::None => return,
    };
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            entity_type,
            &entity_id.to_string(),
            agent_id,
            actor.run_id(),
            &details,
        )
        .await
    {
        tracing::error!(%err, action, %entity_id, "approval-domain activity log failed");
    }
}

/// Fetch by id, then cross-company actors get 404 via
/// `require_company` (sibling pattern, e.g. `get_approval`).
async fn load_issue(state: &AppState, actor: &Actor, id: Uuid) -> Result<Issue, ApiError> {
    let issue = state.store.get_issue(id).await?;
    crate::services::authorization::require_readable_issue(&state.store, actor, issue).await
}

async fn load_approval(state: &AppState, actor: &Actor, id: Uuid) -> Result<Approval, ApiError> {
    crate::services::authorization::require_readable_approval(&state.store, actor, id).await
}

/// The approvals linked to a task the caller reads: only those whose
/// other tasks they may read as well.
async fn readable_issue_approvals(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
) -> Result<Vec<Approval>, ApiError> {
    let scope = crate::services::authorization::read_scope(actor)
        .ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let mut readable = Vec::new();
    for approval in state.store.list_approvals_for_issue(issue.id).await? {
        if state
            .store
            .approval_readable(issue.company_id, &scope, approval.id)
            .await?
        {
            readable.push(approval);
        }
    }
    Ok(readable)
}

/// Upstream-parity link gate (Phase 7 section 6.2): board, or an
/// agent whose role is `ceo` or whose permissions carry
/// `canCreateAgents`. Callers run this AFTER `load_issue` (company
/// already proven; a mismatched agent row is defensively 404) and
/// BEFORE any body parse or write, so denial writes no row or log.
async fn require_can_manage_approval_links(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } => {
            let agent = state.store.get_agent(*agent_id).await?;
            if agent.company_id != company_id {
                return Err(ApiError::not_found("resource not found"));
            }
            if agent.role == AgentRole::Ceo {
                return Ok(());
            }
            let permissions = state.store.get_agent_permissions(*agent_id).await?;
            if permissions.get("canCreateAgents").and_then(Value::as_bool) == Some(true) {
                Ok(())
            } else {
                Err(ApiError::forbidden("Missing permission to link approvals"))
            }
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn comment_to_value(comment: &ApprovalCommentRow) -> Value {
    json!({
        "id": comment.id,
        "approvalId": comment.approval_id,
        "authorAgentId": comment.author_agent_id.map(|id| id.to_string()),
        "authorUserId": comment.author_user_id,
        "body": comment.body,
        "createdAt": comment.created_at,
    })
}

fn required_uuid_field(body: &Value, field: &str) -> Result<Uuid, ApiError> {
    match body.get(field) {
        Some(Value::String(text)) => Uuid::parse_str(text.trim())
            .map_err(|_| ApiError::validation(format!("field {field} must be a UUID"))),
        _ => Err(ApiError::validation(format!(
            "missing or invalid required field: {field}"
        ))),
    }
}

// -- handlers --------------------------------------------------------------

async fn list_issue_approvals(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    ok(to_json(
        &readable_issue_approvals(&state, &actor, &issue).await?,
    )?)
}

async fn link_issue_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    require_can_manage_approval_links(&state, &actor, issue.company_id).await?;
    if body.as_object().is_none() {
        return Err(ApiError::validation("request body must be a JSON object"));
    }
    let approval_id = required_uuid_field(&body, "approvalId")?;
    load_approval(&state, &actor, approval_id).await?;
    let (created_by_agent, created_by_user) = authorship(&actor)?;
    // The store enforces the triple same-company rule (missing or
    // cross-company parents answer 404, no row written); re-linking
    // an existing pair is an idempotent success.
    state
        .store
        .link_issue_approval(
            issue.id,
            approval_id,
            issue.company_id,
            created_by_agent,
            created_by_user,
        )
        .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.approval_linked",
        "issue",
        issue.id,
        json!({ "approvalId": approval_id }),
    )
    .await;
    created(to_json(
        &readable_issue_approvals(&state, &actor, &issue).await?,
    )?)
}

async fn unlink_issue_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, approval_id)): Path<(String, String)>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    require_can_manage_approval_links(&state, &actor, issue.company_id).await?;
    let approval_id = path_uuid(&approval_id)?;
    // Unlinking could open the approval to its caller, so a hidden one
    // stays linked. It answers as an absent pair does: success.
    match load_approval(&state, &actor, approval_id).await {
        Ok(_) => {}
        Err(ApiError::NotFound(_)) => return ok(json!({ "ok": true })),
        Err(err) => return Err(err),
    }
    state
        .store
        .unlink_issue_approval(issue.id, approval_id)
        .await?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.approval_unlinked",
        "issue",
        issue.id,
        json!({ "approvalId": approval_id }),
    )
    .await;
    // Unlinking an absent pair is success (upstream `{ok:true}`).
    ok(json!({ "ok": true }))
}

async fn list_approval_issues(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let approval = load_approval(&state, &actor, path_uuid(&id)?).await?;
    let mut issues = to_json(&state.store.list_issues_for_approval(approval.id).await?)?;
    if let Some(issues) = issues.as_array_mut() {
        crate::services::authorization::redact_issue_references(
            &state.store,
            &actor,
            approval.company_id,
            issues,
        )
        .await?;
    }
    ok(issues)
}

async fn list_approval_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let approval = load_approval(&state, &actor, path_uuid(&id)?).await?;
    let rows = state.store.list_approval_comments(approval.id).await?;
    let out: Vec<Value> = rows.iter().map(comment_to_value).collect();
    ok(Value::Array(out))
}

async fn add_approval_comment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let approval = load_approval(&state, &actor, path_uuid(&id)?).await?;
    if body.as_object().is_none() {
        return Err(ApiError::validation("request body must be a JSON object"));
    }
    // Required non-empty after trim (contract 5.1); stored verbatim.
    // Any author fields in the body are ignored — authorship comes
    // from the server-derived actor only.
    let text = match body.get("body") {
        Some(Value::String(text)) if !text.trim().is_empty() => text.clone(),
        _ => {
            return Err(ApiError::validation(
                "missing or invalid required field: body",
            ));
        }
    };
    let (author_agent, author_user) = authorship(&actor)?;
    let comment = state
        .store
        .add_approval_comment(approval.id, author_agent, author_user, &text)
        .await?;
    log_activity_best_effort(
        &state,
        &actor,
        approval.company_id,
        "approval.comment_added",
        "approval",
        approval.id,
        json!({ "commentId": comment.id }),
    )
    .await;
    created(comment_to_value(&comment))
}

// -- tests -----------------------------------------------------------------
//
// Direct router assembly (no lib.rs wiring yet): in-memory SQLite,
// the contract 0008 DDL applied by the fixture, board via the
// local_trusted loopback-peer seam, agents/scoped keys via Bearer.

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request, StatusCode};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, ApprovalType, IssuePriority};
    use tower::ServiceExt;

    use super::*;
    use crate::auth::{hash_agent_key, sha256_hex};
    use crate::config::Config;

    const CONTRACT_DDL: &[&str] = &[
        "CREATE TABLE IF NOT EXISTS issue_approvals (\
           issue_id TEXT NOT NULL REFERENCES issues (id) ON DELETE CASCADE, \
           approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE, \
           company_id TEXT NOT NULL REFERENCES companies (id) ON DELETE CASCADE, \
           created_by_agent_id TEXT, created_by_user_id TEXT, \
           created_at TEXT NOT NULL, PRIMARY KEY (issue_id, approval_id))",
        "CREATE TABLE IF NOT EXISTS approval_comments (\
           id TEXT PRIMARY KEY, \
           approval_id TEXT NOT NULL REFERENCES approvals (id) ON DELETE CASCADE, \
           author_agent_id TEXT, author_user_id TEXT, \
           body TEXT NOT NULL, created_at TEXT NOT NULL)",
        "CREATE INDEX IF NOT EXISTS approval_comments_by_approval \
           ON approval_comments (approval_id, created_at, id)",
    ];

    struct Seed {
        company_a: Uuid,
        agent_a: Uuid,
        issue_a: Uuid,
        issue_b: Uuid,
        approval_a: Uuid,
        approval_b: Uuid,
    }

    async fn setup() -> (axum::Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        for stmt in CONTRACT_DDL.iter().copied() {
            sqlx::query(stmt)
                .execute(store.pool())
                .await
                .expect("contract DDL");
        }
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = store
            .create_agent(
                company_a.id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent a");
        store
            .insert_agent_key(
                agent_a.id,
                company_a.id,
                "t",
                &hash_agent_key("key-a"),
                "user-1",
            )
            .await
            .expect("agent key");
        let issue_a = store
            .create_issue(
                company_a.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Issue A".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(agent_a.id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue a");
        let issue_b = store
            .create_issue(
                company_b.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Issue B".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue b");
        let approval_a = store
            .create_approval(
                company_a.id,
                ApprovalType::RequestBoardApproval,
                Some(agent_a.id),
                None,
                &json!({}),
            )
            .await
            .expect("approval a");
        let approval_b = store
            .create_approval(
                company_b.id,
                ApprovalType::RequestBoardApproval,
                None,
                Some("user-1"),
                &json!({}),
            )
            .await
            .expect("approval b");
        let config = Config::from_getter(|_| None).expect("local_trusted config");
        let state = AppState::new(store.clone(), config);
        let seed = Seed {
            company_a: company_a.id,
            agent_a: agent_a.id,
            issue_a: issue_a.id,
            issue_b: issue_b.id,
            approval_a: approval_a.id,
            approval_b: approval_b.id,
        };
        (routes().with_state(state), store, seed)
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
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
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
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
    async fn link_list_unlink_round_trip_is_idempotent() {
        let (router, _store, seed) = setup().await;
        let link_uri = format!("/api/issues/{}/approvals", seed.issue_a);

        // Plain same-company engineer agent may NOT link (Phase 7
        // section 6.2 upstream-parity gate): 403, no row written.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &link_uri,
                "key-a",
                Some(json!({ "approvalId": seed.approval_a })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 0);

        // Board links; re-linking the same pair succeeds without
        // duplicating.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &link_uri,
                Some(json!({ "approvalId": seed.approval_a })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);

        let (status, body) =
            send(router.clone(), board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/approvals/{}/issues", seed.approval_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);
        assert_eq!(body[0]["id"], json!(seed.issue_a.to_string()));

        let unlink_uri = format!("{link_uri}/{}", seed.approval_a);
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &unlink_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "ok": true }));

        // Unlinking an absent pair is still {ok:true}.
        let (status, body) = send(
            router.clone(),
            board_request(Method::DELETE, &unlink_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "ok": true }));

        let (status, body) = send(router, board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 0);
    }

    #[tokio::test]
    async fn cross_company_link_is_404_and_writes_no_row() {
        let (router, _store, seed) = setup().await;
        let link_uri = format!("/api/issues/{}/approvals", seed.issue_a);

        // Board reaches the same-company rule (404). The plain
        // engineer agent is stopped earlier by the Phase 7 section
        // 6.2 gate (403 before any approval lookup) — either way no
        // row is written.
        for (label, req, expected) in [
            (
                "board",
                board_request(
                    Method::POST,
                    &link_uri,
                    Some(json!({ "approvalId": seed.approval_b })),
                ),
                StatusCode::NOT_FOUND,
            ),
            (
                "agent-a",
                agent_request(
                    Method::POST,
                    &link_uri,
                    "key-a",
                    Some(json!({ "approvalId": seed.approval_b })),
                ),
                StatusCode::FORBIDDEN,
            ),
        ] {
            let (status, body) = send(router.clone(), req).await;
            assert_eq!(status, expected, "{label}: {body}");
        }

        // Missing approvalId field is validation; unknown approval 404.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &link_uri, Some(json!({}))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &link_uri,
                Some(json!({ "approvalId": Uuid::new_v4() })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

        let (status, body) = send(router, board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.as_array().expect("array").len(),
            0,
            "failed links must write no row"
        );
    }

    #[tokio::test]
    async fn corrupted_cross_company_link_rows_are_not_listed() {
        let (router, store, seed) = setup().await;
        // Hand-seed a cross-company link row (link writes forbid
        // this; only corruption could create it). Lists must not
        // leak the other company's row in either direction.
        sqlx::query(
            "INSERT INTO issue_approvals \
                 (issue_id, approval_id, company_id, created_by_agent_id, created_by_user_id, created_at) \
             VALUES (?, ?, ?, NULL, NULL, '2026-01-01T00:00:00.000Z')",
        )
        .bind(seed.issue_a.to_string())
        .bind(seed.approval_b.to_string())
        .bind(seed.company_a.to_string())
        .execute(store.pool())
        .await
        .expect("seed corrupted link row");

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/issues/{}/approvals", seed.issue_a),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.as_array().expect("array").len(),
            0,
            "cross-company approval leaked: {body}"
        );

        let (status, body) = send(
            router,
            board_request(
                Method::GET,
                &format!("/api/approvals/{}/issues", seed.approval_b),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body.as_array().expect("array").len(),
            0,
            "cross-company issue leaked: {body}"
        );
    }

    #[tokio::test]
    async fn approval_comments_round_trip_with_actor_authorship() {
        let (router, store, seed) = setup().await;
        let comments_uri = format!("/api/approvals/{}/comments", seed.approval_a);
        let expected_keys: BTreeSet<&str> = [
            "id",
            "approvalId",
            "authorAgentId",
            "authorUserId",
            "body",
            "createdAt",
        ]
        .into_iter()
        .collect();

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &comments_uri,
                Some(json!({ "body": "board note" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let keys: BTreeSet<&str> = body
            .as_object()
            .expect("comment object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(keys, expected_keys);
        assert_eq!(body["approvalId"], json!(seed.approval_a.to_string()));
        assert_eq!(body["authorAgentId"], Value::Null);
        assert_eq!(body["authorUserId"], json!("local-board"));
        assert_eq!(body["body"], json!("board note"));

        // Spoofed author fields in the body are ignored: authorship
        // is the server-derived actor (agent A).
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &comments_uri,
                "key-a",
                Some(json!({
                    "body": "agent note",
                    "authorAgentId": seed.approval_b.to_string(),
                    "authorUserId": "spoofed-user",
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["authorAgentId"], json!(seed.agent_a.to_string()));
        assert_eq!(body["authorUserId"], Value::Null);

        // Blank or missing body is validation (422).
        for payload in [json!({ "body": "   " }), json!({})] {
            let (status, body) = send(
                router.clone(),
                board_request(Method::POST, &comments_uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        }

        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, &comments_uri, "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let comments = body.as_array().expect("comments array");
        assert_eq!(comments.len(), 2);
        let bodies: BTreeSet<&str> = comments
            .iter()
            .map(|c| c["body"].as_str().expect("comment body"))
            .collect();
        assert_eq!(bodies, BTreeSet::from(["agent note", "board note"]));

        // activity write lands through the existing helper (no fake).
        let logged: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE action = ?")
            .bind("approval.comment_added")
            .fetch_one(store.pool())
            .await
            .expect("activity count");
        assert_eq!(logged, 2);
    }

    #[tokio::test]
    async fn cross_tenant_reads_and_scoped_key_are_404() {
        let (router, store, seed) = setup().await;

        for uri in [
            format!("/api/issues/{}/approvals", seed.issue_b),
            format!("/api/approvals/{}/issues", seed.approval_b),
            format!("/api/approvals/{}/comments", seed.approval_b),
        ] {
            let (status, body) = send(
                router.clone(),
                agent_request(Method::GET, &uri, "key-a", None),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        }

        // Malformed path UUIDs answer 404, never 400.
        let (status, _body) = send(
            router.clone(),
            board_request(Method::GET, "/api/issues/not-a-uuid/approvals", None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Company-scoped board key (company A) reaching company B: 404.
        let user = store
            .create_user("Scoped", "scoped@example.com", Some("hash"))
            .await
            .expect("user");
        store
            .ensure_membership(
                seed.company_a,
                "user",
                &user.id.to_string(),
                Some("operator"),
            )
            .await
            .expect("key owner's membership");
        let raw_key = "scoped-board-key-mcp3";
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, ?, 'mcp3-scope-test', ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(user.id.to_string())
        .bind(seed.company_a.to_string())
        .bind(sha256_hex(raw_key))
        .execute(store.pool())
        .await
        .expect("scoped board key row");

        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::GET,
                &format!("/api/issues/{}/approvals", seed.issue_a),
                raw_key,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "own company allowed: {body}");

        let (status, body) = send(
            router,
            agent_request(
                Method::GET,
                &format!("/api/issues/{}/approvals", seed.issue_b),
                raw_key,
                None,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "scoped key reaching B: {body}"
        );
    }

    #[tokio::test]
    async fn plain_agent_link_and_unlink_are_forbidden_no_rows() {
        let (router, _store, seed) = setup().await;
        let link_uri = format!("/api/issues/{}/approvals", seed.issue_a);
        let unlink_uri = format!("{link_uri}/{}", seed.approval_a);

        // Plain engineer: link 403, nothing written.
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::POST,
                &link_uri,
                "key-a",
                Some(json!({ "approvalId": seed.approval_a })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 0);

        // Board links; plain-engineer unlink is 403 and the row
        // survives; board unlink still answers {ok:true}.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &link_uri,
                Some(json!({ "approvalId": seed.approval_a })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(Method::DELETE, &unlink_uri, "key-a", None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) =
            send(router.clone(), board_request(Method::GET, &link_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);
        let (status, body) = send(router, board_request(Method::DELETE, &unlink_uri, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "ok": true }));
    }

    #[tokio::test]
    async fn ceo_and_can_create_agents_may_link_and_unlink() {
        let (router, store, seed) = setup().await;
        let link_uri = format!("/api/issues/{}/approvals", seed.issue_a);
        let unlink_uri = format!("{link_uri}/{}", seed.approval_a);

        // CEO-role agent.
        let ceo = store
            .create_agent(
                seed.company_a,
                "Chief",
                AgentRole::Ceo,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("ceo agent");
        store
            .insert_agent_key(
                ceo.id,
                seed.company_a,
                "t",
                &hash_agent_key("key-ceo"),
                "user-1",
            )
            .await
            .expect("ceo key");
        // Engineer with permissions.canCreateAgents == true.
        let creator = store
            .create_agent(
                seed.company_a,
                "Hirer",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("can-create agent");
        store
            .insert_agent_key(
                creator.id,
                seed.company_a,
                "t",
                &hash_agent_key("key-ca"),
                "user-1",
            )
            .await
            .expect("can-create key");
        sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
            .bind(json!({ "canCreateAgents": true }).to_string())
            .bind(creator.id.to_string())
            .execute(store.pool())
            .await
            .expect("seed permissions");

        for key in ["key-ceo", "key-ca"] {
            let (status, body) = send(
                router.clone(),
                agent_request(
                    Method::POST,
                    &link_uri,
                    key,
                    Some(json!({ "approvalId": seed.approval_a })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{key}: {body}");
            let (status, body) = send(
                router.clone(),
                agent_request(Method::DELETE, &unlink_uri, key, None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{key}: {body}");
            assert_eq!(body, json!({ "ok": true }));
        }
    }
}
