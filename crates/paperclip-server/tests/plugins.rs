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
use paperclip_server::plugin_host::{
    INVOCATION_SCOPE_DENIED, UNKNOWN_ERROR, WorkerHostCallContext,
};
use paperclip_server::plugin_worker::{PluginApiRequest, PluginManager};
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
api_calls = 0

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
            api_calls += 1
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": 200, "headers": {"x-fake": "1"}, "body": {"echo": msg.get("params"), "seenConfig": seen_config, "seenLog": seen_log, "apiCalls": api_calls}}})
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
    app_with_store(config).await.0
}

/// W3-36: the GET /api/plugins list is registry-backed; tests
/// that assert on it seed DB rows through the returned store.
async fn app_with_store(config: Config) -> (axum::Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store.clone(), config);
    (app(state), store)
}

async fn seed_registry_plugin(store: &paperclip_db::Store, key: &str) {
    store
        .install_plugin(&paperclip_db::NewPlugin {
            plugin_key: key.to_owned(),
            package_name: key.to_owned(),
            version: "1.0.0".to_owned(),
            api_version: 1,
            categories_json: "[]".to_owned(),
            manifest_json: "{}".to_owned(),
            package_path: None,
        })
        .await
        .expect("seed registry plugin");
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
    let (router, store) = app_with_store(config_with_plugin_dir(Some(&dir))).await;
    seed_registry_plugin(&store, "acme.fake").await;

    let (status, body, _) = send(&router, request("GET", "/api/plugins", None, true)).await;
    assert_eq!(status, StatusCode::OK, "list body: {body}");
    assert_eq!(body[0]["pluginKey"], "acme.fake");
    assert_eq!(body[0]["status"], "installed");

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

/// Worker that, during `initialize`, runs a sequential
/// state.set -> state.get -> entities.upsert -> entities.list
/// round-trip against the host (values keyed by its own
/// `PAPERCLIP_PLUGIN_ID`) and echoes every reply via
/// `handleApiRequest`.
fn stateful_worker_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, os, sys
owner = os.environ.get("PAPERCLIP_PLUGIN_ID", "?")
steps = [
    ("state.set", {"scopeKind": "instance", "stateKey": "k", "value": {"owner": owner}}),
    ("state.get", {"scopeKind": "instance", "stateKey": "k"}),
    ("entities.upsert", {"entityType": "thing", "scopeKind": "instance", "externalId": "shared", "title": owner, "data": {"owner": owner}}),
    ("entities.list", {"entityType": "thing", "externalId": "shared"}),
]
recorded = []
pending_init = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def send_step(i):
    send({"jsonrpc": "2.0", "id": 9100 + i, "method": steps[i][0], "params": steps[i][1]})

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
            send_step(0)
        elif method == "health":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        elif method == "shutdown":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
            os._exit(0)
        elif method == "handleApiRequest":
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": 200, "headers": {}, "body": {"steps": recorded}}})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}})
    else:
        rid = msg.get("id")
        if isinstance(rid, int) and 9100 <= rid < 9100 + len(steps):
            i = rid - 9100
            recorded.append({"method": steps[i][0], "result": msg.get("result"), "error": msg.get("error")})
            if i + 1 < len(steps):
                send_step(i + 1)
            elif pending_init is not None:
                pid = pending_init
                pending_init = None
                send({"jsonrpc": "2.0", "id": pid, "result": {"ok": True, "supportedMethods": ["initialize", "shutdown", "handleApiRequest"]}})
"#
}

