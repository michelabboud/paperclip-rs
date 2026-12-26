use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use paperclip_adapters::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, HttpAdapter, ProcessAdapter, Registry,
};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

fn ctx_with(config: Value) -> ExecCtx {
    ExecCtx {
        run_id: Uuid::now_v7(),
        agent_id: Uuid::now_v7(),
        company_id: Uuid::now_v7(),
        config,
        cwd: std::env::temp_dir(),
        env: BTreeMap::new(),
        timeout: Duration::from_secs(30),
        skills: None,
        hidden: Vec::new(),
        plain: Vec::new(),
        telemetry: None,
        tools: None,
        prompt: String::new(),
        cancellation: CancellationToken::new(),
        local_spawn_guard: None,
    }
}

/// Drain events into a Vec in the background; returns the handle.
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
    tokio::time::timeout(Duration::from_secs(5), handle)
        .await
        .expect("event collector should finish after execute returns")
        .expect("event collector task")
}

#[tokio::test]
async fn echo_success_streams_log_and_exit_zero() {
    let config = json!({ "command": "echo", "args": ["hello-adapters"] });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let ctx = ctx_with(config);
    let probe = adapter.probe(&ctx).await.unwrap();
    assert!(probe.message.contains("echo"), "probe: {}", probe.message);

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let events = finish_events(collector).await;

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    assert!(!result.timed_out);
    assert!(
        result.stdout_tail.contains("hello-adapters"),
        "tail: {:?}",
        result.stdout_tail
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::Spawn { pid } if *pid > 0)),
        "expected Spawn event, got {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, AdapterEvent::Log { stream: "stdout", chunk } if chunk.contains("hello-adapters"))),
        "expected stdout Log event, got {events:?}"
    );
}

#[tokio::test]
async fn failing_command_captures_exit_and_stderr() {
    // The adapter never invokes a shell itself; this config passes `sh`
    // explicitly as argv[0] with -c, which is the test's choice.
    let config = json!({
        "command": "sh",
        "args": ["-c", "echo oops-message >&2; exit 3"],
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let ctx = ctx_with(config);
    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let events = finish_events(collector).await;

    assert_eq!(result.exit_code, Some(3), "result: {result:?}");
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("exit code 3")
    );
    assert!(
        result.stderr_tail.contains("oops-message"),
        "stderr tail: {:?}",
        result.stderr_tail
    );
    assert!(
        events.iter().any(|e| matches!(e, AdapterEvent::Log { stream: "stderr", chunk } if chunk.contains("oops-message"))),
        "expected stderr Log event, got {events:?}"
    );
}

#[tokio::test]
async fn timeout_kills_sleeper_quickly() {
    let config = json!({
        "command": "sleep",
        "args": ["30"],
        "timeoutSec": 0.3,
        "graceSec": 0.5,
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let ctx = ctx_with(config);
    let (tx, collector) = collect_events();
    let start = Instant::now();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let elapsed = start.elapsed();
    let _ = finish_events(collector).await;

    assert!(result.timed_out, "result: {result:?}");
    assert!(result.error.as_deref().unwrap_or("").contains("timed out"));
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout kill took too long: {elapsed:?}"
    );
}

#[tokio::test]
async fn cancellation_kills_sleeper() {
    let config = json!({
        "command": "sleep",
        "args": ["30"],
        "graceSec": 0.5,
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let mut ctx = ctx_with(config);
    let token = ctx.cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        token.cancel();
    });
    ctx.timeout = Duration::from_secs(60);

    let (tx, collector) = collect_events();
    let start = Instant::now();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let elapsed = start.elapsed();
    let _ = finish_events(collector).await;

    assert!(!result.timed_out, "result: {result:?}");
    assert!(
        result.error.as_deref().unwrap_or("").contains("cancelled"),
        "result: {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancellation kill took too long: {elapsed:?}"
    );
}

/// Minimal one-shot HTTP stub: reads one request, replies 200 JSON, and
/// hands the raw request text back for assertions.
async fn spawn_http_stub() -> (u16, Arc<Mutex<String>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let captured = Arc::new(Mutex::new(String::new()));
    let captured_writer = Arc::clone(&captured);
    let handle = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0u8; 2048];
        // Read headers, then as much body as Content-Length promises.
        loop {
            let n = socket.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            let text = String::from_utf8_lossy(&buf);
            if let Some(pos) = text.find("\r\n\r\n") {
                let mut content_length = 0usize;
                for line in text[..pos].lines() {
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
        *captured_writer.lock().unwrap() = String::from_utf8_lossy(&buf).into_owned();
        let body = r#"{"ok":true,"received":true}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
            body.len(),
            body
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    });
    (port, captured, handle)
}

#[tokio::test]
async fn http_adapter_posts_template_and_returns_body() {
    let (port, captured, server) = spawn_http_stub().await;
    let config = json!({
        "url": format!("http://127.0.0.1:{port}/hook"),
        "method": "POST",
        "headers": { "x-test": "adapters" },
        "bodyTemplate": { "hello": "world" },
        "timeoutSec": 5,
        "allowPrivate": true,
    });
    let adapter = HttpAdapter::new(config.clone()).unwrap();
    let mut ctx = ctx_with(config);
    ctx.prompt = "do the thing".to_owned();
    let run_id = ctx.run_id.to_string();
    let agent_id = ctx.agent_id.to_string();

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let events = finish_events(collector).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;

    assert_eq!(result.exit_code, Some(200), "result: {result:?}");
    assert_eq!(result.error, None);
    assert!(
        result.stdout_tail.contains("\"ok\":true"),
        "body tail: {:?}",
        result.stdout_tail
    );
    assert!(
        events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)),
        "expected Dispatched event, got {events:?}"
    );
    let request = captured.lock().unwrap().clone();
    assert!(
        request.contains("hello"),
        "template field missing from request: {request}"
    );
    assert!(
        request.contains(&run_id),
        "runId missing from request: {request}"
    );
    assert!(
        request.contains(&agent_id),
        "agentId missing from request: {request}"
    );
    assert!(
        request.contains("do the thing"),
        "prompt missing from request: {request}"
    );
    assert!(
        request.to_lowercase().contains("x-test: adapters"),
        "custom header missing: {request}"
    );
}

