//! Adapter catalog endpoint tests (Phase 3 contract section 10).
//!
//! Driven through the full `app()` router on in-memory SQLite: the
//! board cases ride the loopback `local_trusted` implicit board, and
//! the anonymous case proves the unchanged `require_auth`
//! middleware answers 401 before the handler (no exemption). No
//! ports are bound; requests run on `oneshot` with `ConnectInfo`.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_server::config::Config;
use paperclip_server::{AppState, app};
use serde_json::Value;
use tower::ServiceExt;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn config_local() -> Config {
    Config::from_getter(|_| None).expect("local config")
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

fn get(uri: &str) -> Request<Body> {
    let mut req = Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", "localhost")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn list_contains_implemented_types_sorted() {
    let router = app_with(config_local()).await;
    let (status, body) = send(router, get("/api/adapters")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let entries = body.as_array().expect("bare JSON array");
    let types: Vec<&str> = entries
        .iter()
        .map(|entry| entry["type"].as_str().expect("type string"))
        .collect();

    // Every concrete Phase 2/3/4/5 type is advertised; nothing
    // deferred (`acpx_local` tombstone, `paperclip_runner`) appears.
    for implemented in [
        "process",
        "http",
        "claude_local",
        "codex_local",
        "gemini_local",
        "opencode_local",
        "cursor",
        "cursor_cloud",
        "grok_local",
        "kimi_local",
        "pi_local",
        "hermes_gateway",
        "hermes_local",
        "openclaw_gateway",
    ] {
        assert!(types.contains(&implemented), "missing {implemented}");
    }
    for deferred in ["acpx_local", "paperclip_runner"] {
        assert!(!types.contains(&deferred), "deferred {deferred} listed");
    }

    let mut sorted = types.clone();
    sorted.sort_unstable();
    assert_eq!(types, sorted, "list is sorted ascending by type");

    for entry in entries {
        assert_eq!(entry["label"], entry["type"]);
        assert_eq!(entry["source"], "builtin");
        // P44: those that are known, and whether somebody can be asked. For
        // `claude_local` that depends on the environment.
        let (count, refreshable) = match entry["type"].as_str().expect("type") {
            "claude_local" => (16, entry["modelCatalogRefreshable"] == true),
            "codex_local" => (19, false),
            "cursor" => (51, true),
            "gemini_local" => (13, false),
            "grok_local" | "kimi_local" => (4, false),
            "opencode_local" => (29, true),
            "pi_local" => (0, true),
            _ => (0, false),
        };
        assert_eq!(entry["modelsCount"], count, "{entry}");
        assert_eq!(entry["modelCatalogRefreshable"], refreshable, "{entry}");
        assert_eq!(entry["loaded"], true);
        assert_eq!(entry["disabled"], false);
        // Phase 5 section 5.4: only the four proven spawn-table
        // vendors advertise ACP support. Phase 7 sections 0/11
        // gate `grok_local` on the section 4.4(B) coordinator
        // real-handshake pass, which has not run yet.
        let expected_acp = matches!(
            entry["type"].as_str(),
            Some("claude_local" | "codex_local" | "gemini_local" | "kimi_local" | "grok_local",)
        );
        assert_eq!(
            entry["capabilities"]["supportsAcp"], expected_acp,
            "supportsAcp for {entry}"
        );
        assert_eq!(entry["capabilities"]["supportsLocalAgentJwt"], false);
        assert!(entry.get("login").is_none(), "no login object: {entry}");
    }
}

#[tokio::test]
async fn config_schema_shape_for_one_vendor() {
    let router = app_with(config_local()).await;
    let (status, body) = send(router, get("/api/adapters/cursor/config-schema")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");

    let fields = body["fields"].as_array().expect("fields array");
    let by_key: HashMap<&str, &Value> = fields
        .iter()
        .map(|field| (field["key"].as_str().expect("key"), field))
        .collect();

    let command = by_key["command"];
    assert_eq!(command["type"], "text");
    assert_eq!(command["default"], "agent");
    assert_eq!(command["label"], "Command");

    let gate = by_key["dangerouslySkipPermissions"];
    assert_eq!(gate["type"], "toggle");
    assert_eq!(gate["default"], false);

    let mode = by_key["mode"];
    assert_eq!(mode["type"], "select");
    let option_values: Vec<&str> = mode["options"]
        .as_array()
        .expect("options array")
        .iter()
        .map(|option| option["value"].as_str().expect("option value"))
        .collect();
    assert_eq!(option_values, ["plan", "ask"]);
    assert!(mode.get("default").is_none(), "mode has no default");

    // Scalars only (section 10.3): no array/object keys, no engine,
    // no meta, and field types stay in the upstream union.
    for forbidden in [
        "args",
        "extraArgs",
        "env",
        "headers",
        "payloadTemplate",
        "engine",
    ] {
        assert!(!by_key.contains_key(forbidden), "{forbidden} leaked");
    }
    for field in fields {
        assert!(field.get("meta").is_none(), "meta leaked: {field}");
        let ty = field["type"].as_str().expect("field type");
        assert!(
            matches!(
                ty,
                "text" | "select" | "toggle" | "number" | "textarea" | "combobox"
            ),
            "unexpected field type {ty}"
        );
    }
}

#[tokio::test]
async fn unknown_type_config_schema_404() {
    let router = app_with(config_local()).await;
    for uri in [
        "/api/adapters/nope/config-schema",
        // Built-in but unimplemented: same JSON 404. The acpx_local
        // tombstone is deliberately unlisted (Phase 4 contract s.8).
        "/api/adapters/acpx_local/config-schema",
    ] {
        let (status, body) = send(router.clone(), get(uri)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri} body: {body}");
        assert!(body["error"].is_string(), "{uri} body: {body}");
    }
}

#[tokio::test]
async fn phase4_schema_defaults() {
    let router = app_with(config_local()).await;

    let (status, body) = send(
        router.clone(),
        get("/api/adapters/hermes_local/config-schema"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let fields = body["fields"].as_array().expect("fields array");
    let by_key: HashMap<&str, &Value> = fields
        .iter()
        .map(|field| (field["key"].as_str().expect("key"), field))
        .collect();
    assert_eq!(by_key["command"]["default"], "hermes");
    assert_eq!(by_key["model"]["default"], "auto");
    assert_eq!(by_key["quiet"]["default"], false);
    assert!(by_key["provider"].get("default").is_none());
    assert_eq!(by_key["maxTurnsPerRun"]["default"], 0);
    assert!(by_key["toolsets"].get("default").is_none());
    assert_eq!(by_key["persistSession"]["default"], true);
    assert_eq!(by_key["worktreeMode"]["default"], false);
    assert_eq!(by_key["checkpoints"]["default"], false);
    assert_eq!(by_key["verbose"]["default"], false);

    let (status, body) = send(router, get("/api/adapters/openclaw_gateway/config-schema")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let fields = body["fields"].as_array().expect("fields array");
    let by_key: HashMap<&str, &Value> = fields
        .iter()
        .map(|field| (field["key"].as_str().expect("key"), field))
        .collect();
    assert_eq!(by_key["url"]["required"], true);
    assert!(by_key["url"].get("default").is_none());
    // Secret-valued key described by name only, never defaulted.
    assert!(by_key["devicePrivateKeyPem"].get("default").is_none());
    assert_eq!(by_key["disableDeviceAuth"]["default"], false);
    assert!(by_key["sessionKey"].get("default").is_none());
    assert!(by_key["timeoutSec"].get("default").is_none());
}

#[tokio::test]
async fn cursor_cloud_schema_shape() {
    let router = app_with(config_local()).await;
    let (status, body) = send(router, get("/api/adapters/cursor_cloud/config-schema")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let fields = body["fields"].as_array().expect("fields array");
    let keys: Vec<&str> = fields
        .iter()
        .map(|field| field["key"].as_str().expect("key"))
        .collect();
    // Pinned order (Phase 5 section 7.4); array/object-shaped keys
    // (`env`, `envVars`, `repos`, `mcpServers`) are never emitted.
    assert_eq!(
        keys,
        ["apiKey", "baseUrl", "model", "agentId", "autoCreatePR"]
    );
    let by_key: HashMap<&str, &Value> = fields
        .iter()
        .map(|field| (field["key"].as_str().expect("key"), field))
        .collect();
    // Secret-valued key described by name only, never defaulted.
    assert!(by_key["apiKey"].get("default").is_none());
    assert_eq!(by_key["apiKey"]["type"], "text");
    assert_eq!(by_key["baseUrl"]["default"], "https://api.cursor.com");
    assert!(by_key["model"].get("default").is_none());
    assert!(by_key["agentId"].get("default").is_none());
    assert_eq!(by_key["autoCreatePR"]["type"], "toggle");
    assert_eq!(by_key["autoCreatePR"]["default"], false);
}

#[tokio::test]
async fn grok_local_schema_defaults() {
    // Phase 6 contract section 4.4: grok descriptor carries the
    // section 4.2 session-split keys; the model sentinel is
    // retired, so `model` has no default and `permissionMode`
    // stays a free-text descriptor (enum enforced in the adapter).
    let router = app_with(config_local()).await;
    let (status, body) = send(router, get("/api/adapters/grok_local/config-schema")).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    let fields = body["fields"].as_array().expect("fields array");
    let by_key: HashMap<&str, &Value> = fields
        .iter()
        .map(|field| (field["key"].as_str().expect("key"), field))
        .collect();
    assert_eq!(by_key["command"]["default"], "grok");
    assert!(by_key["model"].get("default").is_none());
    assert_eq!(by_key["permissionMode"]["type"], "text");
    assert_eq!(by_key["disableWebSearch"]["default"], true);
    assert_eq!(by_key["newSessionId"]["type"], "text");
    assert_eq!(by_key["forkSession"]["type"], "toggle");
    assert_eq!(by_key["forkSession"]["default"], false);
    assert_eq!(by_key["continueSession"]["type"], "toggle");
    assert_eq!(by_key["continueSession"]["default"], false);
    assert!(!by_key.contains_key("engine"), "engine leaked");
}

#[tokio::test]
async fn anonymous_list_is_401() {
    let router = app_with(config_authenticated()).await;
    let (status, _body) = send(router, get("/api/adapters")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let router = app_with(config_authenticated()).await;
    let (status, _body) = send(router, get("/api/adapters/cursor/config-schema")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}
