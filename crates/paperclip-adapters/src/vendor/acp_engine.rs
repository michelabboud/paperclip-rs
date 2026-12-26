//! Bounded ACP (Agent Client Protocol) stdio engine, Phase 5
//! contract section 5: spawn per the vendor table, `initialize`
//! with a handshake timeout, `session/new`/`session/load`,
//! `session/prompt` streamed to [`AdapterEvent`]s, usage checkpoints
//! to `Usage`, and cancel/kill settlement. Hand-rolled NDJSON
//! JSON-RPC 2.0 over `serde_json` only; no new dependency.
//!
//! Permission requests are DENIED by default and always: a
//! `session/request_permission` request is answered immediately
//! with outcome `cancelled`, never approved, and no config key
//! (including any dangerously-skip flag, whose CLI meaning is
//! unchanged) auto-approves it. The upstream approve-all default
//! is deliberately not copied. Other server-to-client requests get
//! a protocol-correct `-32601` error response. `mcpServers`
//! holds the tools of the server, if the program can use them; there is no auth flow, no fs/terminal client
//! capability, and no prompt templating in this slice.

// Entry points are exercised by this module's tests until the
// vendor `engine = "acp"` dispatch is wired in (integration lane).
#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::{Mutex, mpsc};

use crate::{
    AdapterError, AdapterEvent, ExecCtx, ExecResult, RUN_TOKEN_ENV, RedactHoldback, ToolServer,
    append_tail_async, as_object, cooperative_shutdown_grace, get_secs, redact_secrets,
    sort_secrets, stream_reader, terminate_group,
};

use super::acp_choices::{Choices, Tokens, cost_of, cost_since};
use super::cli_common::{get_trimmed_string, validate_session_id};

/// ACP wire protocol version this client speaks (contract 5.2).
const ACP_PROTOCOL_VERSION: u64 = 1;
/// `initialize` must answer within this long (upstream
/// `ACPX_HANDSHAKE_TIMEOUT_MS`, `constants.ts:13`).
const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);
/// Cooperative cancel grace before the process group is terminated
/// when config omits `acpCancelGraceSec`.
const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(10);
/// Upper bound accepted for `acpCancelGraceSec` (contract 5.5).
const MAX_CANCEL_GRACE_SECS: f64 = 120.0;
/// Time allowed for the `gemini --version` probe at spawn resolution.
const GEMINI_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// How long a settled child may linger on open stdio before the
/// shutdown path terminates its process group.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);
const ACP_FAILURE_GRACE: Duration = Duration::from_secs(1);
/// How long a program that was called off is still heard after its answer.
const AFTER_ANSWER: Duration = Duration::from_secs(1);

/// What a program says after it was called off.
enum Heard {
    Other,
    /// It is done, and used that.
    Answer(Option<Tokens>),
}

/// Which execution engine a vendor config selects. Parsed inside
/// each vendor's `Config::parse` (integration wiring); this module
/// only owns the shared rule so every vendor agrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Engine {
    Cli,
    Acp,
}

/// Parse the `engine` config key (contract 5.4): absent, empty, or
/// `"cli"` selects the CLI; `"acp"` selects ACP where the vendor
/// has a spawn-table entry (`acp_supported`) and is a loud
/// `Config` error elsewhere; any other value (including `"ACP"`)
/// is a `Config` error. Matching is exact-case on purpose.
pub(crate) fn parse_engine(
    obj: &Map<String, Value>,
    type_id: &str,
    acp_supported: bool,
) -> Result<Engine, AdapterError> {
    match get_trimmed_string(obj, "engine")?.as_deref() {
        None | Some("cli") => Ok(Engine::Cli),
        Some("acp") if acp_supported => Ok(Engine::Acp),
        Some("acp") => Err(AdapterError::Config(format!(
            "{type_id} engine \"acp\" is not supported; set engine \"cli\" or remove it"
        ))),
        Some(_) => Err(AdapterError::Config(format!(
            "{type_id} engine has invalid value; set engine \"cli\" or \"acp\" or remove it"
        ))),
    }
}

/// Parse the custom `acpCommand` override (contract 5.1/5.5):
/// absent/null yields `None`; a present empty-after-trim string is
/// a `Config` error (never a silent builtin fallback); a non-string
/// is a `Config` error. Metacharacter rejection lives in
/// [`split_custom_command`] at resolution time.
pub(crate) fn parse_acp_command(obj: &Map<String, Value>) -> Result<Option<String>, AdapterError> {
    match obj.get("acpCommand") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err(AdapterError::Config(
                    "acpCommand must not be empty".to_owned(),
                ))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(AdapterError::Config(
            "acpCommand must be a string".to_owned(),
        )),
    }
}

/// Parse `acpCancelGraceSec` (contract 5.5): absent/null yields
/// `None`; a number outside 0..=120 (or a non-number) is a `Config`
/// error at parse time, mirroring the execute-time validation in
/// [`execute_with_options`].
pub(crate) fn parse_acp_cancel_grace(
    obj: &Map<String, Value>,
) -> Result<Option<f64>, AdapterError> {
    match obj.get("acpCancelGraceSec") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let secs = v.as_f64().ok_or_else(|| {
                AdapterError::Config(
                    "acpCancelGraceSec must be a number between 0 and 120".to_owned(),
                )
            })?;
            if !secs.is_finite() || !(0.0..=MAX_CANCEL_GRACE_SECS).contains(&secs) {
                return Err(AdapterError::Config(
                    "acpCancelGraceSec must be a number between 0 and 120".to_owned(),
                ));
            }
            Ok(Some(secs))
        }
    }
}

/// One resolved ACP agent spawn: program plus argv, and the vendor
/// `type_id` that names the provider on `Usage` events and in
/// result errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SpawnSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub vendor: String,
}

/// Test/programmatic overrides for [`execute_with_options`]. Both
/// fields are `None` in production wiring; the handshake timeout
/// is never a config key (contract 5.6 gate (e)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct AcpOptions {
    pub handshake_timeout: Option<Duration>,
    pub cancel_grace: Option<Duration>,
}

/// Split a custom `acpCommand` string (contract 5.1): whitespace
/// tokenisation only, never a shell. Any token containing a quote,
/// backslash, backtick, `$`, `|`, `&`, `;`, `<`, `>`, or a control
/// character is a `Config` error, as is an empty command.
pub(crate) fn split_custom_command(custom: &str) -> Result<(PathBuf, Vec<String>), AdapterError> {
    fn forbidden(token: &str) -> bool {
        token.chars().any(|c| {
            matches!(
                c,
                '\'' | '"' | '\\' | '`' | '$' | '|' | '&' | ';' | '<' | '>'
            ) || c.is_control()
        })
    }
    let mut tokens = custom.split_whitespace();
    let first = tokens
        .next()
        .ok_or_else(|| AdapterError::Config("acpCommand must not be empty".to_owned()))?;
    if forbidden(first) {
        return Err(AdapterError::Config(
            "acpCommand contains a forbidden character".to_owned(),
        ));
    }
    let mut args = Vec::new();
    for token in tokens {
        if forbidden(token) {
            return Err(AdapterError::Config(
                "acpCommand contains a forbidden character".to_owned(),
            ));
        }
        args.push(token.to_owned());
    }
    Ok((PathBuf::from(first), args))
}

/// First `node_modules/.bin/<name>` found walking `cwd` upward.
fn ancestor_bin(cwd: &Path, name: &str) -> Option<PathBuf> {
    for ancestor in cwd.ancestors() {
        let candidate = ancestor.join("node_modules/.bin").join(name);
        if candidate.exists() {
            return Some(candidate);
        }
    }
    None
}

fn ancestor_or_bare(cwd: &Path, name: &str) -> PathBuf {
    ancestor_bin(cwd, name).unwrap_or_else(|| PathBuf::from(name))
}

