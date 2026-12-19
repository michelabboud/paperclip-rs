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
                None,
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
}
