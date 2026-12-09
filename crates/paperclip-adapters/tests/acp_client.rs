//! ACP vendor-dispatch integration tests (Phase 5 contract
//! sections 5.4/5.9): `engine: "acp"` through the real vendor
//! adapter entry points (`Registry::from_config` + `execute`/
//! `probe`) against a fake python ACP agent in a temp dir. No real
//! vendor CLI, network, or port is touched. The in-module engine
//! suite (`vendor/acp_engine.rs`) proves wire details; these tests
//! prove each vendor actually dispatches to it, and that the one
//! vendor without a spawn-table entry (`cursor`) fails loudly.
//! `grok_local` joined the dispatch set on the phase 7 section
//! 4.3 fake-spike pass (its loud-reject row inverted to accept).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use paperclip_adapters::{AdapterError, AdapterEvent, ExecCtx, Registry};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use uuid::Uuid;

static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "paperclip-acp-test-{}-{label}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn python3_path() -> PathBuf {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join("python3");
        if candidate.is_file() {
            return candidate;
        }
    }
    panic!("python3 not found on PATH; fake ACP agent requires it");
}

fn write_executable(path: &Path, body: &str) {
    std::fs::write(path, body).expect("write fake agent");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
    }
}

/// Fake ACP agent: argv[1] = capture file, argv[2] = mode.
/// Records every inbound line; `happy` streams chunks + a usage
/// checkpoint + a permission request, then ends the turn.
/// `loadfail` rejects `session/load` and accepts `session/new`.
fn fake_agent_script() -> String {
    format!(
        "#!{}\n{}",
        python3_path().display(),
        r#"import sys, json

capture_path = sys.argv[1]
mode = sys.argv[2] if len(sys.argv) > 2 else "happy"
cap = open(capture_path, "a", buffering=1)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def notif(update):
    send({"jsonrpc": "2.0", "method": "session/update",
          "params": {"sessionId": "sess-1", "update": update}})

def read_msg():
    line = sys.stdin.readline()
    if not line:
        return None
    cap.write(line.rstrip("\n") + "\n")
    try:
        return json.loads(line)
    except Exception:
        return {}

def result(mid, value):
    send({"jsonrpc": "2.0", "id": mid, "result": value})

def error(mid, code, message):
    send({"jsonrpc": "2.0", "id": mid, "error": {"code": code, "message": message}})

while True:
    msg = read_msg()
    if msg is None:
        break
    method = msg.get("method")
    mid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        result(mid, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/load":
        if mode == "loadfail":
            error(mid, -32000, "session not found")
        else:
            result(mid, {"sessionId": params.get("sessionId", "sess-1")})
    elif method == "session/new":
        result(mid, {"sessionId": "sess-1"})
    elif method == "session/prompt":
        if mode == "happy":
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "Hello "}})
            notif({"sessionUpdate": "usage_update", "used": 42, "size": 100})
            send({"jsonrpc": "2.0", "id": 9001,
                  "method": "session/request_permission",
                  "params": {"sessionId": "sess-1",
                             "toolCall": {"toolCallId": "t1"}}})
            read_msg()
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "world"}})
            result(mid, {"stopReason": "end_turn"})
        else:
            result(mid, {"stopReason": "end_turn"})
    elif method is not None and mid is not None:
        error(mid, -32601, "unknown method")
"#
    )
}

fn test_ctx(dir: &Path, config: Value) -> ExecCtx {
    let mut ctx = ExecCtx::new(
        Uuid::nil(),
        Uuid::nil(),
        Uuid::nil(),
        config,
        dir.to_path_buf(),
    );
    ctx.prompt = "do the thing verbatim".to_owned();
    ctx.timeout = Duration::from_secs(30);
    if let Ok(path) = std::env::var("PATH") {
        ctx.env.insert("PATH".to_owned(), path);
    }
    ctx
}

fn capture_values(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

fn capture_methods(lines: &[Value]) -> Vec<&str> {
    lines
        .iter()
        .filter_map(|l| l.get("method").and_then(Value::as_str))
        .collect()
}

fn drain(rx: &mut mpsc::Receiver<AdapterEvent>) -> Vec<AdapterEvent> {
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event);
    }
    events
}

