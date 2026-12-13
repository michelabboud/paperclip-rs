//! Phase 16 X2 server tests (contract
//! `docs/plans/2026-12-09-phase16-contract.md` section 5.2
//! pins 2–6): board access-events list + gate order,
//! event recording at the resolve/reveal decrypt sites
//! (no secret values in events), and the reduced agent-me
//! core (run-token + running-run recheck, direct/manifest
//! bindings, own-agent binding only).
//!
//! Oneshot + in-memory SQLite only; fake fixtures only; no
//! ports, no network, no real provider calls. Secrets are
//! seeded through the store with ciphertext minted by the
//! local provider under the test master key.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use paperclip_db::{NewIssue, NewSecret, Store};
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
const RUN_SECRET: &str = "phase16-x2-run-secret-0123456789ab";
const STAMP: &str = "2026-06-01T12:00:00.000Z";
const VALUE: &str = "x2-fake-secret-value";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
    agent_b: Uuid,
    agent_c: Uuid,
    issue_a: Uuid,
    run_a: Uuid,
    token_a: String,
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
    let agent_a = make_agent(&store, company_a.id, "Worker A").await;
    let agent_b = make_agent(&store, company_a.id, "Worker B").await;
    let agent_c = make_agent(&store, company_b.id, "Worker C").await;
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
    store
        .insert_agent_key(
            agent_c.id,
            company_b.id,
            "t",
            &hash_agent_key("key-c"),
            "user-1",
        )
        .await
        .expect("key c");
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
    let home = std::env::temp_dir().join(format!(
        "paperclip-secrets-phase16-test-{}",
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
            agent_b: agent_b.id,
            agent_c: agent_c.id,
            issue_a,
            run_a,
            token_a,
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

/// Seed one heartbeat run + minted token. `status` is stored
/// verbatim so tests can mint queued runs (the extractor
/// accepts them; the agent-me running recheck must not).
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
/// test master key, or corrupt when `corrupt`). Returns the
/// secret id and the stored ciphertext string.
async fn seed_secret(
    store: &Store,
    company_id: Uuid,
    key: &str,
    scope: &str,
    active: bool,
    corrupt: bool,
) -> (Uuid, String) {
    let ciphertext = if corrupt {
        "corrupt-ciphertext-not-base64!!".to_owned()
    } else {
        let master: [u8; 32] = MASTER.as_bytes().try_into().expect("32-byte master");
        LocalEncryptedProvider::from_master_key(&master)
            .encrypt(&company_id.to_string(), VALUE)
            .expect("encrypt fixture")
    };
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
    if !active {
        sqlx::query("UPDATE company_secrets SET status = 'disabled' WHERE id = ?")
            .bind(secret.id.to_string())
            .execute(store.pool())
            .await
            .expect("disable secret");
    }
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

/// No credentials and no peer info: the actor stays `None`.
fn no_peer_request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .body(Body::empty())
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

async fn events(store: &Store, company_id: Uuid, secret_id: Uuid) -> Vec<Value> {
    store
        .list_secret_access_events(company_id, secret_id)
        .await
        .expect("list events")
}

async fn activity_rows(router: &Router, cid: Uuid) -> Vec<Value> {
    let (status, activity) = send(
        router,
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/activity?limit=500"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{activity}");
    activity.as_array().expect("activity array").clone()
}

/// Parsed `details` payloads for one activity action, read
/// straight from the store table (the HTTP activity
/// projection deliberately leaves `details` unprojected).
async fn activity_details(store: &Store, company_id: Uuid, action: &str) -> Vec<Value> {
    let texts: Vec<String> = sqlx::query_scalar(
        "SELECT details FROM activity_log WHERE company_id = ? AND action = ? \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(company_id.to_string())
    .bind(action)
    .fetch_all(store.pool())
    .await
    .expect("activity details");
    texts
        .iter()
        .map(|text| serde_json::from_str(text).unwrap_or(Value::Null))
        .collect()
}

#[tokio::test]
async fn resolve_and_reveal_record_events_board_lists_them() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, ciphertext) = seed_secret(
        &store,
        seed.company_a,
        "RESOLVED_KEY",
        "company",
        true,
        false,
    )
    .await;
    let base = format!("/api/companies/{}/secrets", seed.company_a);

    // Agent resolve by name: exactly one success event, and
    // `lastResolvedAt` is still touched (pin 4a / X16-6).
    let (status, resolved) = send(
        &router,
        bearer_request(
            Method::POST,
            &format!("{base}/resolve"),
            "key-a",
            Some(json!({ "name": "RESOLVED_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["value"], VALUE);
    let rows = events(&store, seed.company_a, secret_id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["outcome"], "success");
    assert_eq!(rows[0]["errorCode"], Value::Null);
    assert_eq!(rows[0]["consumerType"], "agent_api");
    assert_eq!(rows[0]["consumerId"], seed.agent_a.to_string());
    assert_eq!(rows[0]["actorType"], "agent");
    assert_eq!(rows[0]["actorId"], seed.agent_a.to_string());
    assert_eq!(rows[0]["responsibleUserId"], "user-1");
    assert_eq!(rows[0]["configPath"], Value::Null);
    assert_eq!(rows[0]["secretScope"], "company");
    assert_eq!(rows[0]["version"], 1);
    assert_eq!(rows[0]["provider"], "local_encrypted");
    let (status, meta) = send(
        &router,
        board_request(Method::GET, &format!("{base}/{secret_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{meta}");
    assert!(!meta["lastResolvedAt"].is_null(), "{meta}");

    // Board reveal: a second success event (system consumer).
    let (status, revealed) = send(
        &router,
        board_request(
            Method::GET,
            &format!("{base}/{secret_id}?reveal=true"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{revealed}");
    assert_eq!(revealed["value"], VALUE);

    // Board list: bare array, both events, no value/ciphertext.
    let (status, listed) = send(
        &router,
        board_request(
            Method::GET,
            &format!("/api/secrets/{secret_id}/access-events"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    let items = listed.as_array().expect("bare array");
    assert_eq!(items.len(), 2, "{listed}");
    let consumers: Vec<(&str, &str)> = items
        .iter()
        .map(|e| {
            (
                e["consumerType"].as_str().expect("consumerType"),
                e["consumerId"].as_str().expect("consumerId"),
            )
        })
        .collect();
    assert!(consumers.contains(&("agent_api", seed.agent_a.to_string().as_str())));
    assert!(consumers.contains(&("system", "system")), "{consumers:?}");
    for event in items {
        assert_eq!(event["outcome"], "success");
        assert_eq!(event["secretId"], secret_id.to_string());
        assert_eq!(event["companyId"], seed.company_a.to_string());
        assert!(event["id"].is_string());
        assert!(event["createdAt"].is_string());
    }
    let wire = serde_json::to_string(&listed).expect("serialize");
    assert!(!wire.contains(VALUE), "plaintext leaked: {wire}");
    assert!(!wire.contains(&ciphertext), "ciphertext leaked: {wire}");
}

#[tokio::test]
async fn access_events_gates_answer_identical_404s() {
    let (router, store, seed) = setup(false).await;
    let (company_secret, _) =
        seed_secret(&store, seed.company_a, "GATED_KEY", "company", true, false).await;
    let (user_secret, _) =
        seed_secret(&store, seed.company_a, "USER_GATED", "user", true, false).await;
    let (foreign_secret, _) = seed_secret(
        &store,
        seed.company_b,
        "FOREIGN_KEY",
        "company",
        true,
        false,
    )
    .await;
    let uri = |id: Uuid| format!("/api/secrets/{id}/access-events");

    // Agent: 403 before any fetch (also for a missing id).
    let (status, _) = send(
        &router,
        bearer_request(Method::GET, &uri(company_secret), "key-a", None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &router,
        bearer_request(Method::GET, &uri(Uuid::now_v7()), "key-a", None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Unauthenticated: 401.
    let (status, _) = send(&router, no_peer_request(Method::GET, &uri(company_secret))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Missing id: house 404 shape.
    let (status, body) = send(
        &router,
        board_request(Method::GET, &uri(Uuid::now_v7()), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({ "error": "secret not found" }));

    // User-scope secret id: identical 404 (company fence).
    let (status, body) = send(&router, board_request(Method::GET, &uri(user_secret), None)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "secret not found" }));

    // Cross-company board (company-scoped board key for A):
    // identical 404 on B's secret, 200 empty array on A's.
    let user = store
        .create_user("Board User", "board-a@example.com", None)
        .await
        .expect("board user");
    store
        .ensure_membership(
            seed.company_a,
            "user",
            &user.id.to_string(),
            Some("operator"),
        )
        .await
        .expect("key owner's membership");
    store
        .create_board_key(
            user.id,
            Some(seed.company_a),
            "cli",
            &sha256_hex("board-key-a"),
            None,
            None,
            None,
        )
        .await
        .expect("board key");
    let (status, body) = send(
        &router,
        bearer_request(Method::GET, &uri(foreign_secret), "board-key-a", None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "secret not found" }));
    let (status, body) = send(
        &router,
        bearer_request(Method::GET, &uri(company_secret), "board-key-a", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("array").len(), 0);

    // Deleted secret: identical 404.
    let (status, _) = send(
        &router,
        board_request(
            Method::DELETE,
            &format!("/api/companies/{}/secrets/{company_secret}", seed.company_a),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) = send(
        &router,
        board_request(Method::GET, &uri(company_secret), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "secret not found" }));
}

#[tokio::test]
async fn decrypt_failure_records_provider_error_response_unchanged() {
    let (router, store, seed) = setup(false).await;
    let (secret_id, ciphertext) =
        seed_secret(&store, seed.company_a, "CORRUPT_KEY", "company", true, true).await;
    let base = format!("/api/companies/{}/secrets", seed.company_a);

    // Agent resolve: house 500, one failure event.
    let (status, body) = send(
        &router,
        bearer_request(
            Method::POST,
            &format!("{base}/resolve"),
            "key-a",
            Some(json!({ "name": "CORRUPT_KEY" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal server error");

    // Board reveal: same 500 shape, second failure event.
    let (status, body) = send(
        &router,
        board_request(
            Method::GET,
            &format!("{base}/{secret_id}?reveal=true"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");

    let rows = events(&store, seed.company_a, secret_id).await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    for event in &rows {
        assert_eq!(event["outcome"], "failure");
        assert_eq!(event["errorCode"], "provider_error");
    }
    let wire = serde_json::to_string(&rows).expect("serialize");
    assert!(!wire.contains(VALUE), "plaintext leaked: {wire}");
    assert!(!wire.contains(&ciphertext), "ciphertext leaked: {wire}");
}

const ME_LIST: &str = "/api/agents/me/secrets";

fn me_value(key: &str) -> String {
    format!("/api/agents/me/secrets/{key}/value")
}

#[tokio::test]
async fn agent_me_list_filters_strips_and_audits_without_event() {
    let (router, store, seed) = setup(false).await;
    let agent_a = seed.agent_a.to_string();
    let agent_b = seed.agent_b.to_string();

    let (both_id, _) =
        seed_secret(&store, seed.company_a, "BOTH_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        both_id,
        "agent",
        &agent_a,
        "env.BOTH_KEY",
        "latest",
    )
    .await;
    seed_binding(
        &store,
        seed.company_a,
        both_id,
        "agent",
        &agent_a,
        "access.BOTH_KEY",
        "latest",
    )
    .await;
    let (env_id, _) = seed_secret(&store, seed.company_a, "ENV_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        env_id,
        "agent",
        &agent_a,
        "env.ENV_KEY",
        "latest",
    )
    .await;
    let (api_id, _) =
        seed_secret(&store, seed.company_a, "ACCESS_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        api_id,
        "agent",
        &agent_a,
        "access.ACCESS_KEY",
        "latest",
    )
    .await;
    let (other_id, _) =
        seed_secret(&store, seed.company_a, "OTHER_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        other_id,
        "agent",
        &agent_b,
        "env.OTHER_KEY",
        "latest",
    )
    .await;
    let (user_id, _) = seed_secret(&store, seed.company_a, "USER_KEY", "user", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        user_id,
        "agent",
        &agent_a,
        "env.USER_KEY",
        "latest",
    )
    .await;
    let (disabled_id, _) = seed_secret(
        &store,
        seed.company_a,
        "DISABLED_KEY",
        "company",
        false,
        false,
    )
    .await;
    seed_binding(
        &store,
        seed.company_a,
        disabled_id,
        "agent",
        &agent_a,
        "env.DISABLED_KEY",
        "latest",
    )
    .await;
    let (_plain_id, _) =
        seed_secret(&store, seed.company_a, "PLAIN_KEY", "company", true, false).await;

    let (status, body) = send(
        &router,
        bearer_request(Method::GET, ME_LIST, &seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secrets = body["secrets"].as_array().expect("secrets array");
    let keys: Vec<&str> = secrets
        .iter()
        .map(|e| e["key"].as_str().expect("key"))
        .collect();
    assert_eq!(keys, vec!["ACCESS_KEY", "BOTH_KEY", "ENV_KEY"], "{body}");
    for entry in secrets {
        assert!(
            entry.get("bindingId").is_none(),
            "bindingId stripped: {entry}"
        );
        assert!(
            entry.get("configPath").is_none(),
            "configPath stripped: {entry}"
        );
        assert!(entry.get("secretId").is_none(), "secretId renamed: {entry}");
        assert!(entry["secretRef"].is_string());
        assert_eq!(entry["latestVersion"], 1);
        assert_eq!(entry["versionSelector"], "latest");
        assert_eq!(entry["resolvedVersion"], 1);
        assert_eq!(entry["projectionClass"], "unclassified");
    }
    let both = secrets
        .iter()
        .find(|e| e["key"] == "BOTH_KEY")
        .expect("both");
    assert_eq!(both["delivery"], "both");
    assert_eq!(both["secretRef"], both_id.to_string());
    assert_eq!(both["name"], "BOTH_KEY");
    let env = secrets.iter().find(|e| e["key"] == "ENV_KEY").expect("env");
    assert_eq!(env["delivery"], "env");
    let api = secrets
        .iter()
        .find(|e| e["key"] == "ACCESS_KEY")
        .expect("api");
    assert_eq!(api["delivery"], "api");
    let wire = serde_json::to_string(&body).expect("serialize");
    assert!(!wire.contains(VALUE), "value leaked: {wire}");

    // List audit records the count; no access event is written.
    let rows = activity_rows(&router, seed.company_a).await;
    let listed: Vec<&Value> = rows
        .iter()
        .filter(|r| r["action"] == "secret.access.listed")
        .collect();
    assert_eq!(listed.len(), 1, "{rows:?}");
    let listed_details = activity_details(&store, seed.company_a, "secret.access.listed").await;
    assert_eq!(listed_details.len(), 1, "{listed_details:?}");
    assert_eq!(listed_details[0]["count"], 3);
    assert!(events(&store, seed.company_a, both_id).await.is_empty());
    assert!(events(&store, seed.company_a, env_id).await.is_empty());
}

#[tokio::test]
async fn agent_me_value_fetch_records_event_and_denials_stay_silent() {
    let (router, store, seed) = setup(false).await;
    let agent_a = seed.agent_a.to_string();
    let (env_id, _) = seed_secret(&store, seed.company_a, "ENV_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        env_id,
        "agent",
        &agent_a,
        "env.ENV_KEY",
        "latest",
    )
    .await;
    let (user_id, _) = seed_secret(&store, seed.company_a, "USER_KEY", "user", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        user_id,
        "agent",
        &agent_a,
        "env.USER_KEY",
        "latest",
    )
    .await;

    // Happy path: value + no-store + success event + activity.
    let (status, headers, body) = send_full(
        &router,
        bearer_request(Method::POST, &me_value("ENV_KEY"), &seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({ "key": "ENV_KEY", "value": VALUE, "version": 1 })
    );
    assert_eq!(
        headers.get("cache-control").and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let rows = events(&store, seed.company_a, env_id).await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["outcome"], "success");
    assert_eq!(rows[0]["consumerType"], "agent_api");
    assert_eq!(rows[0]["consumerId"].as_str(), Some(agent_a.as_str()));
    assert_eq!(rows[0]["actorType"], "agent");
    assert_eq!(rows[0]["actorId"].as_str(), Some(agent_a.as_str()));
    assert_eq!(rows[0]["responsibleUserId"], "user-1");
    assert_eq!(rows[0]["configPath"], "env.ENV_KEY");
    assert_eq!(rows[0]["heartbeatRunId"], seed.run_a.to_string());
    assert_eq!(rows[0]["issueId"], seed.issue_a.to_string());
    let activity = activity_rows(&router, seed.company_a).await;
    let read_rows: Vec<&Value> = activity
        .iter()
        .filter(|r| r["action"] == "secret.value.read")
        .collect();
    assert_eq!(read_rows.len(), 1, "{activity:?}");
    let read_details = activity_details(&store, seed.company_a, "secret.value.read").await;
    assert_eq!(read_details.len(), 1, "{read_details:?}");
    let details = &read_details[0];
    assert_eq!(details["configPath"], "env.ENV_KEY");
    assert_eq!(details["outcome"], "success");
    assert_eq!(details["version"], 1);

    // Unbound key: 403 granted-set message, no event, no activity.
    let (status, body) = send(
        &router,
        bearer_request(Method::POST, &me_value("NOPE_KEY"), &seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "Secret access is not granted for this agent");
    assert_eq!(events(&store, seed.company_a, env_id).await.len(), 1);

    // User-scope bound secret: never listed, 403 on fetch.
    let (status, _) = send(
        &router,
        bearer_request(Method::POST, &me_value("USER_KEY"), &seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(events(&store, seed.company_a, user_id).await.is_empty());

    // Another agent's run cannot fetch this agent's binding.
    let snapshot = json!({ "paperclipSecrets": { "manifest": [] } });
    let (_run_b, token_b) =
        seed_run(&store, seed.company_a, seed.agent_b, "running", &snapshot).await;
    let (status, body) = send(
        &router,
        bearer_request(Method::POST, &me_value("ENV_KEY"), &token_b, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(events(&store, seed.company_a, env_id).await.len(), 1);
}

#[tokio::test]
async fn agent_me_gates_run_token_running_and_strict() {
    let (router, store, seed) = setup(false).await;
    let (env_id, _) = seed_secret(&store, seed.company_a, "ENV_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        env_id,
        "agent",
        &seed.agent_a.to_string(),
        "env.ENV_KEY",
        "latest",
    )
    .await;

    // API-key agent (no run): 403 on both routes.
    for (method, uri) in [
        (Method::GET, ME_LIST.to_owned()),
        (Method::POST, me_value("ENV_KEY")),
    ] {
        let (status, _) = send(&router, bearer_request(method, &uri, "key-a", None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    // Board: 403 on both routes.
    for (method, uri) in [
        (Method::GET, ME_LIST.to_owned()),
        (Method::POST, me_value("ENV_KEY")),
    ] {
        let (status, _) = send(&router, board_request(method, &uri, None)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{uri}");
    }
    // Unauthenticated: 401.
    let (status, _) = send(&router, no_peer_request(Method::GET, ME_LIST)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Queued run: the extractor accepts the token, the strict
    // `running` recheck refuses both routes.
    let snapshot = json!({ "paperclipSecrets": { "manifest": [] } });
    let (_queued_run, queued_token) =
        seed_run(&store, seed.company_a, seed.agent_a, "queued", &snapshot).await;
    let (status, _) = send(
        &router,
        bearer_request(Method::GET, ME_LIST, &queued_token, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        &router,
        bearer_request(Method::POST, &me_value("ENV_KEY"), &queued_token, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(events(&store, seed.company_a, env_id).await.is_empty());

    // Strict mode: run-bound agent refusal on the list route.
    let (strict_router, strict_store, strict_seed) = setup(true).await;
    let (status, _) = send(
        &strict_router,
        bearer_request(Method::GET, ME_LIST, &strict_seed.token_a, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let _ = strict_store;
}

#[tokio::test]
async fn agent_me_version_pins_and_manifest_binding() {
    let (router, store, seed) = setup(false).await;
    let agent_a = seed.agent_a.to_string();

    // Numeric pin equal to the current version proceeds.
    let (pinned_id, _) =
        seed_secret(&store, seed.company_a, "PINNED_OK", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        pinned_id,
        "agent",
        &agent_a,
        "env.PINNED_OK",
        "1",
    )
    .await;
    // Numeric pin past the current version: `version_missing`.
    let (bad_id, _) =
        seed_secret(&store, seed.company_a, "PINNED_BAD", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        bad_id,
        "agent",
        &agent_a,
        "env.PINNED_BAD",
        "99",
    )
    .await;
    // Manifest-only (non-direct) binding, listed via the run
    // snapshot manifest the test seeds directly.
    let (manifest_id, _) = seed_secret(
        &store,
        seed.company_a,
        "MANIFEST_KEY",
        "company",
        true,
        false,
    )
    .await;
    let manifest_binding = seed_binding(
        &store,
        seed.company_a,
        manifest_id,
        "plugin",
        "plugin-1",
        "access.MANIFEST_KEY",
        "latest",
    )
    .await;
    let snapshot = json!({
        "paperclipSecrets": { "manifest": [{ "bindingId": manifest_binding }] },
    });
    let (_run, token) = seed_run(&store, seed.company_a, seed.agent_a, "running", &snapshot).await;

    // List shows the manifest entry with api delivery and the
    // numeric selector shape for the pinned entry.
    let (status, body) = send(&router, bearer_request(Method::GET, ME_LIST, &token, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secrets = body["secrets"].as_array().expect("secrets array");
    let pinned = secrets
        .iter()
        .find(|e| e["key"] == "PINNED_OK")
        .expect("pinned entry");
    assert_eq!(pinned["versionSelector"], 1);
    assert_eq!(pinned["resolvedVersion"], 1);
    let manifest = secrets
        .iter()
        .find(|e| e["key"] == "MANIFEST_KEY")
        .expect("manifest entry");
    assert_eq!(manifest["delivery"], "api");

    // Pinned-ok fetch succeeds.
    let (status, body) = send(
        &router,
        bearer_request(Method::POST, &me_value("PINNED_OK"), &token, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], VALUE);

    // Pinned-bad fetch: 403 + `version_missing` failure event.
    let (status, _) = send(
        &router,
        bearer_request(Method::POST, &me_value("PINNED_BAD"), &token, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let bad_events = events(&store, seed.company_a, bad_id).await;
    assert_eq!(bad_events.len(), 1, "{bad_events:?}");
    assert_eq!(bad_events[0]["outcome"], "failure");
    assert_eq!(bad_events[0]["errorCode"], "version_missing");
    assert_eq!(bad_events[0]["configPath"], "env.PINNED_BAD");

    // Manifest binding fetch succeeds through the manifest half.
    let (status, body) = send(
        &router,
        bearer_request(Method::POST, &me_value("MANIFEST_KEY"), &token, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["value"], VALUE);
    let manifest_events = events(&store, seed.company_a, manifest_id).await;
    assert_eq!(manifest_events.len(), 1, "{manifest_events:?}");
    assert_eq!(manifest_events[0]["outcome"], "success");
    assert_eq!(manifest_events[0]["configPath"], "access.MANIFEST_KEY");
    assert_eq!(manifest_events[0]["pluginId"], Value::Null);
}

#[tokio::test]
async fn agent_me_cross_company_run_sees_only_own_company() {
    let (router, store, seed) = setup(false).await;
    // Own-company (B) secret bound to the B agent.
    let (b_id, _) = seed_secret(&store, seed.company_b, "B_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_b,
        b_id,
        "agent",
        &seed.agent_c.to_string(),
        "env.B_KEY",
        "latest",
    )
    .await;
    // Company A secret + binding targeting the B agent's id
    // from company A's side: never visible to the B run.
    let (a_id, _) = seed_secret(&store, seed.company_a, "A_KEY", "company", true, false).await;
    seed_binding(
        &store,
        seed.company_a,
        a_id,
        "agent",
        &seed.agent_c.to_string(),
        "env.A_KEY",
        "latest",
    )
    .await;
    let snapshot = json!({ "paperclipSecrets": { "manifest": [] } });
    let (_run_c, token_c) =
        seed_run(&store, seed.company_b, seed.agent_c, "running", &snapshot).await;

    let (status, body) = send(
        &router,
        bearer_request(Method::GET, ME_LIST, &token_c, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let secrets = body["secrets"].as_array().expect("secrets array");
    assert_eq!(secrets.len(), 1, "{body}");
    assert_eq!(secrets[0]["key"], "B_KEY");

    let (status, _) = send(
        &router,
        bearer_request(Method::POST, &me_value("B_KEY"), &token_c, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = send(
        &router,
        bearer_request(Method::POST, &me_value("A_KEY"), &token_c, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(events(&store, seed.company_a, a_id).await.is_empty());
}
