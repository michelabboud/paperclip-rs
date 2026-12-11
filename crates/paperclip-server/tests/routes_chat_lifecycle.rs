//! Chat setup-test lifecycle route tests (Phase 26 C1,
//! contract `docs/plans/2026-12-09-phase26-contract.md`
//! sections 5/12, E26-5/E26-6): `POST {id}/finish` happy path
//! and every bounded gate, `GET {id}/test-status`
//! null/stamp/link/earliest cases, the configure
//! `test_started_at` stamp, and the deferred-loud 404 pins
//! for `{id}/test` + `{id}/activity`. Oneshot + in-memory
//! store only; fake fixtures only, no provider call.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::routes_chat::routes;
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

async fn send_raw(router: axum::Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let response = router.oneshot(with_peer(req)).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, bytes)
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _, bytes) = send_raw(router, req).await;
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

async fn send_get(router: axum::Router, uri: &str) -> (StatusCode, Value) {
    let req = request("GET", uri)
        .body(Body::empty())
        .expect("request body");
    send(router, req).await
}

async fn send_session(
    router: axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = request(method, uri).header("cookie", format!("pc_session={token}"));
    let req = match body {
        Some(value) => builder
            .body(Body::from(value.to_string()))
            .expect("request body"),
        None => builder.body(Body::empty()).expect("request body"),
    };
    send(router, req).await
}

async fn send_agent(
    router: axum::Router,
    method: &str,
    uri: &str,
    key: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let builder = request(method, uri).header("authorization", format!("Bearer {key}"));
    let req = match body {
        Some(value) => builder
            .body(Body::from(value.to_string()))
            .expect("request body"),
        None => builder.body(Body::empty()).expect("request body"),
    };
    send(router, req).await
}

async fn agent_key(
    store: &paperclip_db::Store,
    agent_id: Uuid,
    company_id: Uuid,
    raw: &str,
    responsible: &str,
) -> String {
    store
        .insert_agent_key(agent_id, company_id, "t", &hash_agent_key(raw), responsible)
        .await
        .expect("agent key");
    raw.to_owned()
}

