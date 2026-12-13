//! Foundation tests: health routes need no auth; `/api/auth/me` proves
//! the actor extractor in local_trusted and authenticated modes; the
//! host-allowlist and origin guards wrap everything except probes.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::{Config, DeploymentMode};
use paperclip_server::{AppState, app};
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn config_with(mode: DeploymentMode) -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    if mode == DeploymentMode::Authenticated {
        vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
        vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    }
    Config::from_getter(|key| vars.get(key).cloned()).expect("test config")
}

async fn state_with(mode: DeploymentMode) -> (AppState, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store.clone(), config_with(mode));
    (state, store)
}

/// Request with an allowed `Host` header (the host guard requires one
/// outside the probes).
fn request(uri: &str) -> axum::http::request::Builder {
    Request::builder().uri(uri).header("host", "localhost")
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

fn with_peer(mut req: Request<Body>, peer: SocketAddr) -> Request<Body> {
    req.extensions_mut().insert(ConnectInfo(peer));
    req
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    // Router-generated responses (e.g. 405) may have an empty body.
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn get(router: axum::Router, uri: &str) -> (StatusCode, Value) {
    send(router, request(uri).body(Body::empty()).expect("request")).await
}

async fn get_with_key(router: axum::Router, uri: &str, key: &str) -> (StatusCode, Value) {
    send(
        router,
        request(uri)
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(Body::empty())
            .expect("request"),
    )
    .await
}

async fn seed_agent(
    store: &paperclip_db::Store,
    pending_approval: bool,
    raw_key: &str,
) -> (Uuid, Uuid) {
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &serde_json::json!({}),
            Some("user-1"),
            pending_approval,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company.id,
            "test",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    (agent.id, company.id)
}

#[tokio::test]
async fn liveness_ok_without_auth() {
    let (state, _store) = state_with(DeploymentMode::Authenticated).await;
    let (status, body) = get(app(state), "/api/liveness").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "status": "ok" }));
}

#[tokio::test]
async fn ready_ok_after_init() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let (status, body) = get(app(state), "/api/ready").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, serde_json::json!({ "status": "ready" }));
}

#[tokio::test]
async fn health_reports_version_and_sqlite() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let (status, body) = get(app(state), "/api/health").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["database"], "sqlite");
}

#[tokio::test]
async fn auth_me_board_in_local_trusted_with_loopback_peer() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let req = with_peer(
        request("/api/auth/me")
            .body(Body::empty())
            .expect("request"),
        loopback_peer(),
    );
    let (status, body) = send(app(state), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["type"], "board");
    assert_eq!(body["source"], "local_implicit");
}

#[tokio::test]
async fn auth_me_local_trusted_without_peer_is_401() {
    // No ConnectInfo: implicit board fails closed.
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let (status, _body) = get(app(state), "/api/auth/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_me_local_trusted_with_forwarded_header_is_401() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let req = with_peer(
        request("/api/auth/me")
            .header("x-forwarded-for", "127.0.0.1")
            .body(Body::empty())
            .expect("request"),
        loopback_peer(),
    );
    let (status, _body) = send(app(state), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn auth_me_anonymous_in_authenticated_is_401() {
    let (state, _store) = state_with(DeploymentMode::Authenticated).await;
    let (status, body) = get(app(state), "/api/auth/me").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "authentication required");
}

#[tokio::test]
async fn auth_me_agent_with_valid_key() {
    let (state, store) = state_with(DeploymentMode::Authenticated).await;
    let (agent_id, company_id) = seed_agent(&store, false, "raw-agent-key").await;
    let (status, body) = get_with_key(app(state), "/api/auth/me", "raw-agent-key").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["type"], "agent");
    assert_eq!(body["agentId"], agent_id.to_string());
    assert_eq!(body["companyId"], company_id.to_string());
    assert_eq!(body["responsibleUserId"], "user-1");
}

