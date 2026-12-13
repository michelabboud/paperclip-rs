//! Shared substrate for the Phase-2 vendor CLI adapters.
//!
//! Owned by the core lane (contract section 3). Every vendor `execute`
//! spawns through [`run_child`]: no shell, `env_clear()` allowlist,
//! redaction hold-back on stdout, line-buffered parsing of complete
//! redacted lines, and the same biased timeout/cancel race and
//! process-group termination as `ProcessAdapter::execute` in `lib.rs`.
//! Vendor lanes implement [`LineParser`] for their own JSONL dialect
//! and read config through the helpers in this module; they must not
//! reimplement spawning, env handling, or redaction.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    AdapterError, AdapterEvent, ExecCtx, ExecResult, PIPE_DRAIN_TIMEOUT, RedactHoldback,
    append_tail_async, drain_reader, fmt_duration, local_exit_status, redact_secrets,
    secrets_from_args, sort_secrets, status_signal, stream_reader, terminate_group,
};

const STDOUT_FINALIZE_GRACE: Duration = Duration::from_millis(100);

/// Everything needed to spawn one vendor child process.
#[derive(Debug, Clone)]
pub(crate) struct ChildRunSpec {
    pub command: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// `None` = pipe closed empty; `Some` = write then close. Used for
    /// stdin prompt delivery (Claude/Codex/OpenCode); Gemini passes
    /// `None` and carries the prompt in argv instead.
    pub stdin_bytes: Option<String>,
    pub timeout: Option<Duration>,
    pub grace: Duration,
}

/// Transport-level outcome of a child run, before parser-error mapping.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ChildRunOutcome {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub spawn_pid: Option<u32>,
}

/// What a vendor parser extracted from the full stdout stream.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct ParseOutcome {
    pub meta: Option<Value>,
    pub usage: Option<Value>,
    pub error: Option<String>,
    pub final_text_seen: bool,
}

/// Line parser for one vendor's stdout dialect. Lines arrive complete
/// and already redacted, without a trailing newline; parsers trim.
pub(crate) trait LineParser: Send {
    fn feed_line(&mut self, line: &str);
    fn finish(self) -> ParseOutcome;
}

/// Result of [`run_child`]: transport outcome plus parser outcome.
/// Call [`RunOutcome::into_exec_result`] to apply the contract's
/// timeout > cancel > parser-error precedence (section 10).
#[derive(Debug, Clone)]
pub(crate) struct RunOutcome {
    pub outcome: ChildRunOutcome,
    pub parse: ParseOutcome,
    pub timeout: Option<Duration>,
}

impl RunOutcome {
    pub fn into_exec_result(self) -> ExecResult {
        exec_result_from_outcome(self.outcome, self.parse.error, self.timeout)
    }
}