/// Session-board fixture: a real user + active membership +
/// live session. Returns (raw token, user id).
async fn session_user(
    store: &paperclip_db::Store,
    company_id: Uuid,
    name: &str,
    email: &str,
    member: bool,
) -> (String, Uuid) {
    let user = store
        .create_user(name, email, Some("fake-password-hash"))
        .await
        .expect("user");
    if member {
        store
            .ensure_membership(company_id, "user", &user.id.to_string(), Some("admin"))
            .await
            .expect("membership");
    }
    let raw = format!("session-{email}");
    store
        .create_session(
            user.id,
            &sha256_hex(&raw),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("session");
    (raw, user.id)
}

async fn endpoint(
    store: &paperclip_db::Store,
    company_id: Uuid,
    provider: &str,
    agent_id: Uuid,
) -> paperclip_db::ChatEndpointRow {
    store
        .create_chat_endpoint(company_id, provider, agent_id, None, None, None, None, None)
        .await
        .expect("endpoint")
}

/// Move an endpoint into the finish-ready `verifying` posture
/// (account id / webhook stamp / test stamp per flags).
async fn prepare_verifying(
    store: &paperclip_db::Store,
    ep: &paperclip_db::ChatEndpointRow,
    account: bool,
    verified: bool,
    test_started: bool,
) -> paperclip_db::ChatEndpointRow {
    let mut patch = paperclip_db::ChatEndpointUpdate {
        status: Some("verifying".to_owned()),
        stamp_webhook_verified_at: verified,
        stamp_test_started_at: test_started,
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    if account {
        patch.provider_account_id = Some(Some("T-fake-account".to_owned()));
    }
    store
        .update_chat_endpoint(ep.id, &patch)
        .await
        .expect("prepare verifying")
}

async fn principal(
    store: &paperclip_db::Store,
    company_id: Uuid,
    provider: &str,
    external_id: &str,
) -> paperclip_db::ChatExternalPrincipalRow {
    store
        .upsert_chat_external_principal(
            company_id,
            provider,
            Some("T-fake-account"),
            external_id,
            "user",
            None,
            None,
            false,
        )
        .await
        .expect("principal")
}

async fn link_principal(
    store: &paperclip_db::Store,
    company_id: Uuid,
    endpoint_id: Uuid,
    principal_id: Uuid,
    user_id: Uuid,
) {
    let hash = "b".repeat(64);
    let intent = store
        .create_link_intent(
            company_id,
            endpoint_id,
            principal_id,
            &hash,
            "2999-01-01T00:00:00.000Z",
        )
        .await
        .expect("intent");
    store
        .confirm_identity_link(
            intent.id,
            &hash,
            &user_id.to_string(),
            "2026-01-01T00:00:00.000Z",
        )
        .await
        .expect("confirm")
        .expect("linked");
}

async fn delivery_at(
    store: &paperclip_db::Store,
    company_id: Uuid,
    endpoint_id: Uuid,
    provider_event_id: &str,
    event_kind: &str,
    principal_id: Option<Uuid>,
    created_at: &str,
) {
    let (delivery, inserted) = store
        .insert_chat_delivery(
            company_id,
            endpoint_id,
            provider_event_id,
            provider_event_id,
            event_kind,
            &json!({"text": "hi"}),
        )
        .await
        .expect("delivery insert");
    assert!(inserted);
    let delivery_id = Uuid::parse_str(delivery["id"].as_str().expect("delivery id")).expect("uuid");
    if let Some(principal_id) = principal_id {
        store
            .set_chat_delivery_principal(delivery_id, principal_id)
            .await
            .expect("stamp principal");
    }
    sqlx::query("UPDATE chat_deliveries SET created_at = ?, received_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(created_at)
        .bind(delivery_id.to_string())
        .execute(store.pool())
        .await
        .expect("backdate delivery");
}

const SINCE: &str = "2026-12-09T10:00:00.000Z";

async fn stamp_test_started_at(store: &paperclip_db::Store, endpoint_id: Uuid, at: &str) {
    sqlx::query("UPDATE chat_endpoints SET test_started_at = ? WHERE id = ?")
        .bind(at)
        .bind(endpoint_id.to_string())
        .execute(store.pool())
        .await
        .expect("stamp test_started_at");
}

#[tokio::test]
async fn finish_happy_path_persists_and_clears_stamp() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, user_id) =
        session_user(&store, company_id, "Alice", "alice@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    let ep = prepare_verifying(&store, &ep, true, true, true).await;
    assert!(ep.test_started_at.is_some());
    let person = principal(&store, company_id, "slack", "U-alice").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;

    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "active");
    assert_eq!(body["setup"]["step"], "complete");
    assert_eq!(body["setup"]["testStartedAt"], Value::Null);
    assert_eq!(
        body["healthMessage"],
        "Connected; conversation test optional"
    );
    assert!(body["activatedAt"].is_string(), "{body}");

    let row = store.get_chat_endpoint(ep.id).await.expect("read back");
    assert_eq!(row.status, "active");
    assert_eq!(row.setup_step, "complete");
    assert_eq!(row.test_started_at, None);
    assert!(row.activated_at.is_some());
    assert_eq!(
        row.health_message.as_deref(),
        Some("Connected; conversation test optional")
    );
}

#[tokio::test]
async fn finish_not_testing_409() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Bob", "bob@example.com", true).await;
    // Fresh endpoint: status `draft`, never entered `verifying`.
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "This connection is not waiting for a setup test"
    );
    assert_eq!(body["code"], "chat_endpoint_not_testing");
    let row = store.get_chat_endpoint(ep.id).await.expect("read back");
    assert_eq!(row.status, "draft");
}

#[tokio::test]
async fn finish_speko_always_409() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Carol", "carol@example.com", true).await;
    let ep = endpoint(&store, company_id, "speko", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "Verify the Speko connection before finishing setup"
    );
}

