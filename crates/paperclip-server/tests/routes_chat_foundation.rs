//! Chat foundation route tests (Phase 23 E1): resources
//! GET/PUT, principals list, identity-link lifecycle
//! (intent/confirm/preview/revoke/request-access), ingress
//! principal upsert, and the links-not-consulted-at-ingress
//! proof. Oneshot + in-memory store only; fake fixtures only,
//! no provider call is ever made.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::routes_chat::routes;
use serde_json::{Value, json};
use sha2::Sha256;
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

async fn slack_endpoint(
    store: &paperclip_db::Store,
    company_id: Uuid,
    agent_id: Uuid,
) -> paperclip_db::ChatEndpointRow {
    store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint")
}

#[allow(clippy::too_many_arguments)]
async fn seed_resource(
    store: &paperclip_db::Store,
    company_id: Uuid,
    endpoint_id: Uuid,
    resource_type: &str,
    provider_id: &str,
    label: &str,
    availability: &str,
    enabled: bool,
) -> paperclip_db::ChatEndpointResourceRow {
    store
        .create_chat_endpoint_resource(
            company_id,
            endpoint_id,
            resource_type,
            provider_id,
            None,
            label,
            None,
            None,
            availability,
            enabled,
            None,
            &json!({}),
        )
        .await
        .expect("resource")
}

#[allow(clippy::too_many_arguments)]
async fn seed_principal(
    store: &paperclip_db::Store,
    company_id: Uuid,
    provider: &str,
    external_id: &str,
    kind: &str,
    display_name: Option<&str>,
    handle: Option<&str>,
    is_bot: bool,
) -> paperclip_db::ChatExternalPrincipalRow {
    store
        .upsert_chat_external_principal(
            company_id,
            provider,
            None,
            external_id,
            kind,
            display_name,
            handle,
            is_bot,
        )
        .await
        .expect("principal")
}

