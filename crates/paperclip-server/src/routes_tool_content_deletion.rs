//! Stored-content deletion routes (W3-14):
//! `GET /api/tool-connections/{id}/stored-content`,
//! `POST /api/tool-connections/{id}/stored-content/deletion`,
//! and `GET .../deletion` over the 0078 job substrate with
//! the async worker in `services::content_deletion_worker`.
//!
//! Gates are the house masked board gate (load-first, 404
//! `Tool connection not found`, no oracle), a documented
//! divergence from upstream's four-step
//! `connections:configure` chain (creator/manager check,
//! responsible-user intersection, guard-pre-resolve 404 string
//! stay deferred with the evaluator). Inventory counts are
//! honest zeros until the invocation-family substrate lands
//! (Phase B — see `connection_stored_content_counts`).

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{StoredContentCounts, ToolConnectionContentDeletionRow, ToolConnectionRow};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

type HandlerResult = Result<Response, ApiError>;

const NOT_FOUND: &str = "Tool connection not found";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/tool-connections/{id}/stored-content",
            get(stored_content),
        )
        .route(
            "/api/tool-connections/{id}/stored-content/deletion",
            get(content_deletion).post(request_content_deletion),
        )
}

fn stamp_now() -> String {
    paperclip_domain::now()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn require_company_board_masked(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id).map_err(|err| match err {
        ApiError::NotFound(_) => ApiError::not_found(NOT_FOUND),
        other => other,
    })?;
    actor.require_board()
}

async fn load_connection(state: &AppState, raw_id: &str) -> Result<ToolConnectionRow, ApiError> {
    let connection_id = Uuid::parse_str(raw_id).map_err(|_| ApiError::not_found(NOT_FOUND))?;
    state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND))
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

