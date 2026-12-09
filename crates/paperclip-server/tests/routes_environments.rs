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

    // Own company: list works through the company gate (item 3
    // read access via the company scope), but create now 403s:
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
async fn read_gate_rejects_unscoped_board_key() {
    let (router, store) = auth_router().await;
    // Signed-up user (authenticated mode), then an unscoped board
    // key: no company scope, no memberships, not instance admin.
    let mut req = Request::builder()
        .method(Method::POST)
        .uri("/api/auth/sign-up")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "name": "Ula",
                "email": "ula@example.com",
                "password": "password-1",
            })
            .to_string(),
        ))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer(51)));
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let user_id = body["user"]["id"].as_str().expect("user id").to_owned();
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
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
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
