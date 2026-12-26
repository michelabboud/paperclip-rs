//! Stub-HTTP integration tests for the `hermes_gateway` adapter
//! (Phase 3 contract section 12.1). A hand-rolled HTTP/1.1 stub on
//! `127.0.0.1:0` plays the operator Hermes API server: create,
//! poll, SSE events, and stop. No real gateway, vendor CLI,
//! database, or non-loopback network is touched; the only port
//! bound is the OS-assigned port 0.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use paperclip_adapters::{AdapterEvent, ExecCtx, Registry};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum StubMode {
    Happy,
    Create500,
    MissingRunId,
    NeverTerminal,
}

fn respond(mode: StubMode, method: &str, path: &str) -> (u16, &'static str, String) {
    match (mode, method, path) {
        (StubMode::Create500, "POST", "/v1/runs") => (500, "text/plain", "create boom".into()),
        (_, "POST", "/v1/runs") if mode == StubMode::MissingRunId => {
            (201, "application/json", r#"{"status":"queued"}"#.into())
        }
        (_, "POST", "/v1/runs") => (201, "application/json", r#"{"run_id":"run-1"}"#.into()),
        (_, "GET", "/v1/runs/run-1/events") => (
            200,
            "text/event-stream",
            "data: {\"text\":\"hello from sse\"}\n\n".into(),
        ),
        (StubMode::Happy, "GET", "/v1/runs/run-1") => (
            200,
            "application/json",
            json!({
                "status": "completed",
                "session_id": "sess-1",
                "model": "hermes-1",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 2},
                "cost_usd": 0.5,
            })
            .to_string(),
        ),
        (_, "GET", "/v1/runs/run-1") => (200, "application/json", r#"{"status":"running"}"#.into()),
        (_, "POST", "/v1/runs/run-1/stop") => (200, "application/json", "{}".into()),
        _ => (404, "text/plain", "not found".into()),
    }
}

async fn handle_connection(
    mut socket: tokio::net::TcpStream,
    mode: StubMode,
    recorded: Arc<Mutex<Vec<Recorded>>>,
) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => return,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        let text = String::from_utf8_lossy(&buf);
        if let Some(pos) = text.find("\r\n\r\n") {
            let mut content_length = 0usize;
            for line in text[..pos].lines().skip(1) {
                if let Some((name, value)) = line.split_once(':')
                    && name.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = value.trim().parse().unwrap_or(0);
                }
            }
            if text.len() >= pos + 4 + content_length {
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let mut lines = text.lines();
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = BTreeMap::new();
    let mut body = String::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    if let Some(pos) = text.find("\r\n\r\n") {
        body = text[pos + 4..].to_owned();
    }
    recorded.lock().unwrap().push(Recorded {
        method: method.clone(),
        path: path.clone(),
        headers,
        body,
    });
    let (status, content_type, response_body) = respond(mode, &method, &path);
    let response = format!(
        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{response_body}",
        response_body.len()
    );
    let _ = socket.write_all(response.as_bytes()).await;
    let _ = socket.shutdown().await;
}

async fn spawn_stub(
    mode: StubMode,
) -> (u16, Arc<Mutex<Vec<Recorded>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let recorded_writer = Arc::clone(&recorded);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let recorded = Arc::clone(&recorded_writer);
            tokio::spawn(handle_connection(socket, mode, recorded));
        }
    });
    (port, recorded, handle)
}

fn ctx_for(prompt: &str) -> ExecCtx {
    ExecCtx {
        run_id: Uuid::now_v7(),
        agent_id: Uuid::now_v7(),
        company_id: Uuid::now_v7(),
        config: json!({}),
        cwd: std::env::temp_dir(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(30),
        skills: None,
        hidden: Vec::new(),
        plain: Vec::new(),
        telemetry: None,
        tools: Vec::new(),
        prompt: prompt.to_owned(),
        cancellation: CancellationToken::new(),
        local_spawn_guard: None,
    }
}

fn collect_events() -> (
    mpsc::Sender<AdapterEvent>,
    tokio::task::JoinHandle<Vec<AdapterEvent>>,
) {
    let (tx, mut rx) = mpsc::channel::<AdapterEvent>(256);
    let handle = tokio::spawn(async move {
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            out.push(ev);
        }
        out
    });
    (tx, handle)
}

