//! Phase 17 Y2 server tests (contract
//! `docs/plans/2026-12-09-phase17-contract.md` section 5.2
//! pin 6): the six secret-proposal routes — run-bound agent
//! create/list/withdraw, board list/approve/reject with
//! definition-admin gating for secret-kind, lazy expiry
//! sweep, quota, approval effects (secret create, binding +
//! adapterConfig ref), and the deferred loud 422 rows
//! (non-local provider vaults; the user-scope row flipped
//! to declaration mediation in Phase 21, see
//! `routes_secrets_phase21.rs`).
//!
//! Oneshot + in-memory SQLite only; fake fixtures only; no
//! ports, no network, no real provider calls.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use paperclip_db::{NewIssue, NewProviderConfig, NewSecret, SecretProposalRow, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_core;
use paperclip_server::routes_issues;
use paperclip_server::routes_secrets;
use paperclip_server::services::run_token::mint_run_token;
use paperclip_server::services::secrets::{LocalEncryptedProvider, SecretProvider};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const MASTER: &str = "01234567890123456789012345678901";
const RUN_SECRET: &str = "phase17-y2-run-secret-0123456789ab";
const STAMP: &str = "2026-06-01T12:00:00.000Z";
const VALUE: &str = "x2-fake-secret-value";
const PROPOSAL_VALUE: &str = "proposal-fake-value-123";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
    agent_r: Uuid,
    agent_b: Uuid,
    agent_c: Uuid,
    issue_a: Uuid,
    run_a: Uuid,
    token_a: String,
    token_r: String,
    token_b: String,
    token_q: String,
    member_cookie: String,
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

async fn setup(strict: bool) -> (Router, Store, Seed) {
    let store = Store::connect_memory().await.expect("memory store");
    let company_a = store
        .create_company("Alpha", "PXA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "PXB")
        .await
        .expect("company b");
    let agent_a = make_agent(&store, company_a.id, "Proposer").await;
    let agent_r = make_agent(&store, company_a.id, "Report").await;
    let agent_b = make_agent(&store, company_a.id, "Stranger").await;
    let agent_c = make_agent(&store, company_b.id, "Outsider").await;
    store
        .insert_agent_key(
            agent_a.id,
            company_a.id,
            "t",
            &hash_agent_key("key-a"),
            "user-1",
        )
        .await
        .expect("key a");
    store
        .insert_agent_key(
            agent_b.id,
            company_a.id,
            "t",
            &hash_agent_key("key-b"),
            "user-1",
        )
        .await
        .expect("key b");
    // Report reports to Proposer (self_and_reports chain).
    sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
        .bind(agent_a.id.to_string())
        .bind(agent_r.id.to_string())
        .execute(store.pool())
        .await
        .expect("reports_to");
    let issue_a = store
        .create_issue(
            company_a.id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Origin".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_a.id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue a")
        .id;
    let snapshot = json!({
        "issueId": issue_a.to_string(),
        "paperclipSecrets": { "manifest": [] },
    });
    let (run_a, token_a) = seed_run(&store, company_a.id, agent_a.id, "running", &snapshot).await;
    let (_run_r, token_r) = seed_run(&store, company_a.id, agent_r.id, "running", &snapshot).await;
    let (_run_b, token_b) = seed_run(&store, company_a.id, agent_b.id, "running", &snapshot).await;
    let (_run_q, token_q) = seed_run(&store, company_a.id, agent_a.id, "queued", &snapshot).await;
    // Origin issue resolution reads execution_run_id.
    sqlx::query("UPDATE issues SET execution_run_id = ? WHERE id = ?")
        .bind(run_a.to_string())
        .bind(issue_a.to_string())
        .execute(store.pool())
        .await
        .expect("issue execution run");
    let member_cookie = make_session(&store, company_a.id, "member").await;
    let home = std::env::temp_dir().join(format!(
        "paperclip-secrets-phase17-test-{}",
        std::process::id()
    ));
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SECRETS_MASTER_KEY" => Some(MASTER.to_owned()),
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        "PAPERCLIP_SECRETS_STRICT_MODE" => strict.then(|| "true".to_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_issues::routes())
        .merge(routes_secrets::routes())
        .with_state(state);
    (
        router,
        store,
        Seed {
            company_a: company_a.id,
            company_b: company_b.id,
            agent_a: agent_a.id,
            agent_r: agent_r.id,
            agent_b: agent_b.id,
            agent_c: agent_c.id,
            issue_a,
            run_a,
            token_a,
            token_r,
            token_b,
            token_q,
            member_cookie,
        },
    )
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> paperclip_domain::Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent")
}

/// Plain-member board session (cookie value) for the
/// definition-admin gate tests.
async fn make_session(store: &Store, cid: Uuid, role: &str) -> String {
    let user = store
        .create_user(
            "Member",
            &format!("member17-{}@example.test", Uuid::new_v4()),
            None,
        )
        .await
        .expect("user");
    store
        .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
        .await
        .expect("membership");
    let raw = format!("test-session-{}", Uuid::new_v4());
    store
        .create_session(
            user.id,
            &sha256_hex(&raw),
            paperclip_domain::now() + time::Duration::hours(4),
        )
        .await
        .expect("session");
    raw
}

/// Seed one heartbeat run + minted token (status stored
/// verbatim so tests can mint queued runs).
async fn seed_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    status: &str,
    snapshot: &Value,
) -> (Uuid, String) {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', NULL, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(status)
    .bind(snapshot.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    let token = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        agent_id,
        company_id,
        id,
        "user-1",
    );
    store
        .set_run_token(
            id,
            &sha256_hex(&token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    (id, token)
}

/// Seed a secret row directly (ciphertext minted under the
/// test master key). Returns secret id + ciphertext.
async fn seed_secret(store: &Store, company_id: Uuid, key: &str, scope: &str) -> (Uuid, String) {
    let master: [u8; 32] = MASTER.as_bytes().try_into().expect("32-byte master");
    let ciphertext = LocalEncryptedProvider::from_master_key(&master)
        .encrypt(&company_id.to_string(), VALUE)
        .expect("encrypt fixture");
    let secret = store
        .create_secret_wide(NewSecret {
            company_id,
            name: key.to_owned(),
            key: Some(key.to_owned()),
            scope: scope.to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: Some(format!("desc-{key}")),
            external_ref: None,
            provider_config_id: None,
            owner_user_id: (scope == "user").then(|| "user-1".to_owned()),
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(VALUE),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .expect("seed secret");
    (secret.id, ciphertext)
}

#[allow(clippy::too_many_arguments)]
async fn seed_binding(
    store: &Store,
    company_id: Uuid,
    secret_id: Uuid,
    target_type: &str,
    target_id: &str,
    config_path: &str,
    version_selector: &str,
) -> String {
    let id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO company_secret_bindings (id, company_id, secret_id, target_type, \
         target_id, config_path, version_selector, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(target_type)
    .bind(target_id)
    .bind(config_path)
    .bind(version_selector)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

fn decrypt_value(company_id: Uuid, ciphertext: &str) -> String {
    let master: [u8; 32] = MASTER.as_bytes().try_into().expect("32-byte master");
    LocalEncryptedProvider::from_master_key(&master)
        .decrypt(&company_id.to_string(), ciphertext)
        .expect("decrypt fixture")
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
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

fn session_request(
    method: Method,
    uri: &str,
    body: Option<Value>,
    raw_token: &str,
) -> Request<Body> {
    let mut req = board_request(method, uri, body);
    req.headers_mut().insert(
        axum::http::header::COOKIE,
        format!("pc_session={raw_token}")
            .parse()
            .expect("cookie header"),
    );
    req
}

fn bearer_request(
    method: Method,
    uri: &str,
    credential: &str,
    body: Option<Value>,
) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {credential}"),
        )
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request")
}

async fn send_full(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = router.clone().oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _headers, value) = send_full(router, req).await;
    (status, value)
}

fn error_text(body: &Value) -> String {
    body["error"].as_str().unwrap_or_default().to_owned()
}

async fn create_secret_proposal(router: &Router, token: &str, name: &str) -> (StatusCode, Value) {
    send(
        router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            token,
            Some(json!({
                "kind": "secret",
                "name": name,
                "value": PROPOSAL_VALUE,
                "justification": "need it",
            })),
        ),
    )
    .await
}

async fn create_binding_proposal(
    router: &Router,
    token: &str,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({ "kind": "binding", "justification": "bind it" });
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().cloned().unwrap_or_default());
    send(
        router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            token,
            Some(body),
        ),
    )
    .await
}

async fn approve(
    router: &Router,
    cid: Uuid,
    proposal_id: &str,
    body: Value,
) -> (StatusCode, Value) {
    send(
        router,
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/secret-proposals/{proposal_id}/approve"),
            Some(body),
        ),
    )
    .await
}