fn deletion_counts(progress: &Value) -> Value {
    const KEYS: [&str; 7] = [
        "toolCalls",
        "approvals",
        "auditEvents",
        "appViews",
        "runs",
        "runsInProgress",
        "itemsInProgress",
    ];
    let mut counts = Map::new();
    for key in KEYS {
        let value = progress
            .get("counts")
            .and_then(|counts| counts.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        counts.insert(key.to_owned(), Value::from(value));
    }
    Value::Object(counts)
}

fn deletion_json(row: &ToolConnectionContentDeletionRow) -> Value {
    let progress: Value = serde_json::from_str(&row.progress).unwrap_or(Value::Null);
    json!({
        "id": row.id.to_string(),
        "status": row.status,
        "reason": row.reason,
        "requestedAt": row.requested_at,
        "completedAt": row.completed_at,
        "retrying": row.status == "pending" && row.last_error.is_some(),
        "counts": deletion_counts(&progress),
    })
}

fn stored_json(counts: &StoredContentCounts) -> Value {
    json!({
        "toolCalls": counts.tool_calls,
        "approvals": counts.approvals,
        "appViews": counts.app_views,
        "runs": counts.runs,
        "runsInProgress": counts.runs_in_progress,
    })
}

async fn stored_content(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    let counts = state
        .store
        .connection_stored_content_counts(connection.company_id, connection.id)
        .await?;
    let latest = state
        .store
        .latest_connection_content_deletion(connection.company_id, connection.id)
        .await?;
    Ok(json_response(
        StatusCode::OK,
        json!({
            "stored": stored_json(&counts),
            "deletion": latest.as_ref().map(deletion_json),
        }),
    ))
}

async fn content_deletion(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    let latest = state
        .store
        .latest_connection_content_deletion(connection.company_id, connection.id)
        .await?;
    Ok(json_response(
        StatusCode::OK,
        json!({ "deletion": latest.as_ref().map(deletion_json) }),
    ))
}

async fn request_content_deletion(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> HandlerResult {
    let connection = load_connection(&state, &raw_id).await?;
    require_company_board_masked(&actor, connection.company_id)?;
    let (actor_type, actor_id) = match &actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => ("user", Some(user_id.to_string())),
        _ => ("user", Some("board".to_owned())),
    };
    let (row, created) = state
        .store
        .request_connection_content_deletion(
            connection.company_id,
            connection.id,
            actor_type,
            actor_id.as_deref(),
            "requested",
            &stamp_now(),
        )
        .await?;
    if created {
        let counts = state
            .store
            .connection_stored_content_counts(connection.company_id, connection.id)
            .await?;
        let _ = state
            .store
            .log_activity(
                connection.company_id,
                actor_type,
                actor_id.as_deref().unwrap_or("board"),
                "tool_connection.content_deletion_requested",
                "tool_connection",
                &connection.id.to_string(),
                None,
                actor.run_id(),
                &stored_json(&counts),
            )
            .await;
    }
    Ok(json_response(
        StatusCode::ACCEPTED,
        json!({ "deletion": deletion_json(&row) }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use crate::routes_core;
    use crate::services::content_deletion_worker::process_pending_content_deletions;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-content-deletion-route-test-{}-{}",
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

    fn board_request(method: Method, uri: &str) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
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

    async fn create_company(router: &Router, prefix: &str) -> Uuid {
        let mut req = Request::builder()
            .method(Method::POST)
            .uri("/api/companies")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix }).to_string(),
            ))
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        let (status, company) = send(router.clone(), req).await;
        assert_eq!(status, StatusCode::CREATED, "{company}");
        Uuid::parse_str(company["id"].as_str().expect("company id")).expect("uuid")
    }

    async fn seed_connection(state: &AppState, cid: Uuid) -> Uuid {
        let suffix = Uuid::now_v7();
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(format!("app-{suffix}")),
                    name: format!("App {suffix}"),
                    type_: "rest_api".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("create app");
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{id}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        id
    }

    fn stored_uri(conn_id: Uuid) -> String {
        format!("/api/tool-connections/{conn_id}/stored-content")
    }

    fn deletion_uri(conn_id: Uuid) -> String {
        format!("/api/tool-connections/{conn_id}/stored-content/deletion")
    }

    async fn activity_count(state: &AppState, action: &str) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM activity_log WHERE action = ?")
            .bind(action)
            .fetch_one(state.store.pool())
            .await
            .expect("activity count")
    }

    #[tokio::test]
    async fn stored_content_before_any_post() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NA").await;
        let conn = seed_connection(&state, cid).await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &stored_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["stored"],
            json!({
                "toolCalls": 0, "approvals": 0, "appViews": 0,
                "runs": 0, "runsInProgress": 0,
            })
        );
        assert_eq!(body["deletion"], Value::Null);

        let (status, body) = send(router, board_request(Method::GET, &deletion_uri(conn))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!({ "deletion": null }));
    }

    #[tokio::test]
    async fn post_creates_pending_and_is_idempotent() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NB").await;
        let conn = seed_connection(&state, cid).await;

        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let deletion = &body["deletion"];
        assert_eq!(deletion["status"], "pending");
        assert_eq!(deletion["reason"], "requested");
        assert_eq!(deletion["retrying"], false);
        assert_eq!(deletion["completedAt"], Value::Null);
        assert_eq!(deletion["counts"]["toolCalls"], 0);
        assert_eq!(
            activity_count(&state, "tool_connection.content_deletion_requested").await,
            1
        );

        let (status, again) = send(
            router.clone(),
            board_request(Method::POST, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{again}");
        assert_eq!(again["deletion"]["id"], deletion["id"]);
        assert_eq!(
            activity_count(&state, "tool_connection.content_deletion_requested").await,
            1
        );

        let (status, body) = send(router, board_request(Method::GET, &deletion_uri(conn))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deletion"]["id"], deletion["id"]);
    }

    #[tokio::test]
    async fn worker_drain_completes_job_once() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NC").await;
        let conn = seed_connection(&state, cid).await;
        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        process_pending_content_deletions(&state.store)
            .await
            .expect("drain");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deletion"]["status"], "completed");
        assert!(body["deletion"]["completedAt"].as_str().is_some());
        assert_eq!(body["deletion"]["counts"]["itemsInProgress"], 0);
        assert_eq!(
            activity_count(&state, "tool_connection.content_deleted").await,
            1
        );

        // Second drain is a no-op (no due jobs).
        process_pending_content_deletions(&state.store)
            .await
            .expect("second drain");
        assert_eq!(
            activity_count(&state, "tool_connection.content_deleted").await,
            1
        );

        let (status, body) = send(router, board_request(Method::GET, &stored_uri(conn))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["deletion"]["status"], "completed");
    }

    #[tokio::test]
    async fn content_deletion_gates() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "ND").await;
        let foreign_cid = create_company(&router, "NE").await;
        let conn = seed_connection(&state, cid).await;

        let (status, body) = send(
            router.clone(),
            anonymous_request(Method::GET, &stored_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &stored_uri(Uuid::new_v4())),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/tool-connections/nope/stored-content"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");

        let foreign_board = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: vec![foreign_cid],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let result =
            stored_content(State(state.clone()), foreign_board, Path(conn.to_string())).await;
        let err = result.expect_err("foreign board masked");
        assert_eq!(err.status(), StatusCode::NOT_FOUND);
    }

    // ---- Phase B worker tests (S6) ----

    fn now_stamp() -> String {
        let fmt = time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        );
        time::OffsetDateTime::now_utc()
            .to_offset(time::UtcOffset::UTC)
            .format(&fmt)
            .expect("stamp")
    }

    async fn seed_agent_issue(state: &AppState, cid: Uuid) -> (Uuid, Uuid) {
        let agent = state
            .store
            .create_agent(
                cid,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent")
            .id;
        let issue = state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Issue".to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: Some(agent),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id;
        (agent, issue)
    }

    async fn seed_run_row(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        issue: Uuid,
        status: &str,
        finished: bool,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, finished_at, result_json, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .bind(issue.to_string())
        .bind(status)
        .bind(finished.then_some(AT))
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    async fn seed_invocation_row(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        run: Uuid,
        issue: Uuid,
        status: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_invocations (id, company_id, connection_id, run_id, issue_id, \
             tool_name, status, arguments_summary, result_summary, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'tool_a', ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(run.to_string())
        .bind(issue.to_string())
        .bind(status)
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed invocation");
        id
    }

    #[tokio::test]
    async fn worker_end_to_end_requested_never_waits() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NF").await;
        let conn = seed_connection(&state, cid).await;
        let (agent, issue) = seed_agent_issue(&state, cid).await;
        let settled = seed_run_row(&state, cid, agent, issue, "succeeded", true).await;
        let running = seed_run_row(&state, cid, agent, issue, "running", false).await;
        let inv_done = seed_invocation_row(&state, cid, conn, settled, issue, "succeeded").await;
        let _inv_live = seed_invocation_row(&state, cid, conn, running, issue, "executing").await;
        let event = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_call_events (id, company_id, event_type, connection_id, run_id, \
             invocation_id, result_summary, created_at) VALUES (?, ?, 'tool_call', ?, ?, ?, ?, ?)",
        )
        .bind(event.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(settled.to_string())
        .bind(inv_done.to_string())
        .bind(r#"{"summary":"SECRET"}"#)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed event");
        sqlx::query(
            "INSERT INTO tool_access_audit_events (id, company_id, connection_id, action, outcome, \
             details, created_at) VALUES (?, ?, ?, 'tool.call', 'succeeded', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(
            json!({ "argumentsSummary": { "summary": "SECRET" }, "runId": settled.to_string() })
                .to_string(),
        )
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed audit");

        let (status, _) = send(
            router.clone(),
            board_request(Method::POST, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        process_pending_content_deletions(&state.store)
            .await
            .expect("drain");

        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &deletion_uri(conn)),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let deletion = &body["deletion"];
        assert_eq!(deletion["status"], "completed", "{deletion}");
        assert_eq!(deletion["counts"]["toolCalls"], 1);
        assert_eq!(deletion["counts"]["auditEvents"], 2, "event + audit shared");
        assert_eq!(deletion["counts"]["runs"], 1);
        assert_eq!(
            deletion["counts"]["runsInProgress"], 1,
            "requested completes despite the unsettled run"
        );
        let summary: Option<String> =
            sqlx::query_scalar("SELECT result_summary FROM tool_invocations WHERE id = ?")
                .bind(inv_done.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("invocation");
        assert!(
            summary.expect("summary").contains("contentDeletedAt"),
            "invocation masked"
        );
    }

    #[tokio::test]
    async fn system_reason_job_waits_then_rewinds_and_completes() {
        let (router, state) = local_router().await;
        let cid = create_company(&router, "NG").await;
        let conn = seed_connection(&state, cid).await;
        let (agent, issue) = seed_agent_issue(&state, cid).await;
        let running = seed_run_row(&state, cid, agent, issue, "running", false).await;
        let inv = seed_invocation_row(&state, cid, conn, running, issue, "executing").await;
        let (job, _) = state
            .store
            .request_connection_content_deletion(
                cid,
                conn,
                "system",
                None,
                "connection_removed",
                &now_stamp(),
            )
            .await
            .expect("request system job");

        process_pending_content_deletions(&state.store)
            .await
            .expect("first drain");

        let parked = state
            .store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("job");
        assert_eq!(parked.status, "pending");
        let progress: Value = serde_json::from_str(&parked.progress).expect("progress");
        assert_eq!(progress["waiting"], true, "{progress}");
        assert_eq!(progress["phase"], "done");
        let not_before = parked.not_before.expect("not_before set");
        assert!(not_before > now_stamp(), "future recheck: {not_before}");

        // Settle the work, then make the recheck due.
        sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded', finished_at = ? WHERE id = ?")
            .bind(AT)
            .bind(running.to_string())
            .execute(state.store.pool())
            .await
            .expect("settle run");
        sqlx::query("UPDATE tool_invocations SET status = 'succeeded' WHERE id = ?")
            .bind(inv.to_string())
            .execute(state.store.pool())
            .await
            .expect("settle invocation");
        sqlx::query("UPDATE tool_connection_content_deletions SET not_before = '2000-01-01T00:00:00.000Z' WHERE id = ?")
            .bind(job.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("force due");

        process_pending_content_deletions(&state.store)
            .await
            .expect("second drain");

        let done = state
            .store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("job");
        assert_eq!(done.status, "completed");
        let progress: Value = serde_json::from_str(&done.progress).expect("progress");
        assert_eq!(progress["counts"]["toolCalls"], 1, "{progress}");
        let summary: Option<String> =
            sqlx::query_scalar("SELECT result_summary FROM tool_invocations WHERE id = ?")
                .bind(inv.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("invocation");
        assert!(
            summary.expect("summary").contains("contentDeletedAt"),
            "rewind pass masked the invocation"
        );
    }
}
