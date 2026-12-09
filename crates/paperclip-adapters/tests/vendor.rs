//! Fake-executable integration tests for the four Phase-2 vendor CLI
//! adapters (contract `docs/plans/2026-12-09-phase2-vendor-adapter-contract.md`
//! section 11). Every test spawns a python3 fake written into a fresh
//! temp dir; no real vendor binary, database, or network is touched.
//! The fake records argv/cwd/stdin/env to a capture JSON file (path via
//! `ctx.env["FAKE_CAPTURE"]`), then emits canned upstream-shaped JSONL.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use paperclip_adapters::{AdapterError, AdapterEvent, ExecCtx, Registry};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

static TEMP_COUNTER: AtomicU32 = AtomicU32::new(0);

struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(label: &str) -> Self {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "paperclip-vendor-test-{}-{label}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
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
    panic!("python3 not found on PATH; fake executables require it");
}

/// Write an executable fake that captures argv/cwd/stdin/env, prints
/// `lines` on stdout (plus optional stderr text), and exits `exit_code`.
/// Returns (script path, capture path).
fn write_fake(
    dir: &TestDir,
    name: &str,
    lines: &[&str],
    stderr_text: Option<&str>,
    exit_code: i32,
) -> (PathBuf, PathBuf) {
    let script_path = dir.path().join(name);
    let capture_path = dir.path().join(format!("{name}.capture.json"));
    let lines_json = serde_json::to_string(&lines).unwrap();
    let stderr_line = match stderr_text {
        Some(text) => format!("sys.stderr.write({text:?} + \"\\n\")\n"),
        None => String::new(),
    };
    let script = format!(
        "#!{}\n\
import json, os, sys\n\
stdin_data = sys.stdin.read()\n\
capture = {{\"argv\": sys.argv[1:], \"cwd\": os.getcwd(), \"stdin\": stdin_data, \"env\": dict(os.environ)}}\n\
with open(os.environ[\"FAKE_CAPTURE\"], \"w\") as fh:\n    json.dump(capture, fh)\n\
for line in {lines_json}:\n    print(line, flush=True)\n\
{stderr_line}sys.exit({exit_code})\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    (script_path, capture_path)
}

/// Fake that captures, then sleeps 30s (timeout/cancel tests).
fn write_sleep_fake(dir: &TestDir, name: &str) -> (PathBuf, PathBuf) {
    let script_path = dir.path().join(name);
    let capture_path = dir.path().join(format!("{name}.capture.json"));
    let script = format!(
        "#!{}\n\
import json, os, sys, time\n\
stdin_data = sys.stdin.read()\n\
capture = {{\"argv\": sys.argv[1:], \"cwd\": os.getcwd(), \"stdin\": stdin_data, \"env\": dict(os.environ)}}\n\
with open(os.environ[\"FAKE_CAPTURE\"], \"w\") as fh:\n    json.dump(capture, fh)\n\
print(\"sleeping\", flush=True)\n\
time.sleep(30)\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    (script_path, capture_path)
}

/// Fake that spawns a detached (setsid) grandchild `sleep`, records
/// its pid in `GRANDCHILD_PID_FILE`, then sleeps (setsid test).
fn write_setsid_fake(dir: &TestDir, name: &str) -> (PathBuf, PathBuf) {
    let script_path = dir.path().join(name);
    let capture_path = dir.path().join(format!("{name}.capture.json"));
    let script = format!(
        "#!{}\n\
import os, subprocess, sys, time\n\
sys.stdin.read()\n\
gc = subprocess.Popen([\"sleep\", \"30\"], start_new_session=True)\n\
with open(os.environ[\"GRANDCHILD_PID_FILE\"], \"w\") as fh:\n    fh.write(str(gc.pid))\n\
print(\"spawned-grandchild\", flush=True)\n\
time.sleep(30)\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    (script_path, capture_path)
}

/// Fake that prints the `SPLIT_SECRET` env value split across two
/// flushed writes (with padding) on stdout and stderr.
fn write_split_secret_fake(dir: &TestDir, name: &str) -> PathBuf {
    let script_path = dir.path().join(name);
    let script = format!(
        "#!{}\n\
import os, sys, time\n\
s = os.environ[\"SPLIT_SECRET\"]\n\
sys.stdin.read()\n\
sys.stdout.write(s[:11]); sys.stdout.flush()\n\
time.sleep(0.2)\n\
sys.stdout.write(s[11:] + \"y\" * 600 + \"\\n\"); sys.stdout.flush()\n\
sys.stderr.write(s[:11]); sys.stderr.flush()\n\
time.sleep(0.2)\n\
sys.stderr.write(s[11:] + \"\\n\"); sys.stderr.flush()\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    script_path
}

fn write_executable(path: &Path, script: &str) {
    // Write + sync before chmod/spawn: executing a just-written script
    // can otherwise lose the ETXTBSY ("Text file busy") race on some
    // filesystems when test binaries run in parallel.
    {
        use std::io::Write;
        let mut file = std::fs::File::create(path)
            .unwrap_or_else(|e| panic!("create fake {}: {e}", path.display()));
        file.write_all(script.as_bytes())
            .unwrap_or_else(|e| panic!("write fake {}: {e}", path.display()));
        file.sync_all()
            .unwrap_or_else(|e| panic!("sync fake {}: {e}", path.display()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake executable");
    }
}

fn ctx_for(dir: &Path, capture: &Path, prompt: &str) -> ExecCtx {
    let mut env = BTreeMap::new();
    env.insert(
        "FAKE_CAPTURE".to_owned(),
        capture.to_string_lossy().into_owned(),
    );
    // A fixed ctx PATH keeps Codex's include_only key list deterministic
    // regardless of the test process environment.
    env.insert("PATH".to_owned(), "/usr/bin:/bin".to_owned());
    ExecCtx {
        run_id: Uuid::now_v7(),
        agent_id: Uuid::now_v7(),
        company_id: Uuid::now_v7(),
        config: json!({}),
        cwd: dir.to_path_buf(),
        env,
        timeout: Duration::from_secs(30),
        prompt: prompt.to_owned(),
        cancellation: CancellationToken::new(),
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

async fn run_via_registry(
    type_id: &str,
    config: Value,
    ctx: &ExecCtx,
) -> Result<(paperclip_adapters::ExecResult, Vec<AdapterEvent>), AdapterError> {
    let registry = Registry::new();
    // Retry only the ETXTBSY spawn race a just-written fake script can
    // hit under parallel load; a spawn-stage failure means the fake
    // never ran, so no capture or events can be duplicated.
    for attempt in 0..3 {
        let adapter = registry.from_config(type_id, config.clone())?;
        assert_eq!(adapter.type_id(), type_id);
        let (tx, collector) = collect_events();
        let result = adapter.execute(ctx, tx).await;
        let events = finish_events(collector).await;
        match result {
            Ok(r) => return Ok((r, events)),
            Err(AdapterError::Spawn(msg)) if attempt < 2 && msg.contains("Text file busy") => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("spawn-retry loop always returns")
}

fn read_capture(capture: &Path) -> Value {
    let text = std::fs::read_to_string(capture)
        .unwrap_or_else(|e| panic!("read capture {}: {e}", capture.display()));
    serde_json::from_str(&text).expect("capture is valid JSON")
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

fn argv_of(capture: &Value) -> Vec<String> {
    capture["argv"]
        .as_array()
        .expect("capture argv array")
        .iter()
        .map(|a| a.as_str().expect("argv element string").to_owned())
        .collect()
}

const CLAUDE_HAPPY_LINES: &[&str] = &[
    r#"{"type":"system","subtype":"init","session_id":"sess-abc","model":"claude-opus-5-5"}"#,
    r#"{"type":"assistant","session_id":"sess-abc","message":{"id":"msg_1","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":7},"content":[{"type":"text","text":"hello"}]}}"#,
    r#"{"type":"result","subtype":"success","is_error":false,"session_id":"sess-abc","result":"hello","total_cost_usd":0.25,"modelUsage":{"claude-opus-5-5":{"inputTokens":20,"cacheCreationInputTokens":5,"cacheReadInputTokens":2,"outputTokens":9,"costUSD":0.25}}}"#,
];

#[tokio::test]
async fn claude_happy_path_argv_stdin_meta_usage() {
    let dir = TestDir::new("claude-happy");
    let (fake, capture) = write_fake(&dir, "fake-claude", CLAUDE_HAPPY_LINES, None, 0);
    let config = json!({ "command": fake.to_string_lossy() });
    let mut ctx = ctx_for(dir.path(), &capture, "hello prompt");
    ctx.env
        .insert("TEST_MARKER".to_owned(), "marker-value".to_owned());
    let run_id = ctx.run_id.to_string();

    let (result, events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    let cap = read_capture(&capture);

    assert_eq!(
        argv_of(&cap),
        ["--print", "--output-format", "stream-json", "--verbose"],
        "default claude argv"
    );
    assert_eq!(cap["stdin"], json!("hello prompt"), "prompt on stdin");
    assert_eq!(
        cap["cwd"],
        json!(dir.path().to_string_lossy()),
        "child cwd is ctx cwd"
    );
    let env = &cap["env"];
    assert_eq!(env["PAPERCLIP_RUN_ID"], json!(run_id));
    assert_eq!(env["TEST_MARKER"], json!("marker-value"));
    assert_eq!(env["PATH"], json!("/usr/bin:/bin"));
    assert!(
        env.get("HOME").is_none(),
        "server env must not leak into child: {env}"
    );

    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::Spawn { pid } if *pid > 0)),
        "expected Spawn event, got {events:?}"
    );
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("claude_local"));
    assert_eq!(metas[0]["sessionId"], json!("sess-abc"));
    assert_eq!(metas[0]["model"], json!("claude-opus-5-5"));
    let usages = usages(&events);
    assert_eq!(usages.len(), 1, "exactly one Usage: {usages:?}");
    let usage = usages[0];
    assert_eq!(usage["provider"], json!("anthropic"));
    assert_eq!(usage["model"], json!("claude-opus-5-5"));
    assert_eq!(
        usage["inputTokens"],
        json!(25),
        "20 input + 5 cache creation"
    );
    assert_eq!(usage["cacheReadInputTokens"], json!(2));
    assert_eq!(usage["outputTokens"], json!(9));
    assert_eq!(usage["costUsd"], json!(0.25));
    assert_eq!(usage["amountSubCents"], json!(250_000_000));
    assert_eq!(usage["complete"], json!(true));
}

#[tokio::test]
async fn claude_loaded_argv_resume_gate() {
    let dir = TestDir::new("claude-loaded");
    let (fake, capture) = write_fake(&dir, "fake-claude", CLAUDE_HAPPY_LINES, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "model": "claude-opus-5-5",
        "effort": "high",
        "chrome": true,
        "maxTurnsPerRun": 3,
        "managedAiConnection": true,
        "dangerouslySkipPermissions": true,
        "sessionId": "sess-1",
        "extraArgs": ["--foo", "bar"],
    });
    let ctx = ctx_for(dir.path(), &capture, "loaded prompt");
    let (result, _events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let cap = read_capture(&capture);
    assert_eq!(
        argv_of(&cap),
        [
            "--print",
            "--output-format",
            "stream-json",
            "--verbose",
            "--setting-sources",
            "user",
            "--resume",
            "sess-1",
            "--dangerously-skip-permissions",
            "--chrome",
            "--model",
            "claude-opus-5-5",
            "--effort",
            "high",
            "--max-turns",
            "3",
            "--foo",
            "bar",
        ],
        "fully-loaded claude argv exact order"
    );
    assert_eq!(cap["stdin"], json!("loaded prompt"));
}

#[tokio::test]
async fn claude_parser_error_exit_zero_and_nonzero_exit_passthrough() {
    let dir = TestDir::new("claude-errors");
    // 401 result with exit 0: parser error wins, exit code preserved.
    let (fake, capture) = write_fake(
        &dir,
        "fake-claude-401",
        &[
            r#"{"type":"result","is_error":true,"api_error_status":401,"result":"Unauthorized","session_id":"s1"}"#,
        ],
        None,
        0,
    );
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(
        result.error.as_deref(),
        Some("Claude run failed: Unauthorized"),
        "result: {result:?}"
    );

    // Non-zero exit with stderr and no parser error: exit-code error.
    let (fake3, capture3) = write_fake(&dir, "fake-claude-exit3", &[], Some("oops-message"), 3);
    let config3 = json!({ "command": fake3.to_string_lossy() });
    let ctx3 = ctx_for(dir.path(), &capture3, "prompt");
    let (result3, _events3) = run_via_registry("claude_local", config3, &ctx3)
        .await
        .expect("claude execute");
    assert_eq!(result3.exit_code, Some(3), "result: {result3:?}");
    assert_eq!(
        result3.error.as_deref(),
        Some("exit code 3"),
        "result: {result3:?}"
    );
    assert!(
        result3.stderr_tail.contains("oops-message"),
        "stderr tail: {:?}",
        result3.stderr_tail
    );
    assert!(result3.stdout_tail.len() <= 8192 && result3.stderr_tail.len() <= 8192);
}

const CODEX_HAPPY_LINES: &[&str] = &[
    r#"{"type":"thread.started","thread_id":"thr-123"}"#,
    r#"{"type":"turn.started"}"#,
    r#"{"type":"item.completed","item":{"type":"agent_message","text":"done"}}"#,
    r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}}"#,
];

#[tokio::test]
async fn codex_happy_path_default_argv_usage_meta() {
    let dir = TestDir::new("codex-happy");
    let (fake, capture) = write_fake(&dir, "fake-codex", CODEX_HAPPY_LINES, None, 0);
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "codex prompt");
    let (result, events) = run_via_registry("codex_local", config, &ctx)
        .await
        .expect("codex execute");
    let cap = read_capture(&capture);
    assert_eq!(
        argv_of(&cap),
        [
            "exec",
            "--json",
            "-c",
            "features.shell_snapshot=false",
            "-c",
            "shell_environment_policy.inherit=all",
            "-c",
            "shell_environment_policy.include_only=[\"FAKE_CAPTURE\",\"PAPERCLIP_AGENT_ID\",\"PAPERCLIP_COMPANY_ID\",\"PAPERCLIP_RUN_ID\",\"PATH\"]",
            "-c",
            "sandbox_mode=\"workspace-write\"",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "-",
        ],
        "default codex argv (keys sorted, no env values)"
    );
    assert_eq!(
        cap["stdin"],
        json!("codex prompt"),
        "prompt via stdin '-' mode"
    );
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("codex_local"));
    assert_eq!(metas[0]["sessionId"], json!("thr-123"));
    let usages = usages(&events);
    assert_eq!(usages.len(), 1, "exactly one Usage: {usages:?}");
    let usage = usages[0];
    assert_eq!(usage["provider"], json!("openai"));
    assert_eq!(usage["inputTokens"], json!(70), "100 input - 30 cached");
    assert_eq!(usage["cachedInputTokens"], json!(30));
    assert_eq!(usage["outputTokens"], json!(20));
    assert_eq!(usage["costUsd"], Value::Null, "codex is unpriced");
    assert!(usage.get("amountSubCents").is_none());
    assert_eq!(usage["complete"], json!(true));
}

#[tokio::test]
async fn codex_gate_search_alias_and_resume_argv() {
    let dir = TestDir::new("codex-gate");
    let (fake, capture) = write_fake(&dir, "fake-codex", CODEX_HAPPY_LINES, None, 0);
    // Gate on + search + model alias: --search pinned before exec,
    // bypass flag present, sandbox -c pair absent, gpt-5.6 normalized.
    let config = json!({
        "command": fake.to_string_lossy(),
        "dangerouslyBypassApprovalsAndSandbox": true,
        "search": true,
        "model": "gpt-5.6",
    });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("codex_local", config, &ctx)
        .await
        .expect("codex execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let argv = argv_of(&read_capture(&capture));
    assert_eq!(&argv[..3], ["--search", "exec", "--json"], "argv: {argv:?}");
    assert!(
        argv.contains(&"--dangerously-bypass-approvals-and-sandbox".to_owned()),
        "argv: {argv:?}"
    );
    assert!(
        !argv.iter().any(|a| a.contains("sandbox_mode")),
        "gate on suppresses sandbox pair: {argv:?}"
    );
    assert!(
        argv.windows(2).any(|w| w == ["--model", "gpt-5.6-sol"]),
        "gpt-5.6 alias normalized: {argv:?}"
    );
    assert_eq!(argv.last().map(String::as_str), Some("-"));

    // Resume: argv ends with resume <id> -.
    let (fake2, capture2) = write_fake(&dir, "fake-codex-resume", CODEX_HAPPY_LINES, None, 0);
    let config2 = json!({
        "command": fake2.to_string_lossy(),
        "sessionId": "thr-9",
        "networkAccess": false,
    });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("codex_local", config2, &ctx2)
        .await
        .expect("codex resume execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    let argv2 = argv_of(&read_capture(&capture2));
    assert_eq!(
        &argv2[argv2.len() - 3..],
        ["resume", "thr-9", "-"],
        "resume argv tail: {argv2:?}"
    );
    assert!(
        argv2
            .iter()
            .any(|a| a == "sandbox_workspace_write.network_access=false"),
        "networkAccess false pinned: {argv2:?}"
    );
}

#[tokio::test]
async fn codex_harness_crash_and_parser_error() {
    let dir = TestDir::new("codex-errors");
    // Protocol events, exit 1, no terminal event: harness-crash error.
    let (fake, capture) = write_fake(
        &dir,
        "fake-codex-crash",
        &[
            r#"{"type":"thread.started","thread_id":"t1"}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"hi"}}"#,
        ],
        None,
        1,
    );
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("codex_local", config, &ctx)
        .await
        .expect("codex execute");
    assert_eq!(result.exit_code, Some(1), "result: {result:?}");
    assert_eq!(
        result.error.as_deref(),
        Some("codex exited without terminal event (exit code 1)"),
        "result: {result:?}"
    );

    // Terminal error line with exit 0: parser error, exit preserved.
    let (fake2, capture2) = write_fake(
        &dir,
        "fake-codex-err",
        &[r#"{"type":"error","message":"boom"}"#],
        None,
        0,
    );
    let config2 = json!({ "command": fake2.to_string_lossy() });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("codex_local", config2, &ctx2)
        .await
        .expect("codex execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    assert_eq!(
        result2.error.as_deref(),
        Some("boom"),
        "result: {result2:?}"
    );
}

const GEMINI_HAPPY_LINES: &[&str] = &[
    r#"{"type":"init","session_id":"session-abc","model":"auto-gemini-3"}"#,
    r#"{"type":"message","role":"user","content":"Respond with hello."}"#,
    r#"{"type":"message","role":"assistant","content":"hello.","delta":true}"#,
    r#"{"type":"result","status":"success","stats":{"total_tokens":9468,"input_tokens":9095,"output_tokens":29,"cached":8132,"duration_ms":4616}}"#,
];

#[tokio::test]
async fn gemini_happy_path_prompt_argv_usage() {
    let dir = TestDir::new("gemini-happy");
    let (fake, capture) = write_fake(&dir, "fake-gemini", GEMINI_HAPPY_LINES, None, 0);
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "say hello");
    let (result, events) = run_via_registry("gemini_local", config, &ctx)
        .await
        .expect("gemini execute");
    let cap = read_capture(&capture);
    // Gemini is the argv-prompt exception: prompt is the last argv pair
    // and stdin stays empty. Default model `auto` omits --model.
    assert_eq!(
        argv_of(&cap),
        [
            "--output-format",
            "stream-json",
            "--sandbox=none",
            "--prompt",
            "say hello",
        ],
        "default gemini argv"
    );
    assert_eq!(cap["stdin"], json!(""), "gemini stdin stays empty");
    assert_eq!(cap["env"]["NO_BROWSER"], json!("1"));
    assert_eq!(cap["env"]["COLORTERM"], json!("truecolor"));
    assert!(cap["env"].get("GEMINI_CLI_TRUST_WORKSPACE").is_none());
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("gemini_local"));
    assert_eq!(metas[0]["sessionId"], json!("session-abc"));
    assert!(metas[0].get("model").is_none(), "auto model not emitted");
    let usages = usages(&events);
    assert_eq!(usages.len(), 1, "exactly one Usage: {usages:?}");
    let usage = usages[0];
    assert_eq!(usage["provider"], json!("google"));
    assert_eq!(usage["inputTokens"], json!(963));
    assert_eq!(usage["cachedInputTokens"], json!(8132));
    assert_eq!(usage["outputTokens"], json!(373));
    assert_eq!(usage["costUsd"], Value::Null);
    assert!(usage.get("amountSubCents").is_none());
    assert_eq!(usage["complete"], json!(true));
}

#[tokio::test]
async fn gemini_explicit_model_sandbox_gate_cost() {
    let dir = TestDir::new("gemini-loaded");
    let lines: &[&str] = &[
        r#"{"type":"message","role":"assistant","content":"done"}"#,
        r#"{"type":"result","status":"success","session_id":"gem-sess-1","total_cost_usd":0.5,"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":80,"candidatesTokenCount":10,"thoughtsTokenCount":5,"toolUsePromptTokenCount":7,"totalTokenCount":115}}"#,
    ];
    let (fake, capture) = write_fake(&dir, "fake-gemini", lines, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "model": "gemini-2.5-pro",
        "sandbox": true,
        "dangerouslySkipPermissions": true,
    });
    let ctx = ctx_for(dir.path(), &capture, "loaded prompt");
    let (result, events) = run_via_registry("gemini_local", config, &ctx)
        .await
        .expect("gemini execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let cap = read_capture(&capture);
    let argv = argv_of(&cap);
    assert!(
        argv.windows(2).any(|w| w == ["--model", "gemini-2.5-pro"]),
        "argv: {argv:?}"
    );
    assert!(
        argv.windows(2).any(|w| w == ["--approval-mode", "yolo"]),
        "gate on emits yolo approval: {argv:?}"
    );
    assert!(argv.contains(&"--sandbox".to_owned()), "argv: {argv:?}");
    assert!(
        !argv.contains(&"--sandbox=none".to_owned()),
        "argv: {argv:?}"
    );
    assert_eq!(
        &argv[argv.len() - 2..],
        ["--prompt", "loaded prompt"],
        "prompt pair last: {argv:?}"
    );
    assert_eq!(cap["env"]["GEMINI_CLI_TRUST_WORKSPACE"], json!("true"));
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["sessionId"], json!("gem-sess-1"));
    assert_eq!(metas[0]["model"], json!("gemini-2.5-pro"));
    assert_eq!(metas[0]["toolUsePromptTokenCount"], json!(7));
    let usages = usages(&events);
    assert_eq!(usages.len(), 1, "exactly one Usage: {usages:?}");
    let usage = usages[0];
    assert_eq!(
        usage["inputTokens"],
        json!(20),
        "100 - 80 cached, tool-use excluded"
    );
    assert_eq!(usage["cachedInputTokens"], json!(80));
    assert_eq!(
        usage["outputTokens"],
        json!(15),
        "10 candidates + 5 thoughts"
    );
    assert_eq!(usage["costUsd"], json!(0.5));
    assert_eq!(usage["amountSubCents"], json!(500_000_000));
}

#[tokio::test]
async fn gemini_exit53_is_turn_limit_error() {
    let dir = TestDir::new("gemini-exit53");
    let (fake, capture) = write_fake(
        &dir,
        "fake-gemini",
        &[
            r#"{"type":"message","role":"assistant","content":"partial"}"#,
            r#"{"type":"result","status":"success"}"#,
        ],
        None,
        53,
    );
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("gemini_local", config, &ctx)
        .await
        .expect("gemini execute");
    assert_eq!(result.exit_code, Some(53), "result: {result:?}");
    assert_eq!(
        result.error.as_deref(),
        Some("gemini turn limit reached"),
        "result: {result:?}"
    );
}

const OPENCODE_HAPPY_LINES: &[&str] = &[
    r#"{"type":"text","sessionID":"ses_abc","part":{"messageID":"msg_1","text":"final answer"}}"#,
    r#"{"type":"step_finish","sessionID":"ses_abc","part":{"messageID":"msg_1","reason":"stop","cost":0.0025,"tokens":{"input":120,"output":40,"reasoning":10,"cache":{"read":20,"write":0}}}}"#,
];

#[tokio::test]
async fn opencode_happy_path_argv_usage_no_runtime_config() {
    let dir = TestDir::new("opencode-happy");
    let (fake, capture) = write_fake(&dir, "fake-opencode", OPENCODE_HAPPY_LINES, None, 0);
    let config = json!({ "command": fake.to_string_lossy() });
    let ctx = ctx_for(dir.path(), &capture, "opencode prompt");
    let (result, events) = run_via_registry("opencode_local", config, &ctx)
        .await
        .expect("opencode execute");
    let cap = read_capture(&capture);
    assert_eq!(
        argv_of(&cap),
        [
            "run",
            "--format",
            "json",
            "--model",
            "openai/gpt-5.2-codex",
            "--dir",
            &dir.path().to_string_lossy(),
        ],
        "default opencode argv"
    );
    assert_eq!(
        cap["stdin"],
        json!("opencode prompt"),
        "prompt on stdin only"
    );
    assert_eq!(cap["env"]["OPENCODE_DISABLE_PROJECT_CONFIG"], json!("true"));
    assert!(
        cap["env"].get("OPENCODE_CONFIG_DIR").is_none(),
        "gate off sets no config dir: {cap:?}"
    );
    assert!(
        !dir.path().join(".paperclip-opencode").exists(),
        "gate off writes no runtime config"
    );
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("opencode_local"));
    assert_eq!(metas[0]["sessionId"], json!("ses_abc"));
    assert_eq!(metas[0]["model"], json!("openai/gpt-5.2-codex"));
    let usages = usages(&events);
    assert_eq!(usages.len(), 1, "exactly one Usage: {usages:?}");
    let usage = usages[0];
    assert_eq!(usage["provider"], json!("openai"));
    assert_eq!(usage["inputTokens"], json!(120));
    assert_eq!(usage["cachedInputTokens"], json!(20));
    assert_eq!(usage["outputTokens"], json!(50), "40 output + 10 reasoning");
    assert_eq!(usage["reasoningTokens"], json!(10));
    assert_eq!(usage["costUsd"], json!(0.0025));
    assert_eq!(usage["amountSubCents"], json!(2_500_000));
    assert_eq!(usage["complete"], json!(true));
}

#[tokio::test]
async fn opencode_gate_on_runtime_config_and_dir_suppression() {
    let dir = TestDir::new("opencode-gate");
    let (fake, capture) = write_fake(&dir, "fake-opencode", OPENCODE_HAPPY_LINES, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "dangerouslySkipPermissions": true,
        "sessionId": "ses_9",
    });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("opencode_local", config, &ctx)
        .await
        .expect("opencode execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let cap = read_capture(&capture);
    let argv = argv_of(&cap);
    assert!(
        argv.windows(2).any(|w| w == ["--session", "ses_9"]),
        "argv: {argv:?}"
    );
    let config_dir = dir.path().join(".paperclip-opencode");
    assert_eq!(
        cap["env"]["OPENCODE_CONFIG_DIR"],
        json!(config_dir.to_string_lossy()),
        "gate on exposes prepared config dir"
    );
    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(config_dir.join("opencode.json")).unwrap())
            .expect("runtime config is valid JSON");
    assert_eq!(written["permission"], json!("allow"));

    // Operator --dir in extraArgs suppresses the adapter --dir pair.
    let (fake2, capture2) = write_fake(&dir, "fake-opencode-dir", OPENCODE_HAPPY_LINES, None, 0);
    let config2 = json!({
        "command": fake2.to_string_lossy(),
        "extraArgs": ["--dir", "/elsewhere"],
    });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("opencode_local", config2, &ctx2)
        .await
        .expect("opencode execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    let argv2 = argv_of(&read_capture(&capture2));
    assert_eq!(
        argv2.iter().filter(|a| *a == "--dir").count(),
        1,
        "only the operator --dir: {argv2:?}"
    );
    assert!(
        argv2.windows(2).any(|w| w == ["--dir", "/elsewhere"]),
        "argv: {argv2:?}"
    );
    assert!(
        !argv2.contains(&dir.path().to_string_lossy().to_string()),
        "adapter --dir suppressed: {argv2:?}"
    );
}

const VENDOR_TYPES: [&str; 4] = [
    "claude_local",
    "codex_local",
    "gemini_local",
    "opencode_local",
];

#[tokio::test]
async fn probe_found_missing_and_missing_binary_execute_all_vendors() {
    let dir = TestDir::new("probe");
    let (fake, capture) = write_fake(&dir, "fake-any", &[], None, 0);
    let registry = Registry::new();
    for type_id in VENDOR_TYPES {
        // Probe found: resolves the absolute fake path, spawns nothing.
        let adapter = registry
            .from_config(type_id, json!({ "command": fake.to_string_lossy() }))
            .expect("build adapter");
        assert_eq!(adapter.type_id(), type_id);
        let ctx = ctx_for(dir.path(), &capture, "prompt");
        let probe = adapter.probe(&ctx).await.expect("probe found");
        assert!(
            probe.message.contains("found"),
            "{type_id} probe message: {}",
            probe.message
        );
        assert!(
            !capture.exists(),
            "{type_id} probe must spawn nothing (capture absent)"
        );

        // Probe missing: nonsense bare name -> AdapterError::Probe.
        let missing = registry
            .from_config(
                type_id,
                json!({ "command": "definitely-missing-binary-xyz" }),
            )
            .expect("build adapter");
        let err = missing.probe(&ctx).await.unwrap_err();
        assert!(
            matches!(err, AdapterError::Probe(_)),
            "{type_id} probe missing expected Probe error, got: {err:?}"
        );

        // Execute with a missing binary -> AdapterError::Spawn.
        let (tx, collector) = collect_events();
        let err = missing.execute(&ctx, tx).await.unwrap_err();
        let _ = finish_events(collector).await;
        assert!(
            matches!(err, AdapterError::Spawn(_)),
            "{type_id} execute missing expected Spawn error, got: {err:?}"
        );
        assert!(!capture.exists(), "{type_id} missing binary never ran");
    }
}

#[tokio::test]
async fn config_validation_denylist_and_empty_command_never_spawn() {
    let dir = TestDir::new("validation");
    let (fake, capture) = write_fake(&dir, "fake-any", &[], None, 0);
    let registry = Registry::new();
    let fake_str = fake.to_string_lossy().to_string();

    // Wrong-type / invalid known config keys are Config errors at build.
    for type_id in VENDOR_TYPES {
        for bad in [
            json!({ "command": fake_str, "model": 3 }),
            json!({ "command": fake_str, "sessionId": "bad id" }),
            json!({ "command": fake_str, "extraArgs": [1] }),
            json!({ "command": fake_str, "dangerouslySkipPermissions": 1 }),
        ] {
            let err = match registry.from_config(type_id, bad.clone()) {
                Ok(_) => panic!("{type_id} bad config {bad} unexpectedly accepted"),
                Err(err) => err,
            };
            assert!(
                matches!(err, AdapterError::Config(_)),
                "{type_id} bad config {bad} expected Config, got: {err:?}"
            );
        }
    }
    // Vendor-specific validation.
    for (type_id, bad) in [
        ("opencode_local", json!({ "model": "noslash" })),
        ("gemini_local", json!({ "model": "with space" })),
        ("claude_local", json!({ "effort": "banana" })),
    ] {
        match registry.from_config(type_id, bad.clone()) {
            Ok(_) => panic!("{type_id} bad config {bad} unexpectedly accepted"),
            Err(err) => assert!(
                matches!(err, AdapterError::Config(_)),
                "{type_id} bad config {bad} expected Config, got: {err:?}"
            ),
        }
    }

    // Bypass denylist with the gate off: Config error (at build or
    // execute), and the fake is never spawned.
    let denylist_cases: [(&str, Value); 4] = [
        (
            "claude_local",
            json!({ "extraArgs": ["--dangerously-skip-permissions"] }),
        ),
        (
            "codex_local",
            json!({ "extraArgs": ["--dangerously-bypass-approvals-and-sandbox"] }),
        ),
        ("gemini_local", json!({ "extraArgs": ["--yolo"] })),
        ("opencode_local", json!({ "extraArgs": ["--yolo"] })),
    ];
    for (type_id, extra) in denylist_cases {
        let mut config = extra;
        config
            .as_object_mut()
            .expect("config object")
            .insert("command".to_owned(), json!(fake_str));
        let ctx = ctx_for(dir.path(), &capture, "prompt");
        match registry.from_config(type_id, config) {
            Err(err) => assert!(
                matches!(err, AdapterError::Config(_)),
                "{type_id} denylist at build expected Config, got: {err:?}"
            ),
            Ok(adapter) => {
                let (tx, collector) = collect_events();
                let err = adapter.execute(&ctx, tx).await.unwrap_err();
                let _ = finish_events(collector).await;
                assert!(
                    matches!(err, AdapterError::Config(_)),
                    "{type_id} denylist at execute expected Config, got: {err:?}"
                );
            }
        }
        assert!(
            !capture.exists(),
            "{type_id} denylist must never spawn the fake"
        );
    }

    // Empty command: allowed at build, Config at execute.
    for type_id in VENDOR_TYPES {
        let adapter = registry
            .from_config(type_id, json!({ "command": "  " }))
            .unwrap_or_else(|e| panic!("{type_id} empty command at new must be Ok, got: {e:?}"));
        let ctx = ctx_for(dir.path(), &capture, "prompt");
        let (tx, collector) = collect_events();
        let err = adapter.execute(&ctx, tx).await.unwrap_err();
        let _ = finish_events(collector).await;
        assert!(
            matches!(err, AdapterError::Config(_)),
            "{type_id} empty command at execute expected Config, got: {err:?}"
        );
    }
    assert!(!capture.exists(), "no validation case may spawn the fake");
}

#[tokio::test]
async fn bypass_token_deduped_when_gate_on() {
    let dir = TestDir::new("dedupe");
    // Claude: gate on + flag also in extraArgs -> exactly one occurrence.
    let (fake, capture) = write_fake(
        &dir,
        "fake-claude",
        &[
            r#"{"type":"result","is_error":false,"session_id":"s1","total_cost_usd":0.1,"usage":{"input_tokens":1,"output_tokens":1}}"#,
        ],
        None,
        0,
    );
    let config = json!({
        "command": fake.to_string_lossy(),
        "dangerouslySkipPermissions": true,
        "extraArgs": ["--dangerously-skip-permissions"],
    });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let argv = argv_of(&read_capture(&capture));
    assert_eq!(
        argv.iter()
            .filter(|a| *a == "--dangerously-skip-permissions")
            .count(),
        1,
        "bypass flag exactly once: {argv:?}"
    );

    // Codex: same pin for its bypass flag.
    let (fake2, capture2) = write_fake(&dir, "fake-codex", CODEX_HAPPY_LINES, None, 0);
    let config2 = json!({
        "command": fake2.to_string_lossy(),
        "dangerouslyBypassApprovalsAndSandbox": true,
        "extraArgs": ["--dangerously-bypass-approvals-and-sandbox"],
    });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("codex_local", config2, &ctx2)
        .await
        .expect("codex execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    let argv2 = argv_of(&read_capture(&capture2));
    assert_eq!(
        argv2
            .iter()
            .filter(|a| *a == "--dangerously-bypass-approvals-and-sandbox")
            .count(),
        1,
        "bypass flag exactly once: {argv2:?}"
    );
}

#[tokio::test]
async fn timeout_settles_fast() {
    let dir = TestDir::new("timeout");
    let (fake, capture) = write_sleep_fake(&dir, "fake-sleep");
    let config = json!({
        "command": fake.to_string_lossy(),
        "timeoutSec": 1,
        "graceSec": 0.5,
    });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let start = Instant::now();
    let (result, _events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    let elapsed = start.elapsed();
    assert!(result.timed_out, "result: {result:?}");
    assert!(
        result.error.as_deref().unwrap_or("").contains("timed out"),
        "result: {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "timeout settle took too long: {elapsed:?}"
    );
}

#[tokio::test]
async fn cancellation_settles_fast() {
    let dir = TestDir::new("cancel");
    let (fake, capture) = write_sleep_fake(&dir, "fake-sleep");
    let config = json!({
        "command": fake.to_string_lossy(),
        "graceSec": 0.5,
    });
    let mut ctx = ctx_for(dir.path(), &capture, "prompt");
    ctx.timeout = Duration::from_secs(60);
    let token = ctx.cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        token.cancel();
    });
    let start = Instant::now();
    let (result, _events) = run_via_registry("codex_local", config, &ctx)
        .await
        .expect("codex execute");
    let elapsed = start.elapsed();
    assert!(!result.timed_out, "result: {result:?}");
    assert!(
        result.error.as_deref().unwrap_or("").contains("cancelled"),
        "result: {result:?}"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "cancel settle took too long: {elapsed:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn timeout_kills_setsid_grandchild() {
    let dir = TestDir::new("setsid");
    let (fake, capture) = write_setsid_fake(&dir, "fake-setsid");
    let pid_file = dir.path().join("grandchild.pid");
    let config = json!({
        "command": fake.to_string_lossy(),
        "timeoutSec": 1,
        "graceSec": 0.5,
    });
    let mut ctx = ctx_for(dir.path(), &capture, "prompt");
    ctx.env.insert(
        "GRANDCHILD_PID_FILE".to_owned(),
        pid_file.to_string_lossy().into_owned(),
    );
    let (result, _events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    assert!(result.timed_out, "result: {result:?}");
    let grandchild: u32 = std::fs::read_to_string(&pid_file)
        .expect("grandchild pid file written")
        .trim()
        .parse()
        .expect("grandchild pid parses");
    // The setsid grandchild is outside the child's process group, so
    // only the descendant sweep can kill it. Poll briefly for reaping.
    let proc_dir = PathBuf::from(format!("/proc/{grandchild}"));
    let deadline = Instant::now() + Duration::from_secs(3);
    while proc_dir.exists() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if proc_dir.exists() {
        let _ = std::process::Command::new("kill")
            .args(["-9", &grandchild.to_string()])
            .status();
        panic!("setsid grandchild {grandchild} survived timeout settle");
    }
}

#[tokio::test]
async fn split_secret_redacted_on_stdout_and_stderr() {
    let dir = TestDir::new("redaction");
    let fake = write_split_secret_fake(&dir, "fake-split");
    let capture = dir.path().join("unused-capture.json");
    let config = json!({ "command": fake.to_string_lossy() });
    let mut ctx = ctx_for(dir.path(), &capture, "prompt");
    ctx.env.insert(
        "SPLIT_SECRET".to_owned(),
        "split-secret-value-1234".to_owned(),
    );
    let (result, events) = run_via_registry("claude_local", config, &ctx)
        .await
        .expect("claude execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    for (label, tail) in [
        ("stdout", &result.stdout_tail),
        ("stderr", &result.stderr_tail),
    ] {
        assert!(
            !tail.contains("split-secret-value-1234"),
            "{label} tail leaked secret: {tail:?}"
        );
        assert!(
            tail.contains("***"),
            "{label} tail expected redaction: {tail:?}"
        );
    }
    for ev in &events {
        if let AdapterEvent::Log { chunk, .. } = ev {
            assert!(
                !chunk.contains("split-secret-value-1234"),
                "log chunk leaked secret: {chunk:?}"
            );
        }
    }
}