fn hmac_hex(secret: &str, parts: &[&[u8]]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    for part in parts {
        mac.update(part);
    }
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn slack_sig(secret: &str, ts: &str, body: &[u8]) -> String {
    format!(
        "v0={}",
        hmac_hex(secret, &[b"v0:", ts.as_bytes(), b":", body])
    )
}

fn now_ts() -> String {
    paperclip_domain::now().unix_timestamp().to_string()
}

async fn make_secret(
    state: &AppState,
    store: &paperclip_db::Store,
    company_id: Uuid,
    name: &str,
    plaintext: &str,
) -> Uuid {
    let ciphertext = paperclip_server::services::secrets::global_provider(&state.config)
        .expect("provider")
        .encrypt(&company_id.to_string(), plaintext)
        .expect("encrypt");
    store
        .create_secret(company_id, name, "company", &ciphertext, Some("user-1"))
        .await
        .expect("secret row")
}

async fn slack_post(
    router: &axum::Router,
    public_id: &str,
    secret: &str,
    body: &[u8],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let ts = now_ts();
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/slack"))
        .header("x-slack-request-timestamp", &ts)
        .header("x-slack-signature", slack_sig(secret, &ts, body))
        .body(Body::from(body.to_vec()))
        .expect("request");
    send_raw(router.clone(), req).await
}

fn slack_message_event(event_id: &str, ts: &str, text: &str) -> Vec<u8> {
    json!({
        "type": "event_callback",
        "team_id": "T123",
        "event": {
            "type": "message",
            "user": "U100",
            "channel": "C100",
            "ts": ts,
            "text": format!("<@B999> {text}"),
            "event_id": event_id,
        },
    })
    .to_string()
    .into_bytes()
}

/// Activated Slack endpoint wired for ingress (signing secret
/// bound, verified active, mention gate off per the Phase 13
/// pin). Returns (endpoint row, public_id).
async fn ingress_endpoint(
    router: &axum::Router,
    state: &AppState,
    store: &paperclip_db::Store,
    company_id: Uuid,
    agent_id: Uuid,
) -> (paperclip_db::ChatEndpointRow, String) {
    let secret_id = make_secret(
        state,
        store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let endpoint = store
        .create_chat_endpoint(
            company_id,
            "slack",
            agent_id,
            None,
            None,
            Some(secret_id),
            None,
            None,
        )
        .await
        .expect("endpoint");
    let challenge = json!({
        "type": "url_verification",
        "challenge": "test-challenge-123",
        "team_id": "T123",
    })
    .to_string();
    let (status, _, bytes) = slack_post(
        router,
        &endpoint.public_id,
        "slack-test-secret",
        challenge.as_bytes(),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, _) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{}/setup", endpoint.id),
        json!({ "action": "verify" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send_json(
        router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{}", endpoint.id),
        json!({ "requireAtMention": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let patch = paperclip_db::ChatEndpointUpdate {
        bot_external_id: Some(Some("B999".to_owned())),
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    store
        .update_chat_endpoint(endpoint.id, &patch)
        .await
        .expect("patch");
    let public_id = endpoint.public_id.clone();
    (endpoint, public_id)
}

#[tokio::test]
async fn r1_resources_get_empty_and_seeded_ordered() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;

    let (status, body) = send_get(
        app_router.clone(),
        &format!("/api/chat-endpoints/{}/resources", endpoint.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));

    seed_resource(
        &store,
        company_id,
        endpoint.id,
        "channel",
        "C2",
        "Beta",
        "available",
        false,
    )
    .await;
    seed_resource(
        &store,
        company_id,
        endpoint.id,
        "channel",
        "C1",
        "Alpha",
        "available",
        true,
    )
    .await;
    seed_resource(
        &store,
        company_id,
        endpoint.id,
        "direct_message",
        "D1",
        "AAA-dm",
        "available",
        true,
    )
    .await;

    let (status, body) = send_get(
        app_router.clone(),
        &format!("/api/chat-endpoints/{}/resources", endpoint.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    assert_eq!(rows.len(), 2, "{body}");
    assert_eq!(rows[0]["label"], "Alpha");
    assert_eq!(rows[0]["type"], "channel");
    assert_eq!(rows[0]["providerResourceId"], "C1");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(rows[0]["availability"], "available");
    assert_eq!(rows[0]["companyId"], company_id.to_string());
    assert_eq!(rows[0]["endpointId"], endpoint.id.to_string());
    assert_eq!(rows[0]["executionDefaults"], Value::Null);
    assert_eq!(rows[0]["metadata"], json!({}));
    assert_eq!(rows[1]["label"], "Beta");
    assert_eq!(rows[1]["enabled"], false);
}

#[tokio::test]
async fn r2_resources_put_netting_and_fences() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;
    let alpha = seed_resource(
        &store,
        company_id,
        endpoint.id,
        "channel",
        "C1",
        "Alpha",
        "available",
        false,
    )
    .await;
    let gone = seed_resource(
        &store,
        company_id,
        endpoint.id,
        "channel",
        "C9",
        "Gone",
        "removed",
        false,
    )
    .await;
    let uri = format!("/api/chat-endpoints/{}/resources", endpoint.id);
    let project = Uuid::new_v4();

    // Happy: toggle enabled + write execution defaults.
    let (status, body) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": alpha.id.to_string(), "enabled": true, "executionDefaults": { "projectId": project.to_string() } }] }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    assert_eq!(rows[0]["enabled"], true);
    assert_eq!(
        rows[0]["executionDefaults"]["projectId"],
        project.to_string()
    );

    // Empty array: 200 current list, zero writes.
    let (status, body) =
        send_json(app_router.clone(), "PUT", &uri, json!({ "resources": [] })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 2);

    // Foreign id: 422 exact, zero writes.
    let foreign = Uuid::new_v4();
    let (status, body) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": foreign.to_string(), "enabled": false }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "Every resource must belong to this endpoint");

    // Enabling an unavailable row: 409 exact, zero writes.
    let (status, body) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": gone.id.to_string(), "enabled": true }] }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "A destination must still be available from the provider before it can be enabled"
    );
    let stored = store
        .list_chat_endpoint_resources(endpoint.id)
        .await
        .expect("rows");
    assert!(stored.iter().all(|row| row.id != gone.id || !row.enabled));
    assert!(
        stored
            .iter()
            .find(|row| row.id == alpha.id)
            .is_some_and(|row| row.enabled)
    );

    // Malformed entry / unknown key / >500 entries: 422, zero writes.
    let (status, _) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": alpha.id.to_string(), "enabled": "yes" }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": alpha.id.to_string(), "bogus": 1 }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": [{ "id": alpha.id.to_string(), "executionDefaults": { "projectId": "not-a-uuid" } }] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let many: Vec<Value> = (0..501)
        .map(|_| json!({ "id": alpha.id.to_string() }))
        .collect();
    let (status, _) = send_json(
        app_router.clone(),
        "PUT",
        &uri,
        json!({ "resources": many }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Assigned agent (board-only route): 403. Wrong company: 404.
    agent_key(&store, agent_id, company_id, "agent-key-alpha", "user-1").await;
    let (status, _) = send_agent(
        app_router.clone(),
        "PUT",
        &uri,
        "agent-key-alpha",
        Some(json!({ "resources": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let other_company = store.create_company("Other", "OTH").await.expect("company");
    let (other_token, _) = session_user(
        &store,
        other_company.id,
        "Outsider",
        "outsider@example.com",
        true,
    )
    .await;
    let (status, _) = send_session(
        app_router.clone(),
        "PUT",
        &uri,
        &other_token,
        Some(json!({ "resources": [] })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn r3_principals_list_pending_linked_and_github_fields() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;
    let principal = seed_principal(
        &store,
        company_id,
        "slack",
        "U100",
        "user",
        None,
        Some("alice"),
        false,
    )
    .await;
    let uri = format!("/api/chat-endpoints/{}/principals", endpoint.id);

    let (status, body) = send_get(app_router.clone(), &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], principal.id.to_string());
    assert_eq!(rows[0]["principalId"], principal.id.to_string());
    assert_eq!(rows[0]["externalLabel"], "alice");
    assert_eq!(rows[0]["externalDetail"], "@alice");
    assert_eq!(rows[0]["paperclipUserId"], Value::Null);
    assert_eq!(rows[0]["paperclipUserLabel"], Value::Null);
    assert_eq!(rows[0]["status"], "pending");
    assert_eq!(rows[0]["lastConnectAt"], Value::Null);
    assert!(rows[0].get("githubUserId").is_none());

    // Link the principal to a board user (store-seeded confirm),
    // then the list shows the linked row with the user label.
    let (_token, user_id) = session_user(
        &store,
        company_id,
        "Alice Human",
        "alice.h@example.com",
        true,
    )
    .await;
    let hash = "a".repeat(64);
    let intent = store
        .create_link_intent(
            company_id,
            endpoint.id,
            principal.id,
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
    let (status, body) = send_get(app_router.clone(), &uri).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    assert_eq!(rows[0]["id"], intent.id.to_string());
    assert_eq!(rows[0]["status"], "linked");
    assert_eq!(rows[0]["paperclipUserId"], user_id.to_string());
    assert_eq!(rows[0]["paperclipUserLabel"], "Alice Human");

    // GitHub endpoint rows carry the verbatim github fields.
    let gh_endpoint = store
        .create_chat_endpoint(company_id, "github", agent_id, None, None, None, None, None)
        .await
        .expect("github endpoint");
    seed_principal(
        &store,
        company_id,
        "github",
        "octocat",
        "user",
        None,
        Some("octocat"),
        false,
    )
    .await;
    let (status, body) = send_get(
        app_router.clone(),
        &format!("/api/chat-endpoints/{}/principals", gh_endpoint.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["githubUserId"], "octocat");
    assert_eq!(rows[0]["githubLogin"], "octocat");
}

#[tokio::test]
async fn r4_ingress_upserts_principal_and_stamps_delivery() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let (endpoint, public_id) =
        ingress_endpoint(&app_router, &state, &store, company_id, agent_id).await;

    let first = slack_message_event("EvF1", "111.1", "hello agent");
    let (status, _, bytes) = slack_post(&app_router, &public_id, "slack-test-secret", &first).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    let issue_id =
        Uuid::parse_str(admitted["issueId"].as_str().expect("issueId")).expect("issue uuid");

    // One principal row with exact key fields (endpoint has no
    // provider account bound, so the account canonicalizes to
    // "unknown" store-side).
    let principals = store
        .list_chat_external_principals(company_id, "slack", None)
        .await
        .expect("principals");
    assert_eq!(principals.len(), 1);
    let principal = &principals[0];
    assert_eq!(principal.provider, "slack");
    assert_eq!(principal.provider_account_id, "unknown");
    assert_eq!(principal.external_id, "U100");
    assert_eq!(principal.kind, "user");
    assert_eq!(principal.display_name, None);
    assert_eq!(principal.handle, None);
    assert!(!principal.is_bot);
    assert!(principal.last_seen_at.is_some());

    // The delivery is stamped with the principal id.
    let stamped: Option<String> =
        sqlx::query_scalar("SELECT principal_id FROM chat_deliveries WHERE endpoint_id = ?")
            .bind(endpoint.id.to_string())
            .fetch_optional(store.pool())
            .await
            .expect("delivery row")
            .expect("one delivery");
    assert_eq!(stamped.as_deref(), Some(principal.id.to_string().as_str()));

    // Comment author unchanged.
    let comments = store.list_comments(issue_id).await.expect("comments");
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["authorUserId"], "chat:slack:U100");

    // Same sender again: still one principal row.
    let second = slack_message_event("EvF2", "111.2", "hello again");
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &second).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let principals = store
        .list_chat_external_principals(company_id, "slack", None)
        .await
        .expect("principals");
    assert_eq!(principals.len(), 1);
    assert_eq!(principals[0].id, principal.id);
}

#[tokio::test]
async fn r5_a_linked_person_writes_as_themself() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let (endpoint, public_id) =
        ingress_endpoint(&app_router, &state, &store, company_id, agent_id).await;

    // Admit one message so the sender principal exists, then link
    // that principal to a board user through the store ops.
    let first = slack_message_event("EvL1", "111.1", "hello agent");
    let (status, _, bytes) = slack_post(&app_router, &public_id, "slack-test-secret", &first).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    let issue_id =
        Uuid::parse_str(admitted["issueId"].as_str().expect("issueId")).expect("issue uuid");
    let principal = store
        .list_chat_external_principals(company_id, "slack", None)
        .await
        .expect("principals")[0]
        .clone();
    let (_token, user_id) = session_user(
        &store,
        company_id,
        "Linked Human",
        "linked@example.com",
        true,
    )
    .await;
    let hash = "b".repeat(64);
    let intent = store
        .create_link_intent(
            company_id,
            endpoint.id,
            principal.id,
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

    // From then on they write as that person, and their word counts.
    let second = slack_message_event("EvL2", "111.2", "linked sender again");
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &second).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let second_admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    let second_issue_id =
        Uuid::parse_str(second_admitted["issueId"].as_str().expect("issueId")).expect("issue uuid");
    assert_ne!(second_issue_id, issue_id, "new thread opens a new issue");
    let comments = store
        .list_comments(second_issue_id)
        .await
        .expect("comments");
    assert_eq!(comments.len(), 1);
    let latest = &comments[0];
    assert_eq!(latest["authorUserId"], user_id.to_string());
    assert_eq!(latest["sourceTrust"], Value::Null);
    let task = store.get_issue(second_issue_id).await.expect("task");
    assert_eq!(task.title, "Chat C100: linked sender again");
}

/// Extract the token from a link-intent 201 body and assert the
/// stored hash/expiry shape store-side.
fn intent_token(body: &Value) -> String {
    let url = body["confirmationUrl"].as_str().expect("confirmationUrl");
    let token = url
        .strip_prefix("/chat-identity/confirm?token=")
        .expect("relative confirmation url");
    assert!((32..=4096).contains(&token.chars().count()), "{token}");
    token.to_owned()
}

#[tokio::test]
async fn r6_link_intent_happy_bot_unknown_bad_ttl_and_relink_conflict() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;
    let human = seed_principal(
        &store, company_id, "slack", "U100", "user", None, None, false,
    )
    .await;
    let bot = seed_principal(&store, company_id, "slack", "B100", "bot", None, None, true).await;
    let intent_uri = |principal_id: Uuid| {
        format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            endpoint.id, principal_id
        )
    };

    let (status, body) =
        send_json(app_router.clone(), "POST", &intent_uri(human.id), json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = intent_token(&body);
    let stored = store
        .get_chat_identity_link(company_id, endpoint.id, human.id)
        .await
        .expect("link row")
        .expect("pending link");
    assert_eq!(stored.status, "pending");
    assert_eq!(
        stored.confirmation_token_hash.as_deref(),
        Some(sha256_hex(&token).as_str())
    );
    assert!(stored.expires_at.is_some());
    assert!(body["expiresAt"].as_str().is_some_and(|e| e.ends_with('Z')));

    // Bot principal: 422 exact.
    let (status, body) =
        send_json(app_router.clone(), "POST", &intent_uri(bot.id), json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "Only a human external identity can be linked"
    );

    // Unknown principal: 404 exact.
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &intent_uri(Uuid::new_v4()),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "External identity not found");

    // Bad TTL: 422, still exactly one link row (for human).
    let (status, _) = send_json(
        app_router.clone(),
        "POST",
        &intent_uri(human.id),
        json!({ "expiresInSeconds": 60 }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let links = store
        .list_chat_identity_links_for_endpoint(endpoint.id)
        .await
        .expect("links");
    assert_eq!(links.len(), 1);
    assert_eq!(
        links[0].confirmation_token_hash.as_deref(),
        Some(sha256_hex(&token).as_str())
    );

    // Re-intent after linking: 409 exact.
    let (_token, user_id) =
        session_user(&store, company_id, "Linker", "linker@example.com", true).await;
    let hash = stored.confirmation_token_hash.expect("hash");
    store
        .confirm_identity_link(
            stored.id,
            &hash,
            &user_id.to_string(),
            "2026-01-01T00:00:00.000Z",
        )
        .await
        .expect("confirm")
        .expect("linked");
    let (status, body) =
        send_json(app_router.clone(), "POST", &intent_uri(human.id), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], "This external identity is already linked");
}

#[tokio::test]
async fn r7_confirm_lifecycle_preview_replay_expiry_and_gates() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    // Endpoint must be active/verifying for confirm+preview.
    let endpoint = store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint");
    let patch = paperclip_db::ChatEndpointUpdate {
        status: Some("active".to_owned()),
        ..Default::default()
    };
    store
        .update_chat_endpoint(endpoint.id, &patch)
        .await
        .expect("activate");
    let principal = seed_principal(
        &store,
        company_id,
        "slack",
        "U100",
        "user",
        Some("Alice Ext"),
        Some("alice"),
        false,
    )
    .await;
    let (member_token, member_id) =
        session_user(&store, company_id, "Member", "member@example.com", true).await;
    let (outsider_token, _outsider_id) = session_user(
        &store,
        company_id,
        "Outsider",
        "outsider2@example.com",
        false,
    )
    .await;

    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            endpoint.id, principal.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = intent_token(&body);

    // Preview as member: 200 fields + no-store.
    let preview_uri = format!("/api/chat-identity-links/preview?token={token}");
    let req = request("GET", &preview_uri)
        .header("cookie", format!("pc_session={member_token}"))
        .body(Body::empty())
        .expect("request");
    let (status, headers, bytes) = send_raw(app_router.clone(), req).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        headers.get("cache-control").map(|v| v.to_str().unwrap()),
        Some("no-store")
    );
    let preview: Value = serde_json::from_slice(&bytes).expect("preview json");
    assert_eq!(preview["selfService"], false);
    assert_eq!(preview["canConfirm"], true);
    assert_eq!(preview["endpointId"], endpoint.id.to_string());
    assert_eq!(preview["companyId"], company_id.to_string());
    assert_eq!(preview["companyName"], "Acme");
    assert_eq!(preview["companyPrefix"], "ACM");
    assert_eq!(preview["provider"], "slack");
    assert_eq!(preview["externalLabel"], "Alice Ext");
    assert_eq!(preview["externalDetail"], "@alice");
    assert!(preview["expiresAt"].as_str().is_some());

    let (viewer_token, viewer_id) =
        session_user(&store, company_id, "Viewer", "viewer@example.com", false).await;
    store
        .ensure_membership(company_id, "user", &viewer_id.to_string(), Some("viewer"))
        .await
        .expect("viewer membership");
    let (status, preview) =
        send_session(app_router.clone(), "GET", &preview_uri, &viewer_token, None).await;
    assert_eq!(status, StatusCode::OK, "{preview}");
    assert_eq!(preview["canConfirm"], false);

    // Preview as non-member: same 404 as an invalid token.
    let (status, body) = send_session(
        app_router.clone(),
        "GET",
        &preview_uri,
        &outsider_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Identity-link request not found");

    // Confirm as non-member: same result as an invalid token.
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &outsider_token,
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "This identity-link request is invalid or expired"
    );

    // Confirm as agent actor: 403.
    agent_key(&store, agent_id, company_id, "agent-key-r7", "user-1").await;
    let (status, _) = send_agent(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        "agent-key-r7",
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Tampered token: 422 confirm / 404 preview.
    let tampered = format!("{}x", &token[..token.len() - 1]);
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member_token,
        Some(json!({ "token": tampered })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "This identity-link request is invalid or expired"
    );
    let (status, _) = send_session(
        app_router.clone(),
        "GET",
        &format!("/api/chat-identity-links/preview?token={}", "z".repeat(43)),
        &member_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Happy confirm.
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member_token,
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], true);
    assert_eq!(body["endpointId"], endpoint.id.to_string());
    let stored = store
        .get_chat_identity_link(company_id, endpoint.id, principal.id)
        .await
        .expect("link row")
        .expect("linked row");
    assert_eq!(stored.status, "linked");
    assert_eq!(
        stored.paperclip_user_id.as_deref(),
        Some(member_id.to_string().as_str())
    );
    assert_eq!(stored.confirmation_token_hash, None);
    assert!(stored.confirmed_at.is_some());

    // Replay: the hash was cleared on confirm, so the pending
    // lookup misses and pin 3 answers 422 invalid/expired (the
    // 409 consumed string is the CAS-miss race outcome only).
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member_token,
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "This identity-link request is invalid or expired"
    );

    // Expired token: fresh intent, backdate expiry, confirm 422.
    let bot_principal = seed_principal(
        &store, company_id, "slack", "U200", "user", None, None, false,
    )
    .await;
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            endpoint.id, bot_principal.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let fresh = intent_token(&body);
    sqlx::query("UPDATE chat_identity_links SET expires_at = '2000-01-01T00:00:00.000Z' WHERE principal_id = ?")
        .bind(bot_principal.id.to_string())
        .execute(store.pool())
        .await
        .expect("backdate expiry");
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member_token,
        Some(json!({ "token": fresh })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "This identity-link request is invalid or expired"
    );
}

#[tokio::test]
async fn r8_revoke_link_lifecycle() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;
    let principal = seed_principal(
        &store, company_id, "slack", "U100", "user", None, None, false,
    )
    .await;
    let never_linked = seed_principal(
        &store, company_id, "slack", "U300", "user", None, None, false,
    )
    .await;
    let (_token, user_id) =
        session_user(&store, company_id, "Revoke Lab", "revoke@example.com", true).await;
    let hash = "c".repeat(64);
    let intent = store
        .create_link_intent(
            company_id,
            endpoint.id,
            principal.id,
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

    let delete_uri = format!(
        "/api/chat-endpoints/{}/principals/{}/link",
        endpoint.id, principal.id
    );
    let req = request("DELETE", &delete_uri)
        .body(Body::empty())
        .expect("request");
    let (status, _, bytes) = send_raw(app_router.clone(), req).await;
    assert_eq!(
        status,
        StatusCode::NO_CONTENT,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(bytes.is_empty());

    let stored = store
        .get_chat_identity_link(company_id, endpoint.id, principal.id)
        .await
        .expect("link row")
        .expect("revoked row");
    assert_eq!(stored.status, "revoked");
    assert_eq!(stored.paperclip_user_id, None);
    assert_eq!(stored.confirmation_token_hash, None);
    assert!(stored.revoked_at.is_some());

    let (status, body) = send_get(
        app_router.clone(),
        &format!("/api/chat-endpoints/{}/principals", endpoint.id),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("array");
    let row = rows
        .iter()
        .find(|row| row["principalId"] == principal.id.to_string())
        .expect("principal row");
    assert_eq!(row["status"], "revoked");
    assert_eq!(row["paperclipUserId"], Value::Null);
    assert_eq!(row["paperclipUserLabel"], Value::Null);

    // Never-linked principal: 404 exact.
    let (status, body) = send_json(
        app_router.clone(),
        "DELETE",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link",
            endpoint.id, never_linked.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Identity link not found");
}

#[tokio::test]
async fn r9_request_access_always_403_zero_writes() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;
    let principal = seed_principal(
        &store, company_id, "slack", "U100", "user", None, None, false,
    )
    .await;
    let (member_token, _member_id) =
        session_user(&store, company_id, "Member", "member9@example.com", true).await;
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            endpoint.id, principal.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token = intent_token(&body);

    let invites_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invites")
        .fetch_one(store.pool())
        .await
        .expect("invites");
    let joins_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM join_requests")
        .fetch_one(store.pool())
        .await
        .expect("join requests");

    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/request-access",
        &member_token,
        Some(json!({ "token": token })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "This identity link cannot request access");

    let invites_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invites")
        .fetch_one(store.pool())
        .await
        .expect("invites");
    let joins_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM join_requests")
        .fetch_one(store.pool())
        .await
        .expect("join requests");
    assert_eq!(invites_after, invites_before);
    assert_eq!(joins_after, joins_before);

    // Malformed token: 422 before the 403.
    let (status, _) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/request-access",
        &member_token,
        Some(json!({ "token": "short" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn r10_fences_unknown_foreign_and_unauthenticated() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state);
    let endpoint = slack_endpoint(&store, company_id, agent_id).await;

    // Unknown endpoint: 404 on every endpoint-scoped read.
    let unknown = Uuid::new_v4();
    for uri in [
        format!("/api/chat-endpoints/{unknown}/resources"),
        format!("/api/chat-endpoints/{unknown}/principals"),
    ] {
        let (status, _) = send_get(app_router.clone(), &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}");
    }
    let (status, _) = send_json(
        app_router.clone(),
        "PUT",
        &format!("/api/chat-endpoints/{unknown}/resources"),
        json!({ "resources": [] }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Foreign-company endpoint: 404 (no existence oracle).
    let other_company = store.create_company("Other", "OTH").await.expect("company");
    let foreign_agent = store
        .create_agent(
            other_company.id,
            "Foreign",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("foreign agent");
    let foreign_endpoint = slack_endpoint(&store, other_company.id, foreign_agent.id).await;
    // A signed-in member of company one reaches no company-two
    // endpoint (the loopback implicit board is instance-admin
    // and would pass, so the fence is proven as a session user).
    let (home_token, _) =
        session_user(&store, company_id, "Home", "home10@example.com", true).await;
    let (status, _) = send_session(
        app_router.clone(),
        "GET",
        &format!("/api/chat-endpoints/{}/resources", foreign_endpoint.id),
        &home_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_session(
        app_router.clone(),
        "GET",
        &format!("/api/chat-endpoints/{}/principals", foreign_endpoint.id),
        &home_token,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unauthenticated (no peer, no credentials): 401, zero writes.
    let req = request(
        "GET",
        &format!("/api/chat-endpoints/{}/resources", endpoint.id),
    )
    .body(Body::empty())
    .expect("request");
    let response = app_router
        .clone()
        .oneshot(req)
        .await
        .expect("oneshot without peer");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let req = request(
        "GET",
        &format!("/api/chat-endpoints/{}/principals", endpoint.id),
    )
    .body(Body::empty())
    .expect("request");
    let response = app_router.oneshot(req).await.expect("oneshot without peer");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// Phase 23 correctness fix (MEDIUM-1): the different-user
// conflict check must look across endpoints. The pending row
// found by token hash is pending by construction on its own
// endpoint, so a same-endpoint pre-check could never fire and
// two endpoints could link one principal to two users.
#[tokio::test]
async fn r11_confirm_conflict_is_cross_endpoint() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let ep1 = store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint 1");
    store
        .update_chat_endpoint(
            ep1.id,
            &paperclip_db::ChatEndpointUpdate {
                status: Some("active".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("activate 1");
    let ep2 = store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint 2");
    store
        .update_chat_endpoint(
            ep2.id,
            &paperclip_db::ChatEndpointUpdate {
                status: Some("active".to_owned()),
                ..Default::default()
            },
        )
        .await
        .expect("activate 2");
    let principal = seed_principal(
        &store,
        company_id,
        "slack",
        "U300",
        "user",
        Some("Carol Ext"),
        Some("carol"),
        false,
    )
    .await;
    let (member1_token, member1_id) =
        session_user(&store, company_id, "First", "first11@example.com", true).await;
    let (member2_token, _member2_id) =
        session_user(&store, company_id, "Second", "second11@example.com", true).await;

    // Link the principal to member1 via endpoint 1.
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            ep1.id, principal.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token1 = intent_token(&body);
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member1_token,
        Some(json!({ "token": token1 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // A second endpoint mints its own pending intent for the
    // same principal.
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/principals/{}/link-intent",
            ep2.id, principal.id
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let token2 = intent_token(&body);

    // Confirming as a DIFFERENT user via endpoint 2 conflicts
    // 409 (cross-endpoint), and the pending row is untouched.
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member2_token,
        Some(json!({ "token": token2.clone() })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "This provider identity is linked to a different Paperclip account"
    );
    let stored2 = store
        .get_chat_identity_link(company_id, ep2.id, principal.id)
        .await
        .expect("link row 2")
        .expect("pending row 2");
    assert_eq!(stored2.status, "pending");
    assert_eq!(stored2.paperclip_user_id, None);

    // Confirming as the SAME user via endpoint 2 still works.
    let (status, body) = send_session(
        app_router.clone(),
        "POST",
        "/api/chat-identity-links/confirm",
        &member1_token,
        Some(json!({ "token": token2 })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let stored2 = store
        .get_chat_identity_link(company_id, ep2.id, principal.id)
        .await
        .expect("link row 2")
        .expect("linked row 2");
    assert_eq!(stored2.status, "linked");
    assert_eq!(
        stored2.paperclip_user_id.as_deref(),
        Some(member1_id.to_string().as_str())
    );
}