/// First `x.y.z` version triple in `text`, if any.
fn parse_version(text: &str) -> Option<(u32, u32, u32)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let mut nums: Vec<u32> = Vec::with_capacity(3);
            let mut j = i;
            let mut ok = true;
            for part in 0..3 {
                let start = j;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                if start == j {
                    ok = false;
                    break;
                }
                match text[start..j].parse::<u32>() {
                    Ok(n) => nums.push(n),
                    Err(_) => {
                        ok = false;
                        break;
                    }
                }
                if part < 2 {
                    if j < bytes.len() && bytes[j] == b'.' {
                        j += 1;
                    } else {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && nums.len() == 3 {
                return Some((nums[0], nums[1], nums[2]));
            }
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    None
}

/// `gemini --acp`, rewritten to `--experimental-acp` below 0.33.0
/// (contract 5.1). The version probe runs `<gemini> --version`
/// with a 2s timeout; unparseable output, a probe timeout, or a
/// missing binary keeps the native `--acp` flag. Like every other
/// spawn in this crate the probe never inherits the server env:
/// `env_clear()` plus PATH only (the shim's `#!/usr/bin/env`
/// shebang still resolves), so DB/secret credentials stay out.
async fn gemini_version(
    ctx: &ExecCtx,
    program: &Path,
) -> Result<Option<(u32, u32, u32)>, AdapterError> {
    let mut probe = tokio::process::Command::new(program);
    if let Ok(path) = std::env::var("PATH") {
        probe.env("PATH", path);
    }
    let said = version_said(ctx, probe, "Gemini", GEMINI_VERSION_PROBE_TIMEOUT).await?;
    Ok(said.and_then(|(out, err)| parse_version(&(out + &err))))
}

/// What a program says to `--version`, on both of its outputs, or nothing when
/// it does not say it in time. It sees no variable but those that are set
/// already.
pub(crate) async fn version_said(
    ctx: &ExecCtx,
    mut probe_cmd: tokio::process::Command,
    name: &str,
    within: Duration,
) -> Result<Option<(String, String)>, AdapterError> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt;

    const VERSION_OUTPUT_LIMIT: u64 = 4096;

    let kept: Vec<_> = probe_cmd
        .as_std()
        .get_envs()
        .filter_map(|(name, value)| Some((name.to_owned(), value?.to_owned())))
        .collect();
    probe_cmd
        .arg("--version")
        .kill_on_drop(true)
        .env_clear()
        .envs(kept)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let label = format!("{name} version probe");
    let mut child = match ctx.spawn_local(probe_cmd, &label).await {
        Ok(child) => child,
        Err(err @ AdapterError::Cancelled) => return Err(err),
        Err(_) => return Ok(None),
    };
    let probe_pid = child.id();
    let capture = async {
        let (Some(stdout), Some(stderr)) = (child.take_stdout(), child.take_stderr()) else {
            return Err(std::io::Error::other("version probe pipes unavailable"));
        };
        let mut stdout = stdout.take(VERSION_OUTPUT_LIMIT);
        let mut stderr = stderr.take(VERSION_OUTPUT_LIMIT);
        let mut out = Vec::new();
        let mut err = Vec::new();
        tokio::try_join!(stdout.read_to_end(&mut out), stderr.read_to_end(&mut err))?;
        // Keep the leader unreaped until the pipes close. A timeout or
        // cancellation can still stop any surviving group members.
        child.wait().await?;
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Ok((text(&out), text(&err)))
    };
    let outcome = tokio::select! {
        biased;
        result = tokio::time::timeout(within, capture) => match result {
            Ok(Ok(said)) => Ok(Some(said)),
            _ => {
                let _ = terminate_group(&mut child, Duration::ZERO).await;
                Ok(None)
            }
        },
        _ = ctx.cancellation.cancelled() => {
            if !matches!(child.try_wait(), Ok(Some(_))) {
                let _ = terminate_group(&mut child, Duration::ZERO).await;
            }
            Err(AdapterError::Cancelled)
        }
    };
    if let (Some(guard), Some(pid)) = (&ctx.local_spawn_guard, probe_pid) {
        guard.finish_probe(pid).await?;
    }
    outcome
}

/// Resolve the spawn for one of the five spawn-table vendors
/// (`claude_local`, `codex_local`, `gemini_local`, `kimi_local`,
/// `grok_local`; bare names also accepted). A custom `acpCommand`
/// wins for any vendor and skips the ancestor walk (contract 5.1).
/// Resolution never spawns the agent itself; the Gemini version
/// probe is the only process run here, and only inside this
/// resolution. The grok arm is the bare candidate
/// `grok [agent, stdio]` (phase 7 contract section 4.3): grok is
/// a native unified binary, not an npm `node_modules/.bin` shim,
/// so no ancestor walk — kimi-style bare program.
pub(crate) async fn resolve_builtin(
    vendor: &str,
    ctx: &ExecCtx,
    custom: Option<&str>,
) -> Result<SpawnSpec, AdapterError> {
    let cwd = &ctx.cwd;
    let owned_vendor = vendor.to_owned();
    if let Some(custom) = custom {
        let (program, args) = split_custom_command(custom)?;
        return Ok(SpawnSpec {
            program,
            args,
            vendor: owned_vendor,
        });
    }
    let key = vendor.strip_suffix("_local").unwrap_or(vendor);
    match key {
        "claude" => Ok(SpawnSpec {
            program: ancestor_or_bare(cwd, "claude-agent-acp"),
            args: Vec::new(),
            vendor: owned_vendor,
        }),
        "codex" => Ok(SpawnSpec {
            program: ancestor_or_bare(cwd, "codex-acp"),
            args: Vec::new(),
            vendor: owned_vendor,
        }),
        "gemini" => {
            let program = ancestor_or_bare(cwd, "gemini");
            let flag = match gemini_version(ctx, &program).await? {
                Some(version) if version < (0, 33, 0) => "--experimental-acp",
                _ => "--acp",
            };
            Ok(SpawnSpec {
                program,
                args: vec![flag.to_owned()],
                vendor: owned_vendor,
            })
        }
        "kimi" => Ok(SpawnSpec {
            program: PathBuf::from("kimi"),
            args: vec!["acp".to_owned()],
            vendor: owned_vendor,
        }),
        "grok" => Ok(SpawnSpec {
            program: PathBuf::from("grok"),
            args: vec!["agent".to_owned(), "stdio".to_owned()],
            vendor: owned_vendor,
        }),
        _ => Err(AdapterError::Config(format!(
            "unsupported ACP vendor {vendor:?}"
        ))),
    }
}

/// Outcome of waiting for one client-request response. Handshake
/// and overall timeouts are distinguished because they settle with
/// different errors (contract 5.2 step 1 vs 5.3).
enum AwaitOutcome {
    Result(Value),
    RpcError(String),
    Cancelled,
    HandshakeTimeout,
    OverallTimeout,
    Closed,
}

/// Live ACP session state: the writer half of stdin, the raw-line
/// inbound channel fed by the stdout reader task, and the streaming
/// accumulators (last usage checkpoint, coalesced placeholder tool
/// calls). One request is outstanding at a time; responses are
/// matched by numeric id, notifications and server-to-client
/// requests are handled inline while awaiting.
struct Session {
    stdin: ChildStdin,
    inbound: mpsc::UnboundedReceiver<String>,
    events: mpsc::Sender<AdapterEvent>,
    secrets: Vec<String>,
    /// What it says right now, and on which stream, as far as it was not told.
    talk: Option<(&'static str, RedactHoldback)>,
    choices: Choices,
    /// The model it works with, as far as that is known.
    model: Option<String>,
    last_usage: Option<Value>,
    /// What the session cost, as far as it was told, and had cost before this
    /// turn.
    cost_now: Option<f64>,
    cost_before: Option<f64>,
    /// Its prompt was sent. What is told before is of earlier turns.
    is_asked: bool,
    pending_tools: HashMap<String, Value>,
    next_id: u64,
}

fn content_text(update: &Value) -> String {
    if let Some(text) = update
        .get("content")
        .and_then(|c| c.get("text"))
        .and_then(Value::as_str)
    {
        return text.to_owned();
    }
    if let Some(text) = update.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    update
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

impl Session {
    async fn send_value(&mut self, value: &Value) -> Result<(), String> {
        let line = format!("{value}\n");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| e.to_string())?;
        self.stdin.flush().await.map_err(|e| e.to_string())
    }

    async fn notify(&mut self, method: &str, params: Value) {
        let _ = self
            .send_value(&json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            }))
            .await;
    }

    /// What this turn used so far. The answer to the prompt knows its tokens best.
    fn usage_event(&self, answered: Option<Tokens>, complete: bool) -> Value {
        let last = self.last_usage.as_ref().unwrap_or(&Value::Null);
        let tokens = answered.or_else(|| Tokens::read(&last["breakdown"]));
        let cost = self.cost_now.map(|cost| cost_since(self.cost_before, cost));
        let model = self.model.as_deref();
        self.choices.usage(model, (tokens, cost), last, complete)
    }

    /// Keep what was told before and is not told again: most notices only say how
    /// full the session is.
    fn keep_usage(&mut self, mut told: Value) {
        self.cost_now = cost_of(&told).or(self.cost_now);
        if let Some(before) = self.last_usage.take() {
            for key in ["used", "size", "breakdown"] {
                if told[key].is_null() {
                    told[key] = before[key].clone();
                }
            }
        }
        self.last_usage = Some(told);
    }

    /// Hear one more thing after a turn was called off. None when nothing more
    /// can come.
    async fn hear_one(&mut self, turn: u64) -> Option<Heard> {
        let line = self.inbound.recv().await?;
        let Ok(told) = serde_json::from_str::<Value>(&line) else {
            return Some(Heard::Other);
        };
        match told["method"].as_str() {
            Some(method) if told["id"].is_null() => {
                let params = told["params"].clone();
                self.handle_notification(method, params).await;
            }
            // It can wait for that before it ends.
            Some(method) => {
                self.handle_server_request(told["id"].clone(), method).await;
            }
            None if told["id"].as_u64() == Some(turn) => {
                return Some(Heard::Answer(Tokens::read(&told["result"]["usage"])));
            }
            None => {}
        }
        Some(Heard::Other)
    }

    /// After a turn was called off, its program can still say what it cost, and
    /// shortly after its answer, too: Claude ends then what others do for it.
    async fn hear_out(&mut self, grace: Duration) {
        let turn = self.next_id;
        let mut until = tokio::time::Instant::now() + grace;
        let mut tokens = None;
        while let Ok(Some(heard)) = tokio::time::timeout_at(until, self.hear_one(turn)).await {
            if let Heard::Answer(used) = heard {
                tokens = used;
                until = until.min(tokio::time::Instant::now() + AFTER_ANSWER);
            }
        }
        if tokens.is_some() {
            let usage = self.usage_event(tokens, false);
            let _ = self.events.send(AdapterEvent::Usage(usage)).await;
        }
    }

    /// Tell a piece of what it says. A secret can be in several of them.
    async fn say(&mut self, stream: &'static str, text: &str) {
        if self.talk.as_ref().is_none_or(|(of, _)| *of != stream) {
            self.settle_talk().await;
            let held = RedactHoldback::of_talk(self.secrets.clone());
            self.talk = Some((stream, held));
        }
        let Some((_, held)) = &mut self.talk else {
            return;
        };
        let chunk = held.push(text);
        if !chunk.is_empty() {
            let _ = self.events.send(AdapterEvent::Log { stream, chunk }).await;
        }
    }

    /// Tell what of it still waits.
    async fn settle_talk(&mut self) {
        let Some((stream, mut held)) = self.talk.take() else {
            return;
        };
        let chunk = held.flush();
        if !chunk.is_empty() {
            let _ = self.events.send(AdapterEvent::Log { stream, chunk }).await;
        }
    }

    async fn emit_log(&mut self, stream: &'static str, chunk: String) {
        self.settle_talk().await;
        let chunk = redact_secrets(&chunk, &self.secrets);
        let _ = self.events.send(AdapterEvent::Log { stream, chunk }).await;
    }

    async fn flush_pending_tools(&mut self) {
        self.settle_talk().await;
        let mut ids: Vec<String> = self.pending_tools.keys().cloned().collect();
        ids.sort();
        for id in ids {
            if let Some(shape) = self.pending_tools.remove(&id) {
                self.emit_log("stdout", shape.to_string()).await;
            }
        }
    }

    async fn handle_notification(&mut self, method: &str, params: Value) {
        if method != "session/update" {
            return;
        }
        let Some(update) = params.get("update").cloned() else {
            return;
        };
        let kind = update
            .get("sessionUpdate")
            .or_else(|| update.get("type"))
            .or_else(|| update.get("kind"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match kind.as_str() {
            "agent_message_chunk" => {
                let text = content_text(&update);
                self.say("stdout", &text).await;
            }
            "agent_thought_chunk" => {
                let text = content_text(&update);
                self.say("thought", &text).await;
            }
            "tool_call" | "tool_call_update" => {
                let tool_id = update
                    .get("toolCallId")
                    .or_else(|| update.get("tool_call_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                let title = update.get("title").and_then(Value::as_str);
                let placeholder = title.is_none_or(|t| t.is_empty() || t == "tool call");
                let shape = json!({
                    "type": "acp.tool_call",
                    "toolCallId": tool_id,
                    "title": update.get("title").cloned().unwrap_or(Value::Null),
                    "status": update.get("status").cloned().unwrap_or(Value::Null),
                    "text": content_text(&update),
                });
                if placeholder {
                    // Buffer the latest placeholder per id; it is
                    // flushed only when a real title arrives or at
                    // turn end (contract 5.2 step 4).
                    self.pending_tools.insert(tool_id, shape);
                } else {
                    self.pending_tools.remove(&tool_id);
                    self.emit_log("stdout", shape.to_string()).await;
                }
            }
            "usage_update" => {
                let checkpoint = json!({
                    "used": update.get("used").cloned().unwrap_or(Value::Null),
                    "size": update.get("size").cloned().unwrap_or(Value::Null),
                    "cost": update.get("cost").cloned().unwrap_or(Value::Null),
                    "breakdown": update.get("breakdown").unwrap_or(&update["_meta"]["usage"]),
                });
                let mut log_line = json!({ "type": "acp.usage_update" });
                if let Some(obj) = log_line.as_object_mut()
                    && let Some(fields) = checkpoint.as_object()
                {
                    for (k, v) in fields {
                        obj.insert(k.clone(), v.clone());
                    }
                }
                self.emit_log("stdout", log_line.to_string()).await;
                self.keep_usage(checkpoint);
                if self.is_asked {
                    let usage = self.usage_event(None, false);
                    let _ = self.events.send(AdapterEvent::Usage(usage)).await;
                }
            }
            _ => {}
        }
    }

    async fn handle_server_request(&mut self, id: Value, method: &str) {
        // Deny-all permissions: reply immediately with the
        // protocol-correct cancelled outcome, never wait, never
        // approve (contract 5.2 step 5).
        let value = if method == "session/request_permission" {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "outcome": { "outcome": "cancelled" } },
            })
        } else {
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": "method not supported by paperclip-rs client",
                },
            })
        };
        let _ = self.send_value(&value).await;
    }

    async fn exchange(
        &mut self,
        ctx: &ExecCtx,
        child: &mut crate::LocalChild,
        (method, params): (&str, Value),
        handshake_deadline: Option<Instant>,
        overall_deadline: Option<Instant>,
    ) -> AwaitOutcome {
        let handshake_first =
            handshake_deadline.is_some_and(|h| overall_deadline.is_none_or(|o| h <= o));
        let deadline = if handshake_first {
            handshake_deadline
        } else {
            overall_deadline
        };
        let timeout = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
                None => std::future::pending().await,
            }
            if handshake_first {
                AwaitOutcome::HandshakeTimeout
            } else {
                AwaitOutcome::OverallTimeout
            }
        };

        self.next_id += 1;
        let id = self.next_id;
        let protocol = async {
            let request = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
            if self.send_value(&request).await.is_err() {
                return AwaitOutcome::Closed;
            }
            while let Some(line) = self.inbound.recv().await {
                let Ok(value) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                let Some(obj) = value.as_object() else {
                    continue;
                };
                let method = obj.get("method").and_then(Value::as_str);
                match (obj.get("id"), method) {
                    (Some(id), Some(method)) => {
                        self.handle_server_request(id.clone(), method).await
                    }
                    (None, Some(method)) => {
                        let params = obj.get("params").cloned().unwrap_or(Value::Null);
                        self.handle_notification(method, params).await;
                    }
                    (Some(response_id), None) if response_id.as_u64() == Some(id) => {
                        if let Some(error) = obj.get("error") {
                            return AwaitOutcome::RpcError(
                                error
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("acp rpc error")
                                    .to_owned(),
                            );
                        }
                        return AwaitOutcome::Result(
                            obj.get("result").cloned().unwrap_or(Value::Null),
                        );
                    }
                    _ => {}
                }
            }
            AwaitOutcome::Closed
        };
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                // An exit that preceded cancellation is natural.
                let _ = child.try_wait();
                AwaitOutcome::Cancelled
            }
            elapsed = timeout => elapsed,
            response = protocol => response,
            status = child.wait() => {
                if let Err(error) = status {
                    tracing::warn!(%error, "could not wait for ACP child");
                }
                AwaitOutcome::Closed
            }
        };
        if matches!(outcome, AwaitOutcome::Closed) && child.id().is_some() {
            let _ = terminate_group(child, ACP_FAILURE_GRACE).await;
        }
        outcome
    }
}