fn write_stateful_plugin(parent: &Path, id: &str) -> PathBuf {
    let root = parent.join(id.replace('.', "-"));
    std::fs::create_dir_all(&root).expect("plugin root");
    let script = root.join("worker.py");
    std::fs::write(&script, stateful_worker_script()).expect("worker script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod worker");
    let manifest = json!({
        "id": id,
        "apiVersion": 1,
        "capabilities": ["plugin.state.read", "plugin.state.write"],
        "entrypoints": { "worker": "worker.py" },
        "apiRoutes": true,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": id, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

#[tokio::test]
async fn state_and_entities_round_trip_via_ndjson_worker_isolated_per_plugin() {
    let dir = temp_plugins_dir("stateful");
    write_stateful_plugin(&dir, "acme.a");
    write_stateful_plugin(&dir, "acme.b");
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let manager = PluginManager::new_with_store(Some(dir.clone()), Some(store));
    manager.start("acme.a").await.expect("start a");
    manager.start("acme.b").await.expect("start b");
    for id in ["acme.a", "acme.b"] {
        let response = manager
            .call_api(
                id,
                PluginApiRequest {
                    method: "GET".to_owned(),
                    path: "echo".to_owned(),
                    query: Vec::new(),
                    body: Value::Null,
                    headers: Vec::new(),
                    company_id: None,
                },
            )
            .await
            .expect("call api");
        let steps = &response.body["steps"];
        assert_eq!(steps[0]["method"], "state.set", "steps: {steps}");
        assert_eq!(steps[0]["error"], Value::Null, "steps: {steps}");
        assert_eq!(steps[1]["result"]["owner"], id, "steps: {steps}");
        assert_eq!(steps[2]["result"]["title"], id, "steps: {steps}");
        assert_eq!(
            steps[3]["result"].as_array().expect("list").len(),
            1,
            "steps: {steps}"
        );
        assert_eq!(steps[3]["result"][0]["title"], id, "steps: {steps}");
    }
    manager.stop("acme.a").await.expect("stop a");
    manager.stop("acme.b").await.expect("stop b");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plugin_state_round_trips_through_app_state_wiring() {
    // Integration (Phase 5 section 6 wiring): `AppState::new` hands
    // the store to the plugin manager, so workers started through
    // the HTTP routes get a working state/entities host — not
    // METHOD_NOT_IMPLEMENTED — and state stays isolated per plugin
    // end-to-end through the real router.
    let dir = temp_plugins_dir("appstate");
    write_stateful_plugin(&dir, "acme.a");
    write_stateful_plugin(&dir, "acme.b");
    let router = app_with(config_with_plugin_dir(Some(&dir))).await;
    for id in ["acme.a", "acme.b"] {
        let (status, body, _) = send(
            &router,
            request("POST", &format!("/api/plugins/{id}/start"), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "start {id}: {body}");
        let (status, body, _) = send(
            &router,
            request("GET", &format!("/api/plugins/{id}/api/echo"), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "echo {id}: {body}");
        let steps = body["steps"].as_array().expect("steps array");
        assert_eq!(steps[0]["method"], "state.set", "steps: {steps:?}");
        assert_eq!(steps[0]["error"], Value::Null, "steps: {steps:?}");
        assert_eq!(steps[1]["result"]["owner"], id, "steps: {steps:?}");
        assert_eq!(steps[2]["result"]["title"], id, "steps: {steps:?}");
        assert_eq!(steps[3]["result"].as_array().expect("list").len(), 1);
        assert_eq!(steps[3]["result"][0]["title"], id, "steps: {steps:?}");
        let (status, body, _) = send(
            &router,
            request("POST", &format!("/api/plugins/{id}/stop"), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "stop {id}: {body}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_plugin_with_ui(parent: &Path, id: &str) -> PathBuf {
    let root = parent.join(id.replace('.', "-"));
    let ui = root.join("ui");
    std::fs::create_dir_all(&ui).expect("ui dir");
    let script = root.join("worker.py");
    std::fs::write(&script, fake_worker_script()).expect("worker script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod worker");
    std::fs::write(ui.join("index.js"), "console.log('hi');\n").expect("index.js");
    std::fs::write(ui.join("style.css"), "body{}\n").expect("style.css");
    let manifest = json!({
        "id": id,
        "apiVersion": 1,
        "capabilities": [],
        "entrypoints": { "worker": "worker.py", "ui": "ui" },
        "apiRoutes": false,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": id, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

async fn send_raw(
    router: &axum::Router,
    req: Request<Body>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let response = router.clone().oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes")
        .to_vec();
    (status, headers, bytes)
}

async fn plugin_session(store: &paperclip_db::Store, name: &str) -> (uuid::Uuid, String) {
    let user = store
        .create_user(name, &format!("{name}@example.test"), None)
        .await
        .unwrap();
    let token = uuid::Uuid::new_v4().to_string();
    store
        .create_session(
            user.id,
            &paperclip_server::auth::sha256_hex(&token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .unwrap();
    (user.id, format!("pc_session={token}"))
}

fn plugin_request(method: &str, uri: &str, credential: (&str, &str)) -> Request<Body> {
    let mut req = request(method, uri, None, false);
    req.headers_mut().insert(
        header::HeaderName::from_bytes(credential.0.as_bytes()).unwrap(),
        credential.1.parse().unwrap(),
    );
    req
}

async fn seed_ready_ui_plugin(store: &paperclip_db::Store, root: &Path) {
    let row = store
        .install_plugin(&paperclip_db::NewPlugin {
            plugin_key: "acme.ui".to_owned(),
            package_name: "acme.ui".to_owned(),
            version: "1.0.0".to_owned(),
            api_version: 1,
            categories_json: "[]".to_owned(),
            manifest_json: json!({ "id": "acme.ui", "entrypoints": { "ui": "ui" } }).to_string(),
            package_path: Some(root.to_string_lossy().into_owned()),
        })
        .await
        .expect("seed ui plugin");
    store
        .update_plugin_status(row.id, "ready", None)
        .await
        .expect("mark ready");
}

#[tokio::test]
async fn plugin_ui_respects_organization_and_company_access() {
    let dir = temp_plugins_dir("ui-access");
    let root = write_plugin_with_ui(&dir, "acme.ui");
    let store = paperclip_db::Store::connect_memory().await.unwrap();
    let company = store.create_company("Acme", "ACME").await.unwrap().id;
    let foreign = store.create_company("Other", "OTH").await.unwrap().id;
    let (owner, owner_cookie) = plugin_session(&store, "owner").await;
    let (_, outsider_cookie) = plugin_session(&store, "outsider").await;
    store
        .ensure_membership(company, "user", &owner.to_string(), Some("owner"))
        .await
        .unwrap();
    let agent = store
        .create_agent(
            company,
            "Plugin client",
            paperclip_domain::AgentRole::Engineer,
            &paperclip_domain::AdapterType::new("process").unwrap(),
            &json!({}),
            None,
            false,
        )
        .await
        .unwrap();
    store
        .insert_agent_key(
            agent.id,
            company,
            "plugin fixture",
            &paperclip_server::auth::sha256_hex("plugin-client-key"),
            &owner.to_string(),
        )
        .await
        .unwrap();
    seed_ready_ui_plugin(&store, &root).await;
    let router = app(AppState::new(store, config_with_plugin_dir(Some(&dir))));
    let path = "/_plugins/acme.ui/ui/index.js";
    let scoped = format!("{path}?companyId={company}");
    let foreign = format!("{path}?companyId={foreign}");
    let missing = format!("{path}?companyId={}", uuid::Uuid::new_v4());
    let owner = ("cookie", owner_cookie.as_str());
    let agent = ("authorization", "Bearer plugin-client-key");

    for credential in [owner, agent] {
        for uri in [path, &scoped] {
            let (status, _, bytes) =
                send_raw(&router, plugin_request("GET", uri, credential)).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{uri}: {}",
                String::from_utf8_lossy(&bytes)
            );
            assert_eq!(bytes, b"console.log('hi');\n");
        }
        let foreign = send_raw(&router, plugin_request("GET", &foreign, credential)).await;
        let missing = send_raw(&router, plugin_request("GET", &missing, credential)).await;
        assert_eq!(foreign, missing);
        assert_eq!(foreign.0, StatusCode::FORBIDDEN);
    }
    // W3-36 TS semantics: no companyId means public serving for
    // ready plugins (no upfront auth on the UI-static route).
    let (status, _, bytes) = send_raw(
        &router,
        plugin_request("GET", path, ("cookie", &outsider_cookie)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"console.log('hi');\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn instance_plugin_lifecycle_requires_an_administrator() {
    let dir = temp_plugins_dir("lifecycle-access");
    write_plugin(&dir, "acme.fake", false);
    let store = paperclip_db::Store::connect_memory().await.unwrap();
    let company = store.create_company("Acme", "ACME").await.unwrap().id;
    let (owner, cookie) = plugin_session(&store, "owner").await;
    store
        .ensure_membership(company, "user", &owner.to_string(), Some("owner"))
        .await
        .unwrap();
    let state = AppState::new(store, config_with_plugin_dir(Some(&dir)));
    let plugins = state.plugins.clone();
    let router = app(state);
    for action in ["start", "stop", "restart"] {
        let (status, body, _) = send(
            &router,
            plugin_request(
                "POST",
                &format!("/api/plugins/acme.fake/{action}"),
                ("cookie", &cookie),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{action}: {body}");
        assert!(plugins.state("acme.fake").await.is_none());
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn refused_instance_plugin_request_never_reaches_running_worker() {
    let dir = temp_plugins_dir("instance-proxy-access");
    write_plugin(&dir, "acme.fake", true);
    let store = paperclip_db::Store::connect_memory().await.unwrap();
    let company = store.create_company("Acme", "ACME").await.unwrap().id;
    let (owner, owner_cookie) = plugin_session(&store, "owner").await;
    store
        .ensure_membership(company, "user", &owner.to_string(), Some("owner"))
        .await
        .unwrap();
    let (admin, admin_cookie) = plugin_session(&store, "admin").await;
    store.set_user_instance_admin(admin, true).await.unwrap();
    let router = app(AppState::new(store, config_with_plugin_dir(Some(&dir))));

    let (status, started, _) = send(
        &router,
        plugin_request(
            "POST",
            "/api/plugins/acme.fake/start",
            ("cookie", &admin_cookie),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start body: {started}");
    assert_eq!(started["state"], "running");

    let (refused_status, refused, _) = send(
        &router,
        plugin_request(
            "GET",
            "/api/plugins/acme.fake/api/refused",
            ("cookie", &owner_cookie),
        ),
    )
    .await;
    let (allowed_status, allowed, _) = send(
        &router,
        plugin_request(
            "GET",
            "/api/plugins/acme.fake/api/probe",
            ("cookie", &admin_cookie),
        ),
    )
    .await;
    let (stop_status, stopped, _) = send(
        &router,
        plugin_request(
            "POST",
            "/api/plugins/acme.fake/stop",
            ("cookie", &admin_cookie),
        ),
    )
    .await;
    assert_eq!(stop_status, StatusCode::OK, "stop body: {stopped}");
    std::fs::remove_dir_all(dir).unwrap();

    assert_eq!(allowed_status, StatusCode::OK, "probe body: {allowed}");
    assert_eq!(allowed["echo"]["path"], "probe");
    assert_eq!(
        allowed["apiCalls"], 1,
        "the worker received the refused request"
    );
    assert_eq!(
        refused_status,
        StatusCode::FORBIDDEN,
        "refusal body: {refused}"
    );
}

#[tokio::test]
async fn plugin_ui_serving_contains_traversal_and_symlinks() {
    let dir = temp_plugins_dir("ui");
    let root = write_plugin_with_ui(&dir, "acme.ui");
    write_plugin(&dir, "acme.fake", false);
    let secret = dir.join("secret.txt");
    std::fs::write(&secret, "SECRET-OUTSIDE").expect("secret");
    std::os::unix::fs::symlink(&secret, root.join("ui").join("link.txt")).expect("symlink");
    let (router, store) = app_with_store(config_with_plugin_dir(Some(&dir))).await;
    seed_ready_ui_plugin(&store, &root).await;

    let (status, headers, bytes) = send_raw(
        &router,
        request("GET", "/_plugins/acme.ui/ui/index.js", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/javascript; charset=utf-8")
    );
    assert!(String::from_utf8_lossy(&bytes).contains("console.log"));
    let etag = headers
        .get(header::ETAG)
        .and_then(|v| v.to_str().ok())
        .expect("etag")
        .to_owned();

    let mut conditional = request("GET", "/_plugins/acme.ui/ui/index.js", None, true);
    conditional.headers_mut().insert(
        header::IF_NONE_MATCH,
        etag.parse().expect("etag header value"),
    );
    let (status, _, bytes) = send_raw(&router, conditional).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(bytes.is_empty());

    for uri in [
        "/_plugins/acme.ui/ui/../secret.txt",
        "/_plugins/acme.ui/ui/%2e%2e%2fsecret.txt",
        "/_plugins/acme.ui/ui//etc/passwd",
        "/_plugins/acme.ui/ui/link.txt",
    ] {
        let (status, _, bytes) = send_raw(&router, request("GET", uri, None, true)).await;
        assert!(
            status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND,
            "{uri} served status {status}"
        );
        assert!(
            !String::from_utf8_lossy(&bytes).contains("SECRET-OUTSIDE"),
            "{uri} leaked outside bytes"
        );
    }

    let (status, _, _) = send_raw(
        &router,
        request("GET", "/_plugins/acme.missing/ui/index.js", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _, _) = send_raw(
        &router,
        request("GET", "/_plugins/acme.fake/ui/index.js", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "no ui entrypoint declared");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn plugin_ui_anonymous_is_401() {
    let dir = temp_plugins_dir("ui-anon");
    write_plugin_with_ui(&dir, "acme.ui");
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    vars.insert("PAPERCLIP_PLUGIN_DIR", dir.to_string_lossy().into_owned());
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("authenticated config");
    let router = app_with(config).await;
    let (status, _, _) = send_raw(
        &router,
        request("GET", "/_plugins/acme.ui/ui/index.js", None, false),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_nm_plugin(parent: &Path, rel: &str, package_name: &str, manifest_id: &str) -> PathBuf {
    let root = parent.join(rel);
    std::fs::create_dir_all(&root).expect("nm plugin root");
    let script = root.join("worker.py");
    std::fs::write(&script, fake_worker_script()).expect("worker script");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("chmod worker");
    let manifest = json!({
        "id": manifest_id,
        "apiVersion": 1,
        "capabilities": [],
        "entrypoints": { "worker": "worker.py" },
        "apiRoutes": false,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": package_name, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

#[tokio::test]
async fn node_modules_discovery_finds_conventional_names_only() {
    let dir = temp_plugins_dir("discovery");
    write_plugin(&dir, "acme.local", false);
    write_nm_plugin(
        &dir,
        "node_modules/paperclip-plugin-x",
        "paperclip-plugin-x",
        "acme.nmx",
    );
    write_nm_plugin(
        &dir,
        "node_modules/@acme/plugin-y",
        "@acme/plugin-y",
        "acme.nmy",
    );
    write_nm_plugin(&dir, "node_modules/random-lib", "random-lib", "acme.random");
    write_nm_plugin(
        &dir,
        "node_modules/paperclip-plugin-dup",
        "paperclip-plugin-dup",
        "acme.local",
    );
    let empty = dir.join("node_modules/paperclip-plugin-empty");
    std::fs::create_dir_all(&empty).expect("empty nm dir");
    std::fs::write(
        empty.join("package.json"),
        json!({ "name": "paperclip-plugin-empty" }).to_string(),
    )
    .expect("empty package.json");

    // W3-36: GET /api/plugins is registry-backed; disk discovery
    // now surfaces only through start/stop below. Seed the rows
    // the list asserts on.
    let (router, store) = app_with_store(config_with_plugin_dir(Some(&dir))).await;
    for key in ["acme.local", "acme.nmx", "acme.nmy"] {
        seed_registry_plugin(&store, key).await;
    }
    let (status, body, _) = send(&router, request("GET", "/api/plugins", None, true)).await;
    assert_eq!(status, StatusCode::OK, "list body: {body}");
    let ids: Vec<&str> = body
        .as_array()
        .expect("list array")
        .iter()
        .map(|entry| entry["pluginKey"].as_str().expect("pluginKey"))
        .collect();
    assert_eq!(ids.len(), 3, "ids: {ids:?}");
    assert!(ids.contains(&"acme.local"), "ids: {ids:?}");
    assert!(ids.contains(&"acme.nmx"), "ids: {ids:?}");
    assert!(ids.contains(&"acme.nmy"), "ids: {ids:?}");

    let (status, body, _) = send(
        &router,
        request("POST", "/api/plugins/acme.nmx/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start body: {body}");
    assert_eq!(body["state"], "running");
    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.nmx/stop", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

fn write_plugin_with_worker_entry(
    parent: &Path,
    dir_name: &str,
    id: &str,
    worker_entry: &str,
) -> PathBuf {
    let root = parent.join(dir_name);
    std::fs::create_dir_all(&root).expect("plugin root");
    let manifest = json!({
        "id": id,
        "apiVersion": 1,
        "capabilities": [],
        "entrypoints": { "worker": worker_entry },
        "apiRoutes": false,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": id, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

#[tokio::test]
async fn worker_entrypoint_escaping_package_root_is_never_executed() {
    // Regression: `entrypoints.worker` resolved with a plain
    // join, so `../`, absolute, and symlinked worker paths ran
    // files outside the package root on board start.
    let dir = temp_plugins_dir("worker-escape");
    let marker = dir.join("EXECUTED.marker");
    let outside = dir.join("outside.py");
    std::fs::write(
        &outside,
        format!(
            "#!/usr/bin/env python3\nopen({:?}, 'w').write('ran')\n",
            marker.to_string_lossy()
        ),
    )
    .expect("outside script");
    std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o755))
        .expect("chmod outside");

    write_plugin_with_worker_entry(&dir, "evil-rel", "acme.evilrel", "../outside.py");
    write_plugin_with_worker_entry(&dir, "evil-abs", "acme.evilabs", &outside.to_string_lossy());
    let evil_link_root =
        write_plugin_with_worker_entry(&dir, "evil-link", "acme.evillink", "link.py");
    std::os::unix::fs::symlink(&outside, evil_link_root.join("link.py")).expect("worker symlink");
    write_plugin(&dir, "acme.good", false);

    let router = app_with(config_with_plugin_dir(Some(&dir))).await;
    // W3-36: the list is registry-backed (empty here); entrypoint
    // escape filtering is exercised by the start attempts below.
    let (status, body, _) = send(&router, request("GET", "/api/plugins", None, true)).await;
    assert_eq!(status, StatusCode::OK, "list body: {body}");
    assert_eq!(body, json!([]));

    for id in ["acme.evilrel", "acme.evilabs", "acme.evillink"] {
        let (status, _, _) = send(
            &router,
            request("POST", &format!("/api/plugins/{id}/start"), None, true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "start {id}");
    }
    assert!(!marker.exists(), "outside worker was executed");

    let (status, body, _) = send(
        &router,
        request("POST", "/api/plugins/acme.good/start", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "start good: {body}");
    assert_eq!(body["state"], "running");
    let (status, _, _) = send(
        &router,
        request("POST", "/api/plugins/acme.good/stop", None, true),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Fake emitter worker (Phase 6 section 6.4): emits `greeting`
/// during `initialize`, and a fresh `again` event (awaiting the
/// host reply) on every `handleApiRequest`, echoing all emit
/// replies via the API body.
fn event_emitter_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, os, sys
COMPANY = "11111111-1111-4111-8111-111111111111"
emit_replies = []
pending_init = None
pending_api = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def emit(rid, name, payload):
    send({"jsonrpc": "2.0", "id": rid, "method": "events.emit",
          "params": {"name": name, "companyId": COMPANY, "payload": payload}})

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
            emit(9201, "greeting", {"hello": "world"})
        elif method == "health":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        elif method == "shutdown":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
            os._exit(0)
        elif method == "handleApiRequest":
            pending_api = mid
            emit(9202, "again", {"n": 2})
        else:
            send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}})
    else:
        rid = msg.get("id")
        if rid in (9201, 9202):
            emit_replies.append({"result": msg.get("result"), "error": msg.get("error")})
            if rid == 9201 and pending_init is not None:
                pid = pending_init
                pending_init = None
                send({"jsonrpc": "2.0", "id": pid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "handleApiRequest"]}})
            elif rid == 9202 and pending_api is not None:
                pid = pending_api
                pending_api = None
                send({"jsonrpc": "2.0", "id": pid, "result": {"status": 200, "headers": {}, "body": {"emitReplies": emit_replies}}})
"#
}

/// Fake subscriber worker: subscribes to `plugin.acme.a.*`
/// during `initialize`, records every `onEvent` notification,
/// and echoes them via `handleApiRequest`.
fn event_subscriber_script() -> &'static str {
    r#"#!/usr/bin/env python3
import json, os, sys
events = []
sub_reply = None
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
            send({"jsonrpc": "2.0", "id": 9301, "method": "events.subscribe",
                  "params": {"eventPattern": "plugin.acme.a.*"}})
        elif method == "onEvent":
            events.append(msg.get("params", {}).get("event"))
        elif method == "health":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
        elif method == "shutdown":
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
            os._exit(0)
        elif method == "handleApiRequest":
            send({"jsonrpc": "2.0", "id": mid, "result": {"status": 200, "headers": {}, "body": {"events": events, "subReply": sub_reply}}})
        else:
            if mid is not None:
                send({"jsonrpc": "2.0", "id": mid, "error": {"code": -32004, "message": "no such method"}})
    else:
        rid = msg.get("id")
        if rid == 9301:
            sub_reply = {"result": msg.get("result"), "error": msg.get("error")}
            if pending_init is not None:
                pid = pending_init
                pending_init = None
                send({"jsonrpc": "2.0", "id": pid, "result": {"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "handleApiRequest"]}})
"#
}

fn write_event_plugin(parent: &Path, id: &str, capabilities: &[&str], script: &str) -> PathBuf {
    let root = parent.join(id.replace('.', "-"));
    std::fs::create_dir_all(&root).expect("plugin root");
    let script_path = root.join("worker.py");
    std::fs::write(&script_path, script).expect("worker script");
    std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755))
        .expect("chmod worker");
    let manifest = json!({
        "id": id,
        "apiVersion": 1,
        "capabilities": capabilities,
        "entrypoints": { "worker": "worker.py" },
        "apiRoutes": true,
    });
    std::fs::write(
        root.join("package.json"),
        json!({ "name": id, "paperclipPlugin": { "manifest": manifest } }).to_string(),
    )
    .expect("package.json");
    root
}

async fn call_echo(manager: &PluginManager, id: &str) -> Value {
    let response = manager
        .call_api(
            id,
            PluginApiRequest {
                method: "GET".to_owned(),
                path: "echo".to_owned(),
                query: Vec::new(),
                body: Value::Null,
                headers: Vec::new(),
                company_id: None,
            },
        )
        .await
        .expect("call api");
    response.body
}

#[tokio::test]
async fn events_bus_delivers_between_workers_and_clears_on_stop() {
    let dir = temp_plugins_dir("events-bus");
    write_event_plugin(&dir, "acme.a", &["events.emit"], event_emitter_script());
    write_event_plugin(
        &dir,
        "acme.b",
        &["events.subscribe"],
        event_subscriber_script(),
    );
    let manager = PluginManager::new(Some(dir.clone()));
    // Subscriber first so its subscription exists before A emits.
    manager.start("acme.b").await.expect("start subscriber");
    manager.start("acme.a").await.expect("start emitter");

    let body = call_echo(&manager, "acme.b").await;
    assert_eq!(body["subReply"]["error"], Value::Null, "body: {body}");
    let events = body["events"].as_array().expect("events array");
    assert_eq!(events.len(), 1, "body: {body}");
    assert_eq!(events[0]["eventType"], "plugin.acme.a.greeting");
    assert_eq!(events[0]["actorType"], "plugin");
    assert_eq!(events[0]["actorId"], "acme.a");
    assert_eq!(
        events[0]["companyId"],
        "11111111-1111-4111-8111-111111111111"
    );
    assert_eq!(events[0]["payload"], json!({ "hello": "world" }));

    // Stop B: subscriptions clear; a later emit delivers nowhere
    // and does not error.
    manager.stop("acme.b").await.expect("stop subscriber");
    let body = call_echo(&manager, "acme.a").await;
    let replies = body["emitReplies"].as_array().expect("emit replies");
    assert_eq!(replies.len(), 2, "body: {body}");
    assert_eq!(replies[1]["error"], Value::Null, "body: {body}");

    // Restart B: exactly one fresh subscription, so the next
    // emit delivers exactly once (no stale duplicates).
    manager.start("acme.b").await.expect("restart subscriber");
    let body = call_echo(&manager, "acme.a").await;
    let replies = body["emitReplies"].as_array().expect("emit replies");
    assert_eq!(replies.len(), 3, "body: {body}");
    assert_eq!(replies[2]["error"], Value::Null, "body: {body}");
    let body = call_echo(&manager, "acme.b").await;
    let events = body["events"].as_array().expect("events array");
    assert_eq!(events.len(), 1, "body: {body}");
    assert_eq!(events[0]["eventType"], "plugin.acme.a.again");

    manager.stop("acme.a").await.expect("stop emitter");
    manager.stop("acme.b").await.expect("stop subscriber again");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Phase 7 S4: board PUT writes per-company config; the host
/// reads it back only under a matching call context (worker
/// calls during initialize still see the global config), a
/// params spoof is refused, unknown plugins 404, agents 403.
#[tokio::test]
async fn plugin_config_board_put_ctx_read_and_agent_forbidden() {
    let dir = temp_plugins_dir("config-s4");
    write_plugin(&dir, "acme.fake", true);
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let company = store
        .create_company("ConfigCo", "CFG")
        .await
        .expect("company");
    let cid = company.id.to_string();
    store
        .install_plugin(&paperclip_db::NewPlugin {
            plugin_key: "acme.fake".to_owned(),
            package_name: "acme.fake".to_owned(),
            version: "1.0.0".to_owned(),
            api_version: 1,
            categories_json: "[]".to_owned(),
            manifest_json: "{}".to_owned(),
            package_path: None,
        })
        .await
        .expect("seed registry row");
    let manager = PluginManager::new_with_store(Some(dir.clone()), Some(store.clone()));
    let state = AppState::new(store, config_with_plugin_dir(Some(&dir)));
    let router = app(state);
    let put_uri = "/api/plugins/acme.fake/config";

    let (status, body, _) = send(
        &router,
        request(
            "POST",
            put_uri,
            Some(json!({ "companyId": cid, "configJson": { "theme": "company" } })),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "post body: {body}");
    assert_eq!(body["companyId"], cid);
    assert_eq!(body["configJson"], json!({ "theme": "company" }));
    assert!(body["pluginId"].is_string(), "{body}");
    assert!(body["id"].is_string(), "{body}");

    let (status, _, _) = send(
        &router,
        request(
            "POST",
            "/api/plugins/acme.missing/config",
            Some(json!({ "companyId": cid, "configJson": {} })),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Host ctx hit, fallback, spoof, and None-context global pin.
    let host = &manager.host;
    let hit = host
        .handle_request_with_ctx(
            WorkerHostCallContext::new("acme.fake", Some(company.id)),
            "config.get",
            json!({}),
        )
        .await;
    assert_eq!(hit["result"], json!({ "theme": "company" }), "{hit}");
    let miss = host
        .handle_request_with_ctx(
            WorkerHostCallContext::new("acme.fake", Some(uuid::Uuid::new_v4())),
            "config.get",
            json!({}),
        )
        .await;
    assert_eq!(miss["result"], json!({}), "{miss}");
    let spoof = host
        .handle_request_with_ctx(
            WorkerHostCallContext::new("acme.fake", Some(uuid::Uuid::new_v4())),
            "config.get",
            json!({ "companyId": cid }),
        )
        .await;
    assert_eq!(spoof["error"]["code"], INVOCATION_SCOPE_DENIED, "{spoof}");
    let _ = UNKNOWN_ERROR;
    let none_ctx = host
        .handle_request_with_ctx(
            WorkerHostCallContext::new("acme.fake", None),
            "config.get",
            json!({ "companyId": cid }),
        )
        .await;
    assert_eq!(none_ctx["result"], json!({}), "{none_ctx}");

    // Agent write is 403 (board-only route).
    let (status, agent, _) = send(
        &router,
        request(
            "POST",
            &format!("/api/companies/{cid}/agents"),
            Some(json!({ "name": "Worker" })),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = agent["id"].as_str().expect("agent id");
    let (status, key_body, _) = send(
        &router,
        request(
            "POST",
            &format!("/api/agents/{agent_id}/keys"),
            Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            true,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key_body}");
    let key = key_body["key"].as_str().expect("plaintext key");
    let mut agent_put = request(
        "POST",
        put_uri,
        Some(json!({ "companyId": cid, "configJson": { "theme": "hacked" } })),
        false,
    );
    agent_put.headers_mut().insert(
        header::AUTHORIZATION,
        format!("Bearer {key}").parse().expect("auth header"),
    );
    let (status, _, _) = send(&router, agent_put).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Worker-initiated config.get during initialize still reads
    // the global seeded config, not the per-company row.
    manager.start("acme.fake").await.expect("start");
    let body = call_echo(&manager, "acme.fake").await;
    assert_eq!(body["seenConfig"], json!({}), "body: {body}");
    manager.stop("acme.fake").await.expect("stop");
    let _ = std::fs::remove_dir_all(&dir);
}
