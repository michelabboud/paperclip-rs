//! Environment registry route tests (Phase 6 S4, contract 7.4):
//! CRUD happy path, agent 403 / anonymous 401, unknown-id 404,
//! duplicate-name and second-local 409s, list filters, non-UUID
//! company id 400, and the company-scoped board-key 404 gate.
//! In-memory SQLite only; oneshot, no bound ports.
//!
//! The `environments` table is created with the contract-7.1 DDL
//! verbatim (IF NOT EXISTS, so this stays correct once migration
//! 0009 is registered by Lane D).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_db::NewIssue;
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::sha256_hex;
use paperclip_server::config::Config;
use paperclip_server::{routes_auth, routes_core, routes_environments};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const DDL: [&str; 2] = [
    "CREATE TABLE IF NOT EXISTS environments (\
       id TEXT PRIMARY KEY, \
       name TEXT NOT NULL UNIQUE, \
       description TEXT, \
       driver TEXT NOT NULL DEFAULT 'local', \
       status TEXT NOT NULL DEFAULT 'active', \
       config_json TEXT NOT NULL DEFAULT '{}', \
       env_vars_json TEXT NOT NULL DEFAULT '{}', \
       metadata_json TEXT NOT NULL DEFAULT '{}', \
       created_at TEXT NOT NULL, \
       updated_at TEXT NOT NULL \
     )",
    "CREATE INDEX IF NOT EXISTS environments_status_driver \
       ON environments (status, driver)",
];

async fn ensure_environments_table(store: &paperclip_db::Store) {
    for statement in DDL {
        sqlx::query(statement)
            .execute(store.pool())
            .await
            .expect("environments DDL");
    }
}

fn peer(last_octet: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, last_octet]), 49152)
}

fn local_config() -> Config {
    let home = std::env::temp_dir().join(format!(
        "paperclip-environments-route-test-{}",
        std::process::id()
    ));
    Config::from_getter(|key| match key {
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        _ => None,
    })
    .expect("local config")
}

async fn local_router() -> Router {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&store).await;
    let state = AppState::new(store, local_config());
    routes_core::routes()
        .merge(routes_environments::routes())
        .with_state(state)
}

fn config_authenticated() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert(
        "PAPERCLIP_SIGNING_SECRET",
        "test-signing-secret-0123456789".to_owned(),
    );
    vars.insert("PAPERCLIP_AUTH_DISABLE_SIGN_UP", "false".to_owned());
    Config::from_getter(|key| vars.get(key).cloned()).expect("authenticated config")
}

async fn auth_router() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&store).await;
    let state = AppState::new(store.clone(), config_authenticated());
    let router = Router::new()
        .merge(routes_auth::routes())
        .merge(routes_core::routes())
        .merge(routes_environments::routes())
        .with_state(state);
    (router, store)
}

/// Local-trusted board: loopback ConnectInfo, no credential.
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
    req.extensions_mut().insert(ConnectInfo(peer(1)));
    req
}

fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request")
}

/// No ConnectInfo, no credential: the actor must resolve to None.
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
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

