//! Plugin host route tests (Phase 4 contract section 7.5).
//!
//! Driven through the full `app()` router on in-memory SQLite with
//! a fake python NDJSON worker in a temp plugin dir: no ports are
//! bound (oneshot + loopback `ConnectInfo` peer), and the worker
//! speaks the contract protocol — `initialize` handshake with
//! `config.get` + `log` worker-to-host round-trips during setup,
//! then `handleApiRequest` echoes what it received.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode, header};
use paperclip_server::config::Config;
use paperclip_server::{AppState, app};
use serde_json::{Value, json};
use tower::ServiceExt;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn fake_worker_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, os, sys
seen_config = None
seen_log = None
pending_init = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if "method" in msg:
        method = msg.get("method")
        mid = msg.get("id")
        if method == "initialize":
            pending_init = mid
            send({"jsonrpc": "2.0", "id": 9001, "method": "config.get", "params": {}})
        elif method == "health":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True, "seenConfig": seen_config, "seenLog": seen_log}})
        elif method == "shutdown":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
            os._exit(0)
        elif method == "handleApiRequest":
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": 200, "headers": {"x-fake": "1"}, "body": {"echo": msg.get("params"), "seenConfig": seen_config, "seenLog": seen_log}}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}})
    else:
        rid = msg.get("id")
        if rid == 9001:
            seen_config = msg.get("result")
            send({"jsonrpc": "2.0", "id": 9002, "method": "log", "params": {"level": "info", "message": "hello from fake"}})
        elif rid == 9002:
            seen_log = "replied"
            if pending_init is not None:
                pid = pending_init
                pending_init = None
                send({"jsonrpc": "2.0", "id": pid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "handleApiRequest"]}})
"#
}

fn temp_plugins_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "paperclip-plugin-routes-{name}-{}",
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).expect("temp plugin dir");
    dir
}

fn write_plugin(parent: &Path, id: &str, api_routes: bool) -> PathBuf {
    let root = parent.join(id.replace('.', "-"));
    std::fs::create_dir_all(&root).expect("plugin root");
    let script = root.join("worker.py");
    std::fs::write(&script, fake_worker_script()).expect("worker script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod worker");
    let manifest = json!({
        "id": id,
        "apiVersion": 1,
        "capabilities": [],
        "entrypoints": { "worker": "worker.py" },
        "apiRoutes": api_routes,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": id, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

fn config_with_plugin_dir(dir: Option<&Path>) -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    if let Some(dir) = dir {
        vars.insert("PAPERCLIP_PLUGIN_DIR", dir.to_string_lossy().into_owned());
    }
    Config::from_getter(|key| vars.get(key).cloned()).expect("local config")
}

fn config_authenticated() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    Config::from_getter(|key| vars.get(key).cloned()).expect("authenticated config")
}

async fn app_with(config: Config) -> axum::Router {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    app(AppState::new(store, config))
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

fn request(method: &str, uri: &str, body: Option<Value>, with_peer: bool) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    let body = match body {
        Some(value) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&value).expect("body json"))
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body).expect("request");
    if with_peer {
        req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    }
    req
}

async fn send(
    router: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, Value, axum::http::HeaderMap) {
    let response = router.clone().oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("json body")
    };
    (status, value, headers)
}

