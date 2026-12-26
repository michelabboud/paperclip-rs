//! Fake-executable integration tests for the Phase-2 vendor CLI
//! adapters and the four Phase-3 local adapters (`cursor`,
//! `grok_local`, `kimi_local`, `pi_local`; contracts
//! `docs/plans/2026-12-09-phase2-vendor-adapter-contract.md` section 11
//! and `docs/plans/2026-12-09-phase3-contract.md` sections 6-9, 15).
//! Every test spawns a python3 fake written into a fresh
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

const VENDOR_TYPES: [&str; 8] = [
    "claude_local",
    "codex_local",
    "gemini_local",
    "opencode_local",
    "cursor",
    "grok_local",
    "kimi_local",
    "pi_local",
];

#[tokio::test]
async fn probe_found_missing_and_missing_binary_execute_all_vendors() {
    let dir = TestDir::new("probe");
    let (fake, capture) = write_fake(&dir, "fake-any", &[], None, 0);
    // Grok's probe is the one deliberate exception (phase 6
    // contract section 4.3): it spawns a bounded `--version`
    // against a unified-shaped fake instead of spawning nothing.
    let (grok_fake, grok_capture) = write_grok_fake(&dir, "fake-grok-probe", &[], 0);
    let registry = Registry::new();
    for type_id in VENDOR_TYPES {
        let (command_path, capture) = if type_id == "grok_local" {
            (&grok_fake, &grok_capture)
        } else {
            (&fake, &capture)
        };
        // Probe found: resolves the absolute fake path. Every type
        // except grok_local spawns nothing (no capture); grok_local
        // runs only `--version`, which writes no capture either.
        let adapter = registry
            .from_config(
                type_id,
                json!({ "command": command_path.to_string_lossy() }),
            )
            .expect("build adapter");
        assert_eq!(adapter.type_id(), type_id);
        let ctx = ctx_for(dir.path(), capture, "prompt");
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
        ("cursor", json!({ "mode": "edit" })),
        ("grok_local", json!({ "maxTurns": -1 })),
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
    let denylist_cases: [(&str, Value); 8] = [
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
        ("cursor", json!({ "extraArgs": ["--yolo"] })),
        ("grok_local", json!({ "extraArgs": ["--always-approve"] })),
        ("kimi_local", json!({ "extraArgs": ["--yolo"] })),
        ("pi_local", json!({ "extraArgs": ["--yolo"] })),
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

// ---------------------------------------------------------------------------
// Phase 3 local adapters (contract sections 6-9): fake-executable
// happy/error runs via the registry, canned upstream-shaped JSONL.
// ---------------------------------------------------------------------------

const CURSOR_HAPPY_LINES: &[&str] = &[
    r#"{"type":"system","subtype":"init","session_id":"sess-9"}"#,
    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
    r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","usage":{"input_tokens":100,"output_tokens":20,"cached_input_tokens":30},"total_cost_usd":0.42}"#,
];

#[tokio::test]
async fn cursor_happy_path_argv_stdin_meta_usage_and_parser_error() {
    let dir = TestDir::new("cursor-happy");
    let (fake, capture) = write_fake(&dir, "fake-cursor", CURSOR_HAPPY_LINES, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "model": "gpt-5.6-sol",
        "mode": "plan",
        "sessionId": "sess-1",
        "extraArgs": ["--force"],
    });
    let mut ctx = ctx_for(dir.path(), &capture, "cursor prompt");
    ctx.env
        .insert("TEST_MARKER".to_owned(), "marker-value".to_owned());
    let (result, events) = run_via_registry("cursor", config, &ctx)
        .await
        .expect("cursor execute");
    let cap = read_capture(&capture);
    let cwd_s = dir.path().to_string_lossy().to_string();
    assert_eq!(
        argv_of(&cap),
        [
            "-p",
            "--output-format",
            "stream-json",
            "--workspace",
            cwd_s.as_str(),
            "--resume",
            "sess-1",
            "--model",
            "gpt-5.6-sol",
            "--mode",
            "plan",
            "--force",
        ],
        "fully-loaded cursor argv (prompt never in argv)"
    );
    assert_eq!(cap["stdin"], json!("cursor prompt"), "prompt on stdin");
    assert_eq!(cap["env"]["TEST_MARKER"], json!("marker-value"));
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("cursor"));
    assert_eq!(metas[0]["sessionId"], json!("sess-9"));
    assert_eq!(metas[0]["mode"], json!("plan"));
    let usage = usages(&events);
    assert_eq!(usage.len(), 1, "exactly one Usage: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("cursor"));
    assert_eq!(usage[0]["model"], json!("gpt-5.6-sol"));
    assert_eq!(usage[0]["inputTokens"], json!(100));
    assert_eq!(usage[0]["outputTokens"], json!(20));
    assert_eq!(usage[0]["cachedInputTokens"], json!(30));
    assert_eq!(usage[0]["costUsd"], json!(0.42));
    assert_eq!(usage[0]["amountSubCents"], json!(420_000_000));
    assert_eq!(usage[0]["complete"], json!(true));

    // Parser error with exit 0: error text wins, exit code preserved.
    let (fake2, capture2) = write_fake(
        &dir,
        "fake-cursor-err",
        &[r#"{"type":"result","is_error":true,"result":"cursor boom"}"#],
        None,
        0,
    );
    let config2 = json!({ "command": fake2.to_string_lossy() });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("cursor", config2, &ctx2)
        .await
        .expect("cursor execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    assert_eq!(
        result2.error.as_deref(),
        Some("cursor boom"),
        "result: {result2:?}"
    );
}

/// Exact `--version` output of the installed unified binary
/// (forensics, read-only inspection; tests never run the real one).
const GROK_VERSION_LINE: &str = "grok 2.0.15 (f5c6f2a85b5a, public 1.0.106) [unified]";

const GROK_HAPPY_LINES: &[&str] = &[
    r#"{"type":"system","subtype":"init","sessionId":"sess-7"}"#,
    r#"{"type":"thinking","thinking":"planning"}"#,
    r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
    r#"{"type":"result","subtype":"success","sessionId":"sess-7","requestId":"req-3","stopReason":"end_turn","usage":{"input_tokens":120,"output_tokens":25,"cache_read_input_tokens":40},"total_cost_usd":0.09}"#,
];

/// Fake replicating the unified grok binary's argv/output shapes:
/// `--version` prints the unified line and exits 0 (no capture);
/// any other invocation captures argv/cwd/stdin/env like
/// [`write_fake`], emits `lines`, and exits `exit_code`.
fn write_grok_fake(
    dir: &TestDir,
    name: &str,
    lines: &[&str],
    exit_code: i32,
) -> (PathBuf, PathBuf) {
    let script_path = dir.path().join(name);
    let capture_path = dir.path().join(format!("{name}.capture.json"));
    let lines_json = serde_json::to_string(&lines).unwrap();
    let script = format!(
        "#!{}\n\
import json, os, sys\n\
if sys.argv[1:] == [\"--version\"]:\n    print({GROK_VERSION_LINE:?})\n    sys.exit(0)\n\
stdin_data = sys.stdin.read()\n\
capture = {{\"argv\": sys.argv[1:], \"cwd\": os.getcwd(), \"stdin\": stdin_data, \"env\": dict(os.environ)}}\n\
with open(os.environ[\"FAKE_CAPTURE\"], \"w\") as fh:\n    json.dump(capture, fh)\n\
for line in {lines_json}:\n    print(line, flush=True)\n\
sys.exit({exit_code})\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    (script_path, capture_path)
}

/// Fake grok answering `--version` with a legacy (non-unified)
/// line, for the probe-rejection test.
fn write_grok_legacy_fake(dir: &TestDir, name: &str) -> PathBuf {
    let script_path = dir.path().join(name);
    let script = format!(
        "#!{}\n\
import sys\n\
if sys.argv[1:] == [\"--version\"]:\n    print(\"grok 1.0.100 (abc1234)\")\n    sys.exit(0)\n\
sys.exit(0)\n",
        python3_path().display()
    );
    write_executable(&script_path, &script);
    script_path
}

#[tokio::test]
async fn grok_happy_path_prompt_argv_meta_usage_and_error() {
    let dir = TestDir::new("grok-happy");
    let (fake, capture) = write_grok_fake(&dir, "fake-grok", GROK_HAPPY_LINES, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "model": "grok-4",
        "reasoningEffort": "high",
        "maxTurns": 5,
        "permissionMode": "default",
        "sessionId": "sess-1",
        "extraArgs": ["--foo", "bar"],
    });
    let mut ctx = ctx_for(dir.path(), &capture, "grok prompt");
    ctx.env
        .insert("TEST_MARKER".to_owned(), "marker-value".to_owned());
    let (result, events) = run_via_registry("grok_local", config, &ctx)
        .await
        .expect("grok execute");
    let cap = read_capture(&capture);
    let cwd_s = dir.path().to_string_lossy().to_string();
    assert_eq!(
        argv_of(&cap),
        [
            "--cwd",
            cwd_s.as_str(),
            "--output-format",
            "stream-json",
            "--resume=sess-1",
            "--model",
            "grok-4",
            "--reasoning-effort",
            "high",
            "--max-turns",
            "5",
            "--permission-mode",
            "default",
            "--disable-web-search",
            "--foo",
            "bar",
            "--single=grok prompt",
        ],
        "fully-loaded grok argv (equals-form prompt last)"
    );
    assert_eq!(cap["stdin"], json!(""), "grok stdin piped closed empty");
    assert_eq!(cap["env"]["TEST_MARKER"], json!("marker-value"));
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("grok_local"));
    assert_eq!(metas[0]["sessionId"], json!("sess-7"));
    assert_eq!(metas[0]["requestId"], json!("req-3"));
    assert_eq!(metas[0]["stopReason"], json!("end_turn"));
    let usage = usages(&events);
    assert_eq!(usage.len(), 1, "exactly one Usage: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("grok"));
    assert_eq!(usage[0]["inputTokens"], json!(120));
    assert_eq!(usage[0]["outputTokens"], json!(25));
    assert_eq!(usage[0]["cachedInputTokens"], json!(40));
    assert_eq!(usage[0]["costUsd"], json!(0.09));
    assert_eq!(usage[0]["amountSubCents"], json!(90_000_000));
    assert_eq!(usage[0]["complete"], json!(true));

    // Error event with exit 0: parser error wins, exit preserved.
    let (fake2, capture2) = write_grok_fake(
        &dir,
        "fake-grok-err",
        &[
            r#"{"type":"result","sessionId":"sess-7","usage":{"input_tokens":1,"output_tokens":1}}"#,
            r#"{"type":"error","error":{"message":"boom after end"}}"#,
        ],
        0,
    );
    let config2 = json!({ "command": fake2.to_string_lossy() });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("grok_local", config2, &ctx2)
        .await
        .expect("grok execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    assert_eq!(
        result2.error.as_deref(),
        Some("boom after end"),
        "result: {result2:?}"
    );
}

#[tokio::test]
async fn grok_probe_requires_unified_version() {
    let dir = TestDir::new("grok-probe");
    let registry = Registry::new();

    // Unified fake: probe runs only `--version` (no capture file),
    // reports the parsed version in details.
    let (fake, capture) = write_grok_fake(&dir, "fake-grok-probe", GROK_HAPPY_LINES, 0);
    let adapter = registry
        .from_config("grok_local", json!({ "command": fake.to_string_lossy() }))
        .expect("build adapter");
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    // Retry only the ETXTBSY spawn race on the just-written fake
    // (same class `run_via_registry` guards; probe spawns nothing
    // else, so a retry cannot duplicate side effects).
    let mut attempt = 0;
    let probe = loop {
        attempt += 1;
        match adapter.probe(&ctx).await {
            Ok(p) => break p,
            Err(AdapterError::Probe(m)) if attempt < 3 && m.contains("Text file busy") => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(e) => panic!("unified probe: {e:?}"),
        }
    };
    assert!(probe.message.contains("found"), "probe: {}", probe.message);
    assert_eq!(probe.details["adapterType"], json!("grok_local"));
    assert_eq!(
        probe.details["version"],
        json!(GROK_VERSION_LINE),
        "details: {}",
        probe.details
    );
    assert!(
        !capture.exists(),
        "--version probe must not run a prompt (no capture)"
    );

    // Legacy fake: recognizable grok version without [unified]
    // is a loud Probe error, never ProbeOk.
    let legacy = write_grok_legacy_fake(&dir, "fake-grok-legacy");
    let legacy_capture = dir.path().join("legacy.capture.json");
    let adapter = registry
        .from_config("grok_local", json!({ "command": legacy.to_string_lossy() }))
        .expect("build adapter");
    let ctx = ctx_for(dir.path(), &legacy_capture, "prompt");
    let err = adapter.probe(&ctx).await.unwrap_err();
    assert!(
        matches!(err, AdapterError::Probe(_)),
        "legacy probe expected Probe error, got: {err:?}"
    );
}

/// Fake ACP agent for the grok ACP dispatch test (phase 7 contract
/// section 4.3): argv[1] = capture file, argv[2] = mode (`happy`
/// streams chunks + a usage checkpoint + a permission request,
/// then ends the turn). Mirrors the `acp_client.rs` fake shape.
fn write_grok_acp_fake(dir: &TestDir, name: &str) -> (PathBuf, PathBuf) {
    let script_path = dir.path().join(name);
    let capture_path = dir.path().join("grok-acp-capture.jsonl");
    let script = format!(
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
        result(mid, {"sessionId": params.get("sessionId", "sess-1")})
    elif method == "session/new":
        result(mid, {"sessionId": "sess-1"})
    elif method == "session/prompt":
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
    elif method is not None and mid is not None:
        send({"jsonrpc": "2.0", "id": mid,
              "error": {"code": -32601, "message": "unknown method"}})
"#
    );
    write_executable(&script_path, &script);
    (script_path, capture_path)
}

#[tokio::test]
async fn grok_acp_engine_through_registry_denies_streams_and_probes() {
    let dir = TestDir::new("grok-acp");
    let (fake, capture) = write_grok_acp_fake(&dir, "fake-grok-acp");
    let custom = format!("{} {} happy", fake.display(), capture.display());
    let registry = Registry::new();
    let config = json!({
        "engine": "acp",
        "acpCommand": custom,
        // CLI-only keys keep CLI validation on the ACP lane, and
        // the skip gate never auto-approves (deny-all divergence).
        "dangerouslySkipPermissions": true,
    });
    let adapter = registry
        .from_config("grok_local", config.clone())
        .expect("grok acp adapter builds");

    // Shape-only ACP probe: no spawn, engine details.
    let cap_json = dir.path().join("probe-capture.json");
    let ctx = ctx_for(dir.path(), &cap_json, "grok acp prompt");
    let probe = adapter.probe(&ctx).await.expect("acp probe ok");
    assert_eq!(probe.details["engine"], json!("acp"));
    assert_eq!(probe.details["adapterType"], json!("grok_local"));

    let (result, events) = run_via_registry("grok_local", config, &ctx)
        .await
        .expect("grok acp execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);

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
        "streamed chunks missing: {stdout_chunks:?}"
    );

    let usage = usages(&events);
    assert_eq!(usage.len(), 2, "provisional + terminal: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("grok"));
    assert_eq!(usage[0]["complete"], json!(false));
    assert_eq!(usage[1]["complete"], json!(true));

    let metas = metas(&events);
    assert!(
        metas.iter().any(
            |m| m["adapterType"] == json!("grok_local") && m["acpSessionId"] == json!("sess-1")
        ),
        "meta missing: {metas:?}"
    );

    // Wire capture: initialize -> session/new -> session/prompt,
    // permission answered cancelled (never approved) despite the
    // skip gate, prompt verbatim, mcpServers always empty.
    let text = std::fs::read_to_string(&capture).expect("acp capture");
    let lines: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();
    let methods: Vec<&str> = lines
        .iter()
        .filter_map(|l| l.get("method").and_then(Value::as_str))
        .collect();
    assert_eq!(
        methods,
        ["initialize", "session/new", "session/prompt"],
        "wire sequence"
    );
    assert_eq!(lines[1]["params"]["mcpServers"], json!([]));
    let reply = lines
        .iter()
        .find(|l| l.get("id").and_then(Value::as_u64) == Some(9001))
        .expect("permission reply captured");
    assert_eq!(reply["result"]["outcome"]["outcome"], json!("cancelled"));
    assert!(reply.get("error").is_none());

    // Invalid engine values stay loud Config errors through the
    // registry (never silent CLI fallback).
    for bad in [
        json!({ "engine": "turbo" }),
        json!({ "engine": "ACP" }),
        json!({ "engine": "acp", "acpCommand": "" }),
    ] {
        assert!(
            matches!(
                registry.from_config("grok_local", bad.clone()),
                Err(AdapterError::Config(_))
            ),
            "expected Config error for {bad}"
        );
    }
}

const KIMI_HAPPY_LINES: &[&str] = &[
    r#"{"role":"meta","type":"session.resume_hint","session_id":"sess-9","command":"kimi -r sess-9"}"#,
    r#"{"role":"assistant","content":"Let me check."}"#,
    r#"{"role":"assistant","content":"done"}"#,
];

#[tokio::test]
async fn kimi_happy_path_prompt_argv_env_meta_usage_and_error() {
    let dir = TestDir::new("kimi-happy");
    let (fake, capture) = write_fake(&dir, "fake-kimi", KIMI_HAPPY_LINES, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "engine": "cli",
        "model": "kimi-k2",
        "effort": "high",
        "sessionId": "sess-1",
        "args": ["--verbose"],
        "extraArgs": ["--foo", "bar"],
    });
    let mut ctx = ctx_for(dir.path(), &capture, "kimi prompt");
    // Caller value wins over the headless TERM default.
    ctx.env.insert("TERM".to_owned(), "xterm".to_owned());
    let (result, events) = run_via_registry("kimi_local", config, &ctx)
        .await
        .expect("kimi execute");
    let cap = read_capture(&capture);
    assert_eq!(
        argv_of(&cap),
        [
            "--output-format",
            "stream-json",
            "-r",
            "sess-1",
            "-m",
            "kimi-k2",
            "--verbose",
            "--foo",
            "bar",
            "-p",
            "kimi prompt",
        ],
        "fully-loaded kimi argv (prompt only after -p, args before it)"
    );
    assert_eq!(cap["stdin"], json!(""), "kimi stdin piped closed empty");
    let env = &cap["env"];
    assert_eq!(env["CI"], json!("1"));
    assert_eq!(env["NO_COLOR"], json!("1"));
    assert_eq!(env["KIMI_CODE_NO_AUTO_UPDATE"], json!("1"));
    assert_eq!(env["TERM"], json!("xterm"), "caller TERM wins");
    assert_eq!(env["KIMI_MODEL_THINKING_EFFORT"], json!("high"));
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let metas = metas(&events);
    assert_eq!(metas.len(), 1, "exactly one Meta: {metas:?}");
    assert_eq!(metas[0]["adapterType"], json!("kimi_local"));
    assert_eq!(metas[0]["sessionId"], json!("sess-9"));
    assert_eq!(metas[0]["model"], json!("kimi-k2"));
    let usage = usages(&events);
    assert_eq!(usage.len(), 1, "exactly one Usage: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("moonshot"));
    assert_eq!(usage[0]["model"], json!("kimi-k2"));
    assert_eq!(usage[0]["costUsd"], Value::Null, "kimi is unpriced");
    assert!(usage[0].get("amountSubCents").is_none());
    assert!(usage[0].get("inputTokens").is_none());
    assert_eq!(usage[0]["complete"], json!(true));

    // Error role with exit 0: parser error wins, exit preserved.
    let (fake2, capture2) = write_fake(
        &dir,
        "fake-kimi-err",
        &[r#"{"role":"error","message":"kimi boom"}"#],
        None,
        0,
    );
    let config2 = json!({ "command": fake2.to_string_lossy() });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("kimi_local", config2, &ctx2)
        .await
        .expect("kimi execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    assert_eq!(
        result2.error.as_deref(),
        Some("kimi boom"),
        "result: {result2:?}"
    );
}

const PI_HAPPY_LINES: &[&str] = &[
    r#"{"type":"agent_start"}"#,
    r#"{"type":"turn_end","message":{"role":"assistant","content":"working","usage":{"input":100,"cacheRead":10,"cacheWrite":5,"output":20,"cost":{"total":0.01,"input":0.008,"output":0.002}}}}"#,
    r#"{"type":"turn_end","message":{"role":"assistant","content":"done","usage":{"input":50,"cacheRead":0,"cacheWrite":0,"output":30,"cost":{"total":0.02}}}}"#,
    r#"{"type":"agent_end","messages":[{"role":"assistant","content":"done"}]}"#,
];

#[tokio::test]
async fn pi_happy_path_session_file_argv_meta_usage_and_error() {
    let dir = TestDir::new("pi-happy");
    let (fake, capture) = write_fake(&dir, "fake-pi", PI_HAPPY_LINES, None, 0);
    let sessions_dir = dir.path().join(".paperclip-pi-sessions");
    let config = json!({
        "command": fake.to_string_lossy(),
        "provider": "openai",
        "model": "gpt-x",
        "thinking": "high",
        "args": ["--verbose"],
        "extraArgs": ["--foo", "bar"],
    });
    let mut ctx = ctx_for(dir.path(), &capture, "pi prompt");
    ctx.env
        .insert("TEST_MARKER".to_owned(), "marker-value".to_owned());
    let run_stem = ctx.run_id.to_string();
    let session_file = sessions_dir.join(format!("{run_stem}.jsonl"));
    let (result, events) = run_via_registry("pi_local", config, &ctx)
        .await
        .expect("pi execute");
    let cap = read_capture(&capture);
    assert_eq!(
        argv_of(&cap),
        [
            "--mode",
            "json",
            "-p",
            "--provider",
            "openai",
            "--model",
            "gpt-x",
            "--thinking",
            "high",
            "--tools",
            "read,bash,edit,write,grep,find,ls",
            "--session",
            session_file.to_string_lossy().as_ref(),
            "--verbose",
            "--foo",
            "bar",
            "pi prompt",
        ],
        "fully-loaded pi argv (prompt is the final element)"
    );
    assert_eq!(cap["stdin"], json!(""), "pi stdin piped closed empty");
    assert_eq!(cap["env"]["TEST_MARKER"], json!("marker-value"));
    assert!(
        session_file.is_file(),
        "session file created before spawn: {}",
        session_file.display()
    );
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    assert_eq!(result.error, None);
    let meta_events = metas(&events);
    assert_eq!(meta_events.len(), 1, "exactly one Meta: {meta_events:?}");
    assert_eq!(meta_events[0]["adapterType"], json!("pi_local"));
    assert_eq!(
        meta_events[0]["sessionId"],
        json!(run_stem),
        "Meta session is the file stem"
    );
    assert_eq!(meta_events[0]["provider"], json!("openai"));
    assert_eq!(meta_events[0]["model"], json!("gpt-x"));
    let usage = usages(&events);
    assert_eq!(usage.len(), 1, "exactly one Usage: {usage:?}");
    assert_eq!(usage[0]["provider"], json!("pi"));
    assert_eq!(usage[0]["inputTokens"], json!(155), "100+5 cacheWrite + 50");
    assert_eq!(usage[0]["outputTokens"], json!(50));
    assert_eq!(usage[0]["cachedInputTokens"], json!(10));
    assert_eq!(usage[0]["costUsd"], json!(0.03));
    assert_eq!(usage[0]["amountSubCents"], json!(30_000_000));
    assert_eq!(usage[0]["complete"], json!(true));

    // Resume: config sessionId names the earlier session file stem.
    let (fake2, capture2) = write_fake(&dir, "fake-pi-resume", PI_HAPPY_LINES, None, 0);
    let config2 = json!({
        "command": fake2.to_string_lossy(),
        "sessionId": "sess-9",
    });
    let ctx2 = ctx_for(dir.path(), &capture2, "resume prompt");
    let (result2, events2) = run_via_registry("pi_local", config2, &ctx2)
        .await
        .expect("pi resume execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    let cap2 = read_capture(&capture2);
    let argv2 = argv_of(&cap2);
    assert!(
        argv2.windows(2).any(|w| w
            == [
                "--session",
                sessions_dir.join("sess-9.jsonl").to_string_lossy().as_ref()
            ]),
        "resume --session path: {argv2:?}"
    );
    let metas2 = metas(&events2);
    assert_eq!(metas2[0]["sessionId"], json!("sess-9"));

    // Terminal provider error with exit 0: parser error wins.
    let (fake3, capture3) = write_fake(
        &dir,
        "fake-pi-err",
        &[
            r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider down"}}"#,
        ],
        None,
        0,
    );
    let config3 = json!({ "command": fake3.to_string_lossy() });
    let ctx3 = ctx_for(dir.path(), &capture3, "prompt");
    let (result3, _events3) = run_via_registry("pi_local", config3, &ctx3)
        .await
        .expect("pi execute");
    assert_eq!(result3.exit_code, Some(0), "result: {result3:?}");
    assert_eq!(
        result3.error.as_deref(),
        Some("provider down"),
        "result: {result3:?}"
    );
}

#[tokio::test]
async fn phase3_bypass_tokens_deduped_when_gate_on() {
    let dir = TestDir::new("phase3-dedupe");
    // Cursor: gate on + --yolo also in extraArgs -> exactly once.
    let (fake, capture) = write_fake(&dir, "fake-cursor", CURSOR_HAPPY_LINES, None, 0);
    let config = json!({
        "command": fake.to_string_lossy(),
        "dangerouslySkipPermissions": true,
        "extraArgs": ["--yolo"],
    });
    let ctx = ctx_for(dir.path(), &capture, "prompt");
    let (result, _events) = run_via_registry("cursor", config, &ctx)
        .await
        .expect("cursor execute");
    assert_eq!(result.exit_code, Some(0), "result: {result:?}");
    let argv = argv_of(&read_capture(&capture));
    assert_eq!(
        argv.iter().filter(|a| *a == "--yolo").count(),
        1,
        "bypass flag exactly once: {argv:?}"
    );

    // Grok: gate on (alias key) + --always-approve in extraArgs -> once.
    let (fake2, capture2) = write_grok_fake(&dir, "fake-grok", GROK_HAPPY_LINES, 0);
    let config2 = json!({
        "command": fake2.to_string_lossy(),
        "alwaysApprove": true,
        "extraArgs": ["--always-approve"],
    });
    let ctx2 = ctx_for(dir.path(), &capture2, "prompt");
    let (result2, _events2) = run_via_registry("grok_local", config2, &ctx2)
        .await
        .expect("grok execute");
    assert_eq!(result2.exit_code, Some(0), "result: {result2:?}");
    let argv2 = argv_of(&read_capture(&capture2));
    assert_eq!(
        argv2.iter().filter(|a| *a == "--always-approve").count(),
        1,
        "bypass flag exactly once: {argv2:?}"
    );
}

#[tokio::test]
async fn deferred_types_keep_generic_process_fallback() {
    // Phase 3 contract section 4/14: deferred built-in types are NOT
    // registered; `adapter_from_config` keeps the generic
    // ProcessAdapter fallback (with its warning) for them, and
    // non-built-in deferred names stay Config errors. Nothing here
    // spawns a process: construction only.
    let registry = Registry::new();
    // Phase 9 contract 9.2 flip: `paperclip_runner` no longer falls
    // back to ProcessAdapter (which silently executed its config);
    // it is a loud coordinator-required Config error.
    let type_id = "paperclip_runner";
    match registry.from_config(type_id, json!({ "command": "/bin/true" })) {
        Ok(_) => panic!("{type_id} must be a Config error (coordinator required)"),
        Err(AdapterError::Config(message)) => assert!(
            message.contains("paperclip_runner_coordinator_required"),
            "{type_id} error must name the coordinator requirement, got: {message:?}"
        ),
        Err(err) => panic!("{type_id} expected Config error, got: {err:?}"),
    }
    for type_id in ["headless"] {
        match registry.from_config(type_id, json!({ "command": "/bin/true" })) {
            Ok(_) => panic!("{type_id} must be a Config error"),
            Err(err) => assert!(
                matches!(err, AdapterError::Config(_)),
                "{type_id} expected Config, got: {err:?}"
            ),
        }
    }
    // `cursor_cloud` (Phase 5 section 7) resolves to its typed
    // HTTP adapter, never the Process fallback: a non-loopback
    // http baseUrl is a typed-adapter Config error at construction,
    // which the generic fallback would have accepted.
    assert!(matches!(
        registry.from_config("cursor_cloud", json!({ "baseUrl": "http://example.com" })),
        Err(AdapterError::Config(_))
    ));
    assert_eq!(
        registry
            .from_config("cursor_cloud", json!({ "apiKey": "test-key" }))
            .expect("cursor_cloud typed adapter builds")
            .type_id(),
        "cursor_cloud"
    );
    // The five Phase-3 concrete types and the three Phase-4 types
    // (`hermes_local`, `openclaw_gateway`, `acpx_local` tombstone)
    // resolve to their typed adapters, never the Process fallback.
    for type_id in [
        "cursor",
        "grok_local",
        "kimi_local",
        "pi_local",
        "hermes_gateway",
        "hermes_local",
        "openclaw_gateway",
        "acpx_local",
    ] {
        let config = if type_id == "hermes_gateway" {
            json!({ "apiBaseUrl": "http://127.0.0.1:9" })
        } else if type_id == "openclaw_gateway" {
            json!({ "disableDeviceAuth": true })
        } else {
            json!({ "command": "/bin/true" })
        };
        let adapter = registry
            .from_config(type_id, config)
            .unwrap_or_else(|e| panic!("{type_id} must build its typed adapter, got: {e:?}"));
        assert_eq!(adapter.type_id(), type_id);
    }
}