#[tokio::test]
async fn auth_me_pending_approval_agent_is_403() {
    let (state, store) = state_with(DeploymentMode::Authenticated).await;
    seed_agent(&store, true, "pending-key").await;
    let (status, body) = get_with_key(app(state), "/api/auth/me", "pending-key").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert!(body["error"].as_str().is_some_and(|e| !e.is_empty()));
}

#[tokio::test]
async fn auth_me_bad_key_is_401() {
    let (state, _store) = state_with(DeploymentMode::Authenticated).await;
    let (status, _body) = get_with_key(app(state), "/api/auth/me", "no-such-key").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn disallowed_host_rejected_but_probes_exempt() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let router = app(state);
    let bad_host = |uri: &str| {
        Request::builder()
            .uri(uri)
            .header("host", "evil.example.com")
            .body(Body::empty())
            .expect("request")
    };
    let (status, body) = send(router.clone(), bad_host("/api/health")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    // Static text: the supplied host is never echoed back.
    assert_eq!(body, serde_json::json!({ "error": "host not allowed" }));

    let (status, _body) = send(router, bad_host("/api/liveness")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn allowed_hostname_from_env_passes_host_guard() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_ALLOWED_HOSTNAMES" => Some("app.example.com".to_owned()),
        _ => None,
    })
    .expect("config");
    let router = app(AppState::new(store, config));
    let req = Request::builder()
        .uri("/api/health")
        .header("host", "app.example.com:8443")
        .body(Body::empty())
        .expect("request");
    let (status, _body) = send(router, req).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn cross_origin_mutation_is_403_but_same_origin_is_not() {
    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let router = app(state);
    // POST to a GET-only route: guard pass surfaces as 405, guard block as 403.
    let bad = request("/api/health")
        .method("POST")
        .header("origin", "http://evil.example.com")
        .body(Body::empty())
        .expect("request");
    let (status, body) = send(router.clone(), bad).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body, serde_json::json!({ "error": "origin not allowed" }));

    let good = request("/api/health")
        .method("POST")
        .header("origin", "http://localhost")
        .body(Body::empty())
        .expect("request");
    let (status, _body) = send(router, good).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
}

#[test]
fn local_trusted_on_non_loopback_is_refused() {
    let result = Config::from_getter(|key| match key {
        "HOST" => Some("0.0.0.0".to_owned()),
        _ => None,
    });
    assert!(result.is_err());
}

#[test]
fn default_config_is_loopback_local_trusted_on_3100() {
    let config = Config::from_getter(|_| None).expect("defaults");
    assert_eq!(config.port, 3100);
    assert_eq!(config.host, "127.0.0.1");
    assert_eq!(config.deployment_mode, DeploymentMode::LocalTrusted);
    assert!(
        config.database_url.ends_with("/data/paperclip.db?mode=rwc"),
        "default database under PAPERCLIP_HOME, got {}",
        config.database_url
    );
    assert!(config.serve_ui);
}