/// Cooperative grace, then terminate the child's process group
/// (TERM, grace, KILL via [`terminate_group`]). Callers that hold
/// a session send `session/cancel` first.
async fn terminate_and_wait(child: &mut crate::LocalChild, grace: Duration) {
    cooperative_shutdown_grace(child.id(), grace).await;
    let _ = terminate_group(child, Duration::from_secs(2)).await;
}

async fn stderr_excerpt(tail: &Arc<Mutex<String>>, secrets: &[String], fallback: &str) -> String {
    let text = redact_secrets(&tail.lock().await.clone(), secrets);
    let trimmed = text.trim_end().to_owned();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let tail500: String = trimmed
        .chars()
        .rev()
        .take(500)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    tail500.trim().to_owned()
}

/// The tools of the server, as a program is told of them that can use these.
fn tools_for(ctx: &ExecCtx) -> Value {
    let Some(token) = ctx.env.get(RUN_TOKEN_ENV) else {
        return json!([]);
    };
    let authorization = json!({ "name": "Authorization", "value": format!("Bearer {token}") });
    let told = |tools: &ToolServer| {
        json!({
            "type": "http",
            "name": tools.name,
            "url": tools.url,
            "headers": [authorization],
        })
    };
    ctx.tools.iter().map(told).collect()
}

/// Run one ACP turn against `spec`. See
/// [`execute_with_options`] for the settlement rules.
pub(crate) async fn execute(
    ctx: &ExecCtx,
    spec: &SpawnSpec,
    events: mpsc::Sender<AdapterEvent>,
) -> Result<ExecResult, AdapterError> {
    execute_with_options(ctx, spec, events, AcpOptions::default()).await
}