/// Board-seeded company via the core route (local-trusted board).
async fn create_company(router: &Router, prefix: &str) -> String {
    let (status, company) = send(
        router.clone(),
        board_request(
            Method::POST,
            "/api/companies",
            Some(json!({ "name": format!("{prefix}Co"), "issuePrefix": prefix })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{company}");
    company["id"].as_str().expect("company id").to_owned()
}

/// One active agent in `cid` with a live API key; returns the key.
async fn agent_key(router: &Router, cid: &str) -> String {
    let (status, agent) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/agents"),
            Some(json!({ "name": "Worker" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = agent["id"].as_str().expect("agent id");
    let (status, key_body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/agents/{agent_id}/keys"),
            Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key_body}");
    key_body["key"].as_str().expect("plaintext key").to_owned()
}

async fn create_environment(router: &Router, cid: &str, body: Value) -> (StatusCode, Value) {
    send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/environments"),
            Some(body),
        ),
    )
    .await
}

fn env_id(env: &Value) -> String {
    env["id"].as_str().expect("environment id").to_owned()
}

#[tokio::test]
async fn crud_happy_path() {
    let router = local_router().await;
    let cid = create_company(&router, "ENV").await;

    // Create with every field: 201, defaults applied where omitted.
    let (status, created) = create_environment(
        &router,
        &cid,
        json!({
            "name": "prod",
            "description": "production sandboxes",
            "driver": "ssh",
            "config": { "image": "node:22" },
            "envVars": { "NODE_ENV": "production" },
            "metadata": { "owner": "platform" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["name"], "prod");
    assert_eq!(created["description"], "production sandboxes");
    assert_eq!(created["driver"], "ssh");
    assert_eq!(created["status"], "active");
    assert_eq!(created["config"]["image"], "node:22");
    assert_eq!(created["envVars"]["NODE_ENV"], "production");
    assert_eq!(created["metadata"]["owner"], "platform");
    assert!(created["createdAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(created["createdAt"], created["updatedAt"]);
    let id = env_id(&created);

    // Create with only a name: driver defaults to local, JSONs to {}.
    let (status, local) =
        create_environment(&router, &cid, json!({ "name": "bare", "driver": "local" })).await;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    assert_eq!(local["driver"], "local");
    assert_eq!(local["description"], Value::Null);
    assert_eq!(local["config"], json!({}));
    assert_eq!(local["envVars"], json!({}));
    assert_eq!(local["metadata"], json!({}));

    // Get by id.
    let (status, fetched) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["id"], id);

    // Patch: provided fields change, the rest are untouched.
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "status": "archived", "description": "renamed purpose" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"], "archived");
    assert_eq!(patched["description"], "renamed purpose");
    assert_eq!(patched["driver"], "ssh");
    assert_eq!(patched["config"]["image"], "node:22");

    // Delete: {ok:true}, then the row is gone.
    let (status, deleted) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted, json!({ "ok": true }));
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn agent_forbidden_and_anonymous_unauthorized() {
    let router = local_router().await;
    let cid = create_company(&router, "AGT").await;
    let key = agent_key(&router, &cid).await;
    let (status, created) =
        create_environment(&router, &cid, json!({ "name": "fleet", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = env_id(&created);
    let list_uri = format!("/api/companies/{cid}/environments");

    // Agents: board-only surface answers 403 on every route.
    for (method, uri, body) in [
        (Method::GET, list_uri.as_str(), None),
        (
            Method::POST,
            list_uri.as_str(),
            Some(json!({ "name": "nope", "driver": "docker" })),
        ),
        (
            Method::GET,
            format!("/api/environments/{id}").as_str(),
            None,
        ),
        (
            Method::PATCH,
            format!("/api/environments/{id}").as_str(),
            Some(json!({ "status": "archived" })),
        ),
        (
            Method::DELETE,
            format!("/api/environments/{id}").as_str(),
            None,
        ),
    ] {
        let (status, body) = send(router.clone(), agent_request(method, uri, &key, body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }

    // Anonymous (no credential, no loopback peer): 401 everywhere.
    for (method, uri) in [
        (Method::GET, list_uri.as_str()),
        (Method::GET, format!("/api/environments/{id}").as_str()),
        (Method::DELETE, format!("/api/environments/{id}").as_str()),
    ] {
        let (status, body) = send(router.clone(), anonymous_request(method, uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    }
}

#[tokio::test]
async fn unknown_and_malformed_id_404() {
    let router = local_router().await;
    let missing = Uuid::new_v4().to_string();
    for (method, body) in [
        (Method::GET, None),
        (Method::PATCH, Some(json!({ "status": "archived" }))),
        (Method::DELETE, None),
    ] {
        let (status, _) = send(
            router.clone(),
            board_request(method, &format!("/api/environments/{missing}"), body),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    // A non-UUID id is simply unknown: 404, like every path id here.
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, "/api/environments/not-a-uuid", None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn duplicate_name_and_second_local_conflicts() {
    let router = local_router().await;
    let cid = create_company(&router, "CNF").await;

    let (status, first) =
        create_environment(&router, &cid, json!({ "name": "main", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let docker_id = env_id(&first);

    // Duplicate name: 409 even with a different driver.
    let (status, body) = create_environment(
        &router,
        &cid,
        json!({ "name": "main", "driver": "sandbox" }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // First local (explicit driver) is fine; a second local is 409.
    let (status, local) =
        create_environment(&router, &cid, json!({ "name": "home", "driver": "local" })).await;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    let local_id = env_id(&local);
    let (status, body) =
        create_environment(&router, &cid, json!({ "name": "home2", "driver": "local" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // Patching another row onto driver=local is likewise 409.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{docker_id}"),
            Some(json!({ "driver": "local" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The local row patching itself (driver unchanged) stays legal.
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{local_id}"),
            Some(json!({ "description": "still mine" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["driver"], "local");
}

#[tokio::test]
async fn list_filters() {
    let router = local_router().await;
    let cid = create_company(&router, "FLT").await;
    let (status, e1) =
        create_environment(&router, &cid, json!({ "name": "alpha", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{e1}");
    let e1_id = env_id(&e1);
    let (status, e2) = create_environment(
        &router,
        &cid,
        json!({ "name": "beta", "driver": "sandbox" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{e2}");
    let e2_id = env_id(&e2);

    // Archive alpha so status filtering has something to discriminate.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{e1_id}"),
            Some(json!({ "status": "archived" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let list = |query: &str| {
        let router = router.clone();
        let uri = format!("/api/companies/{cid}/environments{query}");
        async move { send(router, board_request(Method::GET, &uri, None)).await }
    };
    let ids = |body: &Value| -> Vec<String> {
        body.as_array()
            .expect("list array")
            .iter()
            .map(|row| row["id"].as_str().expect("id").to_owned())
            .collect()
    };

    let (status, body) = list("").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e1_id.clone(), e2_id.clone()]);

    let (status, body) = list("?driver=ssh").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e1_id.clone()]);

    let (status, body) = list("?status=archived").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e1_id.clone()]);

    let (status, body) = list("?status=active&driver=sandbox").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e2_id.clone()]);

    let (status, body) = list("?driver=nomatch").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.as_array().expect("list array").is_empty());
}

#[tokio::test]
async fn non_uuid_company_id_is_400() {
    let router = local_router().await;
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/companies/not-a-uuid/environments", None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            "/api/companies/not-a-uuid/environments",
            Some(json!({ "name": "x", "driver": "docker" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
}

#[tokio::test]
async fn create_and_patch_validation() {
    let router = local_router().await;
    let cid = create_company(&router, "VAL").await;

    // Missing, blank, and non-string names; non-object JSON fields;
    // a non-active status on create (see module docs): all 422.
    for body in [
        json!({ "driver": "ssh" }),
        json!({ "name": "x" }),
        json!({ "name": "x", "driver": "docker" }),
        json!({ "name": "   ", "driver": "ssh" }),
        json!({ "name": 42, "driver": "ssh" }),
        json!({ "name": "x", "driver": "ssh", "config": [1, 2] }),
        json!({ "name": "x", "driver": "ssh", "envVars": "nope" }),
        json!({ "name": "x", "driver": "ssh", "status": "paused" }),
        json!({ "name": "x", "driver": "ssh", "bogus": 1 }),
        json!({ "name": "x", "driver": "" }),
    ] {
        let (status, resp) = create_environment(&router, &cid, body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    }

    // Nothing was persisted by the rejected creates.
    let (status, list) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/environments"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(list.as_array().expect("list array").is_empty());

    // Rename on patch now applies (item 5); non-string tokens are
    // still 422, and a null name is simply ignored.
    let (status, created) =
        create_environment(&router, &cid, json!({ "name": "keep", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = env_id(&created);
    for body in [
        json!({ "driver": 7 }),
        json!({ "name": "renamed", "bogus": true }),
    ] {
        let (status, resp) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                &format!("/api/environments/{id}"),
                Some(body),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    }
    let (status, renamed) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "name": "renamed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{renamed}");
    assert_eq!(renamed["name"], "renamed");
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "name": null, "status": "archived" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "renamed");
    assert_eq!(patched["status"], "archived");
}

#[tokio::test]
async fn scoped_board_key_company_gate_404() {
    let (router, store) = auth_router().await;

    // First user signs up (authenticated mode, sign-up enabled).
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/sign-up")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "Ada",
                "email": "ada@example.com",
                "password": "password-1",
            })
            .to_string(),
        ))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer(41)));
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let user_id = body["user"]["id"].as_str().expect("user id").to_owned();

    let company_a = store
        .create_company("Alpha", "ALP")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "BET")
        .await
        .expect("company b");

    store
        .ensure_membership(company_a.id, "user", &user_id, Some("operator"))
        .await
        .expect("key owner's membership");
    let raw_key = "env-scope-test-key";
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, ?, 'env-scope-test', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&user_id)
    .bind(company_a.id.to_string())
    .bind(sha256_hex(raw_key))
    .execute(store.pool())
    .await
    .expect("board key row");

    let scoped_request = |method: Method, uri: &str, body: Option<Value>| {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {raw_key}"),
            )
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(42)));
        req
    };

    // A scoped key with an active membership can list environments,
    // but create still answers 403:
    // writes require instance admin (item 2 flip, contract 11.1).
    let (status, body) = send(
        router.clone(),
        scoped_request(
            Method::GET,
            &format!("/api/companies/{}/environments", company_a.id),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router.clone(),
        scoped_request(
            Method::POST,
            &format!("/api/companies/{}/environments", company_a.id),
            Some(json!({ "name": "scoped-env", "driver": "ssh" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    // Seed the row directly so the by-id read checks below run.
    let scoped_env = store
        .create_environment(
            "scoped-env",
            None,
            "ssh",
            None,
            &json!({ "image": "alpine" }),
            &json!({ "TOKEN": "tenant-secret" }),
            &json!({ "owner": "platform" }),
        )
        .await
        .expect("seed scoped env");
    let scoped_env_id = scoped_env.id.to_string();

    // Other company: 404 on list and create — no cross-tenant leak.
    let (status, _) = send(
        router.clone(),
        scoped_request(
            Method::GET,
            &format!("/api/companies/{}/environments", company_b.id),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router.clone(),
        scoped_request(
            Method::POST,
            &format!("/api/companies/{}/environments", company_b.id),
            Some(json!({ "name": "intruder", "driver": "ssh" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The by-id routes carry no company segment: a scoped board key
    // still reads them (item 3 via company scope), redacted
    // (item 1), but patch/delete now 403 (items 1+2 flips).
    let (status, body) = send(
        router.clone(),
        scoped_request(
            Method::GET,
            &format!("/api/environments/{scoped_env_id}"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["config"], json!({}));
    assert_eq!(body["envVars"], json!({}));
    assert_eq!(body["metadata"], Value::Null);
    for (method, payload) in [
        (Method::PATCH, Some(json!({ "description": "nope" }))),
        (Method::DELETE, None),
    ] {
        let (status, body) = send(
            router.clone(),
            scoped_request(
                method,
                &format!("/api/environments/{scoped_env_id}"),
                payload,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    }
}

// -- Phase 8 S5 hardening tests ------------------------------------------------

/// Local-trusted router that also hands back the store handle so
/// tests can seed rows / instance settings directly.
async fn local_router_with_store(config: Config) -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&store).await;
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_environments::routes())
        .with_state(state);
    (router, store)
}

fn cloud_config() -> Config {
    let home = std::env::temp_dir().join(format!(
        "paperclip-environments-cloud-test-{}",
        std::process::id()
    ));
    Config::from_getter(|key| match key {
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        "PAPERCLIP_CLOUD_TENANT_SERVER_TOKEN" => Some("cloud-tenant-token".to_owned()),
        _ => None,
    })
    .expect("cloud config")
}

async fn seed_env(
    store: &paperclip_db::Store,
    name: &str,
    driver: &str,
    config: Value,
    env_vars: Value,
    metadata: Value,
) -> String {
    store
        .create_environment(name, None, driver, None, &config, &env_vars, &metadata)
        .await
        .expect("seed env")
        .id
        .to_string()
}

#[tokio::test]
async fn restricted_read_redaction_plugin_driver_and_probe_strip() {
    // Full local-implicit reader: verbatim except the probe key.
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = create_company(&router, "RED").await;
    let probe_id = seed_env(
        &store,
        "probe-env",
        "plugin",
        json!({ "pluginKey": "acme", "driverKey": "docker", "apiKey": "sk-1" }),
        json!({ "TOKEN": "tenant" }),
        json!({ "owner": "platform", "paperclipSandboxPlatformProbes": { "ok": true } }),
    )
    .await;
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{probe_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["config"]["apiKey"], "sk-1");
    assert_eq!(body["envVars"]["TOKEN"], "tenant");
    assert_eq!(
        body["metadata"],
        json!({ "owner": "platform" }),
        "probe key stripped for every reader"
    );
    assert_eq!(
        body["pluginDriver"],
        json!({ "pluginKey": "acme", "driverKey": "docker" })
    );

    // List on the company route also presents + derives pluginDriver.
    let (status, list) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/environments"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list.as_array().expect("list array")[0]["id"], probe_id);
}

#[tokio::test]
async fn read_gate_rejects_board_key_without_active_membership() {
    let (router, store) = auth_router().await;
    let user = store
        .create_user("Ula", "ula@example.com", None)
        .await
        .expect("user");
    let user_id = user.id.to_string();
    let company = store
        .create_company("GateCo", "GAT")
        .await
        .expect("company");
    let env_id = seed_env(&store, "gate-env", "ssh", json!({}), json!({}), json!({})).await;
    let raw_key = "env-unscoped-test-key";
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, NULL, 'env-unscoped-test', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(&user_id)
    .bind(sha256_hex(raw_key))
    .execute(store.pool())
    .await
    .expect("board key row");
    let unscoped = |method: Method, uri: String| {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {raw_key}"),
            )
            .body(Body::empty())
            .expect("request")
    };
    let (status, body) = send(
        router.clone(),
        unscoped(
            Method::GET,
            format!("/api/companies/{}/environments", company.id),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let (status, body) = send(
        router.clone(),
        unscoped(Method::GET, format!("/api/environments/{env_id}")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn blast_radius_blocks_local_and_instance_default_delete() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = create_company(&router, "BLA").await;
    let (status, local) =
        create_environment(&router, &cid, json!({ "name": "home", "driver": "local" })).await;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    let local_id = env_id(&local);
    let (status, ssh) =
        create_environment(&router, &cid, json!({ "name": "remote", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{ssh}");
    let ssh_id = env_id(&ssh);

    let blast = |router: Router, id: String| async move {
        send(
            router,
            board_request(
                Method::GET,
                &format!("/api/environments/{id}/blast-radius"),
                None,
            ),
        )
        .await
    };
    let (status, body) = blast(router.clone(), local_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canDelete"], false);
    assert_eq!(body["deleteBlockedReasons"], json!(["managed_local"]));
    let (status, body) = blast(router.clone(), ssh_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canDelete"], true);
    assert_eq!(body["deleteBlockedReasons"], json!([]));

    // DELETE local -> 409 handler-local body with reasons; row stays.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::DELETE,
            &format!("/api/environments/{local_id}"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["managed_local"]));
    assert!(body["error"].as_str().is_some_and(|e| e.contains("local")));
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{local_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Instance default blocks too, until cleared.
    store
        .set_instance_default_environment(Some(Uuid::parse_str(&ssh_id).expect("uuid")))
        .await
        .expect("set default");
    let (status, body) = blast(router.clone(), ssh_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["instance_default"]));
    let (status, body) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{ssh_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["instance_default"]));
    store
        .set_instance_default_environment(None)
        .await
        .expect("clear default");
    let (status, body) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{ssh_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "ok": true }));

    // Unknown id + agent both refused on the blast route.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/environments/{}/blast-radius", Uuid::new_v4()),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let key = agent_key(&router, &cid).await;
    let (status, _) = send(
        router.clone(),
        agent_request(
            Method::GET,
            &format!("/api/environments/{local_id}/blast-radius"),
            &key,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn null_clearing_patch_and_probe_key_rejection() {
    let router = local_router().await;
    let cid = create_company(&router, "NUL").await;
    // Probe key in client metadata -> 422 always (item 8).
    let (status, body) = create_environment(
        &router,
        &cid,
        json!({
            "name": "probed", "driver": "ssh",
            "metadata": { "paperclipSandboxPlatformProbes": { "ok": true } }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // Platform marker on a NON-cloud instance is accepted.
    let (status, created) = create_environment(
        &router,
        &cid,
        json!({
            "name": "marked", "driver": "ssh",
            "metadata": { "managedByPaperclip": true }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = env_id(&created);

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({
                "description": "to clear",
                "metadata": { "owner": "platform" }
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], "to clear");
    // Explicit nulls clear (item 9): description -> NULL,
    // metadata -> stored {} (full reader sees {}).
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "description": null, "metadata": null })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], Value::Null);
    assert_eq!(body["metadata"], json!({}));
    // Absent fields keep the cleared values.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "status": "archived" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], Value::Null);
    assert_eq!(body["metadata"], json!({}));
    // Probe key via patch -> 422 as well.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({
                "metadata": { "paperclipSandboxPlatformProbes": {} }
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn cloud_platform_floor_strips_secrets_and_guards_patch() {
    let (router, store) = local_router_with_store(cloud_config()).await;
    let cid = create_company(&router, "CLD").await;
    let platform_id = seed_env(
        &store,
        "platform-sandbox",
        "sandbox",
        json!({
            "image": "node:22",
            "apiKey": "sk-platform-secret",
            "nested": { "password": "hunter2", "region": "eu" },
            "tokenCount": 7
        }),
        json!({ "KEEP": "1" }),
        json!({ "managedByPaperclip": true, "owner": "platform" }),
    )
    .await;

    // Full reader still gets the floor on a platform row (cloud):
    // secret-like keys stripped recursively, structure kept,
    // tenant env vars round-trip on the managed sandbox row.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/environments/{platform_id}"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["config"]["image"], "node:22");
    assert!(body["config"].get("apiKey").is_none(), "{body}");
    assert!(body["config"]["nested"].get("password").is_none(), "{body}");
    assert_eq!(body["config"]["nested"]["region"], "eu");
    assert!(body["config"].get("tokenCount").is_none(), "{body}");
    assert_eq!(body["envVars"]["KEEP"], "1");
    assert_eq!(body["metadata"]["managedByPaperclip"], true);

    // Client-stamped platform marker on create -> 422 (cloud).
    let (status, body) = create_environment(
        &router,
        &cid,
        json!({
            "name": "fake-platform", "driver": "sandbox",
            "metadata": { "managedByPaperclip": true }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Patching the platform row -> 403, except marker-clear-only.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{platform_id}"),
            Some(json!({ "description": "tenant edit" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{platform_id}"),
            Some(json!({ "metadata": { "managedByPaperclip": null } })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Marker cleared: row is tenant-owned again, patches land.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{platform_id}"),
            Some(json!({ "description": "tenant edit" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], "tenant edit");
}

#[tokio::test]
async fn managed_sandbox_only_hides_local_from_reads_only() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = create_company(&router, "MSO").await;
    let local_id = seed_env(&store, "home", "local", json!({}), json!({}), json!({})).await;
    let ssh_id = seed_env(&store, "remote", "ssh", json!({}), json!({}), json!({})).await;

    sqlx::query(
        "UPDATE instance_settings SET experimental_json = '{\"enableManagedSandboxOnly\":true}' \
         WHERE singleton_key = 'default'",
    )
    .execute(store.pool())
    .await
    .expect("enable managed-sandbox-only");

    let (status, list) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/environments"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let ids: Vec<&str> = list
        .as_array()
        .expect("list array")
        .iter()
        .map(|row| row["id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec![ssh_id.as_str()], "{list}");

    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{local_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{ssh_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Writes unaffected: patching the local row still lands.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{local_id}"),
            Some(json!({ "description": "still writable" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // Flag off: local visible again.
    sqlx::query(
        "UPDATE instance_settings SET experimental_json = '{}' WHERE singleton_key = 'default'",
    )
    .execute(store.pool())
    .await
    .expect("disable managed-sandbox-only");
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{local_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["description"], "still writable");
}

// -- Phase 9 contract 6.1 instance-settings setters ---------------------------

#[tokio::test]
async fn instance_settings_default_environment_set_clear_and_validation() {
    let (router, store) = local_router_with_store(local_config()).await;
    let ssh_id = seed_env(&store, "remote", "ssh", json!({}), json!({}), json!({})).await;
    let fake_id = seed_env(
        &store,
        "fake-sandbox",
        "sandbox",
        json!({ "provider": "fake" }),
        json!({}),
        json!({}),
    )
    .await;
    let real_id = seed_env(
        &store,
        "real-sandbox",
        "sandbox",
        json!({ "provider": "docker" }),
        json!({}),
        json!({}),
    )
    .await;
    let archived_id = store
        .create_environment(
            "old-env",
            None,
            "ssh",
            Some("archived"),
            &json!({}),
            &json!({}),
            &json!({}),
        )
        .await
        .expect("seed archived env")
        .id
        .to_string();

    // GET defaults: null default, empty general/experimental.
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["defaultEnvironmentId"], Value::Null);
    assert_eq!(body["general"], json!({}));
    assert_eq!(body["experimental"], json!({}));

    // Set then read back; absent key is a no-op 200.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings",
            Some(json!({ "defaultEnvironmentId": ssh_id })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["defaultEnvironmentId"], ssh_id);
    let (status, body) = send(
        router.clone(),
        board_request(Method::PATCH, "/api/instance/settings", Some(json!({}))),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["defaultEnvironmentId"], ssh_id,
        "absent key is a no-op"
    );

    // Strict body: unknown key, non-GUID, and wrong type all 422,
    // and the stored default survives every rejection.
    for payload in [
        json!({ "defaultEnvironmentId": ssh_id, "general": {} }),
        json!({ "defaultEnvironmentId": "not-a-guid" }),
        json!({ "defaultEnvironmentId": 42 }),
    ] {
        let (status, body) = send(
            router.clone(),
            board_request(Method::PATCH, "/api/instance/settings", Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            store.get_instance_settings().await.expect("settings")["defaultEnvironmentId"],
            ssh_id,
            "rejected patch must not rewrite the default"
        );
    }

    // Upstream-pinned 422 messages: missing, archived, fake provider.
    let missing = Uuid::new_v4().to_string();
    for (candidate, message) in [
        (missing.as_str(), "Environment not found."),
        (archived_id.as_str(), "Environment is archived."),
        (
            fake_id.as_str(),
            "Environment sandbox provider \"fake\" is not allowed here. \
             The built-in fake provider is probe-only and cannot execute runs.",
        ),
    ] {
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings",
                Some(json!({ "defaultEnvironmentId": candidate })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], message, "{body}");
    }
    assert_eq!(
        store.get_instance_settings().await.expect("settings")["defaultEnvironmentId"],
        ssh_id,
        "validation failures happen before any write"
    );

    // A real sandbox provider is accepted; null clears.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings",
            Some(json!({ "defaultEnvironmentId": real_id })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["defaultEnvironmentId"], real_id);
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings",
            Some(json!({ "defaultEnvironmentId": null })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["defaultEnvironmentId"], Value::Null);
}

#[tokio::test]
async fn instance_settings_experimental_single_key_patch_and_effect() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = create_company(&router, "EXP").await;
    let local_id = seed_env(&store, "home", "local", json!({}), json!({}), json!({})).await;

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/experimental", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({}));

    // Non-bool, unknown key, and mixed bodies all 422.
    for payload in [
        json!({ "enableManagedSandboxOnly": "yes" }),
        json!({ "cloudTenant": true }),
        json!({ "enableManagedSandboxOnly": true, "other": 1 }),
        json!({}),
    ] {
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/experimental",
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }

    // Enable via HTTP: merged object returned, GET reflects, and
    // the flag takes effect on environment reads end-to-end.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/experimental",
            Some(json!({ "enableManagedSandboxOnly": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "enableManagedSandboxOnly": true }));
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/experimental", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enableManagedSandboxOnly"], true);
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{local_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "HTTP-set flag hides local");

    // Disable again and confirm the local row is visible.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/experimental",
            Some(json!({ "enableManagedSandboxOnly": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enableManagedSandboxOnly"], false);
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{local_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = cid;
}

#[tokio::test]
async fn instance_settings_gates_agent_403_anonymous_401() {
    let router = local_router().await;
    let cid = create_company(&router, "GAT").await;
    let key = agent_key(&router, &cid).await;
    for (method, uri, body) in [
        (Method::GET, "/api/instance/settings", None),
        (
            Method::PATCH,
            "/api/instance/settings",
            Some(json!({ "defaultEnvironmentId": null })),
        ),
        (Method::GET, "/api/instance/settings/experimental", None),
        (
            Method::PATCH,
            "/api/instance/settings/experimental",
            Some(json!({ "enableManagedSandboxOnly": true })),
        ),
    ] {
        let (status, resp) = send(router.clone(), agent_request(method, uri, &key, body)).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
    }
    for (method, uri) in [
        (Method::GET, "/api/instance/settings"),
        (Method::GET, "/api/instance/settings/experimental"),
    ] {
        let (status, resp) = send(router.clone(), anonymous_request(method, uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{resp}");
    }
}

// -- instance general settings (W2-14) ---------------------------------------

fn general_local_config(extra: &[(&str, &str)]) -> Config {
    let mut vars: HashMap<String, String> = HashMap::new();
    vars.insert(
        "PAPERCLIP_HOME".to_owned(),
        std::env::temp_dir()
            .join(format!(
                "paperclip-general-route-test-{}",
                std::process::id()
            ))
            .to_string_lossy()
            .into_owned(),
    );
    for (key, value) in extra {
        vars.insert((*key).to_owned(), (*value).to_owned());
    }
    Config::from_getter(|key| vars.get(key).cloned()).expect("general config")
}

fn general_router_with(store: &paperclip_db::Store, config: Config) -> Router {
    let state = AppState::new(store.clone(), config);
    routes_core::routes()
        .merge(routes_environments::routes())
        .with_state(state)
}

fn key_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer(44)));
    req
}

/// Seed a board user plus an unscoped board API key; returns
/// `(user_id, raw_key)`. The unique one-admin index allows only one
/// instance-admin user per store.
async fn seed_general_board_user(
    store: &paperclip_db::Store,
    name: &str,
    email: &str,
    instance_admin: bool,
) -> (String, String) {
    let user = store
        .create_user(name, email, Some("unused-password-hash"))
        .await
        .expect("seed user");
    if instance_admin {
        sqlx::query("UPDATE \"user\" SET is_instance_admin = 1 WHERE id = ?")
            .bind(user.id.to_string())
            .execute(store.pool())
            .await
            .expect("promote instance admin");
    }
    let raw_key = format!("general-test-key-{email}");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, NULL, 'general-test', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(user.id.to_string())
    .bind(sha256_hex(&raw_key))
    .execute(store.pool())
    .await
    .expect("seed board key");
    (user.id.to_string(), raw_key)
}

async fn general_audit_details(store: &paperclip_db::Store, cid: &str) -> Vec<Value> {
    use sqlx::Row as _;
    let rows = sqlx::query(
        "SELECT details FROM activity_log \
         WHERE company_id = ? AND action = 'instance.settings.general_updated'",
    )
    .bind(cid)
    .fetch_all(store.pool())
    .await
    .expect("audit rows");
    rows.iter()
        .map(|row| {
            serde_json::from_str::<Value>(&row.get::<String, _>("details")).expect("details json")
        })
        .collect()
}

async fn stored_general_raw(store: &paperclip_db::Store) -> Option<String> {
    use sqlx::Row as _;
    let row =
        sqlx::query("SELECT general_json FROM instance_settings WHERE singleton_key = 'default'")
            .fetch_optional(store.pool())
            .await
            .expect("stored general row");
    row.map(|row| row.get::<String, _>("general_json"))
}

fn general_default_view() -> Value {
    json!({
        "censorUsernameInLogs": false,
        "feedbackDataSharingPreference": "prompt",
        "backupRetention": {"dailyDays": 7, "weeklyWeeks": 4, "monthlyMonths": 1},
        "executionMode": null,
    })
}

#[tokio::test]
async fn general_defaults_and_repeated_reads() {
    let (router, store) = local_router_with_store(local_config()).await;
    for _ in 0..2 {
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/instance/settings/general", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, general_default_view());
    }
    let raw = stored_general_raw(&store).await;
    assert!(
        matches!(raw.as_deref(), None | Some("{}")),
        "reads must not write, stored={raw:?}"
    );
    use sqlx::Row as _;
    let row = sqlx::query("SELECT COUNT(*) AS n FROM activity_log")
        .fetch_one(store.pool())
        .await
        .expect("audit count");
    assert_eq!(row.get::<i64, _>("n"), 0, "reads must not audit");
}

#[tokio::test]
async fn general_patch_merges_and_audits_each_company() {
    let (router, store) = local_router_with_store(local_config()).await;
    let company_a = store
        .create_company("Alpha", "GAL")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "GBE")
        .await
        .expect("company b");
    let env_id = seed_env(
        &store,
        "general-env",
        "ssh",
        json!({}),
        json!({}),
        json!({}),
    )
    .await;
    store
        .set_instance_default_environment(Some(Uuid::parse_str(&env_id).expect("env uuid")))
        .await
        .expect("seed default env");
    store
        .set_instance_experimental(&json!({ "enableCases": true }))
        .await
        .expect("seed experimental");

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "feedbackDataSharingPreference": "allowed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["feedbackDataSharingPreference"], "allowed");
    assert_eq!(body["censorUsernameInLogs"], false);
    assert_eq!(body["executionMode"], Value::Null);

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "backupRetention": { "dailyDays": 14 } })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["backupRetention"],
        json!({ "dailyDays": 14, "weeklyWeeks": 4, "monthlyMonths": 1 })
    );
    assert_eq!(
        body["feedbackDataSharingPreference"], "allowed",
        "preference stays set after retention patch"
    );

    for company in [&company_a, &company_b] {
        let cid = company.id.to_string();
        let details = general_audit_details(&store, &cid).await;
        assert_eq!(details.len(), 2, "two patches audit once each: {details:?}");
        let mut changed: Vec<Vec<String>> = details
            .iter()
            .map(|d| {
                d["changedKeys"]
                    .as_array()
                    .expect("changedKeys array")
                    .iter()
                    .map(|k| k.as_str().expect("changed key").to_owned())
                    .collect()
            })
            .collect();
        changed.sort();
        assert_eq!(
            changed,
            vec![
                vec!["backupRetention".to_owned()],
                vec!["feedbackDataSharingPreference".to_owned()],
            ]
        );
        assert!(
            details
                .iter()
                .all(|d| d["general"]["feedbackDataSharingPreference"] == "allowed"),
            "audit details carry the effective view: {details:?}"
        );
    }
    use sqlx::Row as _;
    let row = sqlx::query(
        "SELECT actor_type, actor_id, action, entity_type, entity_id FROM activity_log LIMIT 1",
    )
    .fetch_one(store.pool())
    .await
    .expect("audit row");
    assert_eq!(row.get::<String, _>("actor_type"), "user");
    assert_eq!(row.get::<String, _>("actor_id"), "local-board");
    assert_eq!(
        row.get::<String, _>("action"),
        "instance.settings.general_updated"
    );
    assert_eq!(row.get::<String, _>("entity_type"), "instance_settings");
    assert_eq!(row.get::<String, _>("entity_id"), "1");

    let settings = store.get_instance_settings().await.expect("settings");
    assert_eq!(settings["experimental"], json!({ "enableCases": true }));
    assert_eq!(settings["defaultEnvironmentId"], env_id);
}

#[tokio::test]
async fn general_reads_are_shared_and_company_admins_cannot_write() {
    let (router, store) = auth_router().await;
    let company_a = store
        .create_company("Alpha", "GRA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "GRB")
        .await
        .expect("company b");
    let (viewer_id, viewer_key) =
        seed_general_board_user(&store, "Viewer", "viewer@example.com", false).await;
    let (member_id, member_key) =
        seed_general_board_user(&store, "Member", "member@example.com", false).await;
    let (co_admin_id, co_admin_key) =
        seed_general_board_user(&store, "CoAdmin", "coadmin@example.com", false).await;
    let (_admin_id, instance_admin_key) =
        seed_general_board_user(&store, "Root", "root@example.com", true).await;
    store
        .ensure_membership(company_a.id, "user", &viewer_id, Some("viewer"))
        .await
        .expect("viewer membership");
    store
        .ensure_membership(company_b.id, "user", &member_id, Some("member"))
        .await
        .expect("member membership");
    store
        .ensure_membership(company_b.id, "user", &co_admin_id, Some("admin"))
        .await
        .expect("company admin membership");

    let (status, body) = send(
        router.clone(),
        key_request(
            Method::PATCH,
            "/api/instance/settings/general",
            &instance_admin_key,
            Some(json!({ "censorUsernameInLogs": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["censorUsernameInLogs"], true);

    let mut views = Vec::new();
    for key in [&viewer_key, &member_key, &co_admin_key, &instance_admin_key] {
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, "/api/instance/settings/general", key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        views.push(body);
    }
    assert!(
        views.windows(2).all(|pair| pair[0] == pair[1]),
        "all board readers see the same view: {views:?}"
    );

    for key in [&viewer_key, &member_key, &co_admin_key] {
        let (status, body) = send(
            router.clone(),
            key_request(
                Method::PATCH,
                "/api/instance/settings/general",
                key,
                Some(json!({ "censorUsernameInLogs": false })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "instance admin access required", "{body}");
    }
    let (status, body) = send(
        router.clone(),
        key_request(
            Method::PATCH,
            "/api/instance/settings/general",
            &instance_admin_key,
            Some(json!({ "censorUsernameInLogs": false })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["censorUsernameInLogs"], false);
}

#[tokio::test]
async fn general_refuses_agents_anonymous_and_unaffiliated_boards() {
    // Agent + anonymous refusals on the local-trusted router.
    let router = local_router().await;
    let company_a = create_company(&router, "GAA").await;
    let company_b = create_company(&router, "GAB").await;
    let agent_key_a = agent_key(&router, &company_a).await;
    let agent_key_b = agent_key(&router, &company_b).await;
    for key in [&agent_key_a, &agent_key_b] {
        let (status, body) = send(
            router.clone(),
            agent_request(Method::GET, "/api/instance/settings/general", key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required", "{body}");
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PATCH,
                "/api/instance/settings/general",
                key,
                Some(json!({ "censorUsernameInLogs": true })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "board access required", "{body}");
    }
    for method in [Method::GET, Method::PATCH] {
        let (status, body) = send(
            router.clone(),
            anonymous_request(method, "/api/instance/settings/general"),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required", "{body}");
    }

    // Board user with no membership and no instance authority.
    let (router, store) = auth_router().await;
    let (_id, key) = seed_general_board_user(&store, "Lone", "lone@example.com", false).await;
    let (status, body) = send(
        router.clone(),
        key_request(Method::GET, "/api/instance/settings/general", &key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"], "board organization access required",
        "{body}"
    );
    let (status, body) = send(
        router.clone(),
        key_request(
            Method::PATCH,
            "/api/instance/settings/general",
            &key,
            Some(json!({ "censorUsernameInLogs": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], "instance admin access required", "{body}");
}

#[tokio::test]
async fn general_validates_body_and_preserves_previous_values() {
    let (router, store) = local_router_with_store(local_config()).await;
    let company = store.create_company("Gamma", "GVA").await.expect("company");
    let cid = company.id.to_string();
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "censorUsernameInLogs": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(general_audit_details(&store, &cid).await.len(), 1);

    for payload in [
        Value::Null,
        json!({ "unknownField": true }),
        json!({ "censorUsernameInLogs": 1 }),
        json!({ "feedbackDataSharingPreference": "sometimes" }),
        json!({ "backupRetention": null }),
        json!({ "backupRetention": { "dailyDays": null } }),
        json!({ "backupRetention": { "dailyDays": 8 } }),
        json!({ "backupRetention": { "weeklyWeeks": 3 } }),
        json!({ "executionMode": "docker" }),
    ] {
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/general",
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body, json!({ "error": "Validation error" }), "{body}");
    }

    // Malformed JSON syntax is the distinct 400.
    let mut req = Request::builder()
        .method(Method::PATCH)
        .uri("/api/instance/settings/general")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from("{"))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer(46)));
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body, json!({ "error": "Invalid JSON body" }), "{body}");

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["censorUsernameInLogs"], true, "rejections keep values");
    assert_eq!(body["feedbackDataSharingPreference"], "prompt");
    assert_eq!(
        general_audit_details(&store, &cid).await.len(),
        1,
        "rejections write no audit"
    );

    // Unknown nested retention keys are ignored, not rejected.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "backupRetention": { "dailyDays": 3, "bogus": 1 } })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["backupRetention"],
        json!({ "dailyDays": 3, "weeklyWeeks": 4, "monthlyMonths": 1 })
    );
}

#[tokio::test]
async fn general_cloud_execution_mode_is_pinned() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&store).await;
    let self_hosted = general_router_with(&store, local_config());
    let cloud = general_router_with(&store, cloud_config());
    let managed_body = json!({
        "error": "executionMode is platform-managed on cloud-managed instances",
        "details": { "code": "execution_mode_platform_managed" },
    });

    let (status, body) = send(
        self_hosted.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "executionMode": "kubernetes" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], "kubernetes");

    for payload in [
        json!({ "executionMode": "any" }),
        json!({ "executionMode": null }),
    ] {
        let (status, body) = send(
            cloud.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/general",
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body, managed_body, "{body}");
    }
    let (status, body) = send(
        cloud.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({
                "executionMode": "kubernetes",
                "censorUsernameInLogs": true,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], "kubernetes");
    assert_eq!(body["censorUsernameInLogs"], true);

    // Fresh cloud row: null and `any` compare equal; pinning fails.
    let fresh_store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&fresh_store).await;
    let fresh_cloud = general_router_with(&fresh_store, cloud_config());
    let (status, body) = send(
        fresh_cloud.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "executionMode": null })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], Value::Null);
    let (status, body) = send(
        fresh_cloud.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "executionMode": "kubernetes" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, managed_body, "{body}");
}

#[tokio::test]
async fn general_operator_hidden_fields_allow_only_echoes() {
    let config = general_local_config(&[(
        "PAPERCLIP_HIDDEN_SETTINGS",
        "instance.general.backupRetention,instance.general.censorUsernameInLogs",
    )]);
    let (router, _store) = local_router_with_store(config).await;

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "backupRetention": { "dailyDays": 14 } })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "backupRetention is managed by the hosting operator on this instance",
            "details": { "code": "settings_operator_managed" },
        }),
        "{body}"
    );
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "censorUsernameInLogs": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "censorUsernameInLogs is managed by the hosting operator on this instance",
            "details": { "code": "settings_operator_managed" },
        }),
        "{body}"
    );

    // Same-value echoes (retention in a different key order) pass,
    // and non-hidden changes in the same patch still apply.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({
                "monthlyMonths": 1,
                "dailyDays": 7,
                "weeklyWeeks": 4,
                "censorUsernameInLogs": false,
                "feedbackDataSharingPreference": "allowed",
            })),
        ),
    )
    .await;
    // Note: retention members arrive at top level here only through
    // the nested object below; this flat echo must 400 instead.
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({
                "backupRetention": {
                    "monthlyMonths": 1,
                    "dailyDays": 7,
                    "weeklyWeeks": 4,
                },
                "censorUsernameInLogs": false,
                "feedbackDataSharingPreference": "allowed",
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["feedbackDataSharingPreference"], "allowed");
    assert_eq!(body["censorUsernameInLogs"], false);
    assert_eq!(
        body["backupRetention"],
        json!({ "dailyDays": 7, "weeklyWeeks": 4, "monthlyMonths": 1 })
    );
}

#[tokio::test]
async fn general_operator_defaults_do_not_turn_into_stored_choices() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    ensure_environments_table(&store).await;
    let overlay = general_router_with(
        &store,
        general_local_config(&[(
            "PAPERCLIP_SETTING_DEFAULTS",
            "{\"feedbackDataSharingPreference\":\"allowed\"}",
        )]),
    );
    let plain = general_router_with(&store, general_local_config(&[]));

    let (status, body) = send(
        overlay.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["feedbackDataSharingPreference"], "allowed");

    for _ in 0..2 {
        let (status, body) = send(
            overlay.clone(),
            board_request(
                Method::PATCH,
                "/api/instance/settings/general",
                Some(json!({ "feedbackDataSharingPreference": "allowed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["feedbackDataSharingPreference"], "allowed");
    }
    let raw = stored_general_raw(&store).await.expect("stored row");
    let stored: Value = serde_json::from_str(&raw).expect("stored json");
    assert_eq!(
        stored["feedbackDataSharingPreference"], "prompt",
        "echoes keep the stored default unchosen: {stored}"
    );
    let (status, body) = send(
        plain.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["feedbackDataSharingPreference"], "prompt");

    let (status, body) = send(
        plain.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "feedbackDataSharingPreference": "not_allowed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for router in [&overlay, &plain] {
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, "/api/instance/settings/general", None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["feedbackDataSharingPreference"], "not_allowed");
    }

    // Bad operator input fails configuration closed, fixed message.
    for raw in [
        "{broken",
        "[1,2]",
        "{\"feedbackDataSharingPreference\":\"banana\"}",
        "{\"feedbackDataSharingPreference\":42}",
    ] {
        let err = Config::from_getter(|key| match key {
            "PAPERCLIP_SETTING_DEFAULTS" => Some(raw.to_owned()),
            _ => None,
        })
        .expect_err("bad operator defaults must fail");
        assert!(
            matches!(
                err,
                paperclip_server::config::ConfigError::InvalidGeneralSettingDefaults
            ),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "invalid PAPERCLIP_SETTING_DEFAULTS: expected a JSON object with a valid feedbackDataSharingPreference"
        );
    }
}

#[tokio::test]
async fn general_self_hosted_can_set_and_clear_execution_mode() {
    let (router, _store) = local_router_with_store(local_config()).await;
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "executionMode": "kubernetes" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], "kubernetes");
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], "kubernetes");

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "executionMode": null })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], Value::Null);
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["executionMode"], Value::Null);
}

#[tokio::test]
async fn general_simultaneous_partial_updates_keep_both_fields() {
    let (router, store) = local_router_with_store(local_config()).await;
    let company = store.create_company("Delta", "GPA").await.expect("company");
    let cid = company.id.to_string();

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "censorUsernameInLogs": true })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            "/api/instance/settings/general",
            Some(json!({ "feedbackDataSharingPreference": "not_allowed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["censorUsernameInLogs"], true, "first patch survives");

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, "/api/instance/settings/general", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["censorUsernameInLogs"], true);
    assert_eq!(body["feedbackDataSharingPreference"], "not_allowed");

    let details = general_audit_details(&store, &cid).await;
    assert_eq!(details.len(), 2, "one audit row per patch: {details:?}");
    let mut changed: Vec<String> = details
        .iter()
        .flat_map(|d| {
            d["changedKeys"]
                .as_array()
                .expect("changedKeys array")
                .iter()
                .map(|k| k.as_str().expect("changed key").to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    changed.sort();
    assert_eq!(
        changed,
        vec![
            "censorUsernameInLogs".to_owned(),
            "feedbackDataSharingPreference".to_owned(),
        ]
    );
}

// -- W2-35 environment lease fixtures ------------------------------------------

fn local_router_for(store: &paperclip_db::Store) -> Router {
    let state = AppState::new(store.clone(), local_config());
    routes_core::routes()
        .merge(routes_environments::routes())
        .with_state(state)
}

async fn lease_agent(store: &paperclip_db::Store, cid: Uuid, name: &str) -> Uuid {
    store
        .create_agent(
            cid,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("seed agent")
        .id
}

async fn seed_issue(
    store: &paperclip_db::Store,
    cid: Uuid,
    creator: Option<&str>,
    visibility: &str,
    title: &str,
) -> Uuid {
    let issue = store
        .create_issue(
            cid,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("seed issue");
    sqlx::query("UPDATE issues SET visibility = ?, created_by_user_id = ? WHERE id = ?")
        .bind(visibility)
        .bind(creator)
        .bind(issue.id.to_string())
        .execute(store.pool())
        .await
        .expect("seed issue fields");
    issue.id
}

async fn seed_ws(
    store: &paperclip_db::Store,
    cid: Uuid,
    name: &str,
    source_issue: Option<Uuid>,
    metadata: Value,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO execution_workspaces \
             (id, company_id, source_issue_id, name, metadata_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(source_issue.map(|u| u.to_string()))
    .bind(name)
    .bind(metadata.to_string())
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

async fn seed_run_for_issue(
    store: &paperclip_db::Store,
    cid: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO heartbeat_runs \
             (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'issue', ?, 'succeeded', \
                 '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent_id.to_string())
    .bind(issue_id.to_string())
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

/// Seed one lease row; `patch` overrides by camelCase key
/// (status, leasePolicy, provider, providerLeaseId, acquiredAt,
/// lastUsedAt, expiresAt, releasedAt, failureReason,
/// cleanupStatus, metadata, executionWorkspaceId, issueId,
/// heartbeatRunId; createdAt defaults to lastUsedAt).
async fn seed_lease(
    store: &paperclip_db::Store,
    cid: Uuid,
    env_id: Option<Uuid>,
    patch: Value,
) -> Uuid {
    let str_field = |key: &str, fallback: &str| -> String {
        patch
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or(fallback)
            .to_owned()
    };
    let opt_field = |key: &str| {
        patch
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let uuid_field = |key: &str| {
        patch
            .get(key)
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
    };
    let last_used = str_field("lastUsedAt", "2026-01-15T10:00:00.000Z");
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO environment_leases \
             (id, company_id, environment_id, execution_workspace_id, issue_id, \
              heartbeat_run_id, status, lease_policy, provider, provider_lease_id, \
              acquired_at, last_used_at, expires_at, released_at, failure_reason, \
              cleanup_status, metadata_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(env_id.map(|u| u.to_string()))
    .bind(uuid_field("executionWorkspaceId"))
    .bind(uuid_field("issueId"))
    .bind(uuid_field("heartbeatRunId"))
    .bind(str_field("status", "active"))
    .bind(str_field("leasePolicy", "ephemeral"))
    .bind(opt_field("provider"))
    .bind(opt_field("providerLeaseId"))
    .bind(str_field("acquiredAt", "2026-01-15T09:00:00.000Z"))
    .bind(last_used.clone())
    .bind(opt_field("expiresAt"))
    .bind(opt_field("releasedAt"))
    .bind(opt_field("failureReason"))
    .bind(opt_field("cleanupStatus"))
    .bind(
        patch
            .get("metadata")
            .map(Value::to_string)
            .unwrap_or_else(|| "{}".to_owned()),
    )
    .bind(str_field("createdAt", &last_used))
    .bind(str_field("updatedAt", &last_used))
    .execute(store.pool())
    .await
    .expect("seed lease");
    id
}

fn lease_list_uri(env_id: &str) -> String {
    format!("/api/environments/{env_id}/leases")
}

fn lease_detail_uri(lease_id: &str) -> String {
    format!("/api/environment-leases/{lease_id}")
}

#[tokio::test]
async fn lease_reads_filter_order_and_repeat() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = store
        .create_company("Alpha", "LRA")
        .await
        .expect("company")
        .id;
    let env = seed_env(&store, "lease-env", "ssh", json!({}), json!({}), json!({})).await;
    let env_uuid = Uuid::parse_str(&env).expect("env uuid");
    let l1 = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({ "status": "active", "lastUsedAt": "2026-01-02T00:00:00.000Z" }),
    )
    .await;
    let l2 = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({
            "status": "released",
            "lastUsedAt": "2026-01-03T00:00:00.000Z",
            "createdAt": "2026-01-03T00:00:00.000Z",
        }),
    )
    .await;
    let l3 = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({
            "status": "active",
            "lastUsedAt": "2026-01-03T00:00:00.000Z",
            "createdAt": "2026-01-03T01:00:00.000Z",
        }),
    )
    .await;

    let uri = lease_list_uri(&env);
    let (status, first) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let ids: Vec<&str> = first
        .as_array()
        .expect("list")
        .iter()
        .map(|row| row["id"].as_str().expect("lease id"))
        .collect();
    assert_eq!(
        ids,
        vec![
            l3.to_string().as_str(),
            l2.to_string().as_str(),
            l1.to_string().as_str()
        ]
    );
    let (status, repeat) = send(router.clone(), board_request(Method::GET, &uri, None)).await;
    assert_eq!(status, StatusCode::OK, "{repeat}");
    assert_eq!(repeat, first);

    let (status, active) = send(
        router.clone(),
        board_request(Method::GET, &format!("{uri}?status=active"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{active}");
    let active_ids: Vec<&str> = active
        .as_array()
        .expect("active")
        .iter()
        .map(|row| row["id"].as_str().expect("lease id"))
        .collect();
    assert_eq!(
        active_ids,
        vec![l3.to_string().as_str(), l1.to_string().as_str()]
    );

    let (status, detail) = send(
        router.clone(),
        board_request(Method::GET, &lease_detail_uri(&l1.to_string()), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    let expected_keys = [
        "id",
        "companyId",
        "environmentId",
        "executionWorkspaceId",
        "issueId",
        "heartbeatRunId",
        "status",
        "leasePolicy",
        "provider",
        "providerLeaseId",
        "acquiredAt",
        "lastUsedAt",
        "expiresAt",
        "releasedAt",
        "failureReason",
        "cleanupStatus",
        "metadata",
        "createdAt",
        "updatedAt",
    ];
    for key in expected_keys {
        assert!(detail.get(key).is_some(), "missing key {key}: {detail}");
    }
    assert_eq!(detail["environmentId"], env.as_str());
    assert_eq!(detail["companyId"], cid.to_string());
    assert_eq!(detail["status"], "active");
    assert_eq!(detail["leasePolicy"], "ephemeral");
    assert!(detail["providerLeaseId"].is_null());
    assert!(detail["metadata"].is_null());
    assert!(detail["failureReason"].is_null());
    assert!(detail["expiresAt"].is_null());
    assert!(detail["releasedAt"].is_null());
    assert!(detail["cleanupStatus"].is_null());
    assert!(detail["executionWorkspaceId"].is_null());
    assert!(detail["issueId"].is_null());
    assert!(detail["heartbeatRunId"].is_null());

    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM environment_leases WHERE company_id = ?")
            .bind(cid.to_string())
            .fetch_one(store.pool())
            .await
            .expect("lease count");
    assert_eq!(count, 3);
}

#[tokio::test]
async fn lease_reads_refuse_agents_and_unscoped_actors() {
    let (router, store) = auth_router().await;
    let local = local_router_for(&store);
    let company_a = store
        .create_company("Alpha", "LAA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "LAB")
        .await
        .expect("company b");
    let (viewer_id, viewer_key) =
        seed_general_board_user(&store, "Viewer", "lviewer@example.com", false).await;
    let (member_id, member_key) =
        seed_general_board_user(&store, "Member", "lmember@example.com", false).await;
    let (_outsider_id, outsider_key) =
        seed_general_board_user(&store, "Outsider", "loutsider@example.com", false).await;
    let (_root_id, root_key) =
        seed_general_board_user(&store, "Root", "lroot@example.com", true).await;
    store
        .ensure_membership(company_a.id, "user", &viewer_id, Some("viewer"))
        .await
        .expect("viewer membership");
    store
        .ensure_membership(company_a.id, "user", &member_id, Some("member"))
        .await
        .expect("member membership");

    let env = seed_env(&store, "rights-env", "ssh", json!({}), json!({}), json!({})).await;
    let env_uuid = Uuid::parse_str(&env).expect("env uuid");
    let lease = seed_lease(&store, company_a.id, Some(env_uuid), json!({})).await;
    let list_uri = lease_list_uri(&env);
    let detail_uri = lease_detail_uri(&lease.to_string());
    let blast_uri = format!("/api/environments/{env}/blast-radius");
    let alias_uri = format!("/api/environments/{env}/delete-blast-radius");

    // Anonymous: 401 everywhere.
    for uri in [&list_uri, &detail_uri, &blast_uri, &alias_uri] {
        let (status, body) = send(router.clone(), anonymous_request(Method::GET, uri)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "authentication required", "{body}");
    }

    // Agents of either company: 403 board access required.
    let cid_a_str = company_a.id.to_string();
    let cid_b_str = company_b.id.to_string();
    let agent_a_key = agent_key(&local, &cid_a_str).await;
    let agent_b_key = agent_key(&local, &cid_b_str).await;
    for key in [&agent_a_key, &agent_b_key] {
        for uri in [&list_uri, &detail_uri, &blast_uri, &alias_uri] {
            let (status, body) =
                send(router.clone(), agent_request(Method::GET, uri, key, None)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "board access required", "{body}");
        }
    }

    // Board with no organization access: lease 403 org, blast 403 admin.
    for uri in [&list_uri, &detail_uri] {
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, uri, &outsider_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"], "board organization access required",
            "{body}"
        );
    }
    for uri in [&blast_uri, &alias_uri] {
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, uri, &outsider_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "instance admin access required", "{body}");
    }

    // Viewer and member of A: leases 200, blast 403 instance admin.
    for key in [&viewer_key, &member_key] {
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, &list_uri, key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body.as_array().expect("list").len(), 1);
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, &detail_uri, key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        for uri in [&blast_uri, &alias_uri] {
            let (status, body) =
                send(router.clone(), key_request(Method::GET, uri, key, None)).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
            assert_eq!(body["error"], "instance admin access required", "{body}");
        }
    }

    // Instance admin: everything 200.
    let (status, body) = send(
        router.clone(),
        key_request(Method::GET, &list_uri, &root_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router.clone(),
        key_request(Method::GET, &blast_uri, &root_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["environmentId"], env.as_str());
}

#[tokio::test]
async fn lease_reads_keep_foreign_and_private_references_hidden() {
    let (router, store) = auth_router().await;
    let company_a = store
        .create_company("Alpha", "LFA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "LFB")
        .await
        .expect("company b");
    let (user1_id, key1) = seed_general_board_user(&store, "One", "lfone@example.com", false).await;
    let (user2_id, key2) = seed_general_board_user(&store, "Two", "lftwo@example.com", false).await;
    let (user_b_id, key_b) =
        seed_general_board_user(&store, "Bee", "lfbee@example.com", false).await;
    for (cid, uid) in [
        (company_a.id, &user1_id),
        (company_a.id, &user2_id),
        (company_b.id, &user_b_id),
    ] {
        store
            .ensure_membership(cid, "user", uid, Some("member"))
            .await
            .expect("membership");
    }
    let agent_a = lease_agent(&store, company_a.id, "AgentA").await;
    let _agent_b = lease_agent(&store, company_b.id, "AgentB").await;
    let open_issue = seed_issue(&store, company_a.id, None, "open", "Open issue").await;
    let private_issue = seed_issue(
        &store,
        company_a.id,
        Some(&user2_id),
        "private",
        "Private issue",
    )
    .await;
    let run_private = seed_run_for_issue(&store, company_a.id, agent_a, private_issue).await;
    let ws_private = seed_ws(
        &store,
        company_a.id,
        "ws-priv",
        Some(private_issue),
        json!({}),
    )
    .await;
    let ws_foreign = seed_ws(&store, company_b.id, "ws-foreign", None, json!({})).await;

    let env = seed_env(&store, "shared-env", "ssh", json!({}), json!({}), json!({})).await;
    let env_uuid = Uuid::parse_str(&env).expect("env uuid");
    let la1 = seed_lease(
        &store,
        company_a.id,
        Some(env_uuid),
        json!({ "issueId": open_issue }),
    )
    .await;
    let la2 = seed_lease(
        &store,
        company_a.id,
        Some(env_uuid),
        json!({ "heartbeatRunId": run_private, "lastUsedAt": "2026-01-16T10:00:00.000Z" }),
    )
    .await;
    let la3 = seed_lease(
        &store,
        company_a.id,
        Some(env_uuid),
        json!({ "executionWorkspaceId": ws_private, "lastUsedAt": "2026-01-17T10:00:00.000Z" }),
    )
    .await;
    let la4 = seed_lease(
        &store,
        company_a.id,
        Some(env_uuid),
        json!({ "executionWorkspaceId": ws_foreign, "lastUsedAt": "2026-01-18T10:00:00.000Z" }),
    )
    .await;
    let lb1 = seed_lease(&store, company_b.id, Some(env_uuid), json!({})).await;
    // Cross-company stored issue: excluded from both reads.
    let lb2 = seed_lease(
        &store,
        company_b.id,
        Some(env_uuid),
        json!({ "issueId": open_issue, "lastUsedAt": "2026-01-19T10:00:00.000Z" }),
    )
    .await;

    let list_ids = |body: &Value| -> Vec<String> {
        body.as_array()
            .expect("list")
            .iter()
            .map(|row| row["id"].as_str().expect("lease id").to_owned())
            .collect()
    };
    let uri = lease_list_uri(&env);
    let (status, body) = send(router.clone(), key_request(Method::GET, &uri, &key1, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(list_ids(&body), vec![la4.to_string(), la1.to_string()]);
    let (status, body) = send(router.clone(), key_request(Method::GET, &uri, &key2, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids2 = list_ids(&body);
    assert!(ids2.contains(&la2.to_string()), "{ids2:?}");
    assert!(ids2.contains(&la3.to_string()), "{ids2:?}");
    assert!(ids2.contains(&la1.to_string()), "{ids2:?}");
    assert!(!ids2.contains(&lb1.to_string()), "{ids2:?}");
    let (status, body) = send(router.clone(), key_request(Method::GET, &uri, &key_b, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(list_ids(&body), vec![lb1.to_string()]);

    // Private-linked detail: hidden from user1, visible to user2.
    for (key, want) in [(&key1, StatusCode::NOT_FOUND), (&key2, StatusCode::OK)] {
        let (status, body) = send(
            router.clone(),
            key_request(Method::GET, &lease_detail_uri(&la2.to_string()), key, None),
        )
        .await;
        assert_eq!(status, want, "{body}");
        if want == StatusCode::NOT_FOUND {
            assert_eq!(body["error"], "environment lease not found", "{body}");
        }
    }
    // Cross-company stored issue detail is concealed everywhere.
    let (status, body) = send(
        router.clone(),
        key_request(
            Method::GET,
            &lease_detail_uri(&lb2.to_string()),
            &key_b,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Foreign workspace reference projects as null.
    let (status, body) = send(
        router.clone(),
        key_request(
            Method::GET,
            &lease_detail_uri(&la4.to_string()),
            &key2,
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["executionWorkspaceId"].is_null(), "{body}");
}

#[tokio::test]
async fn lease_reads_reject_invalid_query_and_missing_ids() {
    let (router, store) = local_router_with_store(local_config()).await;
    let env = seed_env(&store, "query-env", "ssh", json!({}), json!({}), json!({})).await;
    let uri = lease_list_uri(&env);

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &format!("{uri}?status=bogus"), None),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"], "Invalid environment lease status");

    for bad_env in ["not-a-uuid", &Uuid::new_v4().to_string()] {
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &lease_list_uri(bad_env), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "environment not found", "{body}");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("/api/environments/{bad_env}/delete-blast-radius"),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "environment not found", "{body}");
    }

    for bad_lease in ["not-a-uuid", &Uuid::new_v4().to_string()] {
        let (status, body) = send(
            router.clone(),
            board_request(Method::GET, &lease_detail_uri(bad_lease), None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "environment lease not found", "{body}");
    }
}

#[tokio::test]
async fn lease_projection_omits_provider_context() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = store
        .create_company("Alpha", "LPC")
        .await
        .expect("company")
        .id;
    let env = seed_env(
        &store,
        "provider-env",
        "ssh",
        json!({}),
        json!({}),
        json!({}),
    )
    .await;
    let env_uuid = Uuid::parse_str(&env).expect("env uuid");
    let failed = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({
            "status": "failed",
            "provider": "acme",
            "providerLeaseId": "prov-123",
            "failureReason": "raw boom token=supersecretvalue",
            "cleanupStatus": "failed",
            "metadata": { "secret": "hidden" },
        }),
    )
    .await;
    let clean = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({ "status": "released", "failureReason": "   " }),
    )
    .await;

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &lease_detail_uri(&failed.to_string()), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["provider"], "acme");
    assert_eq!(body["status"], "failed");
    assert_eq!(body["cleanupStatus"], "failed");
    assert!(body["providerLeaseId"].is_null(), "{body}");
    assert!(body["metadata"].is_null(), "{body}");
    assert_eq!(body["failureReason"], "Environment lease operation failed");

    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &lease_detail_uri(&clean.to_string()), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["failureReason"].is_null(), "{body}");
}

#[tokio::test]
async fn blast_alias_reuses_report_and_enforces_lease_guards() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = store
        .create_company("Alpha", "LGB")
        .await
        .expect("company")
        .id;
    let agent = lease_agent(&store, cid, "Worker").await;
    let env = seed_env(&store, "guard-env", "ssh", json!({}), json!({}), json!({})).await;
    let env_uuid = Uuid::parse_str(&env).expect("env uuid");
    let issue = seed_issue(&store, cid, None, "open", "Guarded issue").await;
    let ws = seed_ws(
        &store,
        cid,
        "ws-alpha",
        Some(issue),
        json!({ "environmentId": env }),
    )
    .await;
    let _sel_ws = seed_ws(
        &store,
        cid,
        "ws-select",
        None,
        json!({ "environmentId": env }),
    )
    .await;
    sqlx::query("UPDATE agents SET default_environment_id = ? WHERE id = ?")
        .bind(&env)
        .bind(agent.to_string())
        .execute(store.pool())
        .await
        .expect("agent default");

    let active_eph = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({ "status": "active", "lastUsedAt": "2026-01-15T10:00:00.000Z" }),
    )
    .await;
    let pending = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({ "status": "pending_cleanup", "lastUsedAt": "2026-01-15T11:00:00.000Z" }),
    )
    .await;
    let holder = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({
            "status": "retained",
            "leasePolicy": "reuse_by_environment",
            "executionWorkspaceId": ws,
            "issueId": issue,
            "lastUsedAt": "2026-01-15T12:00:00.000Z",
        }),
    )
    .await;
    let released_eph = seed_lease(
        &store,
        cid,
        Some(env_uuid),
        json!({ "status": "released", "lastUsedAt": "2026-01-15T13:00:00.000Z" }),
    )
    .await;
    let _ = (active_eph, released_eph);

    let blast_uri = format!("/api/environments/{env}/blast-radius");
    let alias_uri = format!("/api/environments/{env}/delete-blast-radius");
    let (status, blast) = send(router.clone(), board_request(Method::GET, &blast_uri, None)).await;
    assert_eq!(status, StatusCode::OK, "{blast}");
    let (status, alias) = send(router.clone(), board_request(Method::GET, &alias_uri, None)).await;
    assert_eq!(status, StatusCode::OK, "{alias}");
    assert_eq!(alias, blast);
    assert_eq!(blast["environmentId"], env.as_str());
    assert_eq!(blast["canDelete"], false);
    assert_eq!(
        blast["deleteBlockedReasons"],
        json!([
            "pending_sandbox_cleanup",
            "reusable_sandbox_lease",
            "active_lease"
        ])
    );
    assert_eq!(blast["pendingCleanupLeaseCount"], 1);
    assert_eq!(blast["reusableSandboxLeaseCount"], 1);
    assert_eq!(blast["activeRuntimeUse"]["activeLeaseCount"], 1);
    assert_eq!(blast["activeRuntimeUse"]["hasActiveRuntimeUse"], true);
    assert!(blast["activeRuntimeUse"]["activeCustomImageSetupSessionCount"].is_null());
    let holders = blast["reusableSandboxLeaseHolders"]
        .as_array()
        .expect("holders");
    assert_eq!(holders.len(), 1);
    assert_eq!(holders[0]["leaseId"], holder.to_string());
    assert_eq!(holders[0]["leasePolicy"], "reuse_by_environment");
    assert_eq!(holders[0]["executionWorkspaceId"], ws.to_string());
    assert_eq!(holders[0]["executionWorkspaceName"], "ws-alpha");
    assert_eq!(holders[0]["issueId"], issue.to_string());
    assert!(holders[0]["issueIdentifier"].is_string(), "{holders:?}");
    assert_eq!(holders[0]["issueTitle"], "Guarded issue");
    let statics = &blast["staticReferences"];
    assert_eq!(statics["isManagedLocal"], false);
    assert_eq!(statics["isInstanceDefault"], false);
    assert_eq!(statics["agentDefaultCount"], 1);
    assert_eq!(statics["executionWorkspaceSelectionCount"], 2);
    assert_eq!(statics["projectSelectionCount"], 0);
    assert_eq!(statics["secretBindingCount"], 0);
    assert!(statics["issueSelectionCount"].is_null());

    // DELETE is blocked atomically; evidence stays intact.
    let (status, body) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{env}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body["error"],
        "Cannot delete this environment while sandbox cleanup is pending."
    );
    assert_eq!(
        body["deleteBlockedReasons"],
        json!([
            "pending_sandbox_cleanup",
            "reusable_sandbox_lease",
            "active_lease"
        ])
    );
    let count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM environment_leases WHERE environment_id = ?")
            .bind(&env)
            .fetch_one(store.pool())
            .await
            .expect("lease count");
    assert_eq!(count, 4);

    // Clear every blocker, then deletion succeeds and the
    // historical leases survive with a null environment.
    for (lease_id, new_status) in [
        (active_eph, "released"),
        (pending, "expired"),
        (holder, "expired"),
    ] {
        sqlx::query("UPDATE environment_leases SET status = ? WHERE id = ?")
            .bind(new_status)
            .bind(lease_id.to_string())
            .execute(store.pool())
            .await
            .expect("clear blocker");
    }
    let (status, body) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{env}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "ok": true }));
    let (status, _) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/environments/{env}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let orphaned: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM environment_leases \
         WHERE company_id = ? AND environment_id IS NULL",
    )
    .bind(cid.to_string())
    .fetch_one(store.pool())
    .await
    .expect("orphaned count");
    assert_eq!(orphaned, 4);
}

#[tokio::test]
async fn blast_existing_local_and_default_guards_still_apply() {
    let (router, store) = local_router_with_store(local_config()).await;
    let cid = create_company(&router, "LBL").await;
    let (status, local) =
        create_environment(&router, &cid, json!({ "name": "home2", "driver": "local" })).await;
    assert_eq!(status, StatusCode::CREATED, "{local}");
    let local_id = env_id(&local);
    let (status, ssh) =
        create_environment(&router, &cid, json!({ "name": "remote2", "driver": "ssh" })).await;
    assert_eq!(status, StatusCode::CREATED, "{ssh}");
    let ssh_id = env_id(&ssh);

    let alias = |router: Router, id: String| async move {
        send(
            router,
            board_request(
                Method::GET,
                &format!("/api/environments/{id}/delete-blast-radius"),
                None,
            ),
        )
        .await
    };
    let (status, body) = alias(router.clone(), local_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["managed_local"]));
    assert_eq!(body["canDelete"], false);
    assert_eq!(body["staticReferences"]["isManagedLocal"], true);

    store
        .set_instance_default_environment(Some(Uuid::parse_str(&ssh_id).expect("uuid")))
        .await
        .expect("set default");
    let (status, body) = alias(router.clone(), ssh_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["instance_default"]));
    assert_eq!(body["staticReferences"]["isInstanceDefault"], true);
    let (status, body) = send(
        router.clone(),
        board_request(Method::DELETE, &format!("/api/environments/{ssh_id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("instance default"))
    );

    store
        .set_instance_default_environment(None)
        .await
        .expect("clear default");
    let (status, body) = alias(router.clone(), ssh_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canDelete"], true);
    assert_eq!(body["deleteBlockedReasons"], json!([]));
    let (status, body) = alias(router.clone(), local_id.clone()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleteBlockedReasons"], json!(["managed_local"]));
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM environments WHERE id = ?")
        .bind(&ssh_id)
        .fetch_one(store.pool())
        .await
        .expect("env count");
    assert_eq!(count, 1);
}
