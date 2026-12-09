//! Phase 6 S2 approval-domain routes (contract section 5.1, slices
//! A+B): issue<->approval links and approval comments.
//!
//! Integration: wired by INT in `lib.rs` (`pub mod routes_mcp3;`,
//! `app()` merge, `ROUTE_CATALOG` rows) over migration
//! `0008_approval_links_comments.sql`. Handlers run raw SQL over
//! `Store::pool()` against the contract DDL (portable
//! `ON CONFLICT DO NOTHING` upsert works on SQLite and Postgres)
//! and reuse the existing `get_issue`/`get_approval` store ops for
//! row mapping; inline tests assemble the router directly.
//!
//! Auth (contract 5.1): every handler fetches the parent row first,
//! then `actor.require_company(parent.company_id)` — cross-tenant
//! answers 404, never 403. Link additionally requires the issue and
//! approval to share a company, else 404 with no row written.
//! Authorship (`created_by_*` / `author_*`) is always derived from
//! the server-side `Actor`, never from request fields. Agent actors
//! may read/link/comment within their own company (contract: "Agent
//! actors may read/link only within their own company"); unlike the
//! board-only decide actions, these mutations are not board-gated.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get};
use paperclip_domain::{Approval, Issue, new_id, now};
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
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

fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(paperclip_db::StoreError::Database(err))
}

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

fn fmt_time(value: OffsetDateTime) -> String {
    // Canonical form matching the store (UTC, fixed millisecond
    // width, trailing Z): lexical order equals chronological order.
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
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
            None,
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
    actor.require_company(issue.company_id)?;
    Ok(issue)
}

async fn load_approval(state: &AppState, actor: &Actor, id: Uuid) -> Result<Approval, ApiError> {
    let approval = state.store.get_approval(id).await?;
    actor.require_company(approval.company_id)?;
    Ok(approval)
}

fn row_text(row: &sqlx::any::AnyRow, column: &str) -> Result<String, ApiError> {
    row.try_get::<String, _>(column).map_err(db_err)
}

fn row_uuid(row: &sqlx::any::AnyRow, column: &str) -> Result<Uuid, ApiError> {
    let text = row_text(row, column)?;
    Uuid::parse_str(&text).map_err(|_| ApiError::internal("stored id is not a UUID"))
}

/// Linked approvals, newest link first (upstream ordering).
/// Rows whose approval belongs to another company are skipped:
/// link writes enforce same-company, so a mismatch can only be a
/// corrupted/hand-seeded row, never a legitimate answer.
async fn approvals_for_issue(
    state: &AppState,
    issue_id: Uuid,
    company_id: Uuid,
) -> Result<Vec<Approval>, ApiError> {
    let rows = sqlx::query(
        "SELECT ia.approval_id AS approval_id FROM issue_approvals ia \
         WHERE ia.issue_id = ? ORDER BY ia.created_at DESC, ia.approval_id ASC",
    )
    .bind(issue_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let approval_id = row_uuid(row, "approval_id")?;
        let approval = state.store.get_approval(approval_id).await?;
        if approval.company_id == company_id {
            out.push(approval);
        }
    }
    Ok(out)
}

/// Linked issues, newest link first (upstream ordering).
/// Cross-company rows are skipped (see `approvals_for_issue`).
async fn issues_for_approval(
    state: &AppState,
    approval_id: Uuid,
    company_id: Uuid,
) -> Result<Vec<Issue>, ApiError> {
    let rows = sqlx::query(
        "SELECT ia.issue_id AS issue_id FROM issue_approvals ia \
         WHERE ia.approval_id = ? ORDER BY ia.created_at DESC, ia.issue_id ASC",
    )
    .bind(approval_id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        let issue_id = row_uuid(row, "issue_id")?;
        let issue = state.store.get_issue(issue_id).await?;
        if issue.company_id == company_id {
            out.push(issue);
        }
    }
    Ok(out)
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
        &approvals_for_issue(&state, issue.id, issue.company_id).await?,
    )?)
}

