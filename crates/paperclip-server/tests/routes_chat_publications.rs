//! Chat publications route tests (Phase 22 D1): the four
//! publication routes staging `pending` rows with live dispatch
//! deferred loud. Oneshot + in-memory store only; no provider
//! call is ever made (rows carry the D22-1 deferred string).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_db::{CHAT_PUBLICATION_DISPATCH_DEFERRED, NewIssue};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::routes_chat::routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const DISPATCH_DEFERRED: &str = "outbound dispatch is deferred loud in the bounded core; publication is staged pending and no message was sent";
const ATTACHMENTS_DEFERRED: &str =
    "chat board message attachments are deferred loud in the bounded core; no message was sent";
const FILE_TRANSFER_DEFERRED: &str =
    "Teams file transfer resolution is deferred loud in the bounded core; no transfer was resolved";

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

struct Fixture {
    endpoint_id: Uuid,
    conversation_id: Uuid,
    issue_id: Uuid,
    comment_id: Uuid,
}

async fn fixture(
    store: &paperclip_db::Store,
    company_id: Uuid,
    agent_id: Uuid,
    external: &str,
) -> Fixture {
    let endpoint = store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint");
    let issue = store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Chat hi".to_owned(),
                description: Some("hi".to_owned()),
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");
    let conversation = store
        .create_chat_conversation(
            company_id,
            endpoint.id,
            issue.id,
            external,
            "111.1",
            1,
            external,
            None,
            false,
        )
        .await
        .expect("conversation");
    let conversation_id =
        Uuid::parse_str(conversation["id"].as_str().expect("conv id")).expect("uuid");
    let comment_id = store
        .create_comment(
            company_id,
            issue.id,
            None,
            Some("chat:slack:U1"),
            None,
            "hello staged",
            None,
            None,
        )
        .await
        .expect("comment");
    Fixture {
        endpoint_id: endpoint.id,
        conversation_id,
        issue_id: issue.id,
        comment_id,
    }
}

async fn publication_count(store: &paperclip_db::Store) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM chat_publications")
        .fetch_one(store.pool())
        .await
        .expect("count publications")
}

async fn agent_key(
    store: &paperclip_db::Store,
    agent_id: Uuid,
    company_id: Uuid,
    raw: &str,
) -> String {
    store
        .insert_agent_key(agent_id, company_id, "t", &hash_agent_key(raw), "user-1")
        .await
        .expect("agent key");
    raw.to_owned()
}

fn create_uri(fx: &Fixture) -> String {
    format!(
        "/api/chat-endpoints/{}/conversations/{}/publications",
        fx.endpoint_id, fx.conversation_id
    )
}

#[tokio::test]
async fn r1_comment_arm_stages_pending_row() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R1").await;
    let app_router = router(state);

    let (status, body) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": fx.comment_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["state"], "pending", "{body}");
    assert_eq!(body["redactedError"], DISPATCH_DEFERRED, "{body}");
    assert_eq!(
        body["idempotencyKey"],
        format!("explicit:{}:{}", fx.comment_id, fx.endpoint_id)
    );
    assert_eq!(body["commentId"], fx.comment_id.to_string(), "{body}");
    assert_eq!(body["providerMessageId"], Value::Null, "{body}");
    assert_eq!(body["publishedAt"], Value::Null, "{body}");
    assert_eq!(publication_count(&store).await, 1);
    let payload: String = sqlx::query_scalar("SELECT payload FROM chat_publications")
        .fetch_one(store.pool())
        .await
        .expect("payload");
    assert!(payload.contains("hello staged"), "{payload}");
    assert_eq!(CHAT_PUBLICATION_DISPATCH_DEFERRED, DISPATCH_DEFERRED);
}

#[tokio::test]
async fn r2_comment_arm_replay_returns_same_head() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R2").await;
    let app_router = router(state);

    let (status, first) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": fx.comment_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, second) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": fx.comment_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["id"], first["id"], "{second}");
    assert_eq!(publication_count(&store).await, 1);
}