async fn reject(router: &Router, cid: Uuid, proposal_id: &str, body: Value) -> (StatusCode, Value) {
    send(
        router,
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/secret-proposals/{proposal_id}/reject"),
            Some(body),
        ),
    )
    .await
}

async fn proposal_row(store: &Store, cid: Uuid, id: Uuid) -> SecretProposalRow {
    store
        .get_secret_proposal(cid, id)
        .await
        .expect("get proposal")
        .expect("proposal exists")
}

async fn agent_adapter_config(store: &Store, agent_id: Uuid) -> Value {
    store
        .get_agent(agent_id)
        .await
        .expect("get agent")
        .adapter_config
}

async fn bindings_for(store: &Store, cid: Uuid, agent_id: Uuid) -> Vec<Value> {
    store
        .list_agent_secret_bindings(cid, agent_id)
        .await
        .expect("list bindings")
}

#[tokio::test]
async fn secret_proposal_create_approve_happy() {
    let (router, store, seed) = setup(false).await;
    let (status, created) = create_secret_proposal(&router, &seed.token_a, "team/api-key").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["kind"], "secret");
    assert_eq!(created["status"], "pending");
    assert_eq!(created["proposedName"], "team/api-key");
    assert_eq!(created["proposedKey"], "api-key");
    assert_eq!(created["originRunId"], seed.run_a.to_string());
    assert_eq!(created["proposedBy"]["id"], seed.agent_a.to_string());
    assert_eq!(created["proposedBy"]["name"], "Proposer");
    let look = &created["proposedBy"]["appearance"];
    assert_eq!(look["characterVersion"], "cap-v1");
    assert_eq!(created["target"], Value::Null);
    assert_eq!(created["originIssue"]["id"], seed.issue_a.to_string());
    assert_eq!(created["originIssue"]["title"], "Origin");
    assert!(created["originIssue"]["key"].is_string(), "{created}");
    assert!(
        created["originIssue"]["key"]
            .as_str()
            .unwrap()
            .contains('-')
    );
    // Agent view strips fingerprint/length; no ciphertext/value anywhere.
    assert!(created.get("valueFingerprintSha256").is_none(), "{created}");
    assert!(created.get("valueLength").is_none(), "{created}");
    assert!(created.get("valueCiphertext").is_none(), "{created}");
    let wire = serde_json::to_string(&created).expect("serialize");
    assert!(!wire.contains(PROPOSAL_VALUE), "plaintext leaked: {wire}");
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();

    // Board list: board view carries fingerprint/length + gate fields.
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!("/api/companies/{}/secret-proposals", seed.company_a),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("bare array");
    assert_eq!(items.len(), 1, "{listed}");
    assert_eq!(items[0]["valueLength"], PROPOSAL_VALUE.len());
    assert!(items[0]["valueFingerprintSha256"].is_string());
    assert_eq!(items[0]["viewerCanApprove"], true);
    assert_eq!(items[0]["approveBlockReason"], Value::Null);
    assert!(
        !serde_json::to_string(&listed)
            .expect("serialize")
            .contains(PROPOSAL_VALUE)
    );

    // Approve (local-implicit board is definition-admin): secret
    // created and decryptable; proposal scrubbed.
    let (status, approved) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["viewerCanApprove"], false);
    assert_eq!(
        approved["approveBlockReason"],
        "Proposal is no longer pending"
    );
    let created_secret_id = approved["createdSecretId"]
        .as_str()
        .expect("created secret id")
        .to_owned();
    let secret = store
        .get_secret(Uuid::parse_str(&created_secret_id).expect("uuid"))
        .await
        .expect("get secret")
        .expect("secret exists");
    assert_eq!(secret.name, "team/api-key");
    assert_eq!(secret.key, "api-key");
    assert_eq!(secret.scope, "company");
    assert_eq!(
        decrypt_value(seed.company_a, &secret.ciphertext),
        PROPOSAL_VALUE
    );
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&proposal_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.status, "approved");
    assert!(
        row.value_ciphertext.is_none(),
        "ciphertext must be scrubbed"
    );
    assert!(row.ciphertext_scrubbed_at.is_some());

    // Double approve is a 409.
    let (status, again) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{again}");
    assert_eq!(error_text(&again), "Only pending proposals can be resolved");
}