#[tokio::test]
async fn finish_slack_unverified_409() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Dan", "dan@example.com", true).await;
    // No provider account id.
    let ep1 = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep1, false, true, true).await;
    // Account id but no webhook-verified stamp.
    let ep2 = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep2, true, false, true).await;
    for ep in [&ep1, &ep2] {
        let (status, body) = send_session(
            app.clone(),
            "POST",
            &format!("/api/chat-endpoints/{}/finish", ep.id),
            &token,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Verify the connection before finishing setup"
        );
    }
}

#[tokio::test]
async fn finish_slack_unlinked_403() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Erin", "erin@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "Connect your account before finishing setup");
    let row = store.get_chat_endpoint(ep.id).await.expect("read back");
    assert_eq!(row.status, "verifying");
}

#[tokio::test]
async fn finish_other_provider_409() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, user_id) = session_user(&store, company_id, "Fred", "fred@example.com", true).await;
    let ep = endpoint(&store, company_id, "discord", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let person = principal(&store, company_id, "discord", "U-fred").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "Verify the connection before finishing setup"
    );
}

#[tokio::test]
async fn finish_nil_board_400() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (_token, user_id) =
        session_user(&store, company_id, "Gina", "gina@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let person = principal(&store, company_id, "slack", "U-gina").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;
    // No credentials: the implicit local board (nil user) passes
    // board-or-assigned, then answers the signed-in 400 verbatim.
    let (status, body) = send_json(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "A signed-in Paperclip user is required");
    let row = store.get_chat_endpoint(ep.id).await.expect("read back");
    assert_eq!(row.status, "verifying");
}

#[tokio::test]
async fn finish_assigned_agent_400() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (_token, user_id) =
        session_user(&store, company_id, "Hank", "hank@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let person = principal(&store, company_id, "slack", "U-hank").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;
    let key = agent_key(
        &store,
        agent_id,
        company_id,
        "fake-agent-key-1",
        "hank@example.com",
    )
    .await;
    let (status, body) = send_agent(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "A signed-in Paperclip user is required");
}