/// Truncate a parser error message to 500 chars (contract section 8).
pub(crate) fn truncate_error(message: &str) -> String {
    message
        .chars()
        .take(500)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

/// Map a transport outcome to an [`ExecResult`] exactly like
/// `ProcessAdapter::execute` (`lib.rs`), with one addition: a parser
/// error overrides the substrate exit-code error (never a timeout or
/// cancellation) while `exit_code`/`signal`/`timed_out` are preserved.
pub(crate) fn exec_result_from_outcome(
    outcome: ChildRunOutcome,
    parser_error: Option<String>,
    timeout: Option<Duration>,
) -> ExecResult {
    let error = if outcome.timed_out {
        Some(format!("timed out after {}", fmt_duration(timeout)))
    } else if outcome.cancelled {
        Some("cancelled".to_owned())
    } else if let Some(message) = parser_error.filter(|m| !m.trim().is_empty()) {
        Some(truncate_error(&message))
    } else if let Some(code) = outcome.exit_code {
        if code == 0 {
            None
        } else {
            Some(format!("exit code {code}"))
        }
    } else if let Some(sig) = &outcome.signal {
        Some(format!("terminated by signal {sig}"))
    } else {
        Some("terminated without exit code".to_owned())
    };
    ExecResult {
        exit_code: outcome.exit_code,
        signal: outcome.signal,
        timed_out: outcome.timed_out,
        error,
        stdout_tail: outcome.stdout_tail,
        stderr_tail: outcome.stderr_tail,
    }
}

/// Spawn and supervise one child exactly like `ProcessAdapter::execute`:
/// piped stdio, `kill_on_drop`, unix process group, `env_clear()` then
/// PATH (ctx value else server PATH), then exactly `ctx.env`, then
/// `vendor_env`, then the three `PAPERCLIP_*_ID` values from ctx (these
/// always win). Config `env` is never applied here; the caller folds it
/// into `ctx.env`. Stdout goes through a redaction hold-back, is emitted
/// as `Log` chunks, and feeds `parser` one complete redacted line at a
/// time; stderr uses the shared `stream_reader` unchanged.
/// All descendants of `root` (deepest first) via /proc ppid links;
/// best-effort (empty on non-Linux or any read failure). Collected
/// BEFORE signalling, so reparenting cannot hide a grandchild that
/// called setsid out of the child's process group.
#[cfg(target_os = "linux")]
fn descendant_pids(root: u32) -> Vec<u32> {
    use std::collections::HashMap;
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            continue;
        };
        // comm is parenthesised and may contain spaces: state and
        // ppid are the first two fields after the closing paren.
        let Some(close) = stat.rfind(')') else {
            continue;
        };
        let mut fields = stat[close + 1..].split_whitespace();
        let _state = fields.next();
        let Some(ppid) = fields.next().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        children.entry(ppid).or_default().push(pid);
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if let Some(kids) = children.get(&pid) {
            for kid in kids {
                out.push(*kid);
                stack.push(*kid);
            }
        }
    }
    out.reverse();
    out
}

#[cfg(not(target_os = "linux"))]
fn descendant_pids(_root: u32) -> Vec<u32> {
    Vec::new()
}

#[cfg(unix)]
fn signal_pids(pids: &[u32], sig: nix::sys::signal::Signal) {
    use nix::sys::signal::kill;
    use nix::unistd::Pid;
    for pid in pids {
        let _ = kill(Pid::from_raw(*pid as i32), sig);
    }
}

/// Terminate the child tree: TERM every descendant (including ones
/// that left the process group via setsid) and the child's process
/// group, then KILL both after the grace period. Descendants are
/// collected before any signal so reparenting cannot hide them.
async fn terminate_tree(
    child: &mut tokio::process::Child,
    grace: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    let descendants = child.id().map(descendant_pids).unwrap_or_default();
    #[cfg(unix)]
    if !descendants.is_empty() {
        signal_pids(&descendants, nix::sys::signal::Signal::SIGTERM);
    }
    let status = terminate_group(child, grace).await;
    #[cfg(unix)]
    if !descendants.is_empty() {
        signal_pids(&descendants, nix::sys::signal::Signal::SIGKILL);
    }
    status
}