#[tokio::test]
async fn http_adapter_refuses_private_ip_without_allow_private() {
    // Port 9 (discard) on loopback: if the guard failed, the request would
    // fail differently (connection refused -> Http error), not SsrfBlocked.
    let config = json!({
        "url": "http://127.0.0.1:9/hook",
        "method": "POST",
        "bodyTemplate": { "hello": "world" },
    });
    let adapter = HttpAdapter::new(config.clone()).unwrap();
    let ctx = ctx_with(config);
    let (tx, collector) = collect_events();
    let err = adapter.execute(&ctx, tx).await.unwrap_err();
    let _ = finish_events(collector).await;

    assert!(
        matches!(err, AdapterError::SsrfBlocked(_)),
        "expected SsrfBlocked, got: {err:?}"
    );
}

#[tokio::test]
async fn env_secrets_are_passed_but_redacted_from_output() {
    let config = json!({
        "command": "sh",
        "args": ["-c", "echo token=$SECRET_TOKEN"],
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let mut ctx = ctx_with(config);
    ctx.env
        .insert("SECRET_TOKEN".into(), "super-secret-token-9999".into());

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let events = finish_events(collector).await;

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert!(
        result.stdout_tail.contains("token=***"),
        "tail: {:?}",
        result.stdout_tail
    );
    assert!(!result.stdout_tail.contains("super-secret-token-9999"));
    for ev in &events {
        if let AdapterEvent::Log { chunk, .. } = ev {
            assert!(
                !chunk.contains("super-secret-token-9999"),
                "log chunk leaked secret: {chunk:?}"
            );
        }
    }
}

#[tokio::test]
async fn child_env_is_ctx_allowlist_only_not_server_env() {
    // SAFETY: only this test reads this variable (via the child env
    // check below); no other test in this binary touches it.
    unsafe { std::env::set_var("PAPERCLIP_TEST_SERVER_ONLY", "should-not-leak") };
    let config = json!({
        "command": "sh",
        "args": ["-c", "echo marker=$ADAPTER_TEST_MARKER home=${HOME:-no-home} server=${PAPERCLIP_TEST_SERVER_ONLY:-absent}"],
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let mut ctx = ctx_with(config);
    // Not a secret-shaped value we assert on verbatim: use a short value
    // (< 4 chars stays unredacted) to prove ctx.env reaches the child.
    ctx.env.insert("ADAPTER_TEST_MARKER".into(), "ab".into());

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let _ = finish_events(collector).await;

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert!(
        result.stdout_tail.contains("marker=ab"),
        "ctx env missing in child: {:?}",
        result.stdout_tail
    );
    assert!(
        result.stdout_tail.contains("home=no-home"),
        "server HOME leaked into child: {:?}",
        result.stdout_tail
    );
    assert!(
        result.stdout_tail.contains("server=absent"),
        "server env leaked into child: {:?}",
        result.stdout_tail
    );
}

#[tokio::test]
async fn http_adapter_refuses_metadata_ip_even_with_allow_private() {
    let config = json!({
        "url": "http://169.254.254.254/latest/meta-data",
        "method": "GET",
        "allowPrivate": true,
    });
    let adapter = HttpAdapter::new(config.clone()).unwrap();
    let ctx = ctx_with(config);
    let (tx, collector) = collect_events();
    let err = adapter.execute(&ctx, tx).await.unwrap_err();
    let _ = finish_events(collector).await;

    assert!(
        matches!(err, AdapterError::SsrfBlocked(_)),
        "expected SsrfBlocked, got: {err:?}"
    );
    assert!(err.to_string().contains("metadata"), "got: {err}");
}

#[tokio::test]
async fn http_adapter_refuses_ipv4_mapped_metadata_ip() {
    // IPv4-mapped IPv6 spelling of the metadata address must not
    // bypass the guard, with or without allowPrivate.
    for allow_private in [false, true] {
        let config = json!({
            "url": "https://[::ffff:169.254.169.254]/latest/meta-data",
            "method": "GET",
            "allowPrivate": allow_private,
            "timeoutSec": 2,
        });
        let adapter = HttpAdapter::new(config.clone()).unwrap();
        let ctx = ctx_with(config);
        let (tx, collector) = collect_events();
        let err = adapter.execute(&ctx, tx).await.unwrap_err();
        let _ = finish_events(collector).await;

        assert!(
            matches!(err, AdapterError::SsrfBlocked(_)),
            "allowPrivate={allow_private}: expected SsrfBlocked, got: {err:?}"
        );
        assert!(err.to_string().contains("metadata"), "got: {err}");
    }
}

#[tokio::test]
async fn registry_falls_back_to_process_for_builtin_cli_types() {
    let registry = Registry::new();
    let adapter = registry
        .from_config("claude_local", json!({ "command": "echo", "args": ["hi"] }))
        .unwrap();
    assert_eq!(adapter.type_id(), "claude_local");

    let ctx = ctx_with(json!({}));
    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let _ = finish_events(collector).await;
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert!(result.stdout_tail.contains("hi"));

    match registry.from_config("no_such_adapter", json!({})) {
        Ok(_) => panic!("unknown adapter type should be an error"),
        Err(err) => assert!(matches!(err, AdapterError::Config(_)), "got: {err:?}"),
    }
}

#[tokio::test]
async fn secret_split_across_writes_is_redacted() {
    // python3 prints the secret in two halves (flushed, with a pause so
    // they arrive in separate reads), then padding so the hold-back emit
    // path fires mid-stream. No shell is involved: argv[0] is python3.
    let script = "\
import os, sys, time\n\
s = os.environ['SPLIT_SECRET']\n\
sys.stdout.write(s[:11]); sys.stdout.flush()\n\
time.sleep(0.2)\n\
sys.stdout.write(s[11:]); sys.stdout.flush()\n\
sys.stdout.write('y' * 600 + '\\n'); sys.stdout.flush()\n\
";
    let config = json!({
        "command": "python3",
        "args": ["-c", script],
    });
    let adapter = ProcessAdapter::new(config.clone()).unwrap();
    let mut ctx = ctx_with(config);
    ctx.env
        .insert("SPLIT_SECRET".into(), "split-secret-value-1234".into());

    let (tx, collector) = collect_events();
    let result = adapter.execute(&ctx, tx).await.unwrap();
    let events = finish_events(collector).await;

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert!(!result.stdout_tail.contains("split-secret-value-1234"));
    assert!(
        result.stdout_tail.contains("***"),
        "expected redacted secret in tail: {:?}",
        result.stdout_tail
    );
    let mut concatenated = String::new();
    for ev in &events {
        if let AdapterEvent::Log {
            stream: "stdout",
            chunk,
        } = ev
        {
            assert!(
                !chunk.contains("split-secret-value-1234"),
                "log chunk leaked secret: {chunk:?}"
            );
            concatenated.push_str(chunk);
        }
    }
    assert!(
        !concatenated.contains("split-secret-value-1234"),
        "concatenated log chunks reconstruct the secret: {concatenated:?}"
    );
}