#[test]
fn plugin_dir_env_parses_and_unset_stays_unset() {
    let dir = temp_plugins_dir("config");
    let config = config_with_plugin_dir(Some(&dir));
    assert_eq!(config.plugin_dir.as_deref(), Some(dir.as_path()));
    let unset = config_with_plugin_dir(None);
    assert_eq!(unset.plugin_dir, None);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unset_plugin_dir_lists_empty_and_spawns_nothing() {
    let router = app_with(config_with_plugin_dir(None)).await;
    let (status, body, _) = send(&router, request("GET", "/api/plugins", None, true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!([]));
}

#[tokio::test]
async fn anonymous_list_is_401_no_auth_exemption() {
    let router = app_with(config_authenticated()).await;
    let (status, _, _) = send(&router, request("GET", "/api/plugins", None, false)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn lifecycle_and_scoped_proxy_round_trip() {
    let dir = temp_plugins_dir("lifecycle");
    write_plugin(&dir, "acme.fake", true);
    let router = app_with(config_with_plugin_dir(Some(&dir))).await;

    let (status, body, _) = send(&router, request("GET", "/api/plugins", None, true)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[0]["id"], "acme.fake");
    assert_eq!(body[0]["state"], Value::Null);

    let (status, body, _) = send(
        &router,
        request("POST", "/api/plugins/acme.fake/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start body: {body}");
    assert_eq!(body["state"], "running");

    let (status, body, headers) = send(
        &router,
        request(
            "POST",
            "/api/plugins/acme.fake/api/echo/path?x=1",
            Some(json!({ "a": 1 })),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "proxy body: {body}");
    assert_eq!(
        headers.get("x-fake").and_then(|v| v.to_str().ok()),
        Some("1")
    );
    assert_eq!(body["echo"]["method"], "POST");
    assert_eq!(body["echo"]["path"], "echo/path");
    assert_eq!(body["echo"]["body"], json!({ "a": 1 }));
    assert_eq!(body["echo"]["query"]["x"], "1");
    // The worker saw the host config and its log call was answered
    // during the initialize handshake.
    assert_eq!(body["seenConfig"], json!({}));
    assert_eq!(body["seenLog"], "replied");

    let (status, body, _) = send(
        &router,
        request("POST", "/api/plugins/acme.fake/stop", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "stop body: {body}");
    assert_eq!(body["state"], "stopped");

    let (status, _, _) = send(
        &router,
        request(
            "POST",
            "/api/plugins/acme.fake/api/echo",
            Some(json!({})),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn undeclared_api_routes_proxy_is_404_host_fabricates_nothing() {
    let dir = temp_plugins_dir("undeclared");
    write_plugin(&dir, "acme.quiet", false);
    let router = app_with(config_with_plugin_dir(Some(&dir))).await;

    let (status, body, _) = send(
        &router,
        request("POST", "/api/plugins/acme.quiet/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start body: {body}");

    let (status, body, _) = send(
        &router,
        request("GET", "/api/plugins/acme.quiet/api/echo", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(body.get("error").is_some(), "error body: {body}");

    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.quiet/stop", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Regression: the scoped proxy must not forward the board
/// caller's `pc_session` cookie (or any credential header) to the
/// worker process, which could replay it from the host network
/// despite holding zero capabilities. Benign headers still flow.
#[tokio::test]
async fn proxy_strips_cookie_before_forwarding() {
    let dir = temp_plugins_dir("strip-cookie");
    write_plugin(&dir, "acme.fake", true);
    let router = app_with(config_with_plugin_dir(Some(&dir))).await;

    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.fake/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let mut req = request(
        "POST",
        "/api/plugins/acme.fake/api/echo/path",
        Some(json!({ "a": 1 })),
        true,
    );
    req.headers_mut().insert(
        header::COOKIE,
        "pc_session=route-secret-value"
            .parse()
            .expect("cookie value"),
    );
    req.headers_mut().insert(
        "x-request-id",
        "req-benign-123".parse().expect("request id value"),
    );
    let (status, body, _) = send(&router, req).await;
    assert_eq!(status, StatusCode::OK, "proxy body: {body}");

    let echoed_headers = body["echo"]["headers"]
        .as_object()
        .expect("echoed headers object");
    assert!(
        !echoed_headers
            .keys()
            .any(|k| k.eq_ignore_ascii_case("cookie")),
        "cookie header reached the worker: {echoed_headers:?}"
    );
    let echoed = serde_json::to_string(&body["echo"]).expect("echo json");
    assert!(!echoed.contains("route-secret-value"), "echo: {echoed}");
    assert_eq!(
        echoed_headers.get("x-request-id"),
        Some(&json!("req-benign-123"))
    );

    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.fake/stop", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unknown_plugin_start_is_404() {
    let dir = temp_plugins_dir("unknown");
    let router = app_with(config_with_plugin_dir(Some(&dir))).await;
    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.missing/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&dir);
}