#[tokio::test]
async fn acp_dispatch_through_each_vendor_entry_point() {
    for type_id in [
        "claude_local",
        "codex_local",
        "gemini_local",
        "kimi_local",
        "grok_local",
    ] {
        let dir = TestDir::new("dispatch");
        let script = &dir.path.join("fake_acp.py");
        write_executable(script, &fake_agent_script());
        let capture = &dir.path.join("capture.jsonl");
        let custom = format!("{} {} happy", script.display(), capture.display());
        let registry = Registry::new();
        let adapter = registry
            .from_config(type_id, json!({ "engine": "acp", "acpCommand": custom }))
            .unwrap_or_else(|e| panic!("{type_id} acp adapter must build, got: {e:?}"));
        assert_eq!(adapter.type_id(), type_id);

        let ctx = test_ctx(&dir.path, json!({}));
        let (tx, mut rx) = mpsc::channel(256);
        let result = adapter
            .execute(&ctx, tx)
            .await
            .unwrap_or_else(|e| panic!("{type_id} acp execute must settle, got: {e:?}"));
        let events = drain(&mut rx);

        assert_eq!(result.exit_code, Some(0), "{type_id} result: {result:?}");
        assert!(
            result.error.is_none(),
            "{type_id} error: {:?}",
            result.error
        );

        let stdout_chunks: Vec<&str> = events
            .iter()
            .filter_map(|e| match e {
                AdapterEvent::Log { stream, chunk } if *stream == "stdout" => Some(chunk.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            stdout_chunks.iter().any(|c| c.contains("Hello"))
                && stdout_chunks.iter().any(|c| c.contains("world")),
            "{type_id} streamed chunks missing: {stdout_chunks:?}"
        );

        let usages: Vec<&Value> = events
            .iter()
            .filter_map(|e| match e {
                AdapterEvent::Usage(v) => Some(v),
                _ => None,
            })
            .collect();
        assert_eq!(usages.len(), 2, "{type_id} usage events: {usages:?}");
        assert_eq!(usages[0]["complete"], false, "{type_id} provisional usage");
        assert_eq!(usages[0]["used"], 42, "{type_id} provisional used");
        assert_eq!(usages[1]["complete"], true, "{type_id} terminal usage");

        let metas: Vec<&Value> = events
            .iter()
            .filter_map(|e| match e {
                AdapterEvent::Meta(v) => Some(v),
                _ => None,
            })
            .collect();
        assert!(
            metas
                .iter()
                .any(|m| m["adapterType"] == type_id && m["acpSessionId"] == "sess-1"),
            "{type_id} Meta missing: {metas:?}"
        );

        let lines = capture_values(capture);
        assert_eq!(
            capture_methods(&lines),
            ["initialize", "session/new", "session/prompt"],
            "{type_id} wire sequence"
        );
        let new_params = lines[1]["params"].clone();
        assert_eq!(new_params["mcpServers"], json!([]), "{type_id} mcpServers");
        assert_eq!(
            lines[2]["params"]["prompt"],
            json!([{"type": "text", "text": "do the thing verbatim"}]),
            "{type_id} prompt verbatim"
        );
        // Permission request (id 9001) answered deny-all, captured
        // as the response line between prompt and turn end.
        let permission_reply = lines
            .iter()
            .find(|l| l.get("id") == Some(&json!(9001)) && l.get("method").is_none());
        assert_eq!(
            permission_reply.map(|l| &l["result"]["outcome"]["outcome"]),
            Some(&json!("cancelled")),
            "{type_id} permission must be denied: {lines:?}"
        );
    }
}

#[tokio::test]
async fn acp_session_load_retries_once_with_new_through_vendor() {
    let dir = TestDir::new("loadfail");
    let script = &dir.path.join("fake_acp.py");
    write_executable(script, &fake_agent_script());
    let capture = &dir.path.join("capture.jsonl");
    let custom = format!("{} {} loadfail", script.display(), capture.display());
    let registry = Registry::new();
    let adapter = registry
        .from_config(
            "kimi_local",
            json!({
                "engine": "acp",
                "acpCommand": custom,
                "sessionId": "sess-9",
            }),
        )
        .expect("kimi acp adapter builds");
    let ctx = test_ctx(&dir.path, json!({}));
    let (tx, mut rx) = mpsc::channel(256);
    let result = adapter.execute(&ctx, tx).await.expect("settles");
    let _events = drain(&mut rx);
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let lines = capture_values(capture);
    assert_eq!(
        capture_methods(&lines),
        [
            "initialize",
            "session/load",
            "session/new",
            "session/prompt"
        ]
    );
    assert_eq!(lines[1]["params"]["sessionId"], "sess-9");
}

#[tokio::test]
async fn acp_unsupported_vendors_and_bad_engine_values_are_loud_config_errors() {
    let registry = Registry::new();
    // Grok's former loud-reject row inverted on the phase 7
    // section 4.3 spike pass: `engine: "acp"` now builds (see the
    // dispatch test). Cursor stays the loud-reject regression.
    for (type_id, config, expected) in [
        (
            "cursor",
            json!({ "engine": "acp" }),
            "cursor engine \"acp\" is not supported; set engine \"cli\" or remove it",
        ),
        (
            "claude_local",
            json!({ "engine": "turbo" }),
            "claude_local engine has invalid value; set engine \"cli\" or \"acp\" or remove it",
        ),
        (
            "gemini_local",
            json!({ "engine": "ACP" }),
            "gemini_local engine has invalid value; set engine \"cli\" or \"acp\" or remove it",
        ),
        (
            "codex_local",
            json!({ "engine": "acp", "acpCommand": "" }),
            "acpCommand must not be empty",
        ),
        (
            "kimi_local",
            json!({ "engine": "acp", "acpCommand": 3 }),
            "acpCommand must be a string",
        ),
        (
            "claude_local",
            json!({ "engine": "acp", "acpCancelGraceSec": 121 }),
            "acpCancelGraceSec must be a number between 0 and 120",
        ),
    ] {
        match registry.from_config(type_id, config.clone()) {
            Err(AdapterError::Config(m)) => {
                assert_eq!(m, expected, "{type_id} config {config}");
            }
            Ok(adapter) => panic!(
                "{type_id} config {config} expected Config error, got adapter {}",
                adapter.type_id()
            ),
            Err(other) => panic!("{type_id} config {config} expected Config error, got {other:?}"),
        }
    }
    // CLI lane untouched: absent/`cli` engine still builds everywhere.
    for type_id in [
        "claude_local",
        "codex_local",
        "gemini_local",
        "kimi_local",
        "grok_local",
        "cursor",
    ] {
        assert!(
            registry.from_config(type_id, json!({})).is_ok(),
            "{type_id} default config must build"
        );
        assert!(
            registry
                .from_config(type_id, json!({ "engine": "cli" }))
                .is_ok(),
            "{type_id} cli engine must build"
        );
    }
}

#[tokio::test]
async fn acp_probe_and_metachar_rejection_through_vendor() {
    let dir = TestDir::new("probe");
    let script = &dir.path.join("fake_acp.py");
    write_executable(script, &fake_agent_script());
    let custom = format!(
        "{} {} happy",
        script.display(),
        dir.path.join("c.jsonl").display()
    );
    let registry = Registry::new();
    let adapter = registry
        .from_config(
            "codex_local",
            json!({ "engine": "acp", "acpCommand": custom }),
        )
        .expect("codex acp builds");
    let ctx = test_ctx(&dir.path, json!({}));
    let probe = adapter.probe(&ctx).await.expect("shape-only acp probe ok");
    assert_eq!(probe.details["engine"], "acp");
    assert_eq!(probe.details["adapterType"], "codex_local");

    // Shell metachars in a custom command are a Config error at
    // execute resolution — never a shell, never a spawn.
    let bad = registry
        .from_config(
            "codex_local",
            json!({ "engine": "acp", "acpCommand": "fake;rm -rf /" }),
        )
        .expect("parse accepts the string; resolution rejects it");
    let (tx, _rx) = mpsc::channel(16);
    match bad.execute(&ctx, tx).await {
        Err(AdapterError::Config(m)) => assert!(m.contains("acpCommand"), "got: {m}"),
        other => panic!("expected Config metachar rejection, got {other:?}"),
    }
    match bad.probe(&ctx).await {
        Err(AdapterError::Config(m)) => assert!(m.contains("acpCommand"), "got: {m}"),
        other => panic!("expected Config metachar rejection at probe, got {other:?}"),
    }
}

#[test]
fn acp_ctx_env_is_explicit_only() {
    // Guard against accidental env leakage in this harness: the
    // fake agent receives only ctx.env (PATH inserted by the test).
    let dir = TestDir::new("env");
    let ctx = test_ctx(&dir.path, json!({}));
    let env: BTreeMap<String, String> = ctx.env.clone();
    assert!(env.contains_key("PATH"));
    assert_eq!(env.len(), 1);
}