#[tokio::test]
async fn finish_unassigned_agent_403() {
    let (state, store, company_id, agent_id) = seeded().await;
    let other = store
        .create_agent(
            company_id,
            "Other",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("other agent");
    let app = router(state);
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let key = agent_key(
        &store,
        other.id,
        company_id,
        "fake-agent-key-2",
        "ivy@example.com",
    )
    .await;
    let (status, body) = send_agent(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        "only the board or the assigned agent may do this"
    );
}

#[tokio::test]
async fn finish_unknown_endpoint_404() {
    let (state, store, company_id, _agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Jade", "jade@example.com", true).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", Uuid::new_v4()),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn finish_cross_company_404() {
    let (state, store, company_id, agent_id) = seeded().await;
    let other_company = store
        .create_company("Other Co", "OTH")
        .await
        .expect("other company");
    let app = router(state);
    let (token, _user) =
        session_user(&store, other_company.id, "Kyle", "kyle@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    let (status, body) = send_session(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/finish", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn configure_stamps_test_started_at() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    assert_eq!(ep.test_started_at, None);
    let (status, body) = send_json(
        app,
        "POST",
        &format!("/api/chat-endpoints/{}/setup", ep.id),
        json!({ "action": "configure" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stamped = body["setup"]["testStartedAt"]
        .as_str()
        .expect("stamp in body");
    assert!(!stamped.is_empty());
    let row = store.get_chat_endpoint(ep.id).await.expect("read back");
    assert_eq!(row.test_started_at.as_deref(), Some(stamped));
}

#[tokio::test]
async fn test_status_no_stamp_null_and_no_store() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, user_id) = session_user(&store, company_id, "Liam", "liam@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    let person = principal(&store, company_id, "slack", "U-liam").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;
    // A qualifying delivery exists, but no test is in flight.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvLiam1",
        "message",
        Some(person.id),
        SINCE,
    )
    .await;
    let req = request("GET", &format!("/api/chat-endpoints/{}/test-status", ep.id))
        .header("cookie", format!("pc_session={token}"))
        .body(Body::empty())
        .expect("request body");
    let (status, headers, bytes) = send_raw(app, req).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body: Value = serde_json::from_slice(&bytes).expect("json body");
    assert_eq!(body, json!({ "messageReceivedAt": Value::Null }));
}

#[tokio::test]
async fn test_status_unlinked_null() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Mia", "mia@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    stamp_test_started_at(&store, ep.id, SINCE).await;
    // Qualifying delivery, but from a principal never linked
    // to the signed-in user.
    let person = principal(&store, company_id, "slack", "U-stranger").await;
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvMia1",
        "message",
        Some(person.id),
        SINCE,
    )
    .await;
    let (status, body) = send_session(
        app,
        "GET",
        &format!("/api/chat-endpoints/{}/test-status", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "messageReceivedAt": Value::Null }));
}

#[tokio::test]
async fn test_status_earliest_qualifying() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, user_id) = session_user(&store, company_id, "Noah", "noah@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    stamp_test_started_at(&store, ep.id, SINCE).await;
    let person = principal(&store, company_id, "slack", "U-noah").await;
    link_principal(&store, company_id, ep.id, person.id, user_id).await;
    // Before the stamp: excluded.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvBefore",
        "message",
        Some(person.id),
        "2026-12-09T09:00:00.000Z",
    )
    .await;
    // Wrong kind after the stamp: excluded.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvEdit",
        "edit",
        Some(person.id),
        "2026-12-09T10:00:01.000Z",
    )
    .await;
    // Boundary mention exactly at the stamp: the winner.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvAtSince",
        "mention",
        Some(person.id),
        SINCE,
    )
    .await;
    // Later qualifying message: not earliest.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvLater",
        "message",
        Some(person.id),
        "2026-12-09T11:00:00.000Z",
    )
    .await;
    let (status, body) = send_session(
        app,
        "GET",
        &format!("/api/chat-endpoints/{}/test-status", ep.id),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "messageReceivedAt": SINCE }));
}

#[tokio::test]
async fn test_status_nil_board_400() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    stamp_test_started_at(&store, ep.id, SINCE).await;
    let (status, body) = send_get(app, &format!("/api/chat-endpoints/{}/test-status", ep.id)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "A signed-in Paperclip user is required");
}

#[tokio::test]
async fn test_status_agent_400() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    stamp_test_started_at(&store, ep.id, SINCE).await;
    let key = agent_key(
        &store,
        agent_id,
        company_id,
        "fake-agent-key-3",
        "olga@example.com",
    )
    .await;
    let (status, body) = send_agent(
        app,
        "GET",
        &format!("/api/chat-endpoints/{}/test-status", ep.id),
        &key,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "A signed-in Paperclip user is required");
}

#[tokio::test]
async fn test_status_unknown_endpoint_404() {
    let (state, store, company_id, _agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Paul", "paul@example.com", true).await;
    let (status, body) = send_session(
        app,
        "GET",
        &format!("/api/chat-endpoints/{}/test-status", Uuid::new_v4()),
        &token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn deferred_lifecycle_routes_stay_404() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app = router(state);
    let (token, _user) = session_user(&store, company_id, "Quinn", "quinn@example.com", true).await;
    let ep = endpoint(&store, company_id, "slack", agent_id).await;
    prepare_verifying(&store, &ep, true, true, true).await;
    for (method, uri) in [
        ("POST", format!("/api/chat-endpoints/{}/test", ep.id)),
        ("GET", format!("/api/chat-endpoints/{}/activity", ep.id)),
        (
            "POST",
            format!(
                "/api/chat-endpoints/{}/actions/{}/resolve",
                ep.id,
                Uuid::new_v4()
            ),
        ),
    ] {
        let (status, _body) = send_session(app.clone(), method, &uri, &token, None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
}