#[test]
fn placeholder_signing_secret_is_refused_in_any_mode() {
    for mode in ["local_trusted", "authenticated"] {
        let result = Config::from_getter(|key| match key {
            "PAPERCLIP_DEPLOYMENT_MODE" => Some(mode.to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some("change-me-local-dev-only".to_owned()),
            _ => None,
        });
        assert!(result.is_err(), "placeholder refused in {mode}");
    }
}

#[test]
fn authenticated_mode_requires_16_char_signing_secret() {
    let missing = Config::from_getter(|key| match key {
        "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
        _ => None,
    });
    assert!(missing.is_err());

    let short = Config::from_getter(|key| match key {
        "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
        "PAPERCLIP_SIGNING_SECRET" => Some("too-short".to_owned()),
        _ => None,
    });
    assert!(short.is_err());

    let ok = Config::from_getter(|key| match key {
        "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
        "PAPERCLIP_SIGNING_SECRET" => Some(TEST_SECRET.to_owned()),
        _ => None,
    });
    assert!(ok.is_ok());
}

#[test]
fn local_trusted_allows_empty_signing_secret() {
    let config = Config::from_getter(|_| None).expect("local_trusted without secret");
    assert!(config.signing_secret.is_none());
}

#[tokio::test]
async fn openapi_json_requires_auth_and_lists_routes() {
    let (state, _store) = state_with(DeploymentMode::Authenticated).await;
    let router = app(state);
    let (status, _body) = get(router.clone(), "/api/openapi.json").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (state, _store) = state_with(DeploymentMode::LocalTrusted).await;
    let req = with_peer(
        request("/api/openapi.json")
            .body(Body::empty())
            .expect("request"),
        loopback_peer(),
    );
    let (status, body) = send(app(state), req).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["openapi"], "3.1.0");
    assert_eq!(body["info"]["version"], env!("CARGO_PKG_VERSION"));
    assert!(body["paths"]["/api/companies"]["post"].is_object());
    assert!(body["paths"]["/api/issues/{ref}"]["delete"].is_object());
    let paths = body["paths"].as_object().expect("OpenAPI paths");
    assert_eq!(paths.len(), 291);
    assert_eq!(
        paths
            .values()
            .map(|path| path.as_object().expect("operations").len())
            .sum::<usize>(),
        381,
    );
}

#[tokio::test]
async fn unknown_api_path_unauthenticated_is_401_not_404() {
    // Auth runs before handlers: no route-existence oracle for anonymous
    // callers. The same path with a valid key reaches routing and 404s.
    let (state, store) = state_with(DeploymentMode::Authenticated).await;
    let router = app(state);
    let (status, body) = get(router.clone(), "/api/no-such-route").await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"], "authentication required");

    seed_agent(&store, false, "oracle-key").await;
    let (status, _body) = get_with_key(router, "/api/no-such-route", "oracle-key").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn paused_agent_reads_allowed_writes_forbidden() {
    let (state, store) = state_with(DeploymentMode::Authenticated).await;
    let (agent_id, _company_id) = seed_agent(&store, false, "paused-key").await;
    store
        .set_agent_status(agent_id, paperclip_domain::AgentStatus::Paused)
        .await
        .expect("pause agent");
    let router = app(state);

    // Reads pass extraction: /api/auth/me answers for a paused agent.
    let (status, body) = get_with_key(router.clone(), "/api/auth/me", "paused-key").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["agentId"], agent_id.to_string());

    // Mutations are refused at extraction, before the handler. (A real
    // POST route: /api/auth/me is GET-only and would 405 first.)
    let req = request("/api/companies")
        .method("POST")
        .header(axum::http::header::AUTHORIZATION, "Bearer paused-key")
        .body(Body::empty())
        .expect("request");
    let (status, _body) = send(router, req).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn spa_fallback_never_serves_shell_for_unknown_api_paths() {
    let dir = std::env::temp_dir().join(format!("paperclip-ui-test-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("ui dir");
    std::fs::write(dir.join("index.html"), "<html>spa-shell</html>").expect("index.html");
    let dir_text = dir.to_string_lossy().into_owned();

    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_UI_DIR" => Some(dir_text.clone()),
        _ => None,
    })
    .expect("config");
    let router = app(AppState::new(store, config));

    // Client-side route: loopback board peer passes auth, fallback
    // serves the SPA shell.
    let req = with_peer(
        request("/some/client/route")
            .body(Body::empty())
            .expect("request"),
        loopback_peer(),
    );
    let response = router.clone().oneshot(req).await.expect("oneshot response");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    assert!(
        String::from_utf8_lossy(&bytes).contains("spa-shell"),
        "SPA shell expected, got {}",
        String::from_utf8_lossy(&bytes)
    );

    // Unknown API path: JSON 404, never the shell.
    let req = with_peer(
        request("/api/no-such-route")
            .body(Body::empty())
            .expect("request"),
        loopback_peer(),
    );
    let (status, body) = send(router, req).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.get("error").is_some(), "JSON 404 expected: {body}");

    let _ = std::fs::remove_dir_all(&dir);
}