#[tokio::test]
async fn r3_board_arm_creates_comment_and_is_idempotent() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R3").await;
    let app_router = router(state);
    let comments_before = store
        .list_comments(fx.issue_id)
        .await
        .expect("comments")
        .len();

    let question = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
         continuation_policy, requested_resolver_policy, effective_resolver_policy, \
         effective_resolver_policy_source, title, payload, created_at, updated_at) \
         VALUES (?, ?, ?, 'request_confirmation', 'pending', 'none', 'anyone', 'anyone', \
         'requested', 'Blue?', '{\"supersedeOnUserComment\":true}', \
         '2026-12-25T00:00:00.000Z', '2026-12-25T00:00:00.000Z')",
    )
    .bind(question.to_string())
    .bind(company_id.to_string())
    .bind(fx.issue_id.to_string())
    .execute(store.pool())
    .await
    .expect("question");

    let payload = json!({ "body": "board hello", "idempotencyKey": "board-key-0123456789" });
    let (status, first) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        payload.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    assert_eq!(first["state"], "pending", "{first}");
    assert_eq!(
        first["idempotencyKey"],
        format!(
            "explicit-board:{}:{}:board-key-0123456789",
            fx.endpoint_id, fx.conversation_id
        )
    );
    let comments_after = store.list_comments(fx.issue_id).await.expect("comments");
    assert_eq!(comments_after.len(), comments_before + 1);
    assert_eq!(
        first["commentId"],
        comments_after.last().expect("new comment")["id"]
    );
    // It ends a question as any comment of a person does.
    let question = store
        .get_interaction(company_id, fx.issue_id, question)
        .await
        .expect("question")
        .expect("still there");
    assert_eq!(question["status"], "expired", "{question}");
    assert_eq!(question["result"]["commentId"], first["commentId"]);

    let (status, second) = send_json(app_router.clone(), "POST", &create_uri(&fx), payload).await;
    assert_eq!(status, StatusCode::CREATED, "{second}");
    assert_eq!(second["id"], first["id"], "{second}");
    assert_eq!(
        store
            .list_comments(fx.issue_id)
            .await
            .expect("comments")
            .len(),
        comments_before + 1
    );
    assert_eq!(publication_count(&store).await, 1);
}

#[tokio::test]
async fn r4_create_fences_write_nothing() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R4").await;
    let foreign_fx = fixture(&store, company_id, agent_id, "C22R4B").await;
    let app_router = router(state);
    let body = json!({ "body": "reply", "idempotencyKey": "0123456789abcdef" });

    // Unknown conversation -> 404.
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/conversations/{}/publications",
            fx.endpoint_id,
            Uuid::new_v4()
        ),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(publication_count(&store).await, 0);

    // Conversation under a foreign endpoint -> 404.
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/conversations/{}/publications",
            fx.endpoint_id, foreign_fx.conversation_id
        ),
        body.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(publication_count(&store).await, 0);

    // Agent actor -> 403 (create is board-only).
    let key = agent_key(&store, agent_id, company_id, "assignee-key").await;
    let (status, resp) = send_agent(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        &key,
        Some(body.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
    assert_eq!(publication_count(&store).await, 0);

    // Wrong-company endpoint -> 404 for this company's agent.
    let other = store
        .create_company("Other", "OTH")
        .await
        .expect("other company");
    let other_agent = store
        .create_agent(
            other.id,
            "Foreign",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("other agent");
    let other_fx = fixture(&store, other.id, other_agent.id, "C22R4C").await;
    let (status, resp) = send_agent(
        app_router.clone(),
        "POST",
        &create_uri(&other_fx),
        &key,
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    assert_eq!(publication_count(&store).await, 0);
}

#[tokio::test]
async fn r5_validation_refusals_write_nothing() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R5").await;
    let app_router = router(state);
    let comments_before = store
        .list_comments(fx.issue_id)
        .await
        .expect("comments")
        .len();
    let att = Uuid::new_v4().to_string();
    let many: Vec<Value> = (0..21).map(|_| json!(Uuid::new_v4().to_string())).collect();
    let cases = [
        json!({ "body": "x", "idempotencyKey": "0123456789abcdef", "bogus": 1 }),
        json!({ "commentId": fx.comment_id.to_string(), "body": "x" }),
        json!({ "body": "x", "idempotencyKey": "short" }),
        json!({ "body": "x", "idempotencyKey": "0123456789abcdef", "attachmentIds": many }),
        json!({ "body": "x", "idempotencyKey": "0123456789abcdef", "attachmentIds": [att.clone(), att] }),
    ];
    for case in cases {
        let (status, resp) = send_json(app_router.clone(), "POST", &create_uri(&fx), case).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
        assert_eq!(publication_count(&store).await, 0);
        assert_eq!(
            store
                .list_comments(fx.issue_id)
                .await
                .expect("comments")
                .len(),
            comments_before
        );
    }
}

#[tokio::test]
async fn r6_attachments_refused_loud() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R6").await;
    let app_router = router(state);
    let comments_before = store
        .list_comments(fx.issue_id)
        .await
        .expect("comments")
        .len();

    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "body": "x", "idempotencyKey": "0123456789abcdef", "attachmentIds": [Uuid::new_v4().to_string()] }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"], ATTACHMENTS_DEFERRED, "{resp}");
    assert_eq!(publication_count(&store).await, 0);
    assert_eq!(
        store
            .list_comments(fx.issue_id)
            .await
            .expect("comments")
            .len(),
        comments_before
    );
}

