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
            "driver": "docker",
            "config": { "image": "node:22" },
            "envVars": { "NODE_ENV": "production" },
            "metadata": { "owner": "platform" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["name"], "prod");
    assert_eq!(created["description"], "production sandboxes");
    assert_eq!(created["driver"], "docker");
    assert_eq!(created["status"], "active");
    assert_eq!(created["config"]["image"], "node:22");
    assert_eq!(created["envVars"]["NODE_ENV"], "production");
    assert_eq!(created["metadata"]["owner"], "platform");
    assert!(created["createdAt"].as_str().is_some_and(|s| !s.is_empty()));
    assert_eq!(created["createdAt"], created["updatedAt"]);
    let id = env_id(&created);

    // Create with only a name: driver defaults to local, JSONs to {}.
    let (status, local) = create_environment(&router, &cid, json!({ "name": "bare" })).await;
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
            Some(json!({ "status": "paused", "description": "renamed purpose" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"], "paused");
    assert_eq!(patched["description"], "renamed purpose");
    assert_eq!(patched["driver"], "docker");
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
    let (status, created) = create_environment(
        &router,
        &cid,
        json!({ "name": "fleet", "driver": "docker" }),
    )
    .await;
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
            Some(json!({ "status": "paused" })),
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
        (Method::PATCH, Some(json!({ "status": "paused" }))),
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
        create_environment(&router, &cid, json!({ "name": "main", "driver": "docker" })).await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let docker_id = env_id(&first);

    // Duplicate name: 409 even with a different driver.
    let (status, body) =
        create_environment(&router, &cid, json!({ "name": "main", "driver": "podman" })).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // First local (driver omitted) is fine; a second local is 409.
    let (status, local) = create_environment(&router, &cid, json!({ "name": "home" })).await;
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
    let (status, e1) = create_environment(
        &router,
        &cid,
        json!({ "name": "alpha", "driver": "docker" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{e1}");
    let e1_id = env_id(&e1);
    let (status, e2) =
        create_environment(&router, &cid, json!({ "name": "beta", "driver": "podman" })).await;
    assert_eq!(status, StatusCode::CREATED, "{e2}");
    let e2_id = env_id(&e2);

    // Pause alpha so status filtering has something to discriminate.
    let (status, _) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{e1_id}"),
            Some(json!({ "status": "paused" })),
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

    let (status, body) = list("?driver=docker").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e1_id.clone()]);

    let (status, body) = list("?status=paused").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(ids(&body), vec![e1_id.clone()]);

    let (status, body) = list("?status=active&driver=podman").await;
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
        json!({ "driver": "docker" }),
        json!({ "name": "   ", "driver": "docker" }),
        json!({ "name": 42, "driver": "docker" }),
        json!({ "name": "x", "driver": "docker", "config": [1, 2] }),
        json!({ "name": "x", "driver": "docker", "envVars": "nope" }),
        json!({ "name": "x", "driver": "docker", "status": "paused" }),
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

    // Rename on patch is rejected (no name input in the pinned op),
    // as are non-string tokens; a null name is simply ignored.
    let (status, created) =
        create_environment(&router, &cid, json!({ "name": "keep", "driver": "docker" })).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = env_id(&created);
    for body in [json!({ "name": "renamed" }), json!({ "driver": 7 })] {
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
    let (status, patched) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/environments/{id}"),
            Some(json!({ "name": null, "status": "paused" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["name"], "keep");
    assert_eq!(patched["status"], "paused");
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

    // Own company: list and create work through the gate.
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
            Some(json!({ "name": "scoped-env", "driver": "docker" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let scoped_env_id = env_id(&body);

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
            Some(json!({ "name": "intruder", "driver": "docker" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // The by-id routes carry no company segment: a scoped board key
    // still reaches them (instance-scoped rows, board-only gate).
    let (status, _) = send(
        router.clone(),
        scoped_request(
            Method::GET,
            &format!("/api/environments/{scoped_env_id}"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}
