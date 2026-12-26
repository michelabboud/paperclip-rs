//! Phase 13 Lane C tests, contract pins ADJ-3/ADJ-4: bot
//! identity ids are NOT client-settable (create/PATCH 422
//! unknown-field), the Slack mention gate fails closed when
//! no verified bot id is known, the paused fence is the
//! upstream pre-verification 200 parity for every provider,
//! and the limiter sweeps expired buckets. Plus the
//! decisions `resolve_blocker` executor branch (subset /
//! remove-all / strict-stale / missing target / replay /
//! cross-company remove-id; Phase 14 U2 flips the
//! `create_issue` half to executed `{issueId}`; Phase 15
//! W2 flips the `cancel_issue_tree` half to executed
//! `{cancelledIssueIds}`) and the
//! identity-less board decide guard. Oneshot + in-memory
//! SQLite only; fake fixture secrets; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_chat::routes as chat_routes;
use paperclip_server::routes_decisions::routes as decision_routes;
use paperclip_server::services::decision_signing::sign_decision_spec;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use sha2::Sha256;
use tower::ServiceExt;
use uuid::Uuid;

const RUN_SECRET: &str = "phase13-lane-c-run-secret-0123456789";
const DECISION_SECRET: &str = "phase13-lane-c-decision-secret-01";
const STAMP: &str = "2026-01-01T00:00:00Z";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
    origin_issue: Uuid,
    run_a: Uuid,
    token_a: String,
}

async fn setup() -> (Router, AppState, paperclip_db::Store, Seed) {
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
    let agent = store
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
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company_a.id,
            "t",
            &hash_agent_key("key-a"),
            "user-1",
        )
        .await
        .expect("agent key");
    let origin_issue = make_issue(&store, company_a.id, "Origin", Some(agent.id)).await;
    let run_a = {
        let id = paperclip_domain::new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_a.id.to_string())
        .bind(agent.id.to_string())
        .bind(origin_issue.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("run row");
        id
    };
    let token_a = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        agent.id,
        company_a.id,
        run_a,
        "user-1",
    );
    store
        .set_run_token(
            run_a,
            &sha256_hex(&token_a),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.decision_signing_secret = DECISION_SECRET.to_owned();
    let router = Router::new()
        .merge(chat_routes())
        .merge(decision_routes())
        .with_state(state.clone());
    (
        router,
        state,
        store,
        Seed {
            company_a: company_a.id,
            company_b: company_b.id,
            agent_a: agent.id,
            origin_issue,
            run_a,
            token_a,
        },
    )
}