#[tokio::test]
async fn r7_explicit_mode_refused() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R7").await;
    let app_router = router(state);
    sqlx::query("UPDATE chat_endpoints SET publication_mode = 'explicit' WHERE id = ?")
        .bind(fx.endpoint_id.to_string())
        .execute(store.pool())
        .await
        .expect("set explicit");
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "body": "x", "idempotencyKey": "0123456789abcdef" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"], "Use an explicit email send action", "{resp}");
    assert_eq!(publication_count(&store).await, 0);
}

#[tokio::test]
async fn r8_status_batch_counters_and_fences() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R8").await;
    let app_router = router(state);

    let (status, first) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": fx.comment_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let first_id = Uuid::parse_str(first["id"].as_str().expect("id")).expect("uuid");
    let (second_row, inserted) = store
        .create_chat_publication(
            company_id,
            fx.endpoint_id,
            fx.conversation_id,
            fx.issue_id,
            Some(fx.comment_id),
            "second-part-key-0123456",
            &json!({ "text": "second part" }),
        )
        .await
        .expect("second part");
    assert!(inserted);
    for (id, stamp) in [
        (first_id, "2026-12-09T00:00:01.000Z"),
        (second_row.id, "2026-12-09T00:00:02.000Z"),
    ] {
        sqlx::query("UPDATE chat_publications SET created_at = ? WHERE id = ?")
            .bind(stamp)
            .bind(id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp");
    }
    let status_uri = format!(
        "/api/chat-endpoints/{}/conversations/{}/publications/{}/status",
        fx.endpoint_id, fx.conversation_id, first_id
    );
    let (status, resp) = send(
        app_router.clone(),
        request("GET", &status_uri)
            .body(Body::empty())
            .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    assert_eq!(resp["total"], 2, "{resp}");
    assert_eq!(resp["published"], 0, "{resp}");
    assert_eq!(resp["settled"], 0, "{resp}");
    assert_eq!(resp["canDismiss"], false, "{resp}");
    assert_eq!(resp["publication"]["id"], first_id.to_string(), "{resp}");
    assert_eq!(resp["publication"]["state"], "pending", "{resp}");
    let parts = resp["parts"].as_array().expect("parts");
    assert_eq!(parts.len(), 2, "{resp}");
    assert_eq!(parts[0]["id"], first_id.to_string(), "{resp}");
    assert_eq!(parts[1]["id"], second_row.id.to_string(), "{resp}");

    // Unknown anchor -> 404.
    let (status, resp) = send(
        app_router.clone(),
        request(
            "GET",
            &format!(
                "/api/chat-endpoints/{}/conversations/{}/publications/{}/status",
                fx.endpoint_id,
                fx.conversation_id,
                Uuid::new_v4()
            ),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");

    // Wrong-conversation anchor -> 404.
    let (status, resp) = send(
        app_router.clone(),
        request(
            "GET",
            &format!(
                "/api/chat-endpoints/{}/conversations/{}/publications/{}/status",
                fx.endpoint_id,
                Uuid::new_v4(),
                first_id
            ),
        )
        .body(Body::empty())
        .expect("request"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");

    // Assigned agent -> 200; other agent -> 403.
    let assigned = agent_key(&store, agent_id, company_id, "assignee-key").await;
    let (status, resp) = send_agent(app_router.clone(), "GET", &status_uri, &assigned, None).await;
    assert_eq!(status, StatusCode::OK, "{resp}");
    let nosy = store
        .create_agent(
            company_id,
            "Nosy",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("nosy");
    let nosy_key = agent_key(&store, nosy.id, company_id, "unrelated-key").await;
    let (status, resp) = send_agent(app_router.clone(), "GET", &status_uri, &nosy_key, None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
}

#[tokio::test]
async fn r9_replay_resolve_guards_no_transition() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22R9").await;
    let app_router = router(state);
    let (status, created) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": fx.comment_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let pub_id = created["id"].as_str().expect("id").to_owned();
    let replay_uri = format!(
        "/api/chat-endpoints/{}/publications/{}/replay",
        fx.endpoint_id, pub_id
    );
    let resolve_uri = format!(
        "/api/chat-endpoints/{}/publications/{}/resolve",
        fx.endpoint_id, pub_id
    );

    // Replay on pending -> 409 exact guard.
    let (status, resp) = send_json(app_router.clone(), "POST", &replay_uri, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(
        resp["error"], "Only a failed publication can be replayed",
        "{resp}"
    );

    // Resolve on pending -> 409 exact guard.
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &resolve_uri,
        json!({ "action": "cancel" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{resp}");
    assert_eq!(
        resp["error"], "Only an unconfirmed publication needs an operator resolution",
        "{resp}"
    );

    // Resolve with fileTransfer -> 422 D22-4 string.
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &resolve_uri,
        json!({ "action": "mark_delivered", "fileTransfer": { "phase": "delivered", "version": 1 } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    assert_eq!(resp["error"], FILE_TRANSFER_DEFERRED, "{resp}");

    // Unknown ids -> 404.
    let unknown = Uuid::new_v4();
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/publications/{}/replay",
            fx.endpoint_id, unknown
        ),
        json!({}),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &format!(
            "/api/chat-endpoints/{}/publications/{}/resolve",
            fx.endpoint_id, unknown
        ),
        json!({ "action": "cancel" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");

    // Row stays pending: no transition faked.
    let row = store
        .get_chat_publication(
            company_id,
            fx.endpoint_id,
            None,
            Uuid::parse_str(&pub_id).expect("uuid"),
        )
        .await
        .expect("get")
        .expect("row");
    assert_eq!(row.state, "pending");
    assert_eq!(publication_count(&store).await, 1);
}

async fn stored_payload_text(store: &paperclip_db::Store) -> String {
    let payload: String = sqlx::query_scalar("SELECT payload FROM chat_publications")
        .fetch_one(store.pool())
        .await
        .expect("payload");
    let value: Value = serde_json::from_str(&payload).expect("payload json");
    value["text"].as_str().expect("payload text").to_owned()
}

/// Gap-fix F2 (board arm): the stored payload is projected while
/// the issue comment keeps the verbatim body.
#[tokio::test]
async fn r10_board_arm_payload_projected_comment_verbatim() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22RG").await;
    let app_router = router(state);
    let body_text = "hello <thinking>hidden-thought</thinking> \
                     https://example.com/x?token=sekret99 @channel \
                     password: \"correct horse battery\"";
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "body": body_text, "idempotencyKey": "gapfix-proj-0123456789" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payload = stored_payload_text(&store).await;
    assert!(payload.contains("hello"), "{payload}");
    assert!(!payload.contains("hidden-thought"), "{payload}");
    assert!(!payload.contains("sekret99"), "{payload}");
    assert!(!payload.contains("correct horse battery"), "{payload}");
    assert!(payload.contains("https://example.com/x"), "{payload}");
    assert!(payload.contains("@\u{200b}channel"), "{payload:?}");
    // Raw comment storage is verbatim (trimmed body only).
    let raw_body: String = sqlx::query_scalar("SELECT body FROM issue_comments WHERE id = ?")
        .bind(resp["commentId"].as_str().expect("comment id"))
        .fetch_one(store.pool())
        .await
        .expect("comment body");
    assert_eq!(raw_body, body_text);
}

/// Gap-fix F2 (comment arm): projected payload, comment row in
/// the database untouched.
#[tokio::test]
async fn r11_comment_arm_payload_projected() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22RH").await;
    let app_router = router(state);
    let dirty_id = store
        .create_comment(
            company_id,
            fx.issue_id,
            None,
            Some("chat:slack:U1"),
            None,
            "visible <thinking>hidden-thought</thinking> tail",
            None,
            None,
        )
        .await
        .expect("dirty comment");
    let (status, resp) = send_json(
        app_router.clone(),
        "POST",
        &create_uri(&fx),
        json!({ "commentId": dirty_id.to_string() }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{resp}");
    let payload = stored_payload_text(&store).await;
    // Upstream removal leaves both surrounding spaces in place.
    assert_eq!(payload, "visible  tail");
    let raw_body: String = sqlx::query_scalar("SELECT body FROM issue_comments WHERE id = ?")
        .bind(dirty_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("comment body");
    assert_eq!(raw_body, "visible <thinking>hidden-thought</thinking> tail");
}

/// Gap-fix F1 (route level): concurrent duplicate board posts
/// stage exactly one publication and one new comment.
#[tokio::test]
async fn r12_concurrent_board_duplicates_stage_once() {
    let (state, store, company_id, agent_id) = seeded().await;
    let fx = fixture(&store, company_id, agent_id, "C22RI").await;
    let comments_before = store
        .list_comments(fx.issue_id)
        .await
        .expect("comments")
        .len();
    let payload = json!({ "body": "concurrent hello", "idempotencyKey": "gapfix-conc-0123456789" });
    let mut handles = Vec::new();
    for _ in 0..4 {
        let app_router = router(state.clone());
        let uri = create_uri(&fx);
        let payload = payload.clone();
        handles.push(tokio::spawn(async move {
            send_json(app_router, "POST", &uri, payload).await
        }));
    }
    let mut ids = Vec::new();
    for handle in handles {
        let (status, resp) = handle.await.expect("spawn");
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        ids.push(resp["id"].clone());
    }
    assert!(ids.iter().all(|id| *id == ids[0]), "{ids:?}");
    assert_eq!(publication_count(&store).await, 1);
    assert_eq!(
        store
            .list_comments(fx.issue_id)
            .await
            .expect("comments")
            .len(),
        comments_before + 1
    );
}