pub(crate) async fn run_child<P>(
    ctx: &ExecCtx,
    spec: ChildRunSpec,
    vendor_env: &[(String, String)],
    events: mpsc::Sender<AdapterEvent>,
    parser: P,
) -> Result<RunOutcome, AdapterError>
where
    P: LineParser + Send + 'static,
{
    let ChildRunSpec {
        command,
        argv,
        cwd,
        stdin_bytes,
        timeout,
        grace,
    } = spec;

    let mut cmd = tokio::process::Command::new(&command);
    cmd.args(&argv)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    if !cwd.as_os_str().is_empty() {
        cmd.current_dir(&cwd);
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
    for (k, v) in vendor_env {
        cmd.env(k, v);
    }
    cmd.env("PAPERCLIP_RUN_ID", ctx.run_id.to_string())
        .env("PAPERCLIP_AGENT_ID", ctx.agent_id.to_string())
        .env("PAPERCLIP_COMPANY_ID", ctx.company_id.to_string());

    let mut child = ctx.spawn_local(cmd, &format!("{command:?}")).await?;

    let spawn_pid = child.id();
    if let Some(pid) = spawn_pid {
        let _ = events.send(AdapterEvent::Spawn { pid }).await;
    }

    let stdout_tail = Arc::new(Mutex::new(String::new()));
    let stderr_tail = Arc::new(Mutex::new(String::new()));

    let mut secrets = ctx.secret_values();
    secrets.extend(secrets_from_args(&argv));
    sort_secrets(&mut secrets);

    let parser = Arc::new(std::sync::Mutex::new(parser));
    let stop_stdout = CancellationToken::new();
    let stdout_reader = child.stdout.take().map(|stdout| {
        tokio::spawn(stdout_line_reader(
            stdout,
            events.clone(),
            Arc::clone(&stdout_tail),
            secrets.clone(),
            parser.clone(),
            stop_stdout.clone(),
        ))
    });
    let stderr_reader = child.stderr.take().map(|stderr| {
        tokio::spawn(stream_reader(
            stderr,
            "stderr",
            events.clone(),
            Arc::clone(&stderr_tail),
            secrets.clone(),
        ))
    });

    // Stdin is always piped and closed: bytes are written when present,
    // and dropping the handle closes the pipe either way so a vendor CLI
    // never waits on an inherited terminal.
    if let Some(mut stdin) = child.stdin.take() {
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            if let Some(bytes) = &stdin_bytes
                && !bytes.is_empty()
            {
                let _ = stdin.write_all(bytes.as_bytes()).await;
                let _ = stdin.flush().await;
            }
        });
    }

    let mut timed_out = false;
    let mut cancelled = false;
    let status_result: std::io::Result<std::process::ExitStatus> = tokio::select! {
        biased;
        res = child.wait() => {
            if res.is_err() {
                let _ = terminate_group(&mut child, grace).await;
            }
            res
        }
        _ = tokio::time::sleep(timeout.unwrap_or(Duration::MAX)), if timeout.is_some() => {
            timed_out = true;
            terminate_tree(&mut child, grace).await
        }
        _ = ctx.cancellation.cancelled() => {
            cancelled = true;
            terminate_tree(&mut child, grace).await
        }
    };

    let deadline = tokio::time::Instant::now() + PIPE_DRAIN_TIMEOUT;
    if let Some(mut reader) = stdout_reader
        && tokio::time::timeout_at(deadline, &mut reader)
            .await
            .is_err()
    {
        stop_stdout.cancel();
        drain_reader(reader, deadline + STDOUT_FINALIZE_GRACE).await;
    }
    if let Some(reader) = stderr_reader {
        drain_reader(reader, deadline).await;
    }

    let status = local_exit_status(status_result, timed_out || cancelled)?;
    let parse = Arc::try_unwrap(parser)
        .ok()
        .and_then(|parser| parser.into_inner().ok())
        .map(LineParser::finish)
        .unwrap_or_default();

    Ok(RunOutcome {
        outcome: ChildRunOutcome {
            exit_code: status.and_then(|status| status.code()),
            signal: status.and_then(status_signal),
            timed_out,
            cancelled,
            stdout_tail: redact_secrets(&stdout_tail.lock().await.clone(), &secrets),
            stderr_tail: redact_secrets(&stderr_tail.lock().await.clone(), &secrets),
            spawn_pid,
        },
        parse,
        timeout,
    })
}