async fn make_issue(
    store: &paperclip_db::Store,
    company_id: Uuid,
    title: &str,
    agent: Option<Uuid>,
) -> Uuid {
    store
        .create_issue(
            company_id,
            paperclip_db::NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

// -- HTTP helpers ---------------------------------------------------------

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

async fn send_raw(router: Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = req;
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, bytes)
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _, bytes) = send_raw(router, req).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_json(router: Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = request(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body");
    send(router, req).await
}

// -- chat helpers ---------------------------------------------------------

fn hmac_hex(secret: &str, parts: &[&[u8]]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC key");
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
    router: &Router,
    company_id: Uuid,
    provider: &str,
    agent_id: Uuid,
    secret_field: Option<(&str, Uuid)>,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({
        "provider": provider,
        "assignedAgentId": agent_id.to_string(),
    });
    if let Some((field, secret_id)) = secret_field {
        body[field] = json!(secret_id.to_string());
    }
    if let Value::Object(map) = extra {
        body.as_object_mut().expect("object").extend(map);
    }
    send_json(
        router.clone(),
        "POST",
        &format!("/api/companies/{company_id}/chat-endpoints"),
        body,
    )
    .await
}

async fn slack_post_signed(
    router: &Router,
    public_id: &str,
    secret: &str,
    body: &[u8],
) -> (StatusCode, Vec<u8>) {
    let ts = now_ts();
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/slack"))
        .header("x-slack-request-timestamp", &ts)
        .header("x-slack-signature", slack_sig(secret, &ts, body))
        .body(Body::from(body.to_vec()))
        .expect("request");
    let (status, _, bytes) = send_raw(router.clone(), req).await;
    (status, bytes)
}

async fn slack_post_unsigned(
    router: &Router,
    public_id: &str,
    body: &[u8],
) -> (StatusCode, Vec<u8>) {
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/slack"))
        .body(Body::from(body.to_vec()))
        .expect("request");
    let (status, _, bytes) = send_raw(router.clone(), req).await;
    (status, bytes)
}

fn slack_event(event_id: &str, ts: &str, channel: &str, team_id: &str, text: &str) -> Vec<u8> {
    json!({
        "type": "event_callback",
        "team_id": team_id,
        "event": {
            "type": "message", "user": "U100", "channel": channel,
            "ts": ts, "text": text, "event_id": event_id,
        },
    })
    .to_string()
    .into_bytes()
}

async fn activate_slack(router: &Router, endpoint_id: &str, public_id: &str, secret: &str) {
    let challenge = json!({
        "type": "url_verification", "challenge": "test-challenge-123", "team_id": "T123",
    })
    .to_string();
    let (status, bytes) = slack_post_signed(router, public_id, secret, challenge.as_bytes()).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    let (status, activated) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "verify" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activated}");
    assert_eq!(activated["status"], "active");
}

async fn issue_count(store: &paperclip_db::Store, company_id: Uuid) -> usize {
    store
        .list_issues(company_id, None, None)
        .await
        .expect("issues")
        .len()
}

async fn github_post(
    router: &Router,
    public_id: &str,
    secret: &str,
    event: &str,
    delivery: &str,
    body: &[u8],
) -> (StatusCode, Vec<u8>) {
    let req = request("POST", &format!("/api/chat-webhooks/{public_id}/github"))
        .header("x-github-event", event)
        .header("x-github-delivery", delivery)
        .header("x-hub-signature-256", github_sig(secret, body))
        .body(Body::from(body.to_vec()))
        .expect("request");
    let (status, _, bytes) = send_raw(router.clone(), req).await;
    (status, bytes)
}

// -- chat tests -----------------------------------------------------------

#[tokio::test]
async fn chat_bot_ids_are_not_client_settable_on_create_or_patch() {
    let (router, _state, _store, seed) = setup().await;

    // ADJ-3 pin: bot/workspace identity is server-written, so
    // both ids answer 422 unknown-field on create, in any
    // shape, and no endpoint row is created for them.
    for bad in [
        json!({ "botExternalId": "B999" }),
        json!({ "providerAccountId": "T123" }),
        json!({ "botExternalId": "B999", "providerAccountId": "T123" }),
        json!({ "botExternalId": Value::Null }),
        json!({ "botExternalId": 42 }),
    ] {
        let (status, body) = create_endpoint(
            &router,
            seed.company_a,
            "slack",
            seed.agent_a,
            None,
            bad.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} -> {body}");
    }

    // Create without the ids succeeds and emits them null.
    let (status, created) = create_endpoint(
        &router,
        seed.company_a,
        "slack",
        seed.agent_a,
        None,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["botExternalId"], Value::Null);
    assert_eq!(created["providerAccountId"], Value::Null);
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();

    // PATCH cannot set or clear them either (422 unknown-field,
    // stored values untouched).
    for bad in [
        json!({ "botExternalId": "B111" }),
        json!({ "providerAccountId": "T123" }),
        json!({ "botExternalId": Value::Null }),
        json!({ "providerAccountId": true }),
        json!({ "botExternalId": "B222", "bogus": true }),
    ] {
        let (status, body) = send_json(
            router.clone(),
            "PATCH",
            &format!("/api/chat-endpoints/{endpoint_id}"),
            bad.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad} -> {body}");
    }
    let (status, fetched) = send(
        router.clone(),
        request("GET", &format!("/api/chat-endpoints/{endpoint_id}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["botExternalId"], Value::Null);
    assert_eq!(fetched["providerAccountId"], Value::Null);
}

#[tokio::test]
async fn chat_mention_gate_fails_closed_without_bot_id_and_fences_via_store_ids() {
    let (router, state, store, seed) = setup().await;
    let secret_id = make_secret(
        &state,
        &store,
        seed.company_a,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &router,
        seed.company_a,
        "slack",
        seed.agent_a,
        Some(("signingSecretId", secret_id)),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["requireAtMention"], true);
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    let baseline = issue_count(&store, seed.company_a).await;

    activate_slack(&router, &endpoint_id, &public_id, "slack-test-secret").await;
    let guests = paperclip_db::ChatEndpointUpdate {
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    let id = Uuid::parse_str(&endpoint_id).expect("endpoint uuid");
    store
        .update_chat_endpoint(id, &guests)
        .await
        .expect("guests");

    // ADJ-3 fail-closed pin: with no verified bot id, a
    // non-DM message is filtered even when its text guesses
    // a `<@B999>` mention -- nothing is admitted.
    let guessed = slack_event("EvF0", "333.0", "C100", "T123", "<@B999> anyone there");
    let (status, bytes) =
        slack_post_signed(&router, &public_id, "slack-test-secret", &guessed).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, b"ignored");
    assert_eq!(issue_count(&store, seed.company_a).await, baseline);

    // DM is exempt from the mention gate even with bot=None.
    let dm = slack_event("EvF4", "333.4", "D100", "T123", "no mention needed");
    let (status, bytes) = slack_post_signed(&router, &public_id, "slack-test-secret", &dm).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(issue_count(&store, seed.company_a).await, baseline + 1);

    // The verified-identity writer is deferred loud, so the
    // fences engage only via direct store writes (the
    // routes_chat.rs mention-test precedent).
    let endpoint_uuid = Uuid::parse_str(&endpoint_id).expect("endpoint uuid");
    let patch = paperclip_db::ChatEndpointUpdate {
        bot_external_id: Some(Some("B999".to_owned())),
        provider_account_id: Some(Some("T123".to_owned())),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    store
        .update_chat_endpoint(endpoint_uuid, &patch)
        .await
        .expect("seed fence ids");

    // Non-DM without the bot mention -> filtered, nothing admitted.
    let plain = slack_event("EvF1", "333.1", "C100", "T123", "anyone there");
    let (status, bytes) = slack_post_signed(&router, &public_id, "slack-test-secret", &plain).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(issue_count(&store, seed.company_a).await, baseline + 1);

    // Foreign workspace, even mentioned -> workspace fence ignores.
    let foreign = slack_event("EvF2", "333.2", "C100", "T999", "<@B999> foreign");
    let (status, _) = slack_post_signed(&router, &public_id, "slack-test-secret", &foreign).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(issue_count(&store, seed.company_a).await, baseline + 1);

    // Mentioned, matching workspace -> admitted (202).
    let mentioned = slack_event("EvF3", "333.3", "C100", "T123", "<@B999> please help");
    let (status, bytes) =
        slack_post_signed(&router, &public_id, "slack-test-secret", &mentioned).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(issue_count(&store, seed.company_a).await, baseline + 2);
}

#[tokio::test]
async fn chat_paused_fence_is_pre_verification_parity_for_slack() {
    let (router, state, store, seed) = setup().await;
    let secret_id = make_secret(
        &state,
        &store,
        seed.company_a,
        "slack-signing",
        "slack-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &router,
        seed.company_a,
        "slack",
        seed.agent_a,
        Some(("signingSecretId", secret_id)),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    activate_slack(&router, &endpoint_id, &public_id, "slack-test-secret").await;
    let guests = paperclip_db::ChatEndpointUpdate {
        allow_unlinked_people: Some(true),
        ..paperclip_db::ChatEndpointUpdate::default()
    };
    let id = Uuid::parse_str(&endpoint_id).expect("endpoint uuid");
    store
        .update_chat_endpoint(id, &guests)
        .await
        .expect("guests");
    let baseline = issue_count(&store, seed.company_a).await;

    let (status, paused) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "pause" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["status"], "paused");

    let message = slack_event("EvP1", "444.1", "C100", "T123", "paused hello");

    // ADJ-4 parity pin: the paused fence answers BEFORE any
    // signature check, so unsigned and badly-signed traffic
    // alike get the upstream durable-fence 200 ignored.
    let (status, bytes) = slack_post_unsigned(&router, &public_id, &message).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"ignored");
    let (status, bytes) = slack_post_signed(&router, &public_id, "wrong-secret", &message).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"ignored");

    // Validly signed traffic is likewise 200 ignored, with
    // zero admissions and no side effects (even challenges).
    let (status, bytes) =
        slack_post_signed(&router, &public_id, "slack-test-secret", &message).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, b"ignored");
    let challenge =
        json!({ "type": "url_verification", "challenge": "x", "team_id": "T123" }).to_string();
    let (status, bytes) = slack_post_signed(
        &router,
        &public_id,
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
    assert_eq!(bytes, b"ignored");
    assert_eq!(issue_count(&store, seed.company_a).await, baseline);

    // Resume lifts the fence: signed DM traffic admits again
    // (DM exempt from the fail-closed mention gate).
    let (status, resumed) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "resume" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resumed}");
    let dm = slack_event("EvP2", "444.2", "D100", "T123", "resumed hello");
    let (status, bytes) = slack_post_signed(&router, &public_id, "slack-test-secret", &dm).await;
    assert_eq!(
        status,
        StatusCode::ACCEPTED,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(issue_count(&store, seed.company_a).await, baseline + 1);
}

#[tokio::test]
async fn chat_paused_fence_is_pre_verification_parity_for_github_and_others() {
    let (router, state, store, seed) = setup().await;
    let secret_id = make_secret(
        &state,
        &store,
        seed.company_a,
        "gh-webhook",
        "gh-test-secret",
    )
    .await;
    let (status, created) = create_endpoint(
        &router,
        seed.company_a,
        "github",
        seed.agent_a,
        Some(("webhookSecretId", secret_id)),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let endpoint_id = created["id"].as_str().expect("endpoint id").to_owned();
    let public_id = created["publicId"].as_str().expect("publicId").to_owned();
    let baseline = issue_count(&store, seed.company_a).await;

    let ping = json!({ "zen": "keep it simple" }).to_string().into_bytes();
    let (status, bytes) = github_post(
        &router,
        &public_id,
        "gh-test-secret",
        "ping",
        "d-ping-1",
        &ping,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, b"pong");

    let (status, _) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{endpoint_id}/setup"),
        json!({ "action": "pause" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // ADJ-4 parity: bad signature -> 200 ignored pre-verification
    // (NOT 401, NOT pong); good signature -> 200 ignored, NOT
    // pong (no verified-stamp side effect).
    let (status, bytes) =
        github_post(&router, &public_id, "wrong", "ping", "d-ping-2", &ping).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"ignored");
    let (status, bytes) = github_post(
        &router,
        &public_id,
        "gh-test-secret",
        "ping",
        "d-ping-3",
        &ping,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );
    assert_eq!(bytes, b"ignored");
    assert_eq!(issue_count(&store, seed.company_a).await, baseline);

    // Other providers stay loud 422 while active; once paused
    // the same pre-verification fence answers 200 ignored
    // (ADJ-4 parity applies before provider dispatch).
    let (status, discord) = create_endpoint(
        &router,
        seed.company_a,
        "discord",
        seed.agent_a,
        None,
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{discord}");
    let discord_id = discord["id"].as_str().expect("discord id").to_owned();
    let discord_public = discord["publicId"]
        .as_str()
        .expect("discord publicId")
        .to_owned();
    let req = request(
        "POST",
        &format!("/api/chat-webhooks/{discord_public}/discord"),
    )
    .body(Body::from("{}"))
    .expect("request");
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, _) = send_json(
        router.clone(),
        "POST",
        &format!("/api/chat-endpoints/{discord_id}/setup"),
        json!({ "action": "pause" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let req = request(
        "POST",
        &format!("/api/chat-webhooks/{discord_public}/discord"),
    )
    .body(Body::from("{}"))
    .expect("request");
    let (status, _, bytes) = send_raw(router.clone(), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"ignored");
}

// -- decisions helpers ------------------------------------------------------

async fn seed_relation(
    store: &paperclip_db::Store,
    company_id: Uuid,
    blocker: Uuid,
    target: Uuid,
) -> String {
    let id = paperclip_domain::new_id();
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(blocker.to_string())
    .bind(target.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed relation");
    id.to_string()
}

async fn blockers_of(
    store: &paperclip_db::Store,
    target: Uuid,
) -> Vec<(String, String, Option<String>, Option<String>)> {
    sqlx::query_as::<_, (String, String, Option<String>, Option<String>)>(
        "SELECT id, issue_id, created_by_user_id, created_by_agent_id \
         FROM issue_relations WHERE related_issue_id = ? AND type = 'blocks' ORDER BY issue_id ASC",
    )
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("blockers")
}

fn resolve_blocker_effect(target: Uuid, staleness: &str, remove: &[Uuid]) -> Value {
    json!({
        "type": "resolve_blocker",
        "targetIssueId": target.to_string(),
        "staleness": staleness,
        "removeBlockedByIssueIds": remove.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
    })
}

async fn create_decision_http(router: &Router, seed: &Seed, effect: Value) -> (StatusCode, Value) {
    let payload = json!({
        "title": "Unblock?",
        "body": "Ready to unblock.",
        "options": [{ "id": "go", "label": "Go", "effects": [effect] }],
    });
    let req = request(
        "POST",
        &format!("/api/companies/{}/decisions", seed.company_a),
    )
    .header("authorization", format!("Bearer {}", seed.token_a))
    .header("x-paperclip-run-id", seed.run_a.to_string())
    .body(Body::from(payload.to_string()))
    .expect("request");
    send(router.clone(), req).await
}

async fn decide_http(router: &Router, decision_id: Uuid) -> (StatusCode, Value) {
    send_json(
        router.clone(),
        "POST",
        &format!("/api/decisions/{decision_id}/decide"),
        json!({ "optionId": "go" }),
    )
    .await
}

/// Seed a signed decision row directly (mirrors the HTTP create
/// signer) for shapes the create snapshot gate cannot produce
/// (cross-company remove ids, deferred effect types).
async fn seed_decision_direct(store: &paperclip_db::Store, seed: &Seed, options: Value) -> Uuid {
    seed_decision_direct_with_snapshots(store, seed, options, json!({})).await
}

/// Phase 15 W2 flip variant: seed with explicit signed target
/// snapshots (the cancel executor requires the signed
/// `descendantIds` scope; empty snapshots fail loud
/// `invalid_signed_cancellation_scope` by design).
async fn seed_decision_direct_with_snapshots(
    store: &paperclip_db::Store,
    seed: &Seed,
    options: Value,
    snapshots: Value,
) -> Uuid {
    let id = paperclip_domain::new_id();
    let spec = json!({
        "decisionId": id.to_string(),
        "options": options,
        "targetSnapshots": snapshots,
    });
    let signed = sign_decision_spec(DECISION_SECRET, &spec);
    sqlx::query(
        "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, origin_run_id, \
         title, body, options_json, status, expires_at, signed_spec, \
         target_snapshots_json, continuation_policy, metadata_json, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'Seeded', 'Body', ?, 'open', '2999-01-01T00:00:00Z', ?, ?, 'none', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(seed.origin_issue.to_string())
    .bind(seed.run_a.to_string())
    .bind(serde_json::to_string(&options).expect("options json"))
    .bind(signed)
    .bind(serde_json::to_string(&snapshots).expect("snapshots json"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed decision");
    id
}

// -- decisions tests --------------------------------------------------------

#[tokio::test]
async fn decisions_resolve_blocker_subset_remove_all_and_replay() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Blocked target", Some(seed.agent_a)).await;
    let b1 = make_issue(&store, seed.company_a, "Blocker 1", Some(seed.agent_a)).await;
    let b2 = make_issue(&store, seed.company_a, "Blocker 2", Some(seed.agent_a)).await;
    let b3 = make_issue(&store, seed.company_a, "Blocker 3", Some(seed.agent_a)).await;
    let unrelated = make_issue(&store, seed.company_a, "Not a blocker", Some(seed.agent_a)).await;
    for blocker in [b1, b2, b3] {
        seed_relation(&store, seed.company_a, blocker, target).await;
    }

    // Subset removal: executed (the Phase 13 flip of the old
    // deferred row), verbatim result incl. the absent-id no-op,
    // remainder reinserted stamped with the decider.
    let (status, created) = create_decision_http(
        &router,
        &seed,
        resolve_blocker_effect(target, "lenient", &[b1, unrelated]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"]
        .as_str()
        .expect("decision id")
        .parse()
        .expect("uuid");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(decided["executions"][0]["error"], Value::Null);
    assert_eq!(
        decided["executions"][0]["result"]["removedBlockedByIssueIds"],
        json!([b1.to_string(), unrelated.to_string()])
    );
    let remaining = blockers_of(&store, target).await;
    let mut remaining_ids: Vec<&str> = remaining.iter().map(|r| r.1.as_str()).collect();
    remaining_ids.sort_unstable();
    let mut expected = [b2.to_string(), b3.to_string()];
    expected.sort();
    assert_eq!(
        remaining_ids,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    for (_, _, user, agent) in &remaining {
        assert_eq!(user.as_deref(), Some("local-implicit-board"));
        assert_eq!(*agent, None);
    }

    // Claim-once replay: same option+user decides again without
    // re-executing -- a blocker added after the first execution
    // keeps its original relation row id.
    let b4 = make_issue(&store, seed.company_a, "Late blocker", Some(seed.agent_a)).await;
    let late_row = seed_relation(&store, seed.company_a, b4, target).await;
    let (status, replay) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["executions"].as_array().expect("execs").len(), 1);
    assert_eq!(replay["executions"][0]["status"], json!("executed"));
    let after = blockers_of(&store, target).await;
    assert_eq!(after.len(), 3);
    let late = after
        .iter()
        .find(|r| r.1 == b4.to_string())
        .expect("late blocker kept");
    assert_eq!(late.0, late_row);

    // Remove-all -> zero relation rows, still executed.
    let (status, created) = create_decision_http(
        &router,
        &seed,
        resolve_blocker_effect(target, "lenient", &[b2, b3, b4]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision2: Uuid = created["id"]
        .as_str()
        .expect("decision2 id")
        .parse()
        .expect("uuid");
    let (status, decided) = decide_http(&router, decision2).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(
        decided["executions"][0]["result"]["removedBlockedByIssueIds"],
        json!([b2.to_string(), b3.to_string(), b4.to_string()])
    );
    assert!(blockers_of(&store, target).await.is_empty());
}

#[tokio::test]
async fn decisions_resolve_blocker_strict_stale_skips_and_missing_target_fails() {
    let (router, _state, store, seed) = setup().await;

    // Strict + target changed after the snapshot -> skipped/
    // target_changed, relations untouched (original row kept).
    let target = make_issue(&store, seed.company_a, "Strict target", Some(seed.agent_a)).await;
    let b1 = make_issue(&store, seed.company_a, "Strict blocker", Some(seed.agent_a)).await;
    let row_id = seed_relation(&store, seed.company_a, b1, target).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        resolve_blocker_effect(target, "strict", &[b1]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"]
        .as_str()
        .expect("decision id")
        .parse()
        .expect("uuid");
    sqlx::query("UPDATE issues SET updated_at = '2031-05-05T05:05:05Z' WHERE id = ?")
        .bind(target.to_string())
        .execute(store.pool())
        .await
        .expect("touch target");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("skipped"));
    assert_eq!(decided["executions"][0]["error"], json!("target_changed"));
    let rows = blockers_of(&store, target).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, row_id);
    assert_eq!(rows[0].2, None);

    // Missing target at decide time -> failed/
    // invalid_effect_reference.
    let gone = make_issue(&store, seed.company_a, "Gone target", Some(seed.agent_a)).await;
    let b2 = make_issue(&store, seed.company_a, "Gone blocker", Some(seed.agent_a)).await;
    seed_relation(&store, seed.company_a, b2, gone).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        resolve_blocker_effect(gone, "lenient", &[b2]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision2: Uuid = created["id"]
        .as_str()
        .expect("decision2 id")
        .parse()
        .expect("uuid");
    sqlx::query("DELETE FROM issue_relations WHERE related_issue_id = ?")
        .bind(gone.to_string())
        .execute(store.pool())
        .await
        .expect("clear relations");
    sqlx::query("DELETE FROM issues WHERE id = ?")
        .bind(gone.to_string())
        .execute(store.pool())
        .await
        .expect("delete target");
    let (status, decided) = decide_http(&router, decision2).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("failed"));
    assert_eq!(decided["executions"][0]["status"], json!("failed"));
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference")
    );
}

#[tokio::test]
async fn decisions_resolve_blocker_cross_company_remove_id_is_noop_executed() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Cross target", Some(seed.agent_a)).await;
    let b1 = make_issue(
        &store,
        seed.company_a,
        "Cross blocker 1",
        Some(seed.agent_a),
    )
    .await;
    let b2 = make_issue(&store, seed.company_a, "Cross blocker 2", None).await;
    let foreign = make_issue(&store, seed.company_b, "Foreign issue", None).await;
    seed_relation(&store, seed.company_a, b1, target).await;
    seed_relation(&store, seed.company_a, b2, target).await;

    // Seeded directly: the HTTP create snapshot gate requires
    // every referenced issue in-company, so a cross-company
    // remove id can only arrive via a drifted/seeded spec. The
    // executor still runs; the foreign id is a no-op.
    let options = json!([{
        "id": "go", "label": "Go",
        "effects": [resolve_blocker_effect(target, "lenient", &[b1, foreign])],
    }]);
    let decision_id = seed_decision_direct(&store, &seed, options).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("executed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["result"]["removedBlockedByIssueIds"],
        json!([b1.to_string(), foreign.to_string()])
    );
    let rows = blockers_of(&store, target).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, b2.to_string());
}

#[tokio::test]
async fn decisions_create_executes_under_signed_target() {
    let (router, _state, store, seed) = setup().await;

    // Phase 14 U2 flip (contract 8.1): the create half now
    // executes with result exactly `{issueId}`; the new
    // issue's parent/project default from the signed target.
    let before = issue_count(&store, seed.company_a).await;
    let create_effect = json!({
        "type": "create_issue",
        "targetIssueId": seed.origin_issue.to_string(),
        "staleness": "lenient",
        "draft": { "title": "Spawned" },
    });
    let options = json!([{ "id": "go", "label": "Go", "effects": [create_effect] }]);
    let decision_id = seed_decision_direct(&store, &seed, options).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(decided["executions"][0]["error"], Value::Null);
    let result = decided["executions"][0]["result"].clone();
    let result_obj = result.as_object().expect("result object");
    assert_eq!(result_obj.len(), 1);
    let new_issue_id: Uuid = result_obj["issueId"]
        .as_str()
        .expect("issueId")
        .parse()
        .expect("uuid");
    assert_eq!(
        decided["executions"][0]["targetIssueId"],
        json!(seed.origin_issue.to_string())
    );
    let created = store.get_issue(new_issue_id).await.expect("created issue");
    assert_eq!(created.title, "Spawned");
    assert_eq!(created.parent_id, Some(seed.origin_issue));
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
}

#[tokio::test]
async fn decisions_cancel_executes_root_only() {
    let (router, _state, store, seed) = setup().await;

    // Phase 15 W2 flip (contract 8.1; split from the create
    // half above, which this file's contract explicitly
    // allows, because executing create first would parent a
    // child under the origin and correctly stale the signed
    // empty scope): the cancel half now
    // executes. The origin fixture has no children, so the
    // result is exactly `{cancelledIssueIds: [<origin>]}`;
    // the signed snapshot carries the empty descendant scope
    // and the origin's current `updatedAt` stamp.
    let cancel_effect = json!({
        "type": "cancel_issue_tree",
        "targetIssueId": seed.origin_issue.to_string(),
        "staleness": "strict",
        "reasonComment": "Cancel it.",
    });
    let options = json!([{ "id": "go", "label": "Go", "effects": [cancel_effect] }]);
    let origin_now = store
        .get_issue(seed.origin_issue)
        .await
        .expect("origin issue");
    let origin_stamp = origin_now
        .updated_at
        .format(&time::format_description::well_known::Rfc3339)
        .expect("origin stamp");
    let snapshots = json!({
        seed.origin_issue.to_string(): {
            "status": "todo",
            "assigneeAgentId": seed.agent_a.to_string(),
            "assigneeUserId": null,
            "updatedAt": origin_stamp,
            "descendantCount": 0,
            "descendantIds": [],
        }
    });
    let decision_id = seed_decision_direct_with_snapshots(&store, &seed, options, snapshots).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(decided["executions"][0]["error"], Value::Null);
    assert_eq!(
        decided["executions"][0]["result"],
        json!({ "cancelledIssueIds": [seed.origin_issue.to_string()] }),
        "{decided}"
    );
    let cancelled = store.get_issue(seed.origin_issue).await.expect("origin");
    assert_eq!(
        serde_json::to_value(cancelled.status).expect("status"),
        json!("cancelled")
    );
    assert!(cancelled.cancelled_at.is_some());
    let bodies: Vec<String> = sqlx::query_scalar(
        "SELECT body FROM issue_comments WHERE issue_id = ? ORDER BY created_at",
    )
    .bind(seed.origin_issue.to_string())
    .fetch_all(store.pool())
    .await
    .expect("origin comments");
    assert_eq!(bodies, vec!["Cancel it.".to_owned()]);
}

#[tokio::test]
async fn decisions_identity_less_board_key_cannot_decide_resolve_blocker() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Guarded target", Some(seed.agent_a)).await;
    let b1 = make_issue(
        &store,
        seed.company_a,
        "Guarded blocker",
        Some(seed.agent_a),
    )
    .await;
    let row_id = seed_relation(&store, seed.company_a, b1, target).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        resolve_blocker_effect(target, "lenient", &[b1]),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"]
        .as_str()
        .expect("decision id")
        .parse()
        .expect("uuid");

    // Legacy identity-less board key: user_id is the nil UUID.
    // Seeded by direct SQL with FK deferred -- the store op
    // cannot mint one (board_api_keys.user_id FK), which is
    // exactly how such legacy rows predate the constraint.
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(store.pool())
        .await
        .expect("fk off");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, ?, 'legacy', ?, ?)",
    )
    .bind(paperclip_domain::new_id().to_string())
    .bind(Uuid::nil().to_string())
    .bind(seed.company_a.to_string())
    .bind(sha256_hex("legacy-board-key"))
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("legacy board key");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(store.pool())
        .await
        .expect("fk on");
    let req = request("POST", &format!("/api/decisions/{decision_id}/decide"))
        .header("authorization", "Bearer legacy-board-key")
        .body(Body::from(json!({ "optionId": "go" }).to_string()))
        .expect("request");
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // The guard runs before any effect: decision still open,
    // zero executions, blocker edge row untouched.
    let rows = blockers_of(&store, target).await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].0, row_id);
    assert!(
        store
            .list_decision_effect_executions(decision_id)
            .await
            .expect("executions")
            .is_empty()
    );

    // The same decision still decides under the local board,
    // proving the 401 was the identity gate, not a dead row.
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert!(blockers_of(&store, target).await.is_empty());
}
