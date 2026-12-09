//! Routines route tests: CRUD-lite, PATCH honesty, trigger creation,
//! and manual fire, exercised through the public router with the
//! loopback implicit-board actor.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::routes_routines::routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

async fn seeded() -> (AppState, paperclip_db::Store, Uuid, Uuid) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Echo",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent");
    let vars: HashMap<&str, String> = HashMap::new();
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("test config");
    assert_eq!(config.deployment_mode, DeploymentMode::LocalTrusted);
    let state = AppState::new(store.clone(), config);
    (state, store, company.id, agent.id)
}

fn router(state: AppState) -> axum::Router {
    routes().with_state(state)
}

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

fn with_peer(mut req: Request<Body>) -> Request<Body> {
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(with_peer(req)).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_json(
    router: axum::Router,
    method: &str,
    uri: &str,
    body: Value,
) -> (StatusCode, Value) {
    let req = request(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body");
    send(router, req).await
}

#[tokio::test]
async fn routine_lifecycle_and_manual_fire() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());

    // Create -> 201 with the routine shape.
    let (status, created) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/routines"),
        json!({
            "title": "Daily standup notes",
            "assigneeAgentId": agent_id.to_string(),
            "priority": "high",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let routine_id = created["id"].as_str().expect("routine id").to_owned();
    assert_eq!(created["companyId"], company_id.to_string());
    assert_eq!(created["status"], "active");

    // List + get.
    let (status, list) = send(
        app_router.clone(),
        request("GET", &format!("/api/companies/{company_id}/routines"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().expect("array").len(), 1);

    let (status, fetched) = send(
        app_router.clone(),
        request("GET", &format!("/api/routines/{routine_id}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["id"], routine_id);

    // PATCH title is unsupported in Phase 1 -> 422; status works.
    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/routines/{routine_id}"),
        json!({ "title": "New title" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/routines/{routine_id}"),
        json!({ "status": "paused" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "paused");

    // Triggers: bad cron 422, good schedule 201, webhook 201.
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/routines/{routine_id}/triggers"),
        json!({ "kind": "schedule", "cronExpression": "61 * * * *" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/routines/{routine_id}/triggers"),
        json!({ "kind": "schedule", "cronExpression": "0 9 * * 1-5" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        body["id"]
            .as_str()
            .is_some_and(|s| Uuid::parse_str(s).is_ok())
    );
    assert!(body["nextRunAt"].as_str().is_some_and(|s| s.ends_with('Z')));

    // Webhook create requires a secretId (Phase 9 contract 6.2 flip:
    // secret-less create now 422s instead of 201).
    let ciphertext = paperclip_server::services::secrets::global_provider(&state.config)
        .expect("provider")
        .encrypt(&company_id.to_string(), "whsec_test")
        .expect("encrypt");
    let secret_id = store
        .create_secret(company_id, "wh", "company", &ciphertext, Some("user-1"))
        .await
        .expect("secret");
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/routines/{routine_id}/triggers"),
        json!({ "kind": "webhook", "secretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert!(
        body["publicId"]
            .as_str()
            .is_some_and(|s| s.starts_with("rt_"))
    );

    // Manual fire -> 202 with issue + run ids, run listed.
    let (status, body) = send(
        app_router.clone(),
        request("POST", &format!("/api/routines/{routine_id}/run"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let issue_id = body["issueId"].as_str().expect("issueId").to_owned();
    assert!(Uuid::parse_str(issue_id.trim()).is_ok());
    assert!(body["routineRunId"].as_str().is_some());

    let (status, runs) = send(
        app_router.clone(),
        request("GET", &format!("/api/routines/{routine_id}/runs"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{runs}");
    let runs = runs.as_array().expect("runs array");
    assert_eq!(runs.len(), 1, "{runs:?}");
    assert_eq!(runs[0]["status"], "issue_created");
    assert_eq!(runs[0]["linkedIssueId"], issue_id);
}

#[tokio::test]
async fn routine_patch_by_unrelated_agent_is_403() {
    use paperclip_server::auth::hash_agent_key;
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());

    let (status, created) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/routines"),
        json!({ "title": "Nightly", "assigneeAgentId": agent_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let routine_id = created["id"].as_str().expect("routine id").to_owned();

    // Keys for the assignee and an unrelated same-company agent.
    store
        .insert_agent_key(
            agent_id,
            company_id,
            "t",
            &hash_agent_key("assignee-key"),
            "user-1",
        )
        .await
        .expect("assignee key");
    let unrelated = store
        .create_agent(
            company_id,
            "Nosy",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("unrelated agent");
    store
        .insert_agent_key(
            unrelated.id,
            company_id,
            "t",
            &hash_agent_key("unrelated-key"),
            "user-1",
        )
        .await
        .expect("unrelated key");

    let patch_as = |key: &str, body: Value| {
        let uri = format!("/api/routines/{routine_id}");
        request("PATCH", &uri)
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(body.to_string()))
            .expect("request")
    };

    // Unrelated agent -> 403.
    let (status, body) = send(
        app_router.clone(),
        patch_as("unrelated-key", json!({ "status": "paused" })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Assignee with an invalid status -> 422.
    let (status, body) = send(
        app_router.clone(),
        patch_as("assignee-key", json!({ "status": "bogus" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Assignee with a valid status -> 200.
    let (status, body) = send(
        app_router.clone(),
        patch_as("assignee-key", json!({ "status": "paused" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "paused");

    // Cross-company assignee on create -> 422.
    let other_company = store.create_company("Other", "OTH").await.expect("company");
    let foreign = store
        .create_agent(
            other_company.id,
            "Foreign",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("foreign agent");
    let (status, body) = send_json(
        app_router,
        "POST",
        &format!("/api/companies/{company_id}/routines"),
        json!({ "title": "Bad", "assigneeAgentId": foreign.id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn malformed_routine_path_is_404_not_400() {
    let (state, _store, _company_id, _agent_id) = seeded().await;
    let (status, _) = send(
        router(state),
        request("GET", "/api/routines/not-a-uuid")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// Gap-fix (D1 unanswered, contract section 12): `none`
/// webhook creation stays 422 for every actor — the routine's
/// assignee agent and the board alike (pre-Phase-10 behavior;
/// the S8.2 board-only design ships only on recorded owner
/// approval).
#[tokio::test]
async fn none_webhook_create_is_rejected_for_agent_and_board() {
    use paperclip_server::auth::hash_agent_key;
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());

    let (status, created) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/routines"),
        json!({ "title": "Nightly", "assigneeAgentId": agent_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let routine_id = created["id"].as_str().expect("routine id").to_owned();
    store
        .insert_agent_key(
            agent_id,
            company_id,
            "t",
            &hash_agent_key("assignee-key"),
            "user-1",
        )
        .await
        .expect("assignee key");

    // Assignee agent creating `none` → 422 (D1 unanswered).
    let (status, body) = send(
        app_router.clone(),
        request("POST", &format!("/api/routines/{routine_id}/triggers"))
            .header("authorization", "Bearer assignee-key")
            .body(Body::from(
                json!({ "kind": "webhook", "signingMode": "none" }).to_string(),
            ))
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("signingMode none not supported")),
        "{body}"
    );

    // Board creating `none` → also 422 while D1 is unanswered.
    let (status, body) = send_json(
        app_router,
        "POST",
        &format!("/api/routines/{routine_id}/triggers"),
        json!({ "kind": "webhook", "signingMode": "none" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("signingMode none not supported")),
        "{body}"
    );
    assert!(body.get("publicId").is_none(), "{body}");
}

#[tokio::test]
async fn unauthenticated_read_is_rejected() {
    let (state, _store, company_id, _agent_id) = seeded().await;
    let req = request("GET", &format!("/api/companies/{company_id}/routines"))
        .body(Body::empty())
        .expect("request");
    // No ConnectInfo peer: implicit board fails closed.
    let response = router(state).oneshot(req).await.expect("oneshot");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}