#[tokio::test]
async fn secret_proposal_validation_and_agent_gates() {
    let (router, _store, seed) = setup(false).await;
    async fn post(router: &Router, credential: &str, body: Value) -> (StatusCode, Value) {
        send(
            router,
            bearer_request(
                Method::POST,
                "/api/agents/me/secret-proposals",
                credential,
                Some(body),
            ),
        )
        .await
    }
    // kind missing/other.
    let (status, body) = post(&router, &seed.token_a, json!({ "name": "x" })).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(error_text(&body), "kind must be secret or binding");
    // Bad secret name (empty segment).
    let (status, body) = post(
        &router,
        &seed.token_a,
        json!({ "kind": "secret", "name": "a//b", "value": "v", "justification": "j" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "Secret name must be a slash-separated path without empty segments"
    );
    // Blank justification.
    let (status, body) = post(
        &router,
        &seed.token_a,
        json!({ "kind": "secret", "name": "ok/name", "value": "v", "justification": "  " }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Empty value.
    let (status, body) = post(
        &router,
        &seed.token_a,
        json!({ "kind": "secret", "name": "ok/name", "value": "", "justification": "j" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(error_text(&body), "Secret value is required");
    // Oversized value (> 64 KiB).
    let (status, body) = post(
        &router,
        &seed.token_a,
        json!({
            "kind": "secret", "name": "ok/name",
            "value": "x".repeat(64 * 1024 + 1), "justification": "j",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "Secret value must be at most 65536 bytes"
    );
    // Name whose derived key normalizes to empty.
    let (status, body) = post(
        &router,
        &seed.token_a,
        json!({ "kind": "secret", "name": "!!!", "value": "v", "justification": "j" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(error_text(&body), "Secret key is required");

    // Board actor on an agent route: 403.
    let (status, body) = send(
        &router,
        board_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            Some(json!({ "kind": "secret", "name": "a/b", "value": "v", "justification": "j" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // API-key agent (no run): 403 automatically.
    let (status, body) = post(
        &router,
        "key-a",
        json!({ "kind": "secret", "name": "a/b", "value": "v", "justification": "j" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Queued (non-running) run token: 403 at the running recheck.
    let (status, body) = post(
        &router,
        &seed.token_q,
        json!({ "kind": "secret", "name": "a/b", "value": "v", "justification": "j" }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Strict mode refuses before any fetch.
    let (strict_router, _strict_store, strict_seed) = setup(true).await;
    let (status, body) = create_secret_proposal(&strict_router, &strict_seed.token_a, "a/b").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn binding_secret_approve_full_chain() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "API_KEY", "company").await;
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "secretId": secret_id.to_string(), "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["kind"], "binding");
    assert_eq!(created["configPath"], "env.API_KEY");
    assert_eq!(created["secretId"], secret_id.to_string());
    assert_eq!(created["secretName"], "API_KEY");
    assert_eq!(created["target"]["id"], seed.agent_a.to_string());
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();

    let (status, approved) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["appliedBindingConfigPath"], "env.API_KEY");

    // adapter_config gained the secret_ref; the binding row exists.
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(
        config["env"]["API_KEY"],
        json!({ "type": "secret_ref", "secretId": secret_id.to_string(), "version": "latest" })
    );
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert!(
        bindings
            .iter()
            .any(|b| b["configPath"] == "env.API_KEY" && b["secretId"] == secret_id.to_string()),
        "{bindings:?}"
    );

    // Full chain: agent-me list exposes the key, value resolves.
    let (status, listed) = send(
        &router,
        bearer_request(Method::GET, "/api/agents/me/secrets", &seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let keys: Vec<&str> = listed["secrets"]
        .as_array()
        .expect("secrets array")
        .iter()
        .filter_map(|s| s["key"].as_str())
        .collect();
    assert!(keys.contains(&"API_KEY"), "{listed}");
    let (status, value) = send(
        &router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secrets/API_KEY/value",
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{value}");
    assert_eq!(value["value"], VALUE);
}

#[tokio::test]
async fn binding_access_path_and_source_config_path() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "SRC_KEY", "company").await;
    seed_binding(
        &store,
        seed.company_a,
        secret_id,
        "agent",
        &seed.agent_a.to_string(),
        "env.SRC",
        "latest",
    )
    .await;
    // sourceConfigPath resolves through the proposer's own binding.
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "access.API" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["secretId"], secret_id.to_string());
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();
    let (status, approved) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(
        config["access.API"],
        json!({ "type": "secret_ref", "secretId": secret_id.to_string(), "version": "latest" })
    );
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert!(
        bindings.iter().any(|b| b["configPath"] == "access.API"),
        "{bindings:?}"
    );

    // Report target allowed (agent_r reports to the proposer).
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": seed.agent_r.to_string(),
            "configPath": "env.REPORT_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["target"]["id"], seed.agent_r.to_string());
}

#[tokio::test]
async fn binding_create_validation_matrix() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "API_KEY", "company").await;
    // Zero references -> inline 400.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        error_text(&body),
        "Binding proposals require exactly one of secretId, sourceConfigPath, or secretProposalId"
    );
    // Two references -> inline 400.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "sourceConfigPath": "env.SRC",
            "configPath": "env.API_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Bad configPath shapes.
    for bad in ["foo", "env.1BAD", "env.", "other.KEY", "env.A-B"] {
        let (status, body) = create_binding_proposal(
            &router,
            &seed.token_a,
            json!({ "secretId": secret_id.to_string(), "configPath": bad }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}: {body}");
        assert_eq!(
            error_text(&body),
            "configPath must use env.<KEY> or access.<ALIAS>"
        );
    }
    // Bad sourceConfigPath shape.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "bogus", "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "sourceConfigPath must use env.<KEY> or access.<ALIAS>"
    );
    // Missing source binding -> 404 pinned message.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.NOPE", "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Source secret binding not found");
    // Unknown / malformed secretId -> 404.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "secretId": Uuid::new_v4().to_string(), "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Secret not found");
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "secretId": "not-a-uuid", "configPath": "env.API_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Stranger target -> 403 pinned message; missing target -> 404.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": seed.agent_b.to_string(),
            "configPath": "env.API_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        error_text(&body),
        "Binding proposals may target only the proposing agent or its reports"
    );
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": Uuid::new_v4().to_string(),
            "configPath": "env.API_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "resource not found");
    // The cross-company target has the same response as the missing target.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": seed.agent_c.to_string(),
            "configPath": "env.API_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "resource not found");
    // Oversized justification (> 20000 chars) -> 422.
    let (status, body) = send(
        &router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            &seed.token_a,
            Some(json!({
                "kind": "binding",
                "secretId": secret_id.to_string(),
                "configPath": "env.API_KEY",
                "justification": "x".repeat(20_001),
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "Justification must be at most 20000 characters"
    );
}

#[tokio::test]
async fn binding_dependency_cascade_and_approved_separately() {
    let (router, store, seed) = setup(false).await;
    // Cascade path: dep pending, approve without cascade -> 409
    // exact; with cascade=true both approve, secret created once.
    let (status, dep) = create_secret_proposal(&router, &seed.token_a, "dep/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{dep}");
    let dep_id = dep["id"].as_str().expect("dep id").to_owned();
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretProposalId": dep_id,
            "configPath": "env.DEP_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    assert_eq!(binding["secretProposalName"], "dep/secret");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    let (status, body) = approve(&router, seed.company_a, &binding_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        error_text(&body),
        format!(
            "Binding proposal requires pending secret proposal {dep_id}; retry with cascade=true"
        )
    );
    let (status, approved) = approve(
        &router,
        seed.company_a,
        &binding_id,
        json!({ "cascade": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    let dep_row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&dep_id).expect("uuid"),
    )
    .await;
    assert_eq!(dep_row.status, "approved");
    assert!(dep_row.created_secret_id.is_some());
    let secrets = store
        .list_secrets(seed.company_a)
        .await
        .expect("list secrets");
    assert_eq!(
        secrets.iter().filter(|s| s.name == "dep/secret").count(),
        1,
        "{secrets:?}"
    );

    // Approved-separately path: binding created while dep is
    // pending, dep approved first, then the binding approves
    // without cascade.
    let (status, dep2) = create_secret_proposal(&router, &seed.token_a, "dep/two").await;
    assert_eq!(status, StatusCode::CREATED, "{dep2}");
    let dep2_id = dep2["id"].as_str().expect("dep2 id").to_owned();
    let (status, binding2) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretProposalId": dep2_id,
            "configPath": "env.DEP_TWO",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding2}");
    let binding2_id = binding2["id"].as_str().expect("binding2 id").to_owned();
    let (status, dep2_approved) = approve(&router, seed.company_a, &dep2_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{dep2_approved}");
    let (status, binding2_approved) =
        approve(&router, seed.company_a, &binding2_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{binding2_approved}");
    assert_eq!(binding2_approved["status"], "approved");

    // Terminal prerequisite at create time -> 422 exact.
    let (status, dep3) = create_secret_proposal(&router, &seed.token_a, "dep/three").await;
    assert_eq!(status, StatusCode::CREATED, "{dep3}");
    let dep3_id = dep3["id"].as_str().expect("dep3 id").to_owned();
    let (status, rejected) =
        reject(&router, seed.company_a, &dep3_id, json!({ "reason": "no" })).await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretProposalId": dep3_id,
            "configPath": "env.DEP_THREE",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "Prerequisite secret proposal is no longer pending; use secretId to reference an approved secret"
    );
}

async fn set_adapter_config(store: &Store, agent_id: Uuid, config: Value) {
    sqlx::query("UPDATE agents SET adapter_config = ? WHERE id = ?")
        .bind(config.to_string())
        .bind(agent_id.to_string())
        .execute(store.pool())
        .await
        .expect("set adapter config");
}

#[tokio::test]
async fn binding_adapter_conflict_rolls_back_and_blank_overwrites() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "API_KEY", "company").await;
    // Occupied slot with a different plain value: approve 409s
    // with no agent/binding/proposal mutation.
    set_adapter_config(
        &store,
        seed.agent_a,
        json!({ "env": { "CONFLICT_KEY": { "type": "plain", "value": "existing" } } }),
    )
    .await;
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "configPath": "env.CONFLICT_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    let (status, body) = approve(&router, seed.company_a, &binding_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        error_text(&body),
        "Agent config path already exists: env.CONFLICT_KEY"
    );
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(config["env"]["CONFLICT_KEY"]["value"], "existing");
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert!(
        bindings
            .iter()
            .all(|b| b["configPath"] != "env.CONFLICT_KEY"),
        "{bindings:?}"
    );
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&binding_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.status, "pending");

    // Blank-plain slot overwrites cleanly.
    set_adapter_config(
        &store,
        seed.agent_a,
        json!({ "env": { "BLANK_KEY": { "type": "plain", "value": "" } } }),
    )
    .await;
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "configPath": "env.BLANK_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    let (status, approved) = approve(&router, seed.company_a, &binding_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(config["env"]["BLANK_KEY"]["type"], "secret_ref");

    // Identical ref + existing same-secret binding: reuse, one row.
    set_adapter_config(
        &store,
        seed.agent_a,
        json!({
            "env": {
                "SAME_KEY": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "version": "latest",
                }
            }
        }),
    )
    .await;
    seed_binding(
        &store,
        seed.company_a,
        secret_id,
        "agent",
        &seed.agent_a.to_string(),
        "env.SAME_KEY",
        "latest",
    )
    .await;
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "configPath": "env.SAME_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    let (status, approved) = approve(&router, seed.company_a, &binding_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert_eq!(
        bindings
            .iter()
            .filter(|b| b["configPath"] == "env.SAME_KEY")
            .count(),
        1,
        "{bindings:?}"
    );
}

#[tokio::test]
async fn binding_reparent_breaks_snapshot_approve() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "API_KEY", "company").await;
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": seed.agent_r.to_string(),
            "configPath": "env.REPORT2",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    // Reparent the report under the stranger: the snapshot (and
    // current) chain no longer allows the proposer.
    sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
        .bind(seed.agent_b.to_string())
        .bind(seed.agent_r.to_string())
        .execute(store.pool())
        .await
        .expect("reparent");
    let (status, body) = approve(&router, seed.company_a, &binding_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(error_text(&body).contains("no longer allowed"), "{body}");
    let bindings = bindings_for(&store, seed.company_a, seed.agent_r).await;
    assert!(bindings.is_empty(), "{bindings:?}");
    let config = agent_adapter_config(&store, seed.agent_r).await;
    assert!(config.get("env").is_none(), "{config}");
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&binding_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.status, "pending");
}

#[tokio::test]
async fn reject_reason_order_and_withdraw_flow() {
    let (router, store, seed) = setup(false).await;
    let (status, created) = create_secret_proposal(&router, &seed.token_a, "rej/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();
    // Reason missing -> 422.
    let (status, body) = reject(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(error_text(&body), "Rejection reason is required");
    // Reason check precedes the fetch: unknown id + no reason -> 422.
    let unknown = Uuid::new_v4().to_string();
    let (status, body) = reject(&router, seed.company_a, &unknown, json!({})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Unknown id with a reason -> 404.
    let (status, body) = reject(&router, seed.company_a, &unknown, json!({ "reason": "no" })).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Secret proposal not found");
    // Happy reject: reason trimmed + stored; board view terminal.
    let (status, rejected) = reject(
        &router,
        seed.company_a,
        &proposal_id,
        json!({ "reason": "  no  " }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    assert_eq!(rejected["status"], "rejected");
    assert_eq!(rejected["resolutionReason"], "no");
    assert_eq!(rejected["viewerCanApprove"], false);
    assert_eq!(
        rejected["approveBlockReason"],
        "Proposal is no longer pending"
    );
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&proposal_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.resolution_reason.as_deref(), Some("no"));
    // Approve after reject -> 409.
    let (status, body) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Withdraw: non-proposer 403, proposer 200, terminal 409,
    // unknown 404.
    let (status, created2) = create_secret_proposal(&router, &seed.token_a, "wd/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{created2}");
    let p2 = created2["id"].as_str().expect("proposal id").to_owned();
    let (status, body) = send(
        &router,
        bearer_request(
            Method::DELETE,
            &format!("/api/agents/me/secret-proposals/{p2}"),
            &seed.token_b,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        error_text(&body),
        "Only the proposer can withdraw this proposal"
    );
    let (status, withdrawn) = send(
        &router,
        bearer_request(
            Method::DELETE,
            &format!("/api/agents/me/secret-proposals/{p2}"),
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{withdrawn}");
    assert_eq!(withdrawn["status"], "withdrawn");
    let (status, body) = send(
        &router,
        bearer_request(
            Method::DELETE,
            &format!("/api/agents/me/secret-proposals/{p2}"),
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = send(
        &router,
        bearer_request(
            Method::DELETE,
            &format!("/api/agents/me/secret-proposals/{unknown}"),
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn board_gates_member_views_and_cross_company() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, _ct) = seed_secret(&store, seed.company_a, "API_KEY", "company").await;
    let (status, secret_prop) = create_secret_proposal(&router, &seed.token_a, "gate/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{secret_prop}");
    let secret_pid = secret_prop["id"].as_str().expect("id").to_owned();
    let (status, binding_prop) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "configPath": "env.GATE_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding_prop}");
    let binding_pid = binding_prop["id"].as_str().expect("id").to_owned();

    // Member board list: both kinds blocked for non-admin
    // (GAP-FIX: binding-kind no longer falls back to
    // viewerCanApprove=true for plain board members).
    let (status, listed) = send(
        &router,
        session_request(
            Method::GET,
            &format!("/api/companies/{}/secret-proposals", seed.company_a),
            None,
            &seed.member_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("bare array");
    let secret_view = items
        .iter()
        .find(|i| i["id"] == secret_pid)
        .expect("secret view");
    assert_eq!(secret_view["viewerCanApprove"], false);
    assert_eq!(
        secret_view["approveBlockReason"],
        "Company admin access required"
    );
    let binding_view = items
        .iter()
        .find(|i| i["id"] == binding_pid)
        .expect("binding view");
    assert_eq!(binding_view["viewerCanApprove"], false);
    assert_eq!(
        binding_view["approveBlockReason"],
        "Company admin access required"
    );

    // Member approve/reject secret-kind -> 403 pinned message.
    let (status, body) = send(
        &router,
        session_request(
            Method::POST,
            &format!(
                "/api/companies/{}/secret-proposals/{secret_pid}/approve",
                seed.company_a
            ),
            Some(json!({})),
            &seed.member_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(error_text(&body), "Company admin access required");
    let (status, body) = send(
        &router,
        session_request(
            Method::POST,
            &format!(
                "/api/companies/{}/secret-proposals/{secret_pid}/reject",
                seed.company_a
            ),
            Some(json!({ "reason": "no" })),
            &seed.member_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Member approve AND reject binding-kind -> 403
    // definition-admin gate (GAP-FIX: plain board members no
    // longer mint agent secret access; upstream asks
    // `agent_config:update` + change grant).
    let (status, body) = send(
        &router,
        session_request(
            Method::POST,
            &format!(
                "/api/companies/{}/secret-proposals/{binding_pid}/approve",
                seed.company_a
            ),
            Some(json!({})),
            &seed.member_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(error_text(&body), "Company admin access required");
    let (status, body) = send(
        &router,
        session_request(
            Method::POST,
            &format!(
                "/api/companies/{}/secret-proposals/{binding_pid}/reject",
                seed.company_a
            ),
            Some(json!({ "reason": "no" })),
            &seed.member_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(error_text(&body), "Company admin access required");
    // Admin session approves the same binding -> 200 (the
    // gate admits definition-admins; proposal was untouched
    // by the member attempts above).
    let admin_cookie = make_session(&store, seed.company_a, "admin").await;
    let (status, body) = send(
        &router,
        session_request(
            Method::POST,
            &format!(
                "/api/companies/{}/secret-proposals/{binding_pid}/approve",
                seed.company_a
            ),
            Some(json!({})),
            &admin_cookie,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Agent actor on board routes -> 403.
    let (status, body) = send(
        &router,
        bearer_request(
            Method::GET,
            &format!("/api/companies/{}/secret-proposals", seed.company_a),
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Cross-company id is indistinguishable from missing.
    let (status, body) = approve(&router, seed.company_b, &secret_pid, json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, listed_b) = send(
        &router,
        board_request(
            Method::GET,
            &format!("/api/companies/{}/secret-proposals", seed.company_b),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed_b}");
    assert_eq!(listed_b.as_array().expect("bare array").len(), 0);

    // Agent visibility: stranger sees nothing; the targeted
    // report sees the binding proposal aimed at it.
    let (status, listed) = send(
        &router,
        bearer_request(
            Method::GET,
            "/api/agents/me/secret-proposals",
            &seed.token_b,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed["proposals"].as_array().expect("array").len(), 0);

    // The targeted report sees the binding proposal aimed at it.
    let (status, targeted) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "targetAgentId": seed.agent_r.to_string(),
            "configPath": "env.TARGETED",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{targeted}");
    let targeted_id = targeted["id"].as_str().expect("id").to_owned();
    let (status, listed) = send(
        &router,
        bearer_request(
            Method::GET,
            "/api/agents/me/secret-proposals",
            &seed.token_r,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let visible: Vec<&str> = listed["proposals"]
        .as_array()
        .expect("array")
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert!(visible.contains(&targeted_id.as_str()), "{listed}");
}

#[tokio::test]
async fn pagination_headers_and_board_ordering() {
    let (router, _store, seed) = setup(false).await;
    let mut ids = Vec::new();
    for name in ["pg/one", "pg/two", "pg/three"] {
        let (status, created) = create_secret_proposal(&router, &seed.token_a, name).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        ids.push(created["id"].as_str().expect("id").to_owned());
    }
    // Page 1: 2 items, nextOffset + headers.
    let (status, headers, page) = send_full(
        &router,
        bearer_request(
            Method::GET,
            "/api/agents/me/secret-proposals?limit=2",
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["proposals"].as_array().expect("array").len(), 2);
    assert_eq!(page["nextOffset"], 2);
    assert_eq!(headers.get("X-Page-Limit").unwrap(), "2");
    assert_eq!(headers.get("X-Page-Offset").unwrap(), "0");
    assert_eq!(headers.get("X-Next-Offset").unwrap(), "2");
    // Page 2: last item, no next header.
    let (status, headers, page) = send_full(
        &router,
        bearer_request(
            Method::GET,
            "/api/agents/me/secret-proposals?limit=2&offset=2",
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert_eq!(page["proposals"].as_array().expect("array").len(), 1);
    assert_eq!(page["nextOffset"], Value::Null);
    assert!(headers.get("X-Next-Offset").is_none());
    // Bad page params.
    for uri in [
        "/api/agents/me/secret-proposals?limit=0",
        "/api/agents/me/secret-proposals?limit=abc",
        "/api/agents/me/secret-proposals?offset=-1",
        "/api/agents/me/secret-proposals?offset=1.5",
    ] {
        let (status, body) = send(
            &router,
            bearer_request(Method::GET, uri, &seed.token_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{uri}: {body}");
    }
    // Limit clamps at 200 (header proves it).
    let (status, headers, _page) = send_full(
        &router,
        bearer_request(
            Method::GET,
            "/api/agents/me/secret-proposals?limit=500",
            &seed.token_a,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers.get("X-Page-Limit").unwrap(), "200");

    // Board ordering: resolved puts the rejected row first.
    let (status, rejected) =
        reject(&router, seed.company_a, &ids[0], json!({ "reason": "no" })).await;
    assert_eq!(status, StatusCode::OK, "{rejected}");
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!(
                "/api/companies/{}/secret-proposals?order=resolved",
                seed.company_a
            ),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("bare array");
    assert_eq!(items[0]["id"], ids[0]);
    assert_eq!(items[0]["status"], "rejected");
    // Bad order -> 422 pinned message.
    let (status, body) = send(
        &router,
        board_request(
            Method::GET,
            &format!(
                "/api/companies/{}/secret-proposals?order=bogus",
                seed.company_a
            ),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(error_text(&body), "order must be created or resolved");
    // Status filter: pending only; unknown status matches nothing.
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!(
                "/api/companies/{}/secret-proposals?status=pending",
                seed.company_a
            ),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().expect("bare array").len(), 2);
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!(
                "/api/companies/{}/secret-proposals?status=bogus",
                seed.company_a
            ),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().expect("bare array").len(), 0);
}

#[tokio::test]
async fn expired_proposals_sweep_and_approve_409() {
    let (router, store, seed) = setup(false).await;
    let (status, created) = create_secret_proposal(&router, &seed.token_a, "exp/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("id").to_owned();
    sqlx::query("UPDATE company_secret_proposals SET expires_at = ? WHERE id = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .bind(&proposal_id)
        .execute(store.pool())
        .await
        .expect("backdate");
    // Board list sweeps it to expired + scrubbed.
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!("/api/companies/{}/secret-proposals", seed.company_a),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("bare array");
    assert_eq!(items[0]["status"], "expired", "{listed}");
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&proposal_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.status, "expired");
    assert!(row.value_ciphertext.is_none());
    assert!(row.ciphertext_scrubbed_at.is_some());
    assert_eq!(
        row.resolution_reason.as_deref(),
        Some("Pending proposal expired")
    );
    // Direct approve of the expired row -> 409.
    let (status, body) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Cascade approve with a backdated pending prerequisite -> 409.
    let (status, dep) = create_secret_proposal(&router, &seed.token_a, "exp/dep").await;
    assert_eq!(status, StatusCode::CREATED, "{dep}");
    let dep_id = dep["id"].as_str().expect("dep id").to_owned();
    let (status, binding) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "secretProposalId": dep_id, "configPath": "env.EXP_KEY" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{binding}");
    let binding_id = binding["id"].as_str().expect("binding id").to_owned();
    sqlx::query("UPDATE company_secret_proposals SET expires_at = ? WHERE id = ?")
        .bind("2000-01-01T00:00:00.000Z")
        .bind(&dep_id)
        .execute(store.pool())
        .await
        .expect("backdate dep");
    let (status, body) = approve(
        &router,
        seed.company_a,
        &binding_id,
        json!({ "cascade": true }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    // The sweep expired the prerequisite and cascade-rejected
    // the dependent binding in the same transition.
    let binding_row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&binding_id).expect("uuid"),
    )
    .await;
    assert_eq!(binding_row.status, "rejected");
    assert!(
        binding_row
            .resolution_reason
            .as_deref()
            .is_some_and(|r| r.contains("was expired")),
        "{binding_row:?}"
    );
}

#[tokio::test]
async fn quota_pending_cap_answers_422() {
    let (router, _store, seed) = setup(false).await;
    for i in 0..20 {
        let (status, body) =
            create_secret_proposal(&router, &seed.token_a, &format!("quota/item-{i}")).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }
    let (status, body) = create_secret_proposal(&router, &seed.token_a, "quota/overflow").await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        error_text(&body),
        "Agents may have at most 20 pending secret proposals"
    );
}

#[tokio::test]
async fn deferred_user_scope_and_provider_vaults() {
    let (router, store, seed) = setup(false).await;
    // User-scope source binding with no definition link ->
    // fail-closed 404 at create (Phase 21 amendment B21-3/
    // B21-4 supersedes the blanket deferred 422: declaration
    // mediation lives in routes_secrets_phase21.rs).
    let (user_secret, _ct) = seed_secret(&store, seed.company_a, "USER_KEY", "user").await;
    seed_binding(
        &store,
        seed.company_a,
        user_secret,
        "agent",
        &seed.agent_a.to_string(),
        "env.USER_SRC",
        "latest",
    )
    .await;
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "sourceConfigPath": "env.USER_SRC",
            "configPath": "env.USER_DST",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Source secret binding not found");
    let proposals = store
        .list_secret_proposals_for_agent(seed.company_a, seed.agent_a, 100, 0)
        .await
        .expect("list proposals");
    assert_eq!(proposals.len(), 0, "no proposal may be created: {body}");

    // Non-local provider vault override -> deferred loud 422;
    // unknown vault -> 404. The proposal stays pending.
    let vault = store
        .create_provider_config(NewProviderConfig {
            company_id: seed.company_a,
            provider: "vault".to_owned(),
            display_name: "Vault".to_owned(),
            status: None,
            is_default: false,
            config: json!({}),
            created_by_agent_id: None,
            created_by_user_id: Some("user-1".to_owned()),
        })
        .await
        .expect("provider config");
    let (status, created) = create_secret_proposal(&router, &seed.token_a, "vault/secret").await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("id").to_owned();
    let (status, body) = approve(
        &router,
        seed.company_a,
        &proposal_id,
        json!({ "overrides": { "providerConfigId": vault.id.to_string() } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        error_text(&body).contains("deferred"),
        "expected loud deferral: {body}"
    );
    let (status, body) = approve(
        &router,
        seed.company_a,
        &proposal_id,
        json!({ "overrides": { "providerConfigId": Uuid::new_v4().to_string() } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Provider vault not found");
    let row = proposal_row(
        &store,
        seed.company_a,
        Uuid::parse_str(&proposal_id).expect("uuid"),
    )
    .await;
    assert_eq!(row.status, "pending");
}

#[tokio::test]
async fn secret_approve_overrides_name_and_description() {
    let (router, store, seed) = setup(false).await;
    let (status, created) = send(
        &router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            &seed.token_a,
            Some(json!({
                "kind": "secret",
                "name": "orig/name",
                "description": "orig desc",
                "value": PROPOSAL_VALUE,
                "justification": "need it",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("id").to_owned();
    // Bad override name -> 422, still pending.
    let (status, body) = approve(
        &router,
        seed.company_a,
        &proposal_id,
        json!({ "overrides": { "name": "a//b" } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Rename + clear description.
    let (status, approved) = approve(
        &router,
        seed.company_a,
        &proposal_id,
        json!({ "overrides": { "name": "renamed/key", "description": null } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    let secret_id =
        Uuid::parse_str(approved["createdSecretId"].as_str().expect("secret id")).expect("uuid");
    let secret = store
        .get_secret(secret_id)
        .await
        .expect("get secret")
        .expect("secret");
    assert_eq!(secret.name, "renamed/key");
    assert_eq!(secret.description, None);
}