/// Stream stdout as `Log` events while feeding complete redacted lines
/// to `parser`. Text passes through [`RedactHoldback`] first, so a
/// secret split across read chunks is redacted whole before it reaches
/// the tail, the log, or the parser. A final unterminated line is fed
/// at EOF. Log emission mirrors `stream_reader`: chunks are emitted as
/// the hold-back releases them, and a dropped receiver stops emission
/// without stopping the child or the parser.
async fn stdout_line_reader<R, P>(
    mut reader: R,
    events: mpsc::Sender<AdapterEvent>,
    tail: Arc<Mutex<String>>,
    secrets: Vec<String>,
    parser: Arc<std::sync::Mutex<P>>,
    stop: CancellationToken,
) where
    R: tokio::io::AsyncRead + Unpin,
    P: LineParser,
{
    use tokio::io::AsyncReadExt;
    let mut holdback = RedactHoldback::new(secrets);
    let mut buf = [0u8; 4096];
    let mut line_buffer = String::new();
    let mut send_failed = false;
    loop {
        let chunk = tokio::select! {
            biased;
            _ = stop.cancelled() => None,
            read = reader.read(&mut buf) => match read {
                Ok(0) | Err(_) => None,
                Ok(n) => Some(holdback.push(&String::from_utf8_lossy(&buf[..n]))),
            }
        };
        let finished = chunk.is_none();
        let chunk = chunk.unwrap_or_else(|| holdback.flush());
        if !chunk.is_empty() {
            line_buffer.push_str(&chunk);
            drain_complete_lines(&mut line_buffer, &mut *parser.lock().unwrap());
            append_tail_async(&tail, &chunk).await;
            if !send_failed {
                let event = AdapterEvent::Log {
                    stream: "stdout",
                    chunk,
                };
                send_failed = tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        let _ = events.try_send(event);
                        true
                    }
                    permit = events.reserve() => match permit {
                        Ok(permit) => { permit.send(event); false }
                        Err(_) => true,
                    },
                };
            }
        }
        if finished {
            if !stop.is_cancelled() && !line_buffer.is_empty() {
                parser.lock().unwrap().feed_line(line_buffer.trim_end());
            }
            return;
        }
    }
}

fn drain_complete_lines<P: LineParser>(buffer: &mut String, parser: &mut P) {
    while let Some(idx) = buffer.find('\n') {
        let line: String = buffer.drain(..=idx).collect();
        parser.feed_line(line.trim_end_matches(['\n', '\r']));
    }
}

// ---------------------------------------------------------------------------
// Config helpers (contract section 5; string-number coercion is an error)
// ---------------------------------------------------------------------------

/// Bool config key; absent/null yields `default`, any other type is a
/// `Config` error naming the key.
pub(crate) fn get_bool(
    obj: &Map<String, Value>,
    key: &str,
    default: bool,
) -> Result<bool, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(AdapterError::Config(format!("{key} must be a boolean"))),
    }
}

/// String-array config key (`args`/`extraArgs`); absent/null yields an
/// empty vec, non-string entries are a `Config` error.
pub(crate) fn get_string_array(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Vec<String>, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(
                    item.as_str()
                        .ok_or_else(|| {
                            AdapterError::Config(format!("{key} entries must be strings"))
                        })?
                        .to_owned(),
                );
            }
            Ok(out)
        }
        Some(_) => Err(AdapterError::Config(format!(
            "{key} must be an array of strings"
        ))),
    }
}

/// Trimmed string config key; absent/null/empty-after-trim yields
/// `None`, a non-string value is a `Config` error.
pub(crate) fn get_trimmed_string(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<Option<String>, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(AdapterError::Config(format!("{key} must be a string"))),
    }
}

fn is_valid_id(value: &str, max_len: usize, extra: &[char]) -> bool {
    !value.is_empty()
        && value.len() <= max_len
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value.chars().all(|c| {
            c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' || extra.contains(&c)
        })
}

/// Validate an id-shaped config value (`[A-Za-z0-9][A-Za-z0-9._-]{0,127}`):
/// used for `sessionId` and OpenCode `variant`.
pub(crate) fn validate_id(value: &str, key: &str) -> Result<(), AdapterError> {
    if is_valid_id(value, 128, &[]) {
        Ok(())
    } else {
        Err(AdapterError::Config(format!("{key} has invalid format")))
    }
}

/// Validate a merged-config `sessionId` (contract section 5).
pub(crate) fn validate_session_id(value: &str) -> Result<(), AdapterError> {
    validate_id(value, "sessionId")
}