async fn finish_events(handle: tokio::task::JoinHandle<Vec<AdapterEvent>>) -> Vec<AdapterEvent> {
    tokio::time::timeout(Duration::from_secs(10), handle)
        .await
        .expect("event collector should finish after execute returns")
        .expect("event collector task")
}

fn metas(events: &[AdapterEvent]) -> Vec<&Value> {
    events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::Meta(v) => Some(v),
            _ => None,
        })
        .collect()
}

fn usages(events: &[AdapterEvent]) -> Vec<&Value> {
    events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::Usage(v) => Some(v),
            _ => None,
        })
        .collect()
}

fn gateway_config(port: u16) -> Value {
    json!({
        "apiBaseUrl": format!("http://127.0.0.1:{port}"),
        "apiKey": "test-key-1234",
        "allowPrivate": true,
        "pollIntervalMs": 100,
    })
}

#[tokio::test]
async fn hermes_happy_path_create_poll_sse_usage() {
    let (port, recorded, server) = spawn_stub(StubMode::Happy).await;
    let registry = Registry::new();
    let adapter = registry
        .from_config("hermes_gateway", gateway_config(port))
        .expect("build hermes adapter");
    assert_eq!(adapter.type_id(), "hermes_gateway");
    let ctx = ctx_for("hermes prompt");
    let run_id = ctx.run_id.to_string();
    let expected_session_key = format!(
        "paperclip:company:{}:agent:{}:run:{}",
        ctx.company_id, ctx.agent_id, ctx.run_id
    );

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.expect("hermes execute");
    let events = finish_events(collector).await;
    server.abort();

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    assert!(
        events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)),
        "expected Dispatched, got {events:?}"
    );
    assert!(
        result.stdout_tail.contains("hello from sse"),
        "SSE text in tail: {:?}",
        result.stdout_tail
    );
    assert!(
        !result.stdout_tail.contains("test-key-1234"),
        "apiKey must be redacted from tail: {:?}",
        result.stdout_tail
    );
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("hermes_gateway"));
    assert_eq!(metas[0]["hermesRunId"], json!("run-1"));
    assert_eq!(metas[0]["sessionId"], json!("sess-1"));
    assert_eq!(metas[0]["model"], json!("hermes-1"));
    let usage = usages(&events);
    assert_eq!(usage.len(), 1, "exactly one Usage: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("hermes"));
    assert_eq!(usage[0]["model"], json!("hermes-1"));
    assert_eq!(usage[0]["inputTokens"], json!(10));
    assert_eq!(usage[0]["outputTokens"], json!(5));
    assert_eq!(usage[0]["cachedInputTokens"], json!(2));
    assert_eq!(usage[0]["costUsd"], json!(0.5));
    assert_eq!(usage[0]["amountSubCents"], json!(500_000_000));
    assert_eq!(usage[0]["complete"], json!(true));

    let recorded = recorded.lock().unwrap();
    let create = recorded
        .iter()
        .find(|r| r.method == "POST" && r.path == "/v1/runs")
        .expect("create POST recorded");
    assert_eq!(
        create.headers.get("authorization").map(String::as_str),
        Some("Bearer test-key-1234")
    );
    assert_eq!(
        create.headers.get("idempotency-key").map(String::as_str),
        Some(run_id.as_str()),
        "Idempotency-Key is the ctx run id"
    );
    assert_eq!(
        create
            .headers
            .get("x-hermes-session-key")
            .map(String::as_str),
        Some(expected_session_key.as_str()),
        "issue strategy derives company/agent/run key"
    );
    let create_body: Value = serde_json::from_str(&create.body).expect("create body JSON");
    assert_eq!(create_body["input"], json!("hermes prompt"));
    assert_eq!(create_body["session_id"], json!(expected_session_key));
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "GET" && r.path == "/v1/runs/run-1/events"),
        "SSE events GET recorded: {recorded:?}"
    );
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "GET" && r.path == "/v1/runs/run-1"),
        "poll GET recorded: {recorded:?}"
    );
}