async fn link_issue_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    if body.as_object().is_none() {
        return Err(ApiError::validation("request body must be a JSON object"));
    }
    let approval_id = required_uuid_field(&body, "approvalId")?;
    // Missing approval answers 404 via the store's NotFound mapping.
    let approval = state.store.get_approval(approval_id).await?;
    // Same-company enforcement (contract 5.1): a cross-company pair
    // is a 404 and writes no row — never a 403 existence oracle.
    if approval.company_id != issue.company_id {
        return Err(ApiError::not_found("resource not found"));
    }
    let (created_by_agent, created_by_user) = authorship(&actor)?;
    let stamp = fmt_time(now());
    sqlx::query(
        "INSERT INTO issue_approvals \
             (issue_id, approval_id, company_id, created_by_agent_id, created_by_user_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?) ON CONFLICT (issue_id, approval_id) DO NOTHING",
    )
    .bind(issue.id.to_string())
    .bind(approval.id.to_string())
    .bind(issue.company_id.to_string())
    .bind(created_by_agent.map(|id| id.to_string()))
    .bind(created_by_user)
    .bind(&stamp)
    .execute(state.store.pool())
    .await
    .map_err(db_err)?;
    log_activity_best_effort(
        &state,
        &actor,
        issue.company_id,
        "issue.approval_linked",
        "issue",
        issue.id,
        json!({ "approvalId": approval.id }),
    )
    .await;
    created(to_json(
        &approvals_for_issue(&state, issue.id, issue.company_id).await?,
    )?)
}

async fn unlink_issue_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, approval_id)): Path<(String, String)>,
) -> JsonResult {
    let issue = load_issue(&state, &actor, path_uuid(&id)?).await?;
    let approval_id = path_uuid(&approval_id)?;
    sqlx::query("DELETE FROM issue_approvals WHERE issue_id = ? AND approval_id = ?")
        .bind(issue.id.to_string())
        .bind(approval_id.to_string())
        .execute(state.store.pool())
        .await
        .map_err(db_err)?;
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
    ok(to_json(
        &issues_for_approval(&state, approval.id, approval.company_id).await?,
    )?)
}

struct ApprovalCommentOut {
    id: Uuid,
    approval_id: Uuid,
    author_agent_id: Option<String>,
    author_user_id: Option<String>,
    body: String,
    created_at: String,
}

impl ApprovalCommentOut {
    fn to_value(&self) -> Value {
        json!({
            "id": self.id,
            "approvalId": self.approval_id,
            "authorAgentId": self.author_agent_id,
            "authorUserId": self.author_user_id,
            "body": self.body,
            "createdAt": self.created_at,
        })
    }
}

fn comment_from_row(row: &sqlx::any::AnyRow) -> Result<ApprovalCommentOut, ApiError> {
    Ok(ApprovalCommentOut {
        id: row_uuid(row, "id")?,
        approval_id: row_uuid(row, "approval_id")?,
        author_agent_id: row
            .try_get::<Option<String>, _>("author_agent_id")
            .map_err(db_err)?,
        author_user_id: row
            .try_get::<Option<String>, _>("author_user_id")
            .map_err(db_err)?,
        body: row_text(row, "body")?,
        created_at: row_text(row, "created_at")?,
    })
}

async fn list_approval_comments(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let approval = load_approval(&state, &actor, path_uuid(&id)?).await?;
    let rows = sqlx::query(
        "SELECT id, approval_id, author_agent_id, author_user_id, body, created_at \
         FROM approval_comments WHERE approval_id = ? ORDER BY created_at ASC, id ASC",
    )
    .bind(approval.id.to_string())
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    let mut out = Vec::with_capacity(rows.len());
    for row in &rows {
        out.push(comment_from_row(row)?.to_value());
    }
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
    let comment = ApprovalCommentOut {
        id: new_id(),
        approval_id: approval.id,
        author_agent_id: author_agent.map(|id| id.to_string()),
        author_user_id: author_user,
        body: text,
        created_at: fmt_time(now()),
    };
    sqlx::query(
        "INSERT INTO approval_comments \
             (id, approval_id, author_agent_id, author_user_id, body, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(comment.id.to_string())
    .bind(comment.approval_id.to_string())
    .bind(comment.author_agent_id.clone())
    .bind(comment.author_user_id.clone())
    .bind(&comment.body)
    .bind(&comment.created_at)
    .execute(state.store.pool())
    .await
    .map_err(db_err)?;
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
    created(comment.to_value())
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

        // Agent of the same company may link (contract 5.1).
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
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body.as_array().expect("array").len(), 1);
        assert_eq!(body[0]["id"], json!(seed.approval_a.to_string()));

        // Re-linking the same pair succeeds without duplicating.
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

        for (label, req) in [
            (
                "board",
                board_request(
                    Method::POST,
                    &link_uri,
                    Some(json!({ "approvalId": seed.approval_b })),
                ),
            ),
            (
                "agent-a",
                agent_request(
                    Method::POST,
                    &link_uri,
                    "key-a",
                    Some(json!({ "approvalId": seed.approval_b })),
                ),
            ),
        ] {
            let (status, body) = send(router.clone(), req).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{label}: {body}");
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
}