/// Validate an output-derived session id (contract section 8): trimmed,
/// same charset, at most 256 chars. Invalid ids are ignored, so this
/// returns `Option` instead of an error.
pub(crate) fn output_session_id(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if is_valid_id(trimmed, 256, &[]) {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

/// Validate a model string for Claude/Codex/Gemini
/// (`[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}`).
pub(crate) fn validate_model(value: &str) -> Result<(), AdapterError> {
    if is_valid_id(value, 128, &[':', '/']) {
        Ok(())
    } else {
        Err(AdapterError::Config("model has invalid format".into()))
    }
}

// ---------------------------------------------------------------------------
// Permission-bypass denylist (contract section 9.2)
// ---------------------------------------------------------------------------

const DENIED_BYPASS_FLAGS: [&str; 5] = [
    "--dangerously-skip-permissions",
    "--dangerously-bypass-approvals-and-sandbox",
    "--full-auto",
    "--yolo",
    "--always-approve",
];

fn token_is_denied_bypass(token: &str) -> bool {
    let flag = token.split('=').next().unwrap_or(token);
    DENIED_BYPASS_FLAGS.contains(&flag)
        || token == "--trust"
        || token.starts_with("--trust-")
        || token.starts_with("--trust=")
}

/// Reject permission-bypass tokens in operator `args`/`extraArgs` while
/// the vendor bypass gate is closed. Matching is exact-token and
/// `--flag=value` form; the error names the list and index, never the
/// token value. When `reject_approval_yolo` is set (Gemini), an
/// `--approval-mode` token whose value is `yolo` is also denied; other
/// approval modes pass through. When the gate is open every token
/// passes: vendor argv builders must then dedupe their own emitted
/// bypass token against `extraArgs` so it appears exactly once.
pub(crate) fn check_bypass_denylist(
    args: &[String],
    extra_args: &[String],
    gate_open: bool,
    reject_approval_yolo: bool,
) -> Result<(), AdapterError> {
    if gate_open {
        return Ok(());
    }
    for (list_name, list) in [("args", args), ("extraArgs", extra_args)] {
        for (idx, token) in list.iter().enumerate() {
            let denied = token_is_denied_bypass(token)
                || (reject_approval_yolo
                    && (token == "--approval-mode=yolo"
                        || (token == "--approval-mode"
                            && list.get(idx + 1).is_some_and(|next| next == "yolo"))));
            if denied {
                return Err(AdapterError::Config(format!(
                    "{list_name}[{idx}] contains a denied permission-bypass token"
                )));
            }
        }
    }
    // The vendor argv builders concatenate `args` then `extraArgs`, so
    // an `--approval-mode` at the end of `args` pairs with a leading
    // `yolo` in `extraArgs`. Scan the concatenation too, or the pair
    // evades the per-list check above (security review blocker).
    if reject_approval_yolo
        && args.last().is_some_and(|t| t == "--approval-mode")
        && extra_args.first().is_some_and(|t| t == "yolo")
    {
        return Err(AdapterError::Config(
            "extraArgs[0] completes a denied --approval-mode yolo pair started in args".to_owned(),
        ));
    }
    Ok(())
}

/// Whether `token` appears verbatim in `args` (for bypass dedupe).
pub(crate) fn contains_token(args: &[String], token: &str) -> bool {
    args.iter().any(|a| a == token)
}

// ---------------------------------------------------------------------------
// Usage / Meta builders (contract section 8)
// ---------------------------------------------------------------------------

/// `round(costUsd * 1e9)` clamped to `>= 0`; non-finite costs are 0.
pub(crate) fn amount_sub_cents(cost_usd: f64) -> i64 {
    if !cost_usd.is_finite() {
        return 0;
    }
    ((cost_usd * 1_000_000_000.0).round() as i64).max(0)
}

/// A token count from a JSON number: only unsigned integers count.
/// Negative, fractional, or non-number values are treated as absent.
pub(crate) fn token_count(value: &Value) -> Option<u64> {
    value.as_u64()
}

/// Fields for [`usage_value`]. Only `Some` token counts are emitted;
/// `cost_usd: None` yields `costUsd: null` with no `amountSubCents`.
#[derive(Debug, Clone, Default)]
pub(crate) struct UsageFields {
    pub provider: String,
    pub model: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub cache_read_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub complete: bool,
}

/// Build an `AdapterEvent::Usage` payload per contract section 8.
/// Heartbeat reads `amountSubCents` first, so it is computed whenever
/// the cost is known and finite.
pub(crate) fn usage_value(fields: &UsageFields) -> Value {
    let mut obj = Map::new();
    if !fields.provider.is_empty() {
        obj.insert("provider".into(), json!(fields.provider));
    }
    if let Some(model) = &fields.model {
        obj.insert("model".into(), json!(model));
    }
    if let Some(v) = fields.input_tokens {
        obj.insert("inputTokens".into(), json!(v));
    }
    if let Some(v) = fields.output_tokens {
        obj.insert("outputTokens".into(), json!(v));
    }
    if let Some(v) = fields.cached_input_tokens {
        obj.insert("cachedInputTokens".into(), json!(v));
    }
    if let Some(v) = fields.cache_read_input_tokens {
        obj.insert("cacheReadInputTokens".into(), json!(v));
    }
    if let Some(v) = fields.cache_creation_input_tokens {
        obj.insert("cacheCreationInputTokens".into(), json!(v));
    }
    if let Some(v) = fields.reasoning_tokens {
        obj.insert("reasoningTokens".into(), json!(v));
    }
    match fields.cost_usd {
        Some(cost) if cost.is_finite() => {
            obj.insert("costUsd".into(), json!(cost));
            obj.insert("amountSubCents".into(), json!(amount_sub_cents(cost)));
        }
        _ => {
            obj.insert("costUsd".into(), Value::Null);
        }
    }
    obj.insert("complete".into(), json!(fields.complete));
    Value::Object(obj)
}

/// Build an `AdapterEvent::Meta` payload. Callers pass only validated
/// values (output session ids via [`output_session_id`], models via
/// [`validate_model`]); `extras` must likewise contain no env values,
/// prompt text, or argv elements beyond `command`.
pub(crate) fn meta_value(
    adapter_type: &str,
    command: &str,
    cwd: &Path,
    session_id: Option<&str>,
    model: Option<&str>,
    extras: &[(String, Value)],
) -> Value {
    let mut obj = Map::new();
    obj.insert("adapterType".into(), json!(adapter_type));
    obj.insert("command".into(), json!(command));
    obj.insert("cwd".into(), json!(cwd.to_string_lossy()));
    if let Some(session_id) = session_id {
        obj.insert("sessionId".into(), json!(session_id));
    }
    if let Some(model) = model {
        obj.insert("model".into(), json!(model));
    }
    for (k, v) in extras {
        obj.insert(k.clone(), v.clone());
    }
    Value::Object(obj)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn outcome(exit_code: Option<i32>, timed_out: bool, cancelled: bool) -> ChildRunOutcome {
        ChildRunOutcome {
            exit_code,
            signal: None,
            timed_out,
            cancelled,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            spawn_pid: None,
        }
    }

    #[test]
    fn exec_result_precedence_timeout_then_cancel_then_parser() {
        let timeout = Some(Duration::from_secs(3));
        let r =
            exec_result_from_outcome(outcome(Some(0), true, true), Some("boom".into()), timeout);
        assert!(r.timed_out);
        assert_eq!(r.error.as_deref(), Some("timed out after 3s"));

        let r = exec_result_from_outcome(outcome(Some(0), false, true), Some("boom".into()), None);
        assert_eq!(r.error.as_deref(), Some("cancelled"));

        let r = exec_result_from_outcome(
            outcome(Some(0), false, false),
            Some("parser boom".into()),
            None,
        );
        assert_eq!(r.exit_code, Some(0));
        assert_eq!(r.error.as_deref(), Some("parser boom"));

        let r = exec_result_from_outcome(outcome(Some(3), false, false), None, None);
        assert_eq!(r.error.as_deref(), Some("exit code 3"));
    }

    #[test]
    fn denylist_exact_and_equals_forms() {
        // Phase 3 section 5.3: grok's token is denied gate-off in
        // both lists (exact and `--flag=value` forms) and accepted
        // when the gate is open (builder dedupes).
        assert!(check_bypass_denylist(&strings(&["--always-approve"]), &[], false, false).is_err());
        assert!(
            check_bypass_denylist(&[], &strings(&["--always-approve=true"]), false, false).is_err()
        );
        assert!(check_bypass_denylist(&strings(&["--always-approve"]), &[], true, false).is_ok());
        assert!(check_bypass_denylist(&strings(&["--yolo"]), &[], false, false).is_err());
        assert!(check_bypass_denylist(&[], &strings(&["--yolo=1"]), false, false).is_err());
        assert!(
            check_bypass_denylist(
                &strings(&["--dangerously-skip-permissions"]),
                &[],
                false,
                false
            )
            .is_err()
        );
        assert!(
            check_bypass_denylist(&strings(&["--trust-workspace"]), &[], false, false).is_err()
        );
        assert!(check_bypass_denylist(&strings(&["--yolo"]), &[], true, false).is_ok());
        assert!(check_bypass_denylist(&strings(&["--model", "x"]), &[], false, false).is_ok());
        // Cross-list pair: --approval-mode split from its yolo value.
        assert!(
            check_bypass_denylist(
                &strings(&["--approval-mode"]),
                &strings(&["yolo"]),
                false,
                true
            )
            .is_err()
        );
        assert!(
            check_bypass_denylist(
                &strings(&["--approval-mode"]),
                &strings(&["yolo"]),
                true,
                true
            )
            .is_ok()
        );
        // Gemini approval-mode yolo denied only when the lane asks.
        assert!(
            check_bypass_denylist(&strings(&["--approval-mode", "yolo"]), &[], false, true)
                .is_err()
        );
        assert!(
            check_bypass_denylist(&strings(&["--approval-mode", "default"]), &[], false, true)
                .is_ok()
        );
        assert!(
            check_bypass_denylist(&strings(&["--approval-mode", "yolo"]), &[], false, false)
                .is_ok()
        );
    }

    #[test]
    fn validation_helpers() {
        assert!(validate_session_id("abc-1_2.3").is_ok());
        assert!(validate_session_id("").is_err());
        assert!(validate_session_id("-abc").is_err());
        assert!(validate_session_id("a b").is_err());
        assert!(validate_model("gpt-5.6-sol").is_ok());
        assert!(validate_model("openai/gpt-5.2-codex").is_ok());
        assert!(validate_model("with space").is_err());
        assert_eq!(output_session_id("  abc  ").as_deref(), Some("abc"));
        assert_eq!(output_session_id("bad id"), None);
        assert_eq!(token_count(&json!(7)), Some(7));
        assert_eq!(token_count(&json!(-1)), None);
        assert_eq!(token_count(&json!(1.5)), None);
        assert_eq!(token_count(&json!("7")), None);
    }

    #[test]
    fn usage_and_meta_builders() {
        assert_eq!(amount_sub_cents(0.5), 500_000_000);
        assert_eq!(amount_sub_cents(-1.0), 0);
        assert_eq!(amount_sub_cents(f64::NAN), 0);

        let priced = usage_value(&UsageFields {
            provider: "anthropic".into(),
            model: Some("claude-x".into()),
            input_tokens: Some(10),
            output_tokens: Some(3),
            cost_usd: Some(0.25),
            complete: true,
            ..Default::default()
        });
        assert_eq!(priced["amountSubCents"], json!(250_000_000));
        assert_eq!(priced["costUsd"], json!(0.25));
        assert_eq!(priced["provider"], json!("anthropic"));

        let unpriced = usage_value(&UsageFields {
            provider: "openai".into(),
            complete: true,
            ..Default::default()
        });
        assert_eq!(unpriced["costUsd"], Value::Null);
        assert!(unpriced.get("amountSubCents").is_none());

        let meta = meta_value(
            "claude_local",
            "claude",
            Path::new("/tmp/work"),
            Some("sess-1"),
            None,
            &[],
        );
        assert_eq!(meta["adapterType"], json!("claude_local"));
        assert_eq!(meta["sessionId"], json!("sess-1"));
        assert!(meta.get("model").is_none());
    }

    #[test]
    fn config_helpers_reject_wrong_types() {
        let obj = json!({ "chrome": "yes", "args": [1], "model": 3 })
            .as_object()
            .unwrap()
            .clone();
        assert!(get_bool(&obj, "chrome", false).is_err());
        assert!(get_string_array(&obj, "args").is_err());
        assert!(get_trimmed_string(&obj, "model").is_err());
        assert!(get_bool(&obj, "missing", true).unwrap());
        assert_eq!(get_trimmed_string(&obj, "missing").unwrap(), None);
    }
}