/// Spawn the agent, handshake, open or load the configured
/// session, and send the prompt verbatim. Streaming notifications
/// become `Log` events, `usage_update` becomes a provisional
/// `Usage` and the terminal prompt response a completing `Usage`
/// when usage was reported. Cancellation (`ctx.cancellation`) and
/// the effective timeout both send `session/cancel`, wait the
/// cancel grace, then terminate the process group, so a hung
/// agent can never block settlement. Returns `Err` only when the
/// spawn itself or the config validation fails; every post-spawn
/// failure settles as an `ExecResult` with `exit_code 1`.
pub(crate) async fn execute_with_options(
    ctx: &ExecCtx,
    spec: &SpawnSpec,
    events: mpsc::Sender<AdapterEvent>,
    options: AcpOptions,
) -> Result<ExecResult, AdapterError> {
    let obj = as_object(&ctx.config, "acp")?;
    let configured_session = get_trimmed_string(&obj, "sessionId")?;
    if let Some(session_id) = &configured_session {
        validate_session_id(session_id)?;
    }
    let timeout_sec = get_secs(&obj, "timeoutSec");
    let cancel_grace = match get_secs(&obj, "acpCancelGraceSec") {
        Some(secs) if secs.is_nan() || !(0.0..=MAX_CANCEL_GRACE_SECS).contains(&secs) => {
            return Err(AdapterError::Config(
                "acpCancelGraceSec must be a number between 0 and 120".to_owned(),
            ));
        }
        Some(secs) => Duration::try_from_secs_f64(secs).unwrap_or(DEFAULT_CANCEL_GRACE),
        None => DEFAULT_CANCEL_GRACE,
    };
    let cancel_grace = options.cancel_grace.unwrap_or(cancel_grace);
    let overall_deadline = ctx
        .effective_timeout(timeout_sec)
        .and_then(|d| Instant::now().checked_add(d));

    let mut secrets = ctx.secret_values();
    if ctx.prompt.len() >= 4 {
        secrets.push(ctx.prompt.clone());
    }
    sort_secrets(&mut secrets);

    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !ctx.cwd.as_os_str().is_empty() {
        cmd.current_dir(&ctx.cwd);
    }
    cmd.env_clear();
    match ctx.env.get("PATH") {
        Some(path) => {
            cmd.env("PATH", path);
        }
        None => {
            if let Ok(path) = std::env::var("PATH") {
                cmd.env("PATH", path);
            }
        }
    }
    for (k, v) in &ctx.env {
        cmd.env(k, v);
    }
    let mut choices = Choices::of(&spec.vendor, &obj);
    choices.learn(&ctx.env);
    let (told, wrong) = choices.env(&ctx.env);
    if let Some((key, value)) = told {
        cmd.env(key, value);
    }
    if let Some(wrong) = wrong {
        let chunk = format!("{wrong}\n");
        let stream = "stderr";
        let _ = events.send(AdapterEvent::Log { stream, chunk }).await;
    }
    cmd.env("PAPERCLIP_RUN_ID", ctx.run_id.to_string())
        .env("PAPERCLIP_AGENT_ID", ctx.agent_id.to_string())
        .env("PAPERCLIP_COMPANY_ID", ctx.company_id.to_string());

    let mut child = ctx
        .spawn_local(cmd, &format!("{:?} for {}", spec.program, spec.vendor))
        .await?;
    let Some(stdin) = child.take_stdin() else {
        let _ = terminate_group(&mut child, ACP_FAILURE_GRACE).await;
        return Err(AdapterError::Spawn(format!(
            "failed to spawn {:?} for {}: no stdin pipe",
            spec.program, spec.vendor
        )));
    };
    if let Some(pid) = child.id() {
        let _ = events.send(AdapterEvent::Spawn { pid }).await;
    }

    let stdout_tail = Arc::new(Mutex::new(String::new()));
    let stderr_tail = Arc::new(Mutex::new(String::new()));
    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
    let stdout_reader = child.take_stdout().map(|stdout| {
        let tail = Arc::clone(&stdout_tail);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                append_tail_async(&tail, &line).await;
                append_tail_async(&tail, "\n").await;
                if line_tx.send(line).is_err() {
                    break;
                }
            }
        })
    });
    let stderr_reader = child.take_stderr().map(|stderr| {
        tokio::spawn(stream_reader(
            stderr,
            "stderr",
            events.clone(),
            Arc::clone(&stderr_tail),
            secrets.clone(),
        ))
    });
    let mut session = Session {
        stdin,
        inbound: line_rx,
        events,
        secrets: secrets.clone(),
        talk: None,
        model: choices.model.clone(),
        choices,
        last_usage: None,
        cost_now: None,
        cost_before: None,
        is_asked: false,
        pending_tools: HashMap::new(),
        next_id: 0,
    };

    let cwd_text = if ctx.cwd.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        ctx.cwd.to_string_lossy().into_owned()
    };
    let mut tools = json!([]);
    let (exit_code, timed_out, error): (i32, bool, Option<String>) = 'run: {
        // 1. initialize, bounded by the handshake timeout.
        let handshake_deadline = Instant::now().checked_add(
            options
                .handshake_timeout
                .unwrap_or(DEFAULT_HANDSHAKE_TIMEOUT),
        );
        match session
            .exchange(
                ctx,
                &mut child,
                (
                    "initialize",
                    json!({
                        "protocolVersion": ACP_PROTOCOL_VERSION,
                        "clientCapabilities": {
                            "fs": { "readTextFile": false, "writeTextFile": false },
                            "terminal": false,
                        },
                        "clientInfo": {
                            "name": "paperclip-rs",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    }),
                ),
                handshake_deadline,
                overall_deadline,
            )
            .await
        {
            AwaitOutcome::Result(result) => {
                if result.get("protocolVersion").and_then(Value::as_u64)
                    != Some(ACP_PROTOCOL_VERSION)
                {
                    break 'run (1, false, Some("unsupported ACP protocolVersion".to_owned()));
                }
                let can = &result["agentCapabilities"]["mcpCapabilities"];
                if can["http"] == true {
                    tools = tools_for(ctx);
                }
            }
            AwaitOutcome::HandshakeTimeout => {
                break 'run (1, false, Some("acp handshake timeout".to_owned()));
            }
            AwaitOutcome::Cancelled => {
                break 'run (1, false, Some("cancelled".to_owned()));
            }
            AwaitOutcome::OverallTimeout => {
                break 'run (1, true, Some("timed out".to_owned()));
            }
            AwaitOutcome::RpcError(message) => {
                break 'run (1, false, Some(message));
            }
            AwaitOutcome::Closed => {
                break 'run (
                    1,
                    false,
                    Some(
                        stderr_excerpt(
                            &stderr_tail,
                            &secrets,
                            "acp child exited before initialize response",
                        )
                        .await,
                    ),
                );
            }
        }

        // 2. session/load when a validated sessionId is configured
        // (one retry with session/new on RPC error), else session/new.
        let loaded = if let Some(wanted) = &configured_session {
            Some(
                session
                    .exchange(
                        ctx,
                        &mut child,
                        (
                            "session/load",
                            json!({"sessionId": wanted, "cwd": cwd_text, "mcpServers": tools}),
                        ),
                        None,
                        overall_deadline,
                    )
                    .await,
            )
        } else {
            None
        };
        let (response, known) = match loaded {
            Some(response) if !matches!(response, AwaitOutcome::RpcError(_)) => {
                (response, configured_session)
            }
            _ => {
                let new = session
                    .exchange(
                        ctx,
                        &mut child,
                        ("session/new", json!({"cwd": cwd_text, "mcpServers": tools})),
                        None,
                        overall_deadline,
                    )
                    .await;
                (new, None)
            }
        };
        let session_id = match response {
            AwaitOutcome::Result(result) => {
                session.model = session.choices.model_of(&result);
                // One that is loaded keeps its id, and need not say it again.
                let id = result.get("sessionId").and_then(Value::as_str);
                let Some(id) = id.or(known.as_deref()) else {
                    break 'run (
                        1,
                        false,
                        Some("acp session response missing sessionId".to_owned()),
                    );
                };
                id.to_owned()
            }
            AwaitOutcome::RpcError(message) => {
                break 'run (1, false, Some(message));
            }
            AwaitOutcome::Cancelled => {
                break 'run (1, false, Some("cancelled".to_owned()));
            }
            AwaitOutcome::OverallTimeout | AwaitOutcome::HandshakeTimeout => {
                break 'run (1, true, Some("timed out".to_owned()));
            }
            AwaitOutcome::Closed => {
                break 'run (
                    1,
                    false,
                    Some(
                        stderr_excerpt(
                            &stderr_tail,
                            &secrets,
                            "acp child exited before session response",
                        )
                        .await,
                    ),
                );
            }
        };
        let _ = session
            .events
            .send(AdapterEvent::Meta(json!({
                "adapterType": spec.vendor,
                "acpSessionId": session_id,
            })))
            .await;
        for (key, value) in session.choices.options() {
            let params = json!({"sessionId": session_id, "configId": key, "value": value});
            let request = ("session/set_config_option", params);
            let told = session.exchange(ctx, &mut child, request, None, overall_deadline);
            match told.await {
                AwaitOutcome::Result(_) => {}
                AwaitOutcome::RpcError(why) if key == "effort" => {
                    let word = format!("The program did not take the effort {value}: {why}");
                    session.emit_log("stderr", word).await;
                }
                AwaitOutcome::RpcError(why) => {
                    let why = format!("The program did not take the {key} {value}: {why}");
                    break 'run (1, false, Some(why));
                }
                AwaitOutcome::Cancelled => {
                    break 'run (1, false, Some("cancelled".to_owned()));
                }
                AwaitOutcome::OverallTimeout | AwaitOutcome::HandshakeTimeout => {
                    break 'run (1, true, Some("timed out".to_owned()));
                }
                AwaitOutcome::Closed => {
                    let usual = "acp child exited before it was configured";
                    let why = stderr_excerpt(&stderr_tail, &secrets, usual).await;
                    break 'run (1, false, Some(why));
                }
            }
        }
        // What was told of earlier turns is not of this one.
        session.last_usage = None;
        session.cost_before = session.cost_now.take();
        session.is_asked = true;
        let _ = session.events.send(AdapterEvent::Dispatched).await;

        // 3. session/prompt, prompt verbatim, streamed to events.
        match session
            .exchange(
                ctx,
                &mut child,
                (
                    "session/prompt",
                    json!({
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": ctx.prompt }],
                    }),
                ),
                None,
                overall_deadline,
            )
            .await
        {
            AwaitOutcome::Result(result) => {
                session.flush_pending_tools().await;
                let tokens = Tokens::read(&result["usage"]);
                if tokens.is_some() || session.last_usage.is_some() {
                    let value = session.usage_event(tokens, true);
                    let _ = session.events.send(AdapterEvent::Usage(value)).await;
                }
                match result.get("stopReason").and_then(Value::as_str) {
                    Some("end_turn") => (0, false, None),
                    Some("cancelled") => (1, false, Some("cancelled".to_owned())),
                    Some(other) => (1, false, Some(other.to_owned())),
                    None => (
                        1,
                        false,
                        Some("acp turn ended without stopReason".to_owned()),
                    ),
                }
            }
            AwaitOutcome::RpcError(message) => {
                session.flush_pending_tools().await;
                (1, false, Some(message))
            }
            stopped @ (AwaitOutcome::Cancelled
            | AwaitOutcome::OverallTimeout
            | AwaitOutcome::HandshakeTimeout) => {
                let timed_out = !matches!(stopped, AwaitOutcome::Cancelled);
                if child.id().is_some() {
                    let started = Instant::now();
                    let _ = tokio::time::timeout(
                        cancel_grace,
                        session.notify("session/cancel", json!({ "sessionId": session_id })),
                    )
                    .await;
                    session
                        .hear_out(cancel_grace.saturating_sub(started.elapsed()))
                        .await;
                    terminate_and_wait(&mut child, cancel_grace.saturating_sub(started.elapsed()))
                        .await;
                }
                let reason = if timed_out { "timed out" } else { "cancelled" };
                (1, timed_out, Some(reason.to_owned()))
            }
            AwaitOutcome::Closed => {
                session.flush_pending_tools().await;
                (
                    1,
                    false,
                    Some(
                        stderr_excerpt(
                            &stderr_tail,
                            &secrets,
                            "acp child exited before prompt response",
                        )
                        .await,
                    ),
                )
            }
        }
    };

    session.settle_talk().await;
    drop(session);
    if error.is_none() {
        // Closing stdin lets a successful agent exit cooperatively, leaving
        // any background work started during the turn alone.
        let graceful = tokio::select! {
            biased;
            status = child.wait() => status.is_ok(),
            // What it was asked for is done by now.
            _ = ctx.cancellation.cancelled() => false,
            _ = tokio::time::sleep(SHUTDOWN_GRACE) => false,
        };
        if !graceful {
            let _ = terminate_group(&mut child, ACP_FAILURE_GRACE).await;
        }
    } else if child.id().is_some() {
        let _ = terminate_group(&mut child, ACP_FAILURE_GRACE).await;
    }
    if let Some(reader) = stdout_reader {
        reader.abort();
        let _ = reader.await;
    }
    if let Some(reader) = stderr_reader {
        reader.abort();
        let _ = reader.await;
    }

    Ok(ExecResult {
        exit_code: Some(exit_code),
        signal: None,
        timed_out,
        error,
        stdout_tail: redact_secrets(&stdout_tail.lock().await.clone(), &secrets),
        stderr_tail: redact_secrets(&stderr_tail.lock().await.clone(), &secrets),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("paperclip-acp-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn make_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        make_executable(&path);
        path
    }

    fn pid_alive(pid: u32) -> bool {
        Path::new(&format!("/proc/{pid}")).exists()
    }

    fn test_ctx(dir: &Path, config: Value, prompt: &str) -> ExecCtx {
        let mut ctx = ExecCtx::new(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            config,
            dir.to_path_buf(),
        );
        ctx.prompt = prompt.to_owned();
        if let Ok(path) = std::env::var("PATH") {
            ctx.env.insert("PATH".to_owned(), path);
        }
        ctx
    }

    fn log_chunks(events: &[AdapterEvent], stream: &str) -> Vec<String> {
        events
            .iter()
            .filter_map(|e| match e {
                AdapterEvent::Log { stream: s, chunk } if *s == stream => Some(chunk.clone()),
                _ => None,
            })
            .collect()
    }

    fn usage_values(events: &[AdapterEvent]) -> Vec<Value> {
        events
            .iter()
            .filter_map(|e| match e {
                AdapterEvent::Usage(v) => Some(v.clone()),
                _ => None,
            })
            .collect()
    }

    fn spawn_pid(events: &[AdapterEvent]) -> u32 {
        events
            .iter()
            .find_map(|e| match e {
                AdapterEvent::Spawn { pid } => Some(*pid),
                _ => None,
            })
            .expect("spawn event")
    }

    fn capture_values(path: &Path) -> Vec<Value> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    fn capture_methods(lines: &[Value]) -> Vec<String> {
        lines
            .iter()
            .filter_map(|l| l.get("method").and_then(Value::as_str).map(str::to_owned))
            .collect()
    }

    // -- pure unit tests ------------------------------------------------

    #[test]
    fn parse_version_rows() {
        assert_eq!(parse_version("0.32.1"), Some((0, 32, 1)));
        assert_eq!(parse_version("gemini 0.33.0 (build 7)"), Some((0, 33, 0)));
        assert_eq!(parse_version("v1.2.3-nightly"), Some((1, 2, 3)));
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("10.2"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn split_custom_command_rows() {
        let (program, args) =
            split_custom_command("/tmp/fake --acp --flag=value").expect("clean split");
        assert_eq!(program, PathBuf::from("/tmp/fake"));
        assert_eq!(args, vec!["--acp", "--flag=value"]);
        for bad in [
            "",
            "   ",
            "fake;rm -rf /",
            "fake|cat",
            "fake $(id)",
            "fake 'quoted'",
            "fake \"quoted\"",
            "fake `tick`",
            "fake a&b",
            "fake a>b",
            "fake a\\b",
        ] {
            assert!(split_custom_command(bad).is_err(), "rejected: {bad:?}");
        }
    }

    #[test]
    fn parse_engine_matrix() {
        let obj = |v: Value| {
            let mut m = Map::new();
            if !v.is_null() {
                m.insert("engine".to_owned(), v);
            }
            m
        };
        assert_eq!(
            parse_engine(&obj(Value::Null), "claude_local", true).unwrap(),
            Engine::Cli
        );
        assert_eq!(
            parse_engine(&obj(json!("cli")), "claude_local", true).unwrap(),
            Engine::Cli
        );
        assert_eq!(
            parse_engine(&obj(json!("acp")), "claude_local", true).unwrap(),
            Engine::Acp
        );
        assert!(parse_engine(&obj(json!("acp")), "grok_local", false).is_err());
        assert!(parse_engine(&obj(json!("ACP")), "claude_local", true).is_err());
        assert!(parse_engine(&obj(json!("turbo")), "claude_local", true).is_err());
        assert!(parse_engine(&obj(json!(3)), "claude_local", true).is_err());
    }

    #[tokio::test]
    async fn resolve_builtin_spawn_table() {
        let dir = temp_dir("resolve");
        let claude = resolve_builtin("claude_local", &test_ctx(&dir, Value::Null, ""), None)
            .await
            .unwrap();
        assert_eq!(claude.program, PathBuf::from("claude-agent-acp"));
        assert!(claude.args.is_empty());
        let codex = resolve_builtin("codex_local", &test_ctx(&dir, Value::Null, ""), None)
            .await
            .unwrap();
        assert_eq!(codex.program, PathBuf::from("codex-acp"));
        let kimi = resolve_builtin("kimi_local", &test_ctx(&dir, Value::Null, ""), None)
            .await
            .unwrap();
        assert_eq!(kimi.program, PathBuf::from("kimi"));
        assert_eq!(kimi.args, vec!["acp"]);
        // Grok spawn arm landed on the phase 7 section 4.3 fake
        // spike pass: bare candidate, no ancestor walk.
        let grok = resolve_builtin("grok_local", &test_ctx(&dir, Value::Null, ""), None)
            .await
            .unwrap();
        assert_eq!(grok.program, PathBuf::from("grok"));
        assert_eq!(grok.args, vec!["agent", "stdio"]);
        assert_eq!(grok.vendor, "grok_local");
        assert!(
            resolve_builtin("cursor", &test_ctx(&dir, Value::Null, ""), None)
                .await
                .is_err()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gemini_version_rewrite_rows() {
        for (version, expected) in [
            ("0.32.9", "--experimental-acp"),
            ("0.33.0", "--acp"),
            ("not a version", "--acp"),
        ] {
            let dir = temp_dir("gemini");
            let bin_dir = dir.join("node_modules/.bin");
            std::fs::create_dir_all(&bin_dir).expect("bin dir");
            let quoted = format!("{version:?}");
            let body = format!("#!/usr/bin/env python3\nimport sys\nprint({quoted})\n");
            write_script(&bin_dir, "gemini", &body);
            let spec = resolve_builtin("gemini_local", &test_ctx(&dir, Value::Null, ""), None)
                .await
                .unwrap();
            assert_eq!(spec.args, vec![expected], "version {version}");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gemini_probe_obeys_local_spawn_admission() {
        #[derive(Debug)]
        struct RefuseSpawn;

        #[async_trait::async_trait]
        impl crate::LocalSpawnGuard for RefuseSpawn {
            async fn spawn(
                &self,
                _spawn: crate::LocalChildSpawn,
            ) -> Result<crate::LocalChild, AdapterError> {
                Err(AdapterError::Cancelled)
            }

            async fn finish_probe(&self, _pid: u32) -> Result<(), AdapterError> {
                unreachable!("probe never started")
            }
        }

        let dir = std::env::temp_dir().join(format!("phase44-gemini-{}", uuid::Uuid::new_v4()));
        let bin_dir = dir.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).unwrap();
        let marker = dir.join("version-probed");
        write_script(
            &bin_dir,
            "gemini",
            &format!("#!/bin/sh\n: > {:?}\nprintf '0.33.0\n'\n", marker),
        );
        let mut ctx = test_ctx(&dir, json!({"engine": "acp"}), "fixture");
        ctx.local_spawn_guard = Some(Arc::new(RefuseSpawn));
        assert!(!ctx.cancellation.is_cancelled());
        let adapter = crate::Registry::new()
            .from_config("gemini_local", ctx.config.clone())
            .unwrap();
        let (events, _receiver) = mpsc::channel(4);
        let result = adapter.execute(&ctx, events).await;
        assert!(matches!(result, Err(AdapterError::Cancelled)), "{result:?}");
        assert!(
            !marker.exists(),
            "Gemini version probe bypassed local spawn admission"
        );
    }

    #[tokio::test]
    async fn gemini_version_probe_env_cleared() {
        let dir = temp_dir("gemini-env");
        let bin_dir = dir.join("node_modules/.bin");
        std::fs::create_dir_all(&bin_dir).expect("bin dir");
        let capture = dir.join("probe-env.txt");
        let body = format!(
            "#!/usr/bin/env python3\nimport os\nwith open({:?}, \"w\") as f:\n    f.write(''.join(k + '=' + v + '\\n' for k, v in sorted(os.environ.items())))\nprint('0.33.0')\n",
            capture.to_string_lossy().into_owned()
        );
        write_script(&bin_dir, "gemini", &body);
        // SAFETY: unique key read by no other test; removed before asserts.
        unsafe {
            std::env::set_var("PL_TEST_PROBE_SECRET", "probe-secret-value");
        }
        let spec = resolve_builtin("gemini_local", &test_ctx(&dir, Value::Null, ""), None)
            .await
            .unwrap();
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("PL_TEST_PROBE_SECRET");
        }
        assert_eq!(spec.args, vec!["--acp"]);
        let dumped = std::fs::read_to_string(&capture).expect("probe env capture");
        assert!(
            !dumped.contains("PL_TEST_PROBE_SECRET"),
            "secret name leaked to probe: {dumped}"
        );
        assert!(
            !dumped.contains("probe-secret-value"),
            "secret value leaked to probe: {dumped}"
        );
        if let Ok(path) = std::env::var("PATH") {
            assert!(
                dumped.contains(&format!("PATH={path}")),
                "PATH passthrough missing: {dumped}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- fake ACP agent + live-protocol tests ---------------------------

    const FAKE_AGENT: &str = r#"#!/usr/bin/env python3
import sys, json, subprocess, time

capture_path = sys.argv[1]
mode = sys.argv[2] if len(sys.argv) > 2 else "happy"
cap = open(capture_path, "a", buffering=1)

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def send_raw(text):
    sys.stdout.write(text + "\n")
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
        if mode == "hang_init":
            time.sleep(30)
        if mode == "tools":
            result(mid, {"protocolVersion": 1,
                         "agentCapabilities": {"mcpCapabilities": {"http": True}}})
        elif mode == "bad_version":
            result(mid, {"protocolVersion": 2, "agentCapabilities": {}})
        else:
            result(mid, {"protocolVersion": 1, "agentCapabilities": {}})
    elif method == "session/load":
        if mode == "loadfail":
            error(mid, -32000, "session not found")
        else:
            notif({"sessionUpdate": "usage_update", "used": 1, "size": 100,
                   "cost": {"amount": 0.25, "currency": "USD"}})
            notif({"sessionUpdate": "usage_update", "used": 2, "size": 100})
            result(mid, {"models": {"currentModelId": "claude-opus-5-5"}})
    elif method == "session/new":
        result(mid, {"sessionId": "sess-new" if mode == "loadfail" else "sess-1"})
        if mode == "stalled_input":
            time.sleep(8)
    elif method == "session/set_config_option":
        if params.get("value") == "max":
            error(mid, -32603, "Unknown config option")
        else:
            result(mid, {"configOptions": []})
    elif method == "session/prompt":
        if mode == "happy":
            send_raw("this is not json")
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "Hello "}})
            notif({"sessionUpdate": "agent_thought_chunk",
                   "content": {"type": "text", "text": "thinking"}})
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "world"}})
            notif({"sessionUpdate": "tool_call", "toolCallId": "t1",
                   "title": "tool call", "status": "in_progress"})
            notif({"sessionUpdate": "tool_call_update", "toolCallId": "t1",
                   "title": "run tests", "status": "completed"})
            notif({"sessionUpdate": "usage_update", "used": 42, "size": 100,
                   "cost": {"amount": 0.5, "currency": "USD"},
                   "_meta": {"usage": {"input_tokens": 10, "output_tokens": 2,
                                       "cache_creation_input_tokens": 5}}})
            send({"jsonrpc": "2.0", "id": 9001,
                  "method": "session/request_permission",
                  "params": {"sessionId": "sess-1",
                             "toolCall": {"toolCallId": "t1"}}})
            read_msg()
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "done"}})
            result(mid, {"stopReason": "end_turn"})
        elif mode == "split":
            for piece in ["It is plum-", "tree-", "42. And pl"]:
                notif({"sessionUpdate": "agent_message_chunk",
                       "content": {"type": "text", "text": piece}})
            notif({"sessionUpdate": "tool_call", "toolCallId": "t1",
                   "title": "run tests", "status": "completed"})
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "ums"}})
            result(mid, {"stopReason": "end_turn"})
        elif mode == "background":
            subprocess.Popen(
                ["/bin/sh", "-c", 'for i in $(seq 100); do if [ -e "$1" ]; then : > "$2"; exit; fi; sleep 0.05; done',
                 "fixture", capture_path + ".release", capture_path + ".helper"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            result(mid, {"stopReason": "end_turn"})
        elif mode == "refused":
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "no"}})
            result(mid, {"stopReason": "refused",
                         "usage": {"inputTokens": 7, "outputTokens": 8}})
        elif mode == "nostop":
            result(mid, {})
        elif mode == "costly_cancel":
            notif({"sessionUpdate": "usage_update", "used": 42, "size": 100,
                   "cost": {"amount": 0.5, "currency": "USD"},
                   "_meta": {"usage": {"input_tokens": 10, "output_tokens": 2}}})
            notif({"sessionUpdate": "usage_update", "used": 43, "size": 100})
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "started"}})
            read_msg()
            send({"jsonrpc": "2.0", "id": 900, "method": "session/request_permission",
                  "params": {}})
            while (read_msg() or {}).get("id") != 900:
                pass
            result(mid, {"stopReason": "cancelled",
                         "usage": {"inputTokens": 20, "outputTokens": 4}})
            notif({"sessionUpdate": "usage_update", "used": 44, "size": 100,
                   "cost": {"amount": 0.75, "currency": "USD"}})
            break
        elif mode == "cancel":
            notif({"sessionUpdate": "agent_message_chunk",
                   "content": {"type": "text", "text": "started"}})
            while True:
                nxt = read_msg()
                if nxt is None:
                    break
                time.sleep(0.02)
            break
        else:
            result(mid, {"stopReason": "end_turn"})
    elif method is not None and mid is not None:
        error(mid, -32601, "unknown method")
