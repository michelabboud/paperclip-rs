//! Chat routes tests (Phase 12 lane R1 bounded core): endpoint
//! CRUD/setup lifecycle, Slack + GitHub signed ingress with
//! fixture secrets (loopback oneshot only, no live provider
//! calls), deferred-loud provider/publication paths, and the
//! full-app auth exemption for the webhook pair.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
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

fn github_sig(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", hmac_hex(secret, &[body]))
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

async fn create_endpoint(
    router: &axum::Router,
    company_id: Uuid,
    provider: &str,
    agent_id: Uuid,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({
        "provider": provider,
        "assignedAgentId": agent_id.to_string(),
    });
    if let Value::Object(extra_map) = extra {
        body.as_object_mut().expect("object").extend(extra_map);
    }
    send_json(
        router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/chat-endpoints"),
        body,
    )
    .await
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

async fn activate_slack(
    router: &axum::Router,
    endpoint_id: &str,
    public_id: &str,
    secret: &str,
) -> Value {
    let challenge_body = json!({
        "type": "url_verification",
        "challenge": "test-challenge-123",
        "team_id": "T123",
    })
    .to_string();
    let (status, _, bytes) = slack_post(router, public_id, secret, challenge_body.as_bytes()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let value: Value = serde_json::from_slice(&bytes).expect("challenge json");
    assert_eq!(value["challenge"], "test-challenge-123");
    let (status, activated) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "verify" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    assert_eq!(activated["status"], "active");
    activated
}

#[tokio::test]
async fn chat_endpoint_crud_lifecycle() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());

    // Create defaults mirror upstream endpoints.ts reach defaults.
    let (status, created) =
        create_endpoint(&app_router, company_id, "slack", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    assert_eq!(public_id.len(), 64);
    assert_eq!(created["status"], "draft");
    assert_eq!(created["provider"], "slack");
    assert_eq!(created["requireAtMention"], true);
    assert_eq!(created["allowUnlinkedPeople"], false);
    assert_eq!(created["allowGroupChats"], true);
    assert_eq!(created["setup"]["signingSecretConfigured"], false);

    // Rejections: agentmail create, unknown provider, missing agent,
    // foreign agent, deferred slackApp/wizard fields.
    let (status, body) =
        create_endpoint(&app_router, company_id, "agentmail", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) =
        create_endpoint(&app_router, company_id, "myspace", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/chat-endpoints"),
        json!({ "provider": "slack" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let other = store.create_company("Other", "OTH").await.expect("company");
    let foreign = store
        .create_agent(
            other.id,
            "Foreign",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("foreign agent");
    let (status, body) =
        create_endpoint(&app_router, company_id, "slack", foreign.id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = create_endpoint(
        &app_router,
        company_id,
        "slack",
        agent_id,
        json!({ "slackApp": { "appName": "x" } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("deferred loud")),
        "{body}"
    );

    // List + get; missing/malformed ids answer 404.
    let (status, list) = send(
        app_router.clone(),
        request(
            "GET",
            &format!("/api/companies/{company_id}/chat-endpoints"),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().expect("array").len(), 1);
    let (status, _) = send(
        app_router.clone(),
        request("GET", &format!("/api/chat-endpoints/{}", Uuid::new_v4()))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        app_router.clone(),
        request("GET", "/api/chat-endpoints/not-a-uuid")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // PATCH honesty: empty/unknown 422, slack-only instructions.
    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({ "bogus": true }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, patched) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({
            "communicationInstructions": "Be concise.",
            "allowDirectMessages": false,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["communicationInstructions"], "Be concise.");
    assert_eq!(patched["allowDirectMessages"], false);

    // Secret binding never echoes plaintext/ciphertext.
    let secret_id = make_secret(
        &state,
        &store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, patched) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({ "signingSecretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["setup"]["signingSecretConfigured"], true);
    let rendered = patched.to_string();
    assert!(!rendered.contains("slack-test-secret"), "{patched}");
    assert!(!rendered.contains("ciphertext"), "{patched}");

    // Foreign-company secret id -> 422.
    let foreign_secret = make_secret(&state, &store, other.id, "foreign", "x").await;
    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({ "signingSecretId": foreign_secret.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Setup lifecycle: verify needs a signed challenge first.
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "verify" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("webhook not verified")),
        "{body}"
    );
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "bogus" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "configure", "credentials": { "signingSecret": "raw" } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("credentials.botToken is required")),
        "{body}"
    );
    let (status, paused) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "pause" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["status"], "paused");
    let (status, resumed) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "resume" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    assert_eq!(resumed["status"], "verifying");

    // GitHub endpoint rejects slack-only communicationInstructions.
    let (status, gh) =
        create_endpoint(&app_router, company_id, "github", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{gh}");
    assert_eq!(gh["requireAtMention"], false);
    assert_eq!(gh["allowUnlinkedPeople"], true);
    let gh_id = gh["id"].as_str().expect("gh id");
    let (status, body) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{gh_id}"),
        json!({ "communicationInstructions": "hi" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let _ = public_id;
}

#[tokio::test]
async fn chat_endpoint_patch_by_unrelated_agent_is_403() {
    use paperclip_server::auth::hash_agent_key;
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let (status, created) =
        create_endpoint(&app_router, company_id, "slack", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();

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

    let patch_as = |key: &str| {
        request("PATCH", &format!("/api/chat-endpoints/{endpoint_id}"))
            .header("authorization", format!("Bearer {key}"))
            .body(Body::from(
                json!({ "allowDirectMessages": false }).to_string(),
            ))
            .expect("request")
    };
    let (status, body) = send(app_router.clone(), patch_as("unrelated-key")).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(app_router.clone(), patch_as("assignee-key")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["allowDirectMessages"], false);
}

fn slack_message_event(event_id: &str, ts: &str, thread_ts: Option<&str>, text: &str) -> Vec<u8> {
    let mut event = json!({
        "type": "message",
        "user": "U100",
        "channel": "C100",
        "ts": ts,
        "text": text,
        "event_id": event_id,
    });
    if let Some(thread) = thread_ts {
        event["thread_ts"] = json!(thread);
    }
    json!({
        "type": "event_callback",
        "team_id": "T123",
        "event": event,
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn slack_ingress_admits_threads_and_dedupes() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let secret_id = make_secret(
        &state,
        &store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &app_router,
        company_id,
        "slack",
        agent_id,
        json!({ "signingSecretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();

    let activated =
        activate_slack(&app_router, &endpoint_id, &public_id, "slack-test-secret").await;
    assert!(
        activated["setup"]["webhookVerifiedAt"]
            .as_str()
            .is_some_and(|s| s.ends_with('Z'))
    );

    // Contract ADJ-3 flip (§11.1): with no verified bot id the
    // mention gate now fails closed, so this admission-focused
    // test turns the knob off; the fail-closed pin itself
    // lives in routes_phase13_chat_decisions.rs.
    let (status, patched) = send_json(
        app_router.clone(),
        "PATCH",
        &format!("/api/chat-endpoints/{endpoint_id}"),
        json!({ "requireAtMention": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    // Guests may write, and the bot is known by its id.
    let patch = paperclip_db::ChatEndpointUpdate {
        bot_external_id: Some(Some("B999".to_owned())),
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    store
        .update_chat_endpoint(Uuid::parse_str(&endpoint_id).expect("uuid"), &patch)
        .await
        .expect("patch");

    // What nobody said to the bot is not for it, and nothing is kept of it.
    let aside = slack_message_event("Ev0", "110.1", None, "lunch anyone?");
    let (status, _, bytes) = slack_post(&app_router, &public_id, "slack-test-secret", &aside).await;
    assert_eq!(
        (status, bytes.as_slice()),
        (StatusCode::OK, &b"ignored"[..])
    );
    let kept: String = sqlx::query_scalar("SELECT normalized_event FROM chat_deliveries")
        .fetch_one(store.pool())
        .await
        .expect("delivery");
    assert!(!kept.contains("lunch"), "{kept}");

    // First message opens issue + conversation + comment.
    let first = slack_message_event("Ev1", "111.1", None, "<@B999> hello agent");
    let (status, headers, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &first).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        headers
            .get("x-ratelimit-limit")
            .map(|v| v.to_str().unwrap()),
        Some("600")
    );
    let admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    assert_eq!(admitted["deduplicated"], false);
    let issue_id =
        Uuid::parse_str(admitted["issueId"].as_str().expect("issueId")).expect("issue uuid");
    let issue = store.get_issue(issue_id).await.expect("issue row");
    assert_eq!(issue.assignee_agent_id, Some(agent_id));
    // Words of a guest are in the comment only, where they are marked.
    assert_eq!(issue.title, "Chat C100");
    let description = issue.description.expect("description");
    assert_eq!(description, "Started from Slack: C100");
    let origin: String = sqlx::query_scalar("SELECT origin_kind FROM issues WHERE id = ?")
        .bind(issue_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("origin");
    assert_eq!(origin, "chat_channel");
    let comments = store.list_comments(issue_id).await.expect("comments");
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["body"], "hello agent");
    assert_eq!(comments[0]["authorUserId"], "chat:slack:U100");
    // Unlinked external ingress is stamped quarantined low-trust,
    // never null/trusted-equivalent (security review fix).
    assert_eq!(comments[0]["sourceTrust"]["preset"], "low_trust_review");
    assert_eq!(comments[0]["sourceTrust"]["disposition"], "quarantined");
    assert_eq!(
        comments[0]["sourceTrust"]["sourceIssueId"],
        issue_id.to_string()
    );
    assert_eq!(
        comments[0]["sourceTrust"]["sourceAgentId"],
        agent_id.to_string()
    );

    // Thread reply reuses the same issue.
    let reply = slack_message_event("Ev2", "111.2", Some("111.1"), "follow up");
    let (status, _, bytes) = slack_post(&app_router, &public_id, "slack-test-secret", &reply).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted2: Value = serde_json::from_slice(&bytes).expect("admitted json");
    assert_eq!(admitted2["issueId"], issue_id.to_string());
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        2
    );
    let thread_comments = store.list_comments(issue_id).await.expect("comments");
    assert_eq!(
        thread_comments[1]["sourceTrust"]["disposition"],
        "quarantined"
    );

    // Duplicate provider event acks idempotently, no second comment.
    let (status, _, bytes) = slack_post(&app_router, &public_id, "slack-test-secret", &first).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let dup: Value = serde_json::from_slice(&bytes).expect("dup json");
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        2
    );

    // Conversation list + chat binding reads.
    let (status, conversations) = send(
        app_router.clone(),
        request(
            "GET",
            &format!("/api/chat-endpoints/{endpoint_id}/conversations"),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{conversations}");
    assert_eq!(conversations.as_array().expect("array").len(), 1);

    let (status, binding) = send(
        app_router.clone(),
        request("GET", &format!("/api/issues/{issue_id}/chat-binding"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{binding}");
    assert_eq!(binding["provider"], "slack");
    assert_eq!(binding["endpointId"], endpoint_id);
    assert_eq!(binding["assignedAgentLocked"], true);

    let (status, binding) = send(
        app_router.clone(),
        request(
            "GET",
            &format!("/api/issues/{}/chat-binding", Uuid::new_v4()),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{binding}");
    assert_eq!(binding, json!({"error": "resource not found"}));

    let (status, _) = send(
        app_router.clone(),
        request("GET", "/api/issues/not-a-uuid/chat-binding")
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn slack_ingress_refusals_fail_closed() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let secret_id = make_secret(
        &state,
        &store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &app_router,
        company_id,
        "slack",
        agent_id,
        json!({ "signingSecretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();

    let message = slack_message_event("EvX", "222.1", None, "must not land");

    // Draft fence: signed message before activation is ignored.
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(String::from_utf8_lossy(&bytes).contains("ignored"));
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    let _ = activate_slack(&app_router, &endpoint_id, &public_id, "slack-test-secret").await;

    // Bad signature -> 401, nothing admitted.
    let (status, _, bytes) = slack_post(&app_router, &public_id, "wrong-secret", &message).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Stale (301s) but correctly signed timestamp -> 401.
    let stale_ts = (paperclip_domain::now().unix_timestamp() - 301).to_string();
    let stale_req = request("POST", &format!("/api/chat-webhooks/{public_id}/slack"))
        .header("x-slack-request-timestamp", &stale_ts)
        .header(
            "x-slack-signature",
            slack_sig("slack-test-secret", &stale_ts, &message),
        )
        .body(Body::from(message.clone()))
        .expect("request");
    let (status, _) = send(app_router.clone(), stale_req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Bot echoes (bot_id present) never admit.
    let bot_event = json!({
        "type": "event_callback",
        "team_id": "T123",
        "event": {
            "type": "message", "bot_id": "B1", "user": "U100",
            "channel": "C100", "ts": "222.9", "text": "loop", "event_id": "EvBot",
        },
    })
    .to_string()
    .into_bytes();
    let (status, _, _) = slack_post(&app_router, &public_id, "slack-test-secret", &bot_event).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Paused fence ignores signed traffic without admission.
    let (status, _) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "pause" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Removed (archived) endpoint answers 404 like an unknown id.
    let (status, _) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "remove" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) = slack_post(&app_router, &public_id, "slack-test-secret", &message).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Unknown public id -> 404; excluded providers -> 400.
    let (status, _, _) = slack_post(
        &app_router,
        "no-such-public-id",
        "slack-test-secret",
        &message,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for provider in ["agentmail", "speko"] {
        let req = request(
            "POST",
            &format!("/api/chat-webhooks/{public_id}/{provider}"),
        )
        .body(Body::from("{}"))
        .expect("request");
        let (status, _) = send(app_router.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{provider}");
    }

    // Oversized body -> 413 before routing (no rate-limit headers).
    let oversized = vec![b'x'; 1024 * 1024 + 1];
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/slack"))
        .header("content-length", oversized.len().to_string())
        .body(Body::from(oversized))
        .expect("request");
    let (status, headers, _) = send_raw(app_router.clone(), req).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert!(headers.get("x-ratelimit-limit").is_none());

    // Endpoint without a bound secret -> 503 (slack), nothing admitted.
    let (status, bare) =
        create_endpoint(&app_router, company_id, "slack", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{bare}");
    let bare_public = bare["publicId"].as_str().expect("publicId");
    let (status, _, _) = slack_post(&app_router, bare_public, "anything", &message).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );
}

#[tokio::test]
async fn slack_mention_gate_and_workspace_fence() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let secret_id = make_secret(
        &state,
        &store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &app_router,
        company_id,
        "slack",
        agent_id,
        json!({ "signingSecretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = Uuid::parse_str(created["id"].as_str().expect("endpoint id")).expect("uuid");
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    let _ = activate_slack(
        &app_router,
        &endpoint_id.to_string(),
        &public_id,
        "slack-test-secret",
    )
    .await;

    // Bind bot + workspace ids directly at the store (no bounded
    // route exposes them; ingress fences read them).
    let patch = paperclip_db::ChatEndpointUpdate {
        bot_external_id: Some(Some("B999".to_owned())),
        provider_account_id: Some(Some("T123".to_owned())),
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    store
        .update_chat_endpoint(endpoint_id, &patch)
        .await
        .expect("patch");

    // Non-DM message without the bot mention is filtered.
    let plain = slack_message_event("EvM1", "333.1", None, "anyone there");
    let (status, _, _) = slack_post(&app_router, &public_id, "slack-test-secret", &plain).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Mentioned message admits.
    let mentioned = slack_message_event("EvM2", "333.2", None, "<@B999> please help");
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &mentioned).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        1
    );

    // Foreign workspace (signed) is acknowledged without admission.
    let foreign = json!({
        "type": "event_callback",
        "team_id": "T999",
        "event": {
            "type": "message", "user": "U100", "channel": "C100",
            "ts": "333.3", "text": "<@B999> foreign", "event_id": "EvM3",
        },
    })
    .to_string()
    .into_bytes();
    let (status, _, _) = slack_post(&app_router, &public_id, "slack-test-secret", &foreign).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        1
    );
}

async fn github_post(
    router: &axum::Router,
    public_id: &str,
    secret: &str,
    event: &str,
    delivery: &str,
    body: &[u8],
) -> (StatusCode, HeaderMap, Vec<u8>) {
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/github"))
        .header("x-github-event", event)
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", github_sig(secret, body))
        .body(Body::from(body.to_vec()))
        .expect("request");
    send_raw(router.clone(), req).await
}

fn github_issue_comment(
    action: &str,
    comment_id: u64,
    text: &str,
    installation_id: u64,
) -> Vec<u8> {
    json!({
        "action": action,
        "installation": { "id": installation_id },
        "repository": { "full_name": "acme/widgets" },
        "issue": { "number": 7, "title": "Bug report" },
        "comment": {
            "id": comment_id,
            "body": text,
            "html_url": "https://example.invalid/c/1",
            "user": { "login": "octocat", "id": 42 },
        },
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn github_ingress_ping_admit_dedupe_and_fences() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let secret_id = make_secret(&state, &store, company_id, "gh-webhook", "gh-test-secret").await;
    let (status, created) = create_endpoint(
        &app_router,
        company_id,
        "github",
        agent_id,
        json!({
            "webhookSecretId": secret_id.to_string(),
            "installationId": "4242",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    assert_eq!(created["installationConfigured"], true);

    // Ping: bad signature 401, good signature pong + verified stamp.
    let ping_body = json!({ "zen": "keep it simple" }).to_string().into_bytes();
    let (status, _, _) = github_post(
        &app_router,
        &public_id,
        "wrong",
        "ping",
        "d-ping",
        &ping_body,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, bytes) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "ping",
        "d-ping",
        &ping_body,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(String::from_utf8_lossy(&bytes), "pong");

    let (status, activated) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "verify" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    assert_eq!(activated["status"], "active");

    // issue_comment created admits issue + comment.
    let comment = github_issue_comment("created", 1001, "please look", 4242);
    let (status, _, bytes) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "issue_comment",
        "d-1",
        &comment,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    let issue_id =
        Uuid::parse_str(admitted["issueId"].as_str().expect("issueId")).expect("issue uuid");
    let issue = store.get_issue(issue_id).await.expect("issue row");
    assert_eq!(issue.title, "acme/widgets #7");
    assert_eq!(issue.assignee_agent_id, Some(agent_id));
    let comments = store.list_comments(issue_id).await.expect("comments");
    assert_eq!(comments.len(), 1);
    assert_eq!(comments[0]["body"], "please look");
    assert_eq!(comments[0]["authorUserId"], "chat:github:octocat");

    // Replay of the same GitHub delivery dedupes.
    let (status, _, bytes) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "issue_comment",
        "d-1",
        &comment,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let dup: Value = serde_json::from_slice(&bytes).expect("dup json");
    assert_eq!(dup["deduplicated"], true);
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        1
    );

    // Second comment on the same GitHub issue lands on the same issue.
    let comment2 = github_issue_comment("created", 1002, "thanks", 4242);
    let (status, _, bytes) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "issue_comment",
        "d-2",
        &comment2,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted2: Value = serde_json::from_slice(&bytes).expect("admitted json");
    assert_eq!(admitted2["issueId"], issue_id.to_string());
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        2
    );

    // Foreign installation (validly signed) is ignored.
    let foreign = github_issue_comment("created", 1003, "foreign", 9999);
    let (status, _, _) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "issue_comment",
        "d-3",
        &foreign,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        2
    );

    // Non-created actions are ignored without rows.
    let edited = github_issue_comment("edited", 1002, "edited text", 4242);
    let (status, _, _) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "issue_comment",
        "d-4",
        &edited,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        store.list_comments(issue_id).await.expect("comments").len(),
        2
    );

    // Installation lifecycle records a delivery, opens no issue.
    let lifecycle = json!({ "action": "created", "installation": { "id": 4242 } })
        .to_string()
        .into_bytes();
    let (status, _, bytes) = github_post(
        &app_router,
        &public_id,
        "gh-test-secret",
        "installation",
        "d-5",
        &lifecycle,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let lifecycle_value: Value = serde_json::from_slice(&bytes).expect("lifecycle json");
    assert_eq!(lifecycle_value["lifecycle"], true);
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        1
    );

    // Unsigned-prefix signature and missing secret both fail closed.
    let (status, _, _) = github_post(
        &app_router,
        &public_id,
        "bad-secret",
        "issue_comment",
        "d-6",
        &comment2,
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn setup_secret_generation_roundtrip() {
    use paperclip_server::auth::hash_agent_key;
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());
    let (status, created) =
        create_endpoint(&app_router, company_id, "github", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();

    // Agent actors may not generate secrets (board-only).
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
    let agent_key = ["assignee", "-key"].concat();
    let req = request(
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup-secret"),
    )
    .header("authorization", format!("Bearer {agent_key}"))
    .body(Body::empty())
    .expect("request");
    let (status, _) = send(app_router.clone(), req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, generated) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup-secret"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{generated}");
    let secret = generated["webhookSecret"]
        .as_str()
        .expect("webhookSecret")
        .to_owned();
    assert!(secret.len() >= 32);

    let (status, fetched) = send(
        app_router.clone(),
        request("GET", &format!("/api/chat-endpoints/{endpoint_id}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["setup"]["webhookSecretConfigured"], true);
    assert!(!fetched.to_string().contains(&secret), "{fetched}");

    // Generated secret verifies a ping; rotation invalidates it.
    let ping_body = b"{}".to_vec();
    let (status, _, bytes) =
        github_post(&app_router, &public_id, &secret, "ping", "p1", &ping_body).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, rotated) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup-secret"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{rotated}");
    let secret2 = rotated["webhookSecret"]
        .as_str()
        .expect("rotated secret")
        .to_owned();
    assert_ne!(secret, secret2);
    let (status, _, _) =
        github_post(&app_router, &public_id, &secret, "ping", "p2", &ping_body).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) =
        github_post(&app_router, &public_id, &secret2, "ping", "p3", &ping_body).await;
    assert_eq!(status, StatusCode::OK);

    // Non-HMAC providers defer generation loud.
    let (status, discord) =
        create_endpoint(&app_router, company_id, "discord", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{discord}");
    let discord_id = discord["id"].as_str().expect("discord id");
    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{discord_id}/setup-secret"),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("deferred loud")),
        "{body}"
    );
}

#[tokio::test]
async fn deferred_providers_and_publications_are_loud() {
    let (state, store, company_id, agent_id) = seeded().await;
    let app_router = router(state.clone());

    // Discord ingress: endpoint exists, verification substrate is
    // deferred loud (422) and nothing is admitted.
    let (status, discord) =
        create_endpoint(&app_router, company_id, "discord", agent_id, json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{discord}");
    let discord_public = discord["publicId"].as_str().expect("publicId");
    let req = request(
        "POST",
        &format!("/api/chat-webhooks/{discord_public}/discord"),
    )
    .body(Body::from("{}"))
    .expect("request");
    let (status, body) = send(app_router.clone(), req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|m| m.contains("deferred loud")),
        "{body}"
    );
    assert_eq!(
        store
            .list_issues(company_id, None, None)
            .await
            .expect("issues")
            .len(),
        0
    );

    // Publication creation (Phase 22 D1): stages a pending row
    // (dispatch deferred loud, nothing sent); unknown
    // conversation -> 404.
    let secret_id = make_secret(
        &state,
        &store,
        company_id,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &app_router,
        company_id,
        "slack",
        agent_id,
        json!({ "signingSecretId": secret_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    let _ = activate_slack(&app_router, &endpoint_id, &public_id, "slack-test-secret").await;
    // This test needs an admitted conversation: guests may write, and
    // the bot is known and named.
    let patch = paperclip_db::ChatEndpointUpdate {
        bot_external_id: Some(Some("B999".to_owned())),
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    store
        .update_chat_endpoint(Uuid::parse_str(&endpoint_id).expect("uuid"), &patch)
        .await
        .expect("patch");
    let message = slack_message_event("EvP1", "444.1", None, "<@B999> hi");
    let (status, _, bytes) =
        slack_post(&app_router, &public_id, "slack-test-secret", &message).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let admitted: Value = serde_json::from_slice(&bytes).expect("admitted json");
    let conversation_id = admitted["conversationId"].as_str().expect("conversationId");

    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/conversations/{conversation_id}/publications"),
        json!({ "body": "reply", "idempotencyKey": "0123456789abcdef" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "pending", "{body}");
    assert!(
        body["redactedError"]
            .as_str()
            .is_some_and(|m| m.contains("deferred loud")),
        "{body}"
    );

    let (status, _) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{endpoint_id}/conversations/{}/publications",
            Uuid::new_v4()
        ),
        json!({ "body": "reply", "idempotencyKey": "0123456789abcdef" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn full_app_webhook_exemption_and_catalog() {
    let (state, _store, company_id, _agent_id) = seeded().await;
    let app = paperclip_server::app(state);

    // Webhook pair reaches its handler without actor credentials
    // (404 unknown endpoint, not the middleware 401).
    let req = request("POST", "/api/chat-webhooks/nope/slack")
        .body(Body::from("{}"))
        .expect("request");
    let (status, body) = send(app.clone(), req).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Chat endpoint not found");

    // Deeper webhook-shaped paths stay authenticated (no peer, no
    // credentials: require_auth answers 401 before routing).
    let req = request("POST", "/api/chat-webhooks/a/b/c")
        .body(Body::from("{}"))
        .expect("request");
    let response = app.clone().oneshot(req).await.expect("oneshot");
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // OpenAPI catalog carries the bounded chat surface (loopback
    // implicit board passes require_auth with a provable peer).
    let req = request("GET", "/api/openapi.json")
        .body(Body::empty())
        .expect("request");
    let (status, openapi) = send(app, req).await;
    assert_eq!(status, StatusCode::OK);
    let rendered = openapi.to_string();
    assert!(
        rendered.contains("/api/chat-webhooks/{publicId}/{provider}"),
        "catalog missing webhook row"
    );
    assert!(
        rendered.contains("/api/companies/{cid}/chat-endpoints"),
        "catalog missing endpoints row"
    );
    let _ = company_id;
}