#[tokio::test]
async fn hermes_create_500_and_missing_run_id_settle_without_meta() {
    // Create 500: exit code + http status error, no Dispatched/Meta.
    let (port, _recorded, server) = spawn_stub(StubMode::Create500).await;
    let registry = Registry::new();
    let adapter = registry
        .from_config("hermes_gateway", gateway_config(port))
        .expect("build hermes adapter");
    let ctx = ctx_for("prompt");
    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.expect("hermes execute");
    let events = finish_events(collector).await;
    server.abort();
    assert_eq!(result.exit_code, Some(500), "result: {result:?}");
    assert_eq!(result.error.as_deref(), Some("http status 500"));
    assert!(metas(&events).is_empty(), "no Meta on create failure");
    assert!(
        !events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)),
        "no Dispatched before a 2xx create: {events:?}"
    );

    // Missing run_id in a 2xx create: exit 1 with the pinned error.
    let (port2, _recorded2, server2) = spawn_stub(StubMode::MissingRunId).await;
    let adapter2 = registry
        .from_config("hermes_gateway", gateway_config(port2))
        .expect("build hermes adapter");
    let ctx2 = ctx_for("prompt");
    let (tx2, collector2) = collect_events();
    let result2 = adapter2.execute(&ctx2, tx2).await.expect("hermes execute");
    let _events2 = finish_events(collector2).await;
    server2.abort();
    assert_eq!(result2.exit_code, Some(1), "result: {result2:?}");
    assert!(
        result2
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("did not include run_id"),
        "result: {result2:?}"
    );
}

#[tokio::test]
async fn hermes_deadline_posts_stop_and_settles_timed_out() {
    let (port, recorded, server) = spawn_stub(StubMode::NeverTerminal).await;
    let registry = Registry::new();
    let mut config = gateway_config(port);
    config
        .as_object_mut()
        .expect("config object")
        .insert("timeoutSec".to_owned(), json!(1));
    let adapter = registry
        .from_config("hermes_gateway", config)
        .expect("build hermes adapter");
    let ctx = ctx_for("prompt");
    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.expect("hermes execute");
    let events = finish_events(collector).await;
    server.abort();

    assert!(result.timed_out, "result: {result:?}");
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("timed out"),
        "result: {result:?}"
    );
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "settle Meta on deadline: {metas:?}");
    assert_eq!(metas[0]["hermesRunId"], json!("run-1"));
    let recorded = recorded.lock().unwrap();
    assert!(
        recorded
            .iter()
            .any(|r| r.method == "POST" && r.path == "/v1/runs/run-1/stop"),
        "deadline must best-effort POST stop: {recorded:?}"
    );
}

#[tokio::test]
async fn hermes_probe_is_shape_only_and_missing_base_is_config_error() {
    let registry = Registry::new();
    let ctx = ctx_for("prompt");
    // Probe never connects: an unroutable loopback port still probes Ok.
    let adapter = registry
        .from_config(
            "hermes_gateway",
            json!({ "apiBaseUrl": "http://127.0.0.1:9" }),
        )
        .expect("build hermes adapter");
    let probe = adapter.probe(&ctx).await.expect("shape-only probe");
    assert!(probe.message.contains("configured"), "{probe:?}");
    assert_eq!(probe.details["adapterType"], json!("hermes_gateway"));

    // Missing base URL: construction allowed, execute is Config.
    let bare = registry
        .from_config("hermes_gateway", json!({}))
        .expect("missing base allowed at build");
    let (tx, collector) = collect_events();
    let err = bare.execute(&ctx, tx).await.unwrap_err();
    let _ = finish_events(collector).await;
    assert!(
        matches!(err, paperclip_adapters::AdapterError::Config(_)),
        "missing apiBaseUrl expected Config, got: {err:?}"
    );
}

#[tokio::test]
async fn hermes_refuses_ipv4_mapped_metadata_base_url() {
    // IPv4-mapped IPv6 spelling of the cloud metadata address must
    // not bypass the SSRF guard via apiBaseUrl (allowPrivate unset).
    let registry = Registry::new();
    let adapter = registry
        .from_config(
            "hermes_gateway",
            json!({
                "apiBaseUrl": "https://[::ffff:169.254.169.254]/",
                "timeoutSec": 2,
            }),
        )
        .expect("build hermes adapter");
    let ctx = ctx_for("prompt");
    let (tx, collector) = collect_events();
    let err = adapter.execute(&ctx, tx).await.unwrap_err();
    let _ = finish_events(collector).await;
    assert!(
        matches!(err, paperclip_adapters::AdapterError::SsrfBlocked(_)),
        "expected SsrfBlocked, got: {err:?}"
    );
    assert!(err.to_string().contains("metadata"), "got: {err}");
}