"#;

    struct Harness {
        dir: PathBuf,
        spec: SpawnSpec,
        capture: PathBuf,
    }

    async fn harness(mode: &str) -> Harness {
        let dir = temp_dir("fake");
        let script = write_script(&dir, "fake_acp.py", FAKE_AGENT);
        let capture = dir.join("capture.jsonl");
        let custom = format!("{} {} {}", script.display(), capture.display(), mode);
        let spec = resolve_builtin(
            "claude_local",
            &test_ctx(&dir, Value::Null, ""),
            Some(&custom),
        )
        .await
        .expect("custom spec");
        Harness { dir, spec, capture }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelling_acp_interrupts_a_blocked_prompt_write() {
        let h = harness("stalled_input").await;
        let ctx = test_ctx(&h.dir, Value::Null, &"x".repeat(1024 * 1024));
        let cancellation = ctx.cancellation.clone();
        let (events, mut observed) = mpsc::channel(32);
        let mut run = tokio::spawn(async move {
            execute_with_options(
                &ctx,
                &h.spec,
                events,
                AcpOptions {
                    cancel_grace: Some(Duration::from_millis(100)),
                    ..AcpOptions::default()
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(event) = observed.recv().await {
                if matches!(event, AdapterEvent::Dispatched) {
                    return;
                }
            }
            panic!("ACP fixture exited before dispatch");
        })
        .await
        .expect("ACP fixture did not reach the prompt");
        tokio::time::sleep(Duration::from_millis(80)).await;
        cancellation.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(3), &mut run).await;
        if ended.is_err() {
            run.abort();
            let _ = run.await;
        }
        let result = ended
            .expect("cancellation did not interrupt the blocked prompt write")
            .unwrap()
            .unwrap();
        assert_eq!(result.error.as_deref(), Some("cancelled"));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn successful_acp_turn_leaves_cooperative_leaders_helper_running() {
        let h = harness("background").await;
        let ctx = test_ctx(&h.dir, Value::Null, "fixture");
        let (result, _) = execute_settled(&ctx, &h.spec, AcpOptions::default()).await;
        assert_eq!(result.error, None);
        std::fs::write(h.capture.with_extension("jsonl.release"), []).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while !h.capture.with_extension("jsonl.helper").exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("successful ACP turn killed the helper before it could respond");
    }

    /// Execute and drain events, retrying only the ETXTBSY spawn
    /// race a just-written fake script can hit under parallel load
    /// (vendor.rs `run_via_registry` precedent; a spawn-stage
    /// failure means the fake never ran, so its capture file is
    /// untouched and the retry cannot duplicate lines).
    async fn execute_settled(
        ctx: &ExecCtx,
        spec: &SpawnSpec,
        options: AcpOptions,
    ) -> (ExecResult, Vec<AdapterEvent>) {
        for attempt in 0..3 {
            let (tx, mut rx) = mpsc::channel(256);
            match execute_with_options(ctx, spec, tx, options).await {
                Ok(result) => {
                    let mut events = Vec::new();
                    while let Ok(event) = rx.try_recv() {
                        events.push(event);
                    }
                    return (result, events);
                }
                Err(AdapterError::Spawn(msg)) if attempt < 2 && msg.contains("Text file busy") => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => panic!("execute settles: {e:?}"),
            }
        }
        unreachable!("retry loop returns or panics");
    }

    async fn run_case(
        mode: &str,
        config: Value,
        options: AcpOptions,
    ) -> (ExecResult, Vec<AdapterEvent>, Vec<Value>) {
        let h = harness(mode).await;
        let ctx = test_ctx(&h.dir, config, "do the thing verbatim");
        let (result, events) = execute_settled(&ctx, &h.spec, options).await;
        let capture = capture_values(&h.capture);
        let _ = std::fs::remove_dir_all(&h.dir);
        (result, events, capture)
    }

    #[tokio::test]
    async fn a_program_that_can_use_them_gets_the_tools_of_the_server() {
        let h = harness("tools").await;
        let mut ctx = test_ctx(&h.dir, json!({}), "go");
        let url = "http://localhost:1/api/mcp/project-tools".to_owned();
        ctx.tools.push(ToolServer {
            name: ToolServer::PROJECTS,
            url: url.clone(),
        });
        ctx.env
            .insert(RUN_TOKEN_ENV.to_owned(), "run-token".to_owned());
        let _ = execute_settled(&ctx, &h.spec, AcpOptions::default()).await;
        let capture = capture_values(&h.capture);
        let _ = std::fs::remove_dir_all(&h.dir);
        let new = capture.iter().find(|line| line["method"] == "session/new");
        let authorization = json!({ "name": "Authorization", "value": "Bearer run-token" });
        assert_eq!(
            new.unwrap()["params"]["mcpServers"],
            json!([{
                "type": "http", "name": "paperclip_projects", "url": url,
                "headers": [authorization],
            }])
        );
    }

    #[tokio::test]
    async fn happy_streaming_usage_and_permission_deny() {
        let (result, events, capture) = run_case("happy", json!({}), AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        assert_eq!(result.error, None);

        let methods = capture_methods(&capture);
        assert_eq!(
            methods[..3],
            ["initialize", "session/new", "session/prompt"]
        );
        for line in &capture {
            if line.get("method").and_then(Value::as_str) == Some("session/new")
                || line.get("method").and_then(Value::as_str) == Some("session/load")
            {
                assert_eq!(
                    line["params"]["mcpServers"],
                    json!([]),
                    "it did not say that it can use them"
                );
            }
        }
        let prompt_line = capture
            .iter()
            .find(|l| l.get("method").and_then(Value::as_str) == Some("session/prompt"))
            .expect("prompt line");
        assert_eq!(
            prompt_line["params"]["prompt"][0]["text"],
            json!("do the thing verbatim")
        );
        let init_line = &capture[0];
        assert_eq!(init_line["params"]["protocolVersion"], json!(1));
        assert_eq!(
            init_line["params"]["clientCapabilities"]["terminal"],
            json!(false)
        );

        // Permission request answered cancelled, never approved.
        let reply = capture
            .iter()
            .find(|l| l.get("id").and_then(Value::as_u64) == Some(9001))
            .expect("permission reply captured");
        assert_eq!(reply["result"]["outcome"]["outcome"], json!("cancelled"));
        assert!(reply.get("error").is_none());

        let stdout = log_chunks(&events, "stdout");
        assert!(stdout.iter().any(|c| c == "Hello "), "stdout: {stdout:?}");
        // It may come in pieces, as its end could begin a secret.
        assert!(stdout.concat().contains("Hello world"));
        assert!(stdout.iter().any(|c| c == "done"));
        let thought = log_chunks(&events, "thought");
        assert!(
            thought.iter().any(|c| c == "thinking"),
            "thought: {thought:?}"
        );
        // Placeholder tool call coalesced: exactly one real-title line.
        let tool_lines: Vec<&String> = stdout
            .iter()
            .filter(|c| c.contains("acp.tool_call"))
            .collect();
        assert_eq!(tool_lines.len(), 1, "{tool_lines:?}");
        assert!(tool_lines[0].contains("run tests"));
        assert!(stdout.iter().any(|c| c.contains("acp.usage_update")));

        let usage = usage_values(&events);
        assert_eq!(usage.len(), 2, "provisional + terminal usage: {usage:?}");
        assert_eq!(usage[0]["complete"], json!(false));
        assert_eq!(usage[0]["used"], json!(42));
        assert_eq!(usage[0]["provider"], json!("anthropic"));
        assert_eq!(usage[1]["complete"], json!(true));
        assert_eq!(usage[1]["used"], json!(42));
        assert_eq!(usage[1]["costUsd"], json!(0.5));
        assert_eq!(usage[1]["inputTokens"], json!(15));
        assert_eq!(usage[1]["cacheCreationInputTokens"], json!(5));

        let meta = events.iter().find_map(|e| match e {
            AdapterEvent::Meta(v) => Some(v.clone()),
            _ => None,
        });
        assert_eq!(meta.expect("meta")["acpSessionId"], json!("sess-1"));
        assert!(events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)));
    }

    #[tokio::test]
    async fn a_session_goes_on_with_its_settings_and_only_its_own_cost() {
        let config = json!({ "sessionId": "sess-old", "effort": "high" });
        let (result, events, capture) = run_case("happy", config, AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        assert_eq!(
            capture_methods(&capture)[..4],
            [
                "initialize",
                "session/load",
                "session/set_config_option",
                "session/prompt"
            ]
        );
        assert_eq!(
            capture[2]["params"],
            json!({ "sessionId": "sess-old", "configId": "effort", "value": "high" })
        );
        let usage = usage_values(&events);
        let last = usage.last().expect("usage");
        // The rest was of earlier turns, and is never told as of this one.
        assert_eq!(last["costUsd"], json!(0.25), "{last}");
        assert!(
            usage.iter().all(|told| told["used"] == json!(42)),
            "{usage:?}"
        );
        assert_eq!(last["model"], json!("claude-opus-5-5"), "{last}");

        // Not every model thinks as hard as it is told.
        let config = json!({ "effort": "max" });
        let (result, events, _) = run_case("happy", config, AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        let told = log_chunks(&events, "stderr");
        assert!(told.iter().any(|word| word.contains("max")), "{told:?}");
    }

    #[tokio::test]
    async fn session_load_failure_retries_session_new() {
        let (result, events, capture) = run_case(
            "loadfail",
            json!({ "sessionId": "sess-old" }),
            AcpOptions::default(),
        )
        .await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        let methods = capture_methods(&capture);
        assert_eq!(
            methods,
            [
                "initialize",
                "session/load",
                "session/new",
                "session/prompt"
            ]
        );
        assert_eq!(capture[1]["params"]["sessionId"], json!("sess-old"));
        let meta = events.iter().find_map(|e| match e {
            AdapterEvent::Meta(v) => Some(v.clone()),
            _ => None,
        });
        assert_eq!(meta.expect("meta")["acpSessionId"], json!("sess-new"));
    }

    #[tokio::test]
    async fn refused_stop_reason_and_response_usage() {
        let (result, events, _capture) =
            run_case("refused", json!({}), AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("refused"));
        let usage = usage_values(&events);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["inputTokens"], json!(7));
        assert_eq!(usage[0]["outputTokens"], json!(8));
        assert_eq!(usage[0]["complete"], json!(true));
        assert_eq!(usage[0]["provider"], json!("anthropic"));
    }

    #[tokio::test]
    async fn handshake_timeout_kills_child() {
        let started = Instant::now();
        let (result, events, _capture) = run_case(
            "hang_init",
            json!({}),
            AcpOptions {
                handshake_timeout: Some(Duration::from_millis(300)),
                cancel_grace: None,
            },
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("acp handshake timeout"));
        assert!(!pid_alive(spawn_pid(&events)), "child pid must be dead");
    }

    #[tokio::test]
    async fn what_a_turn_cost_is_known_also_when_it_is_called_off() {
        let h = harness("costly_cancel").await;
        let ctx = test_ctx(&h.dir, json!({}), "long task");
        let token = ctx.cancellation.clone();
        let (tx, mut rx) = mpsc::channel(256);
        let options = AcpOptions {
            handshake_timeout: None,
            cancel_grace: Some(Duration::from_secs(5)),
        };
        let spec = h.spec.clone();
        let run = tokio::spawn(async move { execute_with_options(&ctx, &spec, tx, options).await });
        let mut used = Vec::new();
        let listens = async {
            while let Some(event) = rx.recv().await {
                match event {
                    AdapterEvent::Usage(told) => used.push(told),
                    AdapterEvent::Log { chunk, .. } if chunk == "started" => {
                        // The notice after it did not say it again.
                        let last = used.last().unwrap();
                        assert_eq!(last["costUsd"], json!(0.5), "{last}");
                        assert_eq!(last["inputTokens"], json!(10), "{last}");
                        token.cancel();
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(20), listens)
            .await
            .expect("it should end");
        let result = run.await.unwrap().unwrap();
        assert_eq!(result.error.as_deref(), Some("cancelled"));
        let last = used.last().unwrap();
        assert_eq!(last["costUsd"], json!(0.75), "{last}");
        assert_eq!(last["inputTokens"], json!(20), "{last}");
        assert_eq!(last["complete"], json!(false), "{last}");
    }

    #[tokio::test]
    async fn a_secret_said_in_pieces_is_hidden_and_nothing_is_lost() {
        let h = harness("split").await;
        let mut ctx = test_ctx(&h.dir, json!({}), "long task");
        ctx.env.insert("KEY".into(), "plum-tree-42".into());
        let (result, events) = execute_settled(&ctx, &h.spec, AcpOptions::default()).await;
        assert_eq!(result.error, None);
        let said = log_chunks(&events, "stdout").concat();
        let (before, after) = said.split_once("{").unwrap();
        assert_eq!(before, "It is ***. And pl");
        assert!(after.ends_with("}ums"), "{said}");

        // What waits is told also when it is called off.
        let h = harness("cancel").await;
        let mut ctx = test_ctx(&h.dir, json!({}), "long task");
        ctx.env.insert("KEY".into(), "started-plum-tree".into());
        let token = ctx.cancellation.clone();
        let options = AcpOptions {
            handshake_timeout: None,
            cancel_grace: Some(Duration::from_millis(200)),
        };
        let calls_off = async {
            while !std::fs::read_to_string(&h.capture).is_ok_and(|told| told.contains("long task"))
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
            token.cancel();
        };
        let runs = execute_settled(&ctx, &h.spec, options);
        let ((result, events), ()) = tokio::join!(runs, calls_off);
        assert_eq!(result.error.as_deref(), Some("cancelled"));
        assert_eq!(log_chunks(&events, "stdout").concat(), "started");
    }

    #[tokio::test]
    async fn cancel_mid_stream_kills_ignoring_agent() {
        let h = harness("cancel").await;
        let ctx = test_ctx(&h.dir, json!({}), "long task");
        let token = ctx.cancellation.clone();
        let (tx, mut rx) = mpsc::channel(256);
        let spec = h.spec.clone();
        let task = tokio::spawn(async move {
            execute_with_options(
                &ctx,
                &spec,
                tx,
                AcpOptions {
                    handshake_timeout: None,
                    cancel_grace: Some(Duration::from_millis(200)),
                },
            )
            .await
        });
        let mut seen_started = false;
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !seen_started {
            match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                Ok(Some(event)) => {
                    if matches!(&event, AdapterEvent::Log { chunk, .. } if chunk == "started") {
                        seen_started = true;
                    }
                    events.push(event);
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(seen_started, "fake agent chunk observed before cancel");
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .expect("execute settles after cancel")
            .expect("task join")
            .expect("execute settles");
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("cancelled"));
        assert!(!result.timed_out);
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(!pid_alive(spawn_pid(&events)), "cancelled child pid dead");
        let capture = capture_values(&h.capture);
        assert!(
            capture_methods(&capture)
                .iter()
                .any(|m| m == "session/cancel"),
            "session/cancel sent: {}",
            capture_methods(&capture).join(",")
        );
        let _ = std::fs::remove_dir_all(&h.dir);
    }

    // -- grok ACP spike (phase 7 contract section 4.3) -------------------
    //
    // Fake-harness only, run BEFORE any grok wiring existed: the
    // harness drives the Phase 5 client directly through a custom
    // command (`split_custom_command` -> `SpawnSpec` ->
    // `execute_with_options`), exactly as `harness()` above does,
    // plus a fake binary named `grok` asserting the candidate
    // `[agent, stdio]` argv. This proves the client handles a
    // grok-shaped turn; it proves nothing about the real
    // `grok agent stdio` server (handshake, vocabulary, usage
    // emission stay coordinator-check territory, contract 4.4).
    // Consumed wire fields enumerated per contract 4.3 point 10:
    // initialize `protocolVersion`; session `sessionId`; update
    // kind + `content.text` + tool title/status +
    // `used/size/cost/breakdown`; prompt `stopReason` +
    // `usage.inputTokens/outputTokens`; permission reply
    // `outcome.outcome`. `_meta.usage` only counts when nothing better is said.

    async fn grok_harness(mode: &str) -> (PathBuf, SpawnSpec, PathBuf) {
        let dir = temp_dir("grok-spike");
        let script = write_script(&dir, "fake_acp.py", FAKE_AGENT);
        let capture = dir.join("capture.jsonl");
        let custom = format!("{} {} {}", script.display(), capture.display(), mode);
        let spec = resolve_builtin(
            "grok_local",
            &test_ctx(&dir, Value::Null, ""),
            Some(&custom),
        )
        .await
        .expect("custom spec");
        (dir, spec, capture)
    }

    async fn run_grok_case(
        mode: &str,
        config: Value,
        options: AcpOptions,
    ) -> (ExecResult, Vec<AdapterEvent>, Vec<Value>) {
        let (dir, spec, capture) = grok_harness(mode).await;
        let ctx = test_ctx(&dir, config, "do the thing verbatim");
        let (result, events) = execute_settled(&ctx, &spec, options).await;
        let lines = capture_values(&capture);
        let _ = std::fs::remove_dir_all(&dir);
        (result, events, lines)
    }

    /// FAKE_AGENT re-pointed at argv[3]/argv[4] and fronted with an
    /// assertion that argv[1:3] is exactly the candidate spawn.
    fn grok_named_script() -> String {
        let body = FAKE_AGENT
            .replace("capture_path = sys.argv[1]", "capture_path = sys.argv[3]")
            .replace(
                "mode = sys.argv[2] if len(sys.argv) > 2 else \"happy\"",
                "mode = sys.argv[4] if len(sys.argv) > 4 else \"happy\"",
            );
        let (first, rest) = body.split_once('\n').expect("fake has shebang");
        format!(
            "{first}\nimport sys\nif sys.argv[1:3] != [\"agent\", \"stdio\"]:\n    sys.stderr.write(\"unexpected argv: \" + repr(sys.argv[1:]) + \"\\n\")\n    sys.exit(2)\n{rest}"
        )
    }

    #[tokio::test]
    async fn grok_spike_candidate_spawn_shape_happy_turn() {
        let dir = temp_dir("grok-shape");
        let script = write_script(&dir, "grok", &grok_named_script());
        let capture = dir.join("capture.jsonl");
        let custom = format!(
            "{} agent stdio {} happy",
            script.display(),
            capture.display()
        );
        let spec = resolve_builtin(
            "grok_local",
            &test_ctx(&dir, Value::Null, ""),
            Some(&custom),
        )
        .await
        .expect("custom spec");
        assert_eq!(spec.vendor, "grok_local");
        assert_eq!(spec.args[..2], ["agent", "stdio"], "candidate argv");
        let ctx = test_ctx(&dir, json!({}), "do the thing verbatim");
        let (result, events) = execute_settled(&ctx, &spec, AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        assert_eq!(result.error, None);

        let lines = capture_values(&capture);
        let methods = capture_methods(&lines);
        assert_eq!(
            methods[..3],
            ["initialize", "session/new", "session/prompt"]
        );
        for line in &lines {
            if matches!(
                line.get("method").and_then(Value::as_str),
                Some("session/new" | "session/load")
            ) {
                assert_eq!(line["params"]["mcpServers"], json!([]));
            }
        }
        assert_eq!(
            lines[2]["params"]["prompt"],
            json!([{"type": "text", "text": "do the thing verbatim"}])
        );
        assert_eq!(lines[0]["params"]["protocolVersion"], json!(1));
        assert_eq!(
            lines[0]["params"]["clientCapabilities"]["fs"]["readTextFile"],
            json!(false)
        );
        assert_eq!(
            lines[0]["params"]["clientCapabilities"]["terminal"],
            json!(false)
        );
        // Deny-all: cancelled outcome, no error field.
        let reply = lines
            .iter()
            .find(|l| l.get("id").and_then(Value::as_u64) == Some(9001))
            .expect("permission reply captured");
        assert_eq!(reply["result"]["outcome"]["outcome"], json!("cancelled"));
        assert!(reply.get("error").is_none());
        // Stdout purity: every captured client line is valid JSON.
        let raw = std::fs::read_to_string(&capture).expect("capture");
        for raw_line in raw.lines() {
            assert!(
                serde_json::from_str::<Value>(raw_line).is_ok(),
                "client wrote non-JSON line: {raw_line}"
            );
        }

        let stdout = log_chunks(&events, "stdout");
        let said = stdout.concat();
        assert!(
            said.contains("Hello world") && said.contains("done"),
            "{said}"
        );
        assert!(
            log_chunks(&events, "thought")
                .iter()
                .any(|c| c == "thinking")
        );
        let tool_lines: Vec<&String> = stdout
            .iter()
            .filter(|c| c.contains("acp.tool_call"))
            .collect();
        assert_eq!(tool_lines.len(), 1, "{tool_lines:?}");
        assert!(tool_lines[0].contains("run tests"));

        let usage = usage_values(&events);
        assert_eq!(usage.len(), 2, "checkpoint + terminal: {usage:?}");
        assert_eq!(usage[0]["provider"], json!("grok"));
        assert_eq!(usage[0]["used"], json!(42));
        assert_eq!(usage[0]["complete"], json!(false));
        assert_eq!(usage[1]["complete"], json!(true));
        assert_eq!(usage[1]["used"], json!(42));
        assert_eq!(usage[1]["costUsd"], json!(0.5));
        assert_eq!(usage[1]["inputTokens"], json!(15));
        assert_eq!(usage[1]["cacheCreationInputTokens"], json!(5));

        let meta = events.iter().find_map(|e| match e {
            AdapterEvent::Meta(v) => Some(v.clone()),
            _ => None,
        });
        let meta = meta.expect("meta");
        assert_eq!(meta["adapterType"], json!("grok_local"));
        assert_eq!(meta["acpSessionId"], json!("sess-1"));
        assert!(events.iter().any(|e| matches!(e, AdapterEvent::Dispatched)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grok_spike_skip_permissions_still_denies() {
        // `dangerouslySkipPermissions` keeps CLI meaning only: the
        // ACP gate outcome is byte-identical (cancelled, exit 0).
        let (result, _events, capture) = run_grok_case(
            "happy",
            json!({ "dangerouslySkipPermissions": true }),
            AcpOptions::default(),
        )
        .await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        let reply = capture
            .iter()
            .find(|l| l.get("id").and_then(Value::as_u64) == Some(9001))
            .expect("permission reply captured");
        assert_eq!(reply["result"]["outcome"]["outcome"], json!("cancelled"));
        assert!(reply.get("error").is_none());
        // Metachar/empty custom commands are Config errors before
        // spawn (inherited split rule, grok row).
        assert!(split_custom_command("").is_err());
        assert!(split_custom_command("grok agent;stdio").is_err());
    }

    #[tokio::test]
    async fn grok_spike_loadfail_retry_refused_usage_and_nostop() {
        let (result, events, capture) = run_grok_case(
            "loadfail",
            json!({ "sessionId": "sess-old" }),
            AcpOptions::default(),
        )
        .await;
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        assert_eq!(
            capture_methods(&capture),
            [
                "initialize",
                "session/load",
                "session/new",
                "session/prompt"
            ]
        );
        assert_eq!(capture[1]["params"]["sessionId"], json!("sess-old"));
        let meta = events.iter().find_map(|e| match e {
            AdapterEvent::Meta(v) => Some(v.clone()),
            _ => None,
        });
        assert_eq!(meta.expect("meta")["acpSessionId"], json!("sess-new"));
        // No usage anywhere in loadfail mode: never fabricated.
        assert!(usage_values(&events).is_empty());

        let (result, events, _capture) =
            run_grok_case("refused", json!({}), AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("refused"));
        let usage = usage_values(&events);
        assert_eq!(usage.len(), 1);
        assert_eq!(usage[0]["inputTokens"], json!(7));
        assert_eq!(usage[0]["outputTokens"], json!(8));
        assert_eq!(usage[0]["complete"], json!(true));
        assert_eq!(usage[0]["provider"], json!("grok"));

        let (result, events, _capture) =
            run_grok_case("nostop", json!({}), AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(
            result.error.as_deref(),
            Some("acp turn ended without stopReason")
        );
        assert!(usage_values(&events).is_empty());
    }

    #[tokio::test]
    async fn grok_spike_bad_version_and_handshake_timeout() {
        let (result, _events, capture) =
            run_grok_case("bad_version", json!({}), AcpOptions::default()).await;
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(
            result.error.as_deref(),
            Some("unsupported ACP protocolVersion")
        );
        assert_eq!(capture_methods(&capture), ["initialize"]);

        let started = Instant::now();
        let (result, events, _capture) = run_grok_case(
            "hang_init",
            json!({}),
            AcpOptions {
                handshake_timeout: Some(Duration::from_millis(300)),
                cancel_grace: None,
            },
        )
        .await;
        assert!(started.elapsed() < Duration::from_secs(15));
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("acp handshake timeout"));
        assert!(!pid_alive(spawn_pid(&events)), "child pid must be dead");
    }

    #[tokio::test]
    async fn grok_spike_env_hygiene() {
        let dir = temp_dir("grok-env");
        let dump = dir.join("env.txt");
        let body = concat!(
            "#!/usr/bin/env python3\nimport json, os, sys\n",
            "with open(__DUMP__, \"w\") as f:\n",
            "    f.write(''.join(k + '=' + v + '\\n' for k, v in sorted(os.environ.items())))\n",
            "cap = open(sys.argv[2], \"a\", buffering=1)\n",
            "while True:\n",
            "    line = sys.stdin.readline()\n",
            "    if not line:\n        break\n",
            "    cap.write(line)\n",
            "    msg = json.loads(line)\n",
            "    m = msg.get(\"method\")\n",
            "    if m == \"initialize\":\n        r = {\"protocolVersion\": 1}\n",
            "    elif m == \"session/new\":\n        r = {\"sessionId\": \"sess-1\"}\n",
            "    elif m == \"session/prompt\":\n        r = {\"stopReason\": \"end_turn\"}\n",
            "    else:\n        continue\n",
            "    sys.stdout.write(json.dumps({\"jsonrpc\": \"2.0\", \"id\": msg.get(\"id\"), \"result\": r}) + \"\\n\")\n",
            "    sys.stdout.flush()\n",
        )
        .replace("__DUMP__", &format!("{:?}", dump.to_string_lossy().into_owned()));
        let script = write_script(&dir, "fake_env.py", &body);
        let capture = dir.join("capture.jsonl");
        let custom = format!(
            "{} {} {}",
            script.display(),
            dump.display(),
            capture.display()
        );
        let spec = resolve_builtin(
            "grok_local",
            &test_ctx(&dir, Value::Null, ""),
            Some(&custom),
        )
        .await
        .expect("custom spec");
        // SAFETY: unique key; removed before asserts (gemini probe
        // test pattern).
        unsafe {
            std::env::set_var("PL_GROK_SPIKE_SECRET", "grok-spike-secret-value");
        }
        let ctx = test_ctx(&dir, json!({}), "do the thing verbatim");
        let (result, _events) = execute_settled(&ctx, &spec, AcpOptions::default()).await;
        // SAFETY: as above.
        unsafe {
            std::env::remove_var("PL_GROK_SPIKE_SECRET");
        }
        assert_eq!(result.exit_code, Some(0), "error: {:?}", result.error);
        let dumped = std::fs::read_to_string(&dump).expect("env dump");
        assert!(!dumped.contains("PL_GROK_SPIKE_SECRET"), "{dumped}");
        assert!(!dumped.contains("grok-spike-secret-value"), "{dumped}");
        for key in [
            "PAPERCLIP_RUN_ID=",
            "PAPERCLIP_AGENT_ID=",
            "PAPERCLIP_COMPANY_ID=",
        ] {
            assert!(dumped.contains(key), "missing {key}: {dumped}");
        }
        for line in dumped.lines() {
            let key = line.split('=').next().unwrap_or("");
            // `LC_CTYPE` is added by the python3 interpreter's
            // locale coercion, not by the engine.
            assert!(
                key == "PATH" || key == "LC_CTYPE" || key.starts_with("PAPERCLIP_"),
                "unexpected env key {key:?}: {dumped}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn grok_spike_cancel_kills_group() {
        let (dir, spec, capture) = grok_harness("cancel").await;
        let ctx = test_ctx(&dir, json!({}), "long task");
        let token = ctx.cancellation.clone();
        let (tx, mut rx) = mpsc::channel(256);
        let task = tokio::spawn(async move {
            execute_with_options(
                &ctx,
                &spec,
                tx,
                AcpOptions {
                    handshake_timeout: None,
                    cancel_grace: Some(Duration::from_millis(200)),
                },
            )
            .await
        });
        let mut seen_started = false;
        let mut events = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline && !seen_started {
            match tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
                Ok(Some(event)) => {
                    if matches!(&event, AdapterEvent::Log { chunk, .. } if chunk == "started") {
                        seen_started = true;
                    }
                    events.push(event);
                }
                Ok(None) => break,
                Err(_) => {}
            }
        }
        assert!(seen_started, "fake agent chunk observed before cancel");
        token.cancel();
        let result = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .expect("execute settles after cancel")
            .expect("task join")
            .expect("execute settles");
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.error.as_deref(), Some("cancelled"));
        assert!(!result.timed_out);
        while let Ok(event) = rx.try_recv() {
            events.push(event);
        }
        assert!(!pid_alive(spawn_pid(&events)), "cancelled child pid dead");
        let lines = capture_values(&capture);
        assert!(
            capture_methods(&lines)
                .iter()
                .any(|m| m == "session/cancel"),
            "session/cancel sent: {}",
            capture_methods(&lines).join(",")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
