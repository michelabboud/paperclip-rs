//! Paperclip agent execution adapters.
//!
//! Phase 1 ships two pure-config substrates (ARCHITECTURE.md §Execution):
//! [`ProcessAdapter`] (tokio process, piped stdout/stderr streamed as log
//! events, process-group SIGTERM→grace→SIGKILL) and [`HttpAdapter`]
//! (single reqwest request behind an SSRF guard). Phase 2 adds typed
//! vendor CLI adapters (`claude_local`, `codex_local`, `gemini_local`,
//! `opencode_local`) under [`vendor`], built on the shared process
//! substrate. Phase 3 adds `cursor`, `grok_local`, `kimi_local`,
//! `pi_local`, and the `hermes_gateway` HTTP/SSE adapter; the
//! [`Registry`] still falls back to [`ProcessAdapter`] for every
//! other built-in type (deferred vendors stay unregistered).

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paperclip_domain::BUILT_IN_ADAPTER_TYPES;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub mod agent_key;
pub mod git_changes;
pub mod git_close;
pub mod git_login;
pub mod git_repositories;
pub mod git_worktree;
mod local_child;
pub mod service_process;
pub mod shell_job;
#[cfg(unix)]
pub mod terminal;
pub mod vendor;

pub use local_child::{LocalChild, kill_local_groups_for_exit};

pub use vendor::{
    AcpxLocalAdapter, ClaudeAdapter, CodexAdapter, CursorAdapter, CursorCloudAdapter,
    GeminiAdapter, GrokAdapter, HermesGatewayAdapter, HermesLocalAdapter, KimiAdapter,
    OpenClawGatewayAdapter, OpenCodeAdapter, PiAdapter,
};

/// Maximum bytes kept in each of `stdout_tail` / `stderr_tail`.
pub const TAIL_CAP_BYTES: usize = 8 * 1024;

/// Errors returned by adapters.
#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("invalid adapter config: {0}")]
    Config(String),
    #[error("adapter spawn failed: {0}")]
    Spawn(String),
    #[error("ssrf blocked: {0}")]
    SsrfBlocked(String),
    #[error("http request failed: {0}")]
    Http(String),
    #[error("probe failed: {0}")]
    Probe(String),
    #[error("cancelled")]
    Cancelled,
}

/// Successful probe result.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOk {
    pub message: String,
    pub details: Value,
}

impl ProbeOk {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            details: json!({}),
        }
    }

    pub fn with_details(message: impl Into<String>, details: Value) -> Self {
        Self {
            message: message.into(),
            details,
        }
    }
}

/// A synchronous local launch, prepared by the adapter.
pub type LocalChildSpawn = Box<dyn FnOnce() -> Result<LocalChild, AdapterError> + Send>;

/// Optional dispatcher admission and recording for a local launch.
#[async_trait]
pub trait LocalSpawnGuard: std::fmt::Debug + Send + Sync {
    async fn spawn(&self, spawn: LocalChildSpawn) -> Result<LocalChild, AdapterError>;
    async fn finish_probe(&self, pid: u32) -> Result<(), AdapterError>;
}

/// Where a run works: the folder, how it was chosen, the workspace, and the
/// services that run there. A run speaks of its files all the time, so these are not hidden.
pub const WORKSPACE_ENV: [&str; 10] = [
    "PAPERCLIP_WORKSPACE_CWD",
    "PAPERCLIP_WORKSPACE_SOURCE",
    "PAPERCLIP_WORKSPACE_ID",
    "PAPERCLIP_WORKSPACE_STRATEGY",
    "PAPERCLIP_WORKSPACE_REPO_URL",
    "PAPERCLIP_WORKSPACE_REPO_REF",
    "PAPERCLIP_WORKSPACE_BRANCH",
    "PAPERCLIP_WORKSPACE_WORKTREE_PATH",
    "PAPERCLIP_RUNTIME_SERVICES_JSON",
    "PAPERCLIP_RUNTIME_PRIMARY_URL",
];

/// What a run is told of why it runs, in words that are in every text. Not
/// hidden either.
pub const WAKE_ENV: [&str; 7] = [
    "PAPERCLIP_TASK_ID",
    "PAPERCLIP_ISSUE_WORK_MODE",
    "PAPERCLIP_WAKE_REASON",
    "PAPERCLIP_WAKE_COMMENT_ID",
    "PAPERCLIP_APPROVAL_ID",
    "PAPERCLIP_APPROVAL_STATUS",
    "PAPERCLIP_LINKED_ISSUE_IDS",
];

/// Words of JSON itself: without them, nothing a program writes can be read.
const PLAIN_WORDS: [&str; 3] = ["true", "false", "null"];

/// Whether the value of this variable stays in what a run writes. The server
/// sets these itself, and the home of its user is in the path of most files.
pub fn is_shown(name: &str) -> bool {
    [AGENT_HOME_ENV, API_URL_ENV, "HOME"].contains(&name)
        || WORKSPACE_ENV.contains(&name)
        || WAKE_ENV.contains(&name)
}

/// The folder of an agent's own files. Not hidden either.
pub const AGENT_HOME_ENV: &str = "AGENT_HOME";

/// Where a run reaches the server.
pub const API_URL_ENV: &str = "PAPERCLIP_API_URL";
/// What a run signs in with at the server.
pub const RUN_TOKEN_ENV: &str = "PAPERCLIP_RUN_TOKEN";

/// Tools for the program of a run over MCP. It signs in with [`RUN_TOKEN_ENV`],
/// which stands in no argument and no file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolServer {
    /// The name that programs know it by.
    pub name: &'static str,
    pub url: String,
}

impl ToolServer {
    /// Projects and new tasks.
    pub const PROJECTS: &str = "paperclip_projects";
    /// The connected apps that the agent may use. As in TS, since the names of their
    /// tools are made to fit behind it.
    pub const ASSIGNED: &str = "paperclip-assigned";
}

/// What programs read about whom they tell what they do (P101). The company
/// sets these, so an agent has none of its own, and what its program starts
/// does not see them.
pub const TELEMETRY_ENV: [&str; 27] = [
    "CLAUDE_CODE_ENABLE_TELEMETRY",
    "CLAUDE_CODE_ENHANCED_TELEMETRY_BETA",
    "ENABLE_ENHANCED_TELEMETRY_BETA",
    "OTEL_EXPORTER_OTLP_ENDPOINT",
    "OTEL_EXPORTER_OTLP_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_LOGS_HEADERS",
    "OTEL_EXPORTER_OTLP_LOGS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_LOGS_TIMEOUT",
    "OTEL_EXPORTER_OTLP_METRICS_ENDPOINT",
    "OTEL_EXPORTER_OTLP_METRICS_HEADERS",
    "OTEL_EXPORTER_OTLP_METRICS_PROTOCOL",
    "OTEL_EXPORTER_OTLP_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TIMEOUT",
    "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
    "OTEL_EXPORTER_OTLP_TRACES_HEADERS",
    "OTEL_EXPORTER_OTLP_TRACES_PROTOCOL",
    "OTEL_EXPORTER_OTLP_TRACES_TIMEOUT",
    "OTEL_LOGS_EXPORTER",
    "OTEL_LOG_ASSISTANT_RESPONSES",
    "OTEL_LOG_RAW_API_BODIES",
    "OTEL_LOG_TOOL_CONTENT",
    "OTEL_LOG_TOOL_DETAILS",
    "OTEL_LOG_USER_PROMPTS",
    "OTEL_METRICS_EXPORTER",
    "OTEL_RESOURCE_ATTRIBUTES",
    "OTEL_TRACES_EXPORTER",
];

/// Settings of Codex about whom it tells what it does.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Telemetry {
    /// As `key=value` for `-c`. With what it signs in is in the environment.
    pub settings: Vec<String>,
    /// Whether it tells somebody. Only a version is told to that is known to
    /// keep back what it is not to tell.
    pub is_on: bool,
}

/// Everything an adapter needs for one execution.
#[derive(Debug, Clone)]
pub struct ExecCtx {
    pub run_id: Uuid,
    pub agent_id: Uuid,
    pub company_id: Uuid,
    /// Adapter-specific JSON config; merged over the adapter's stored
    /// config (per-run fields win) when the adapter was built with one.
    pub config: Value,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// The folder with the skills of the agent, in `.claude/skills`, for
    /// programs that can be given one. All others are told of it.
    pub skills: Option<PathBuf>,
    /// Secrets that the program finds in files, which must not be in its
    /// output either.
    pub hidden: Vec<String>,
    /// Variables with no secret in them, though nobody else could know: those
    /// that the server set beside the key of an account.
    pub plain: Vec<String>,
    /// Where Codex tells about its run, or that it tells nobody.
    pub telemetry: Option<Telemetry>,
    /// The tools that this server has for the run.
    pub tools: Vec<ToolServer>,
    /// Execute timeout; a `timeoutSec` in config takes precedence.
    /// `Duration::ZERO` means "no ctx timeout".
    pub timeout: Duration,
    pub prompt: String,
    pub cancellation: CancellationToken,
    pub local_spawn_guard: Option<Arc<dyn LocalSpawnGuard>>,
}

impl ExecCtx {
    pub fn new(
        run_id: Uuid,
        agent_id: Uuid,
        company_id: Uuid,
        config: Value,
        cwd: PathBuf,
    ) -> Self {
        Self {
            run_id,
            agent_id,
            company_id,
            config,
            cwd,
            env: BTreeMap::new(),
            skills: None,
            hidden: Vec::new(),
            plain: Vec::new(),
            telemetry: None,
            tools: Vec::new(),
            timeout: Duration::ZERO,
            prompt: String::new(),
            cancellation: CancellationToken::new(),
            local_spawn_guard: None,
        }
    }

    pub(crate) async fn spawn_local(
        &self,
        command: tokio::process::Command,
        label: &str,
    ) -> Result<LocalChild, AdapterError> {
        let label = label.to_owned();
        let cancellation = self.cancellation.clone();
        let spawn = move || {
            if cancellation.is_cancelled() {
                return Err(AdapterError::Cancelled);
            }
            LocalChild::spawn(command)
                .map_err(|err| AdapterError::Spawn(format!("failed to spawn {label}: {err}")))
        };
        if let Some(guard) = &self.local_spawn_guard {
            guard.spawn(Box::new(spawn)).await
        } else {
            spawn()
        }
    }

    /// Values that must never appear in log output or result tails:
    /// every ctx env value of at least 4 bytes but the server's own word on
    /// where and why the run works ([`WORKSPACE_ENV`], [`WAKE_ENV`]) and its address, plus secret-ish values
    /// found in `ctx.config` (header values, values under secret-ish
    /// keys, and argv values following secret-ish flags), longest first
    /// so longer secrets are replaced before their prefixes can match.
    pub fn secret_values(&self) -> Vec<String> {
        let mut secrets: Vec<String> = self
            .env
            .iter()
            .filter(|(key, v)| {
                let is_plain = is_shown(key) || self.plain.contains(key);
                v.len() >= 4 && !is_plain && !PLAIN_WORDS.contains(&v.as_str())
            })
            .map(|(_, v)| v.clone())
            .collect();
        let hidden = self.hidden.iter().filter(|value| value.len() >= 4);
        secrets.extend(hidden.cloned());
        collect_config_secrets(&self.config, &mut secrets);
        sort_secrets(&mut secrets);
        secrets
    }

    /// Effective timeout: config `timeoutSec` beats `ctx.timeout`.
    /// Config values are clamped to at most 3600s; a NaN config value
    /// falls back to `ctx.timeout`, a non-positive one disables the
    /// timeout (existing semantics).
    pub(crate) fn effective_timeout(&self, config_timeout_sec: Option<f64>) -> Option<Duration> {
        if let Some(secs) = config_timeout_sec
            && !secs.is_nan()
        {
            return timeout_from_secs(secs);
        }
        if self.timeout > Duration::ZERO {
            return Some(
                self.timeout
                    .min(Duration::from_secs(MAX_TIMEOUT_SECS as u64)),
            );
        }
        None
    }
}

/// Events streamed out of [`Adapter::execute`] while a run is in flight.
#[derive(Debug, Clone, PartialEq)]
pub enum AdapterEvent {
    Log { stream: &'static str, chunk: String },
    Spawn { pid: u32 },
    Dispatched,
    Meta(Value),
    Usage(Value),
}

/// Terminal result of one execution.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub error: Option<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

/// One agent-runtime adapter. `probe` is mandatory; `cancel` defaults to a
/// no-op because cancellation normally flows through the
/// [`ExecCtx::cancellation`] token handed to `execute`.
#[async_trait]
pub trait Adapter: Send + Sync {
    fn type_id(&self) -> &str;

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError>;

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError>;

    async fn cancel(&self) -> Result<(), AdapterError> {
        Ok(())
    }
}

/// Merge per-run ctx config over the adapter's stored config. Non-object
/// or empty configs fall back to the other side wholesale.
pub(crate) fn merged_config(stored: &Value, ctx_config: &Value) -> Value {
    match (stored, ctx_config) {
        (Value::Object(a), Value::Object(b)) if !b.is_empty() => {
            let mut out = a.clone();
            for (k, v) in b {
                out.insert(k.clone(), v.clone());
            }
            Value::Object(out)
        }
        (_, Value::Object(b)) if !b.is_empty() => Value::Object(b.clone()),
        (Value::Object(a), _) => Value::Object(a.clone()),
        _ => json!({}),
    }
}

pub(crate) fn get_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

pub(crate) fn get_secs(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key).and_then(Value::as_f64)
}

pub(crate) fn get_string_map(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<BTreeMap<String, String>, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(m)) => {
            let mut out = BTreeMap::new();
            for (k, v) in m {
                let s = v
                    .as_str()
                    .ok_or_else(|| AdapterError::Config(format!("{key}.{k} must be a string")))?;
                out.insert(k.clone(), s.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(AdapterError::Config(format!("{key} must be an object"))),
    }
}

pub(crate) fn as_object(config: &Value, what: &str) -> Result<Map<String, Value>, AdapterError> {
    match config {
        Value::Object(m) => Ok(m.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err(AdapterError::Config(format!(
            "{what} config must be a JSON object"
        ))),
    }
}

/// Replace every occurrence of each secret (already filtered to
/// length >= 4, longest first) with `***`.
pub(crate) fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Duration clamping (never panic on hostile config values)
// ---------------------------------------------------------------------------

/// Maximum accepted execution timeout, seconds.
const MAX_TIMEOUT_SECS: f64 = 3600.0;
/// Maximum accepted termination grace period, seconds.
const MAX_GRACE_SECS: f64 = 60.0;
/// Grace period when config omits `graceSec` (or sets it to NaN).
const DEFAULT_GRACE: Duration = Duration::from_secs(15);

/// Clamp a finite-or-infinite non-negative `secs` to `[0, max_secs]` and
/// convert without panicking (`try_from_secs_f64` with a max fallback).
fn clamp_secs(secs: f64, max_secs: f64) -> Duration {
    let clamped = secs.clamp(0.0, max_secs);
    Duration::try_from_secs_f64(clamped).unwrap_or_else(|_| Duration::from_secs(max_secs as u64))
}

/// Config timeout -> `Some(clamped)` for positive values (`+inf` clamps
/// to the max), `None` for zero/negative/`-inf`. Callers handle NaN.
pub(crate) fn timeout_from_secs(secs: f64) -> Option<Duration> {
    if secs.is_nan() || secs <= 0.0 {
        return None;
    }
    Some(clamp_secs(secs, MAX_TIMEOUT_SECS))
}

/// Config grace -> clamped duration; NaN falls back to the default,
/// non-positive values mean no grace.
pub(crate) fn grace_from_secs(secs: Option<f64>) -> Duration {
    match secs {
        Some(secs) if secs.is_nan() => DEFAULT_GRACE,
        Some(secs) if secs > 0.0 => clamp_secs(secs, MAX_GRACE_SECS),
        Some(_) => Duration::ZERO,
        None => DEFAULT_GRACE,
    }
}

// ---------------------------------------------------------------------------
// Secret collection from config (headers / secret-ish keys / argv flags)
// ---------------------------------------------------------------------------

pub(crate) fn sort_secrets(secrets: &mut Vec<String>) {
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets.dedup();
}

fn push_secret(out: &mut Vec<String>, value: &str) {
    if value.len() >= 4 {
        out.push(value.to_owned());
    }
}

/// Does a config key / argv flag name look like it carries a secret?
fn is_secretish_key(lower_key: &str) -> bool {
    // "prompt" is included because the Gemini adapter delivers the
    // run prompt as a --prompt argv element; its value (issue snapshot
    // text) must be redacted if the child echoes it to stdout/stderr.
    const NEEDLES: [&str; 12] = [
        "token",
        "secret",
        "password",
        "passwd",
        "credential",
        "authorization",
        "api_key",
        "apikey",
        "api-key",
        "access_key",
        "accesskey",
        "prompt",
    ];
    NEEDLES.iter().any(|n| lower_key.contains(n))
}

/// Values in `args` that follow a secret-ish flag (`--token value`,
/// `--token=value`), plus inline `key=value` values under secret-ish
/// keys. Plain positional args are not collected. The exact flag
/// `-q` (case-sensitive) is also secret-carrying: the Hermes adapter
/// delivers the run prompt as a `-q` argv element, so its value must
/// be redacted if the child echoes it, like Gemini's `--prompt`.
/// Case-sensitivity keeps the boolean `-Q` quiet flag from collecting
/// the following argument. The grok adapter likewise delivers the run
/// prompt as `--single=<prompt>` (Phase 6 contract section 4.2), so
/// `--single` is secret-carrying in both `--single=value` and
/// separate-value forms even though "single" matches no needle.
pub(crate) fn secrets_from_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut prev_is_secret_flag = false;
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        if prev_is_secret_flag {
            push_secret(&mut out, arg);
        }
        prev_is_secret_flag = false;
        if lower.starts_with('-') {
            if let Some((key, _)) = lower.split_once('=') {
                let bare_key = key.trim_start_matches('-');
                if (arg.starts_with("-q=") || bare_key == "single" || is_secretish_key(bare_key))
                    && let Some((_, inline)) = arg.split_once('=')
                {
                    push_secret(&mut out, inline);
                }
            } else if arg == "-q"
                || lower == "--single"
                || is_secretish_key(lower.trim_start_matches('-'))
            {
                prev_is_secret_flag = true;
            }
        }
    }
    out
}

/// Collect secret-ish string values from a config JSON tree into `out`:
/// every value of a `headers` object, string values under secret-ish
/// keys, and secret-ish argv values under `args`.
fn collect_config_secrets(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (key, val) in map {
                let lower = key.to_ascii_lowercase();
                if lower == "headers" {
                    if let Value::Object(headers) = val {
                        for hv in headers.values() {
                            if let Some(s) = hv.as_str() {
                                push_secret(out, s);
                            }
                        }
                    }
                } else if lower == "args" {
                    if let Value::Array(items) = val {
                        let strs: Vec<String> = items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect();
                        out.extend(secrets_from_args(&strs));
                    }
                } else if is_secretish_key(&lower) {
                    collect_string_values(val, out);
                } else {
                    collect_config_secrets(val, out);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_config_secrets(item, out);
            }
        }
        _ => {}
    }
}

fn collect_string_values(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s) => push_secret(out, s),
        Value::Array(items) => {
            for item in items {
                collect_string_values(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_string_values(v, out);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Redaction hold-back: a secret split across stream chunks must not leak
// ---------------------------------------------------------------------------

/// Minimum trailing text held back per stream round (chars are held back
/// as bytes here, which covers at least 512 chars for ASCII and never
/// splits a char boundary).
const HOLD_BACK_BYTES: usize = 512;
/// So much of a secret at the very end is hidden, though its rest never came.
const TELLING_BYTES: usize = 8;
/// More is not held back. Only secrets that overlap each other again and again
/// come to that.
const MOST_HELD_BYTES: usize = 1024 * 1024;

/// Accumulates streamed text and emits only what no more text can turn into a
/// secret, so that one split across chunks is whole in the buffer when
/// redacted, and none is cut in two when a part is emitted.
/// The remainder is emitted (redacted) by [`RedactHoldback::flush`].
pub(crate) struct RedactHoldback {
    pending: String,
    secrets: Vec<String>,
    hold_back_bytes: usize,
}

impl RedactHoldback {
    pub(crate) fn new(secrets: Vec<String>) -> Self {
        Self {
            pending: String::new(),
            secrets,
            hold_back_bytes: HOLD_BACK_BYTES,
        }
    }

    /// For what somebody reads while it is written: nothing waits that cannot
    /// be the beginning of a secret.
    pub(crate) fn of_talk(secrets: Vec<String>) -> Self {
        Self {
            hold_back_bytes: 0,
            ..Self::new(secrets)
        }
    }

    /// How much at the end is the beginning of this secret, but not all of it.
    fn begun(&self, secret: &str) -> usize {
        let longest = self.pending.len().min(secret.len().saturating_sub(1));
        (1..=longest)
            .rev()
            .filter(|size| secret.is_char_boundary(*size))
            .find(|size| self.pending.ends_with(&secret[..*size]))
            .unwrap_or(0)
    }

    /// Up to where no secret is, or only whole ones.
    fn settled(&self) -> usize {
        let end = self.pending.len();
        let mut settled = end.saturating_sub(self.hold_back_bytes);
        while !self.pending.is_char_boundary(settled) {
            settled -= 1;
        }
        for secret in &self.secrets {
            settled = settled.min(end - self.begun(secret));
        }
        self.before_secrets(settled)
    }

    /// This place, or one before it that is within no secret. What stands across
    /// it is emitted later, as a whole.
    fn before_secrets(&self, place: usize) -> usize {
        let mut found: Vec<(usize, usize)> = Vec::new();
        for secret in &self.secrets {
            let places = self.pending.match_indices(secret.as_str());
            let before = places.map(|(at, _)| at).take_while(|at| *at < place);
            found.extend(before.map(|at| (at, at + secret.len())));
        }
        found.sort_unstable();
        // The last of those that overlap each other.
        let (mut from, mut to) = (0, 0);
        for (at, end) in found {
            if at >= to {
                from = at;
            }
            to = to.max(end);
        }
        if to > place { from } else { place }
    }

    /// Append `text`; returns the redacted chunk safe to emit now
    /// (empty while everything is still held back).
    pub(crate) fn push(&mut self, text: &str) -> String {
        self.pending.push_str(text);
        if self.pending.len() <= self.hold_back_bytes {
            return String::new();
        }
        let raw: String = self.pending.drain(..self.settled()).collect();
        let mut told = redact_secrets(&raw, &self.secrets);
        if self.pending.len() > MOST_HELD_BYTES {
            self.pending.clear();
            told.push_str("***");
        }
        told
    }

    /// Emit everything still held back, redacted.
    pub(crate) fn flush(&mut self) -> String {
        // Most of a secret is one too.
        let begun = self.secrets.iter().filter_map(|secret| {
            let begun = self.begun(secret);
            (begun >= TELLING_BYTES && begun * 2 >= secret.len()).then_some(begun)
        });
        let begun = begun.max().unwrap_or(0);
        let end = self.before_secrets(self.pending.len() - begun);
        let end = self.pending.split_off(end);
        let raw = std::mem::take(&mut self.pending);
        let mut told = redact_secrets(&raw, &self.secrets);
        if !end.is_empty() {
            told.push_str("***");
        }
        told
    }
}

// ---------------------------------------------------------------------------
// URL userinfo stripping (for Meta / log / error surfaces)
// ---------------------------------------------------------------------------

/// Rebuild `url` without username/password so credentials in userinfo
/// never reach Meta events, log events, or error messages.
fn url_without_userinfo(url: &reqwest::Url) -> reqwest::Url {
    let mut stripped = url.clone();
    let _ = stripped.set_username("");
    let _ = stripped.set_password(None);
    stripped
}

/// Strip userinfo from a raw URL string that may not parse; falls back
/// to removing the `user[:pass]@` segment between `//` and the host.
fn strip_userinfo_str(raw: &str) -> String {
    if let Ok(url) = reqwest::Url::parse(raw) {
        return url_without_userinfo(&url).to_string();
    }
    if let Some(scheme_end) = raw.find("://") {
        let authority_start = scheme_end + 3;
        let authority_end = raw[authority_start..]
            .find(['/', '?', '#'])
            .map(|i| authority_start + i)
            .unwrap_or(raw.len());
        if let Some(at) = raw[authority_start..authority_end].rfind('@') {
            let mut out = String::with_capacity(raw.len());
            out.push_str(&raw[..authority_start]);
            out.push_str(&raw[authority_start + at + 1..]);
            return out;
        }
    }
    raw.to_owned()
}

/// Append `chunk` to a tail buffer, keeping only the last
/// [`TAIL_CAP_BYTES`] bytes on a char boundary.
pub(crate) async fn append_tail_async(tail: &Arc<Mutex<String>>, chunk: &str) {
    let mut guard = tail.lock().await;
    guard.push_str(chunk);
    if guard.len() > TAIL_CAP_BYTES {
        let mut cut = guard.len() - TAIL_CAP_BYTES;
        while cut < guard.len() && !guard.is_char_boundary(cut) {
            cut += 1;
        }
        guard.drain(..cut);
    }
}

// ---------------------------------------------------------------------------
// ProcessAdapter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ProcessConfig {
    command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    // NOTE: a config `env` object is intentionally not applied. The
    // child environment is exactly ctx.env plus PATH (review ruling):
    // per-agent env must be folded into ExecCtx.env by the caller.
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
}

impl ProcessConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "process")?;
        let command = get_str(&obj, "command").unwrap_or("").trim().to_owned();
        let args: Vec<String> = match obj.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        item.as_str()
                            .ok_or_else(|| {
                                AdapterError::Config("args entries must be strings".into())
                            })?
                            .to_owned(),
                    );
                }
                out
            }
            Some(_) => {
                return Err(AdapterError::Config(
                    "args must be an array of strings".into(),
                ));
            }
        };
        Ok(Self {
            command,
            args,
            cwd: get_str(&obj, "cwd").map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
        })
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec)
    }
}

/// Runs a configured command directly (never through a shell): the binary
/// and argv come from config, `command` + `args` only.
#[derive(Debug, Clone)]
pub struct ProcessAdapter {
    type_id: String,
    config: Value,
}

impl ProcessAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        Self::with_type_id("process", config)
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    pub fn with_type_id(type_id: impl Into<String>, config: Value) -> Result<Self, AdapterError> {
        // Validate shape eagerly, but allow an empty config at build time:
        // per-run ctx config may supply the command at execute time.
        let _ = ProcessConfig::parse(&config)?;
        Ok(Self {
            type_id: type_id.into(),
            config,
        })
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<ProcessConfig, AdapterError> {
        let cfg = ProcessConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if cfg.command.is_empty() {
            return Err(AdapterError::Config(
                "process adapter requires a non-empty `command`".into(),
            ));
        }
        Ok(cfg)
    }
}

impl Default for ProcessAdapter {
    fn default() -> Self {
        Self {
            type_id: "process".to_owned(),
            config: json!({}),
        }
    }
}

/// Resolve a binary the way execvp would: literal path if it contains a
/// separator, otherwise search `PATH` from `path_env` (falling back to the
/// process PATH).
pub(crate) fn resolve_binary(command: &str, path_env: Option<&str>) -> Option<PathBuf> {
    let candidate = PathBuf::from(command);
    if command.contains('/') {
        return if candidate.exists() {
            Some(candidate)
        } else {
            None
        };
    }
    let path_var = path_env
        .map(str::to_owned)
        .or_else(|| std::env::var_os("PATH").map(|v| v.to_string_lossy().into_owned()))?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(command);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        3 => "SIGQUIT".into(),
        9 => "SIGKILL".into(),
        15 => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

#[cfg(unix)]
pub(crate) fn status_signal(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(signal_name)
}

#[cfg(not(unix))]
pub(crate) fn status_signal(_status: std::process::ExitStatus) -> Option<String> {
    None
}

const CHILD_REAP_RETRY_INTERVAL: Duration = Duration::from_millis(100);
pub(crate) const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

// The unreaped child pins the numeric ID used to create its group. On
// Linux, observe the leader without consuming its exit status so a
// descendant that survives TERM can still be signalled safely.
#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
fn leader_status(child: nix::unistd::Pid) -> nix::Result<nix::sys::wait::WaitStatus> {
    use nix::sys::wait::{Id, WaitPidFlag, waitid};
    waitid(
        Id::Pid(child),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
    )
}

#[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
async fn wait_for_leader_exit(child: nix::unistd::Pid, grace: Duration) {
    use nix::sys::wait::WaitStatus;

    const LEADER_POLL_INTERVAL: Duration = Duration::from_millis(20);
    let deadline = tokio::time::Instant::now() + grace;
    while matches!(
        leader_status(child),
        Ok(WaitStatus::StillAlive) | Err(nix::errno::Errno::EINTR)
    ) {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return;
        }
        tokio::time::sleep_until(deadline.min(now + LEADER_POLL_INTERVAL)).await;
    }
}

#[cfg(unix)]
fn signal_child_group(child: nix::unistd::Pid, signal: nix::sys::signal::Signal) {
    use nix::sys::signal::killpg;

    // An unexpected external reap invalidates the handle's numeric ID.
    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    if let Err(error) = leader_status(child) {
        tracing::warn!(%error, pid = child.as_raw(), "could not prove local process group ownership");
        return;
    }

    if let Err(error) = killpg(child, signal)
        && error != nix::errno::Errno::ESRCH
    {
        tracing::warn!(%error, pgid = child.as_raw(), ?signal, "could not signal local process group");
    }
}

/// Allow a protocol-level shutdown to complete while the child handle
/// still pins the process group identity.
pub(crate) async fn cooperative_shutdown_grace(pid: Option<u32>, grace: Duration) {
    let Some(pid) = pid else {
        return;
    };
    #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
    wait_for_leader_exit(nix::unistd::Pid::from_raw(pid as i32), grace).await;
    #[cfg(not(all(target_os = "linux", not(target_env = "uclibc"))))]
    {
        let _ = pid;
        tokio::time::sleep(grace).await;
    }
}

/// Signal the group before reaping its leader. A leader that exits on
/// TERM ends its grace period, after which KILL also reaches survivors.
/// The leader remains owned until it is reaped.
pub async fn terminate_group(
    child: &mut LocalChild,
    grace: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        use nix::sys::signal::Signal;
        let leader = nix::unistd::Pid::from_raw(pid as i32);
        signal_child_group(leader, Signal::SIGTERM);
        cooperative_shutdown_grace(Some(pid), grace).await;
        signal_child_group(leader, Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    {
        let _ = grace;
        if let Err(error) = child.start_kill() {
            tracing::warn!(%error, "could not kill local child");
        }
    }
    let mut reported = false;
    loop {
        match child.wait().await {
            Ok(status) => return Ok(status),
            #[cfg(unix)]
            Err(error) if error.raw_os_error() == Some(nix::errno::Errno::ECHILD as i32) => {
                // An external waiter already consumed this child's status.
                return Err(error);
            }
            Err(error) => {
                if !reported {
                    tracing::warn!(%error, "retrying local child reap");
                    reported = true;
                }
                tokio::time::sleep(CHILD_REAP_RETRY_INTERVAL).await;
            }
        }
    }
}

/// Keep timeout and cancellation authoritative even if the leader's exit
/// status is unavailable. A plain wait error remains an adapter failure.
pub(crate) fn local_exit_status(
    status: std::io::Result<std::process::ExitStatus>,
    stopped: bool,
) -> Result<Option<std::process::ExitStatus>, AdapterError> {
    match status {
        Ok(status) => Ok(Some(status)),
        Err(error) if stopped => {
            tracing::warn!(%error, "no exit status after stopping local child");
            Ok(None)
        }
        Err(error) => Err(AdapterError::Spawn(format!(
            "waiting for child failed: {error}"
        ))),
    }
}

pub(crate) async fn drain_reader<T>(
    mut reader: tokio::task::JoinHandle<T>,
    deadline: tokio::time::Instant,
) {
    if tokio::time::timeout_at(deadline, &mut reader)
        .await
        .is_err()
    {
        reader.abort();
        let _ = reader.await;
    }
}

#[async_trait]
impl Adapter for ProcessAdapter {
    fn type_id(&self) -> &str {
        &self.type_id
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let path_env = ctx.env.get("PATH").map(String::as_str);
        match resolve_binary(&cfg.command, path_env) {
            Some(path) => Ok(ProbeOk::with_details(
                format!("command {} found", cfg.command),
                json!({ "command": cfg.command, "path": path.to_string_lossy() }),
            )),
            None => Err(AdapterError::Probe(format!(
                "command {:?} not found on PATH",
                cfg.command
            ))),
        }
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let cfg = self.resolved(ctx)?;

        let cwd = cfg.cwd.clone().unwrap_or_else(|| ctx.cwd.clone());
        let mut cmd = tokio::process::Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // If this future is dropped (task abort, panic unwind), tokio
            // kills the child instead of leaving it running detached.
            .kill_on_drop(true);
        if !cwd.as_os_str().is_empty() {
            cmd.current_dir(&cwd);
        }
        // Environment allowlist: never inherit the server process env.
        // The child gets exactly ctx.env plus PATH (from ctx.env when
        // present, else the server's PATH value itself).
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
        cmd.env("PAPERCLIP_RUN_ID", ctx.run_id.to_string())
            .env("PAPERCLIP_AGENT_ID", ctx.agent_id.to_string())
            .env("PAPERCLIP_COMPANY_ID", ctx.company_id.to_string());

        let mut child = ctx.spawn_local(cmd, &format!("{:?}", cfg.command)).await?;

        if let Some(pid) = child.id() {
            let _ = events.send(AdapterEvent::Spawn { pid }).await;
        }

        let stdout_tail = Arc::new(Mutex::new(String::new()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        // ctx env + config secrets, plus secret-ish argv values from the
        // resolved (stored+ctx) config, which ctx.config alone may miss.
        let mut secrets = ctx.secret_values();
        secrets.extend(secrets_from_args(&cfg.args));
        sort_secrets(&mut secrets);
        let mut readers = Vec::new();
        if let Some(stdout) = child.take_stdout() {
            readers.push(tokio::spawn(stream_reader(
                stdout,
                "stdout",
                events.clone(),
                Arc::clone(&stdout_tail),
                secrets.clone(),
            )));
        }
        if let Some(stderr) = child.take_stderr() {
            readers.push(tokio::spawn(stream_reader(
                stderr,
                "stderr",
                events.clone(),
                Arc::clone(&stderr_tail),
                secrets.clone(),
            )));
        }
        if !ctx.prompt.is_empty()
            && let Some(mut stdin) = child.take_stdin()
        {
            let prompt = ctx.prompt.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.flush().await;
            });
        }

        let timeout_dur = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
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
            _ = tokio::time::sleep(timeout_dur.unwrap_or(Duration::MAX)), if timeout_dur.is_some() => {
                timed_out = true;
                terminate_group(&mut child, grace).await
            }
            _ = ctx.cancellation.cancelled() => {
                cancelled = true;
                terminate_group(&mut child, grace).await
            }
        };

        // A detached process can retain a pipe. End both readers at the
        // same deadline so neither keeps the heartbeat event channel open.
        let deadline = tokio::time::Instant::now() + PIPE_DRAIN_TIMEOUT;
        for reader in readers {
            drain_reader(reader, deadline).await;
        }

        let status = local_exit_status(status_result, timed_out || cancelled)?;
        let exit_code = status.and_then(|status| status.code());
        let signal = status.and_then(status_signal);
        let error = if timed_out {
            Some(format!("timed out after {}", fmt_duration(timeout_dur)))
        } else if cancelled {
            Some("cancelled".to_owned())
        } else if let Some(code) = exit_code {
            if code == 0 {
                None
            } else {
                Some(format!("exit code {code}"))
            }
        } else if let Some(sig) = &signal {
            Some(format!("terminated by signal {sig}"))
        } else {
            Some("terminated without exit code".to_owned())
        };

        Ok(ExecResult {
            exit_code,
            signal,
            timed_out,
            error,
            stdout_tail: redact_secrets(&stdout_tail.lock().await.clone(), &secrets),
            stderr_tail: redact_secrets(&stderr_tail.lock().await.clone(), &secrets),
        })
    }
}

pub(crate) fn fmt_duration(d: Option<Duration>) -> String {
    match d {
        Some(d) => format!("{d:?}"),
        None => "unknown duration".to_owned(),
    }
}

/// Stream one pipe as `Log` events while accumulating its tail. Text is
/// accumulated in a [`RedactHoldback`] so a secret split across read
/// chunks is redacted whole before it reaches either sink; the held-back
/// remainder is flushed (redacted) at EOF. The tail keeps the final redaction.
pub(crate) async fn stream_reader<R>(
    mut reader: R,
    stream: &'static str,
    events: mpsc::Sender<AdapterEvent>,
    tail: Arc<Mutex<String>>,
    secrets: Vec<String>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut holdback = RedactHoldback::new(secrets);
    let mut buf = [0u8; 4096];
    let mut send_failed = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = holdback.push(&String::from_utf8_lossy(&buf[..n]));
                if chunk.is_empty() {
                    continue;
                }
                append_tail_async(&tail, &chunk).await;
                if events
                    .send(AdapterEvent::Log { stream, chunk })
                    .await
                    .is_err()
                {
                    send_failed = true;
                    break;
                }
            }
        }
    }
    // Flush the held-back remainder (redacted) so no trailing output is
    // lost and no split secret escapes.
    let chunk = holdback.flush();
    if !chunk.is_empty() {
        append_tail_async(&tail, &chunk).await;
        if !send_failed {
            let _ = events.send(AdapterEvent::Log { stream, chunk }).await;
        }
    }
}

// ---------------------------------------------------------------------------
// HttpAdapter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct HttpConfig {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    body_template: Option<Value>,
    timeout_sec: Option<f64>,
    allow_private: bool,
}

impl HttpConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "http")?;
        Ok(Self {
            url: get_str(&obj, "url").unwrap_or("").trim().to_owned(),
            method: get_str(&obj, "method")
                .unwrap_or("POST")
                .trim()
                .to_ascii_uppercase(),
            headers: get_string_map(&obj, "headers")?,
            body_template: obj.get("bodyTemplate").cloned(),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            allow_private: matches!(obj.get("allowPrivate"), Some(Value::Bool(true))),
        })
    }
}

/// Whether an IP must never be contacted without `allowPrivate`:
/// any non-public address on either family — private, loopback,
/// link-local, unspecified, multicast, broadcast, documentation,
/// shared/CGNAT (100.64.0.0/10), benchmarking (198.18.0.0/15),
/// IETF protocol assignments (192.0.0.0/24), and the reserved
/// 240.0.0.0/4 block (Phase 8 review: the strict fetcher pin is
/// reject-any-non-public, which the std helpers alone do not cover).
fn ipv4_is_blocked(v4: Ipv4Addr) -> bool {
    let bits = u32::from(v4);
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_broadcast()
        || v4.is_documentation()
        // 100.64.0.0/10 shared address space (RFC 6598, CGNAT/tailnet).
        || bits & 0xffc0_0000 == 0x6440_0000
        // 198.18.0.0/15 benchmarking (RFC 2544).
        || bits & 0xfffe_0000 == 0xc612_0000
        // 192.0.0.0/24 IETF protocol assignments (RFC 6890).
        || bits & 0xffff_ff00 == 0xc000_0000
        // 240.0.0.0/4 reserved (broadcast 255.255.255.255 already above).
        || bits & 0xf000_0000 == 0xf000_0000
}

pub fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => ipv4_is_blocked(v4),
        IpAddr::V6(v6) => {
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                // 2001:db8::/32 documentation range (no stable std helper).
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                // 2001:2::/48 benchmarking (RFC 5180).
                || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                // fec0::/10 site-local (deprecated, RFC 3879).
                || seg[0] & 0xffc0 == 0xfec0
                // IPv4-mapped IPv6 (::ffff:a.b.c.d) reaches the embedded
                // IPv4 target, so it inherits the IPv4 verdict.
                || v6.to_ipv4_mapped().is_some_and(ipv4_is_blocked)
        }
    }
}

/// Cloud metadata addresses, in plain IPv4 or IPv4-mapped IPv6 form.
fn is_cloud_metadata(ip: IpAddr) -> bool {
    let v4 = match ip {
        IpAddr::V4(v4) => v4,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4,
            None => return false,
        },
    };
    v4 == Ipv4Addr::new(169, 254, 254, 254) || v4 == Ipv4Addr::new(169, 254, 169, 254)
}

/// SSRF guard, run before any bytes are sent: resolve the URL host and
/// refuse if any resolved address is blocked (IP literals are checked
/// directly, without DNS).
///
/// Returns `Some((host, vetted_addr))` when the host is a domain name
/// (not an IP literal): the caller pins that exact address with
/// reqwest's `ClientBuilder::resolve(host, addr)` so the connection goes
/// to the vetted IP (closing the check-to-connect DNS-rebinding window)
/// while the URL host is kept for SNI / Host. IP literals need no
/// pinning and return `None`.
pub async fn guard_url(
    url: &reqwest::Url,
    allow_private: bool,
) -> Result<Option<(String, std::net::SocketAddr)>, AdapterError> {
    let host = url
        .host_str()
        .ok_or_else(|| AdapterError::Config("http adapter requires a URL with a host".into()))?;
    // IPv6 literals keep their brackets in `host_str` (e.g.
    // "[::ffff:a9fe:a9fe]"), so strip them before parsing as an IP.
    let bare_host = host.trim_matches(['[', ']']);
    // Cloud metadata endpoints are refused explicitly and unconditionally
    // (both are link-local; allowPrivate does not reopen them).
    if let Ok(ip) = bare_host.parse::<IpAddr>()
        && is_cloud_metadata(ip)
    {
        return Err(AdapterError::SsrfBlocked(format!(
            "host {host} ({ip}) is a cloud metadata address; refused unconditionally"
        )));
    }
    if let Ok(ip) = bare_host.parse::<IpAddr>() {
        if !allow_private && ip_is_blocked(ip) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} ({ip}) is a private/loopback/link-local address; set allowPrivate to permit"
            )));
        }
        return Ok(None);
    }
    if !allow_private && host.eq_ignore_ascii_case("localhost") {
        return Err(AdapterError::SsrfBlocked(
            "host localhost resolves to a loopback address; set allowPrivate to permit".into(),
        ));
    }
    // Domain name: resolve once, vet every address, and pin the first
    // vetted address for reqwest (even with allowPrivate, so a permitted
    // private target is still the address that was checked).
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| AdapterError::Http(format!("failed to resolve host {host}: {e}")))?
        .collect();
    for addr in &resolved {
        if is_cloud_metadata(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} resolves to cloud metadata address {}; refused unconditionally",
                addr.ip()
            )));
        }
        if !allow_private && ip_is_blocked(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} resolves to blocked address {}; set allowPrivate to permit",
                addr.ip()
            )));
        }
    }
    match resolved.first() {
        Some(addr) => Ok(Some((host.to_owned(), *addr))),
        None => Err(AdapterError::Http(format!(
            "failed to resolve host {host}: no addresses"
        ))),
    }
}

/// Single-request HTTP adapter: one reqwest call per execution.
#[derive(Debug, Clone)]
pub struct HttpAdapter {
    type_id: String,
    config: Value,
}

impl HttpAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        Self::with_type_id("http", config)
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    pub fn with_type_id(type_id: impl Into<String>, config: Value) -> Result<Self, AdapterError> {
        let _ = HttpConfig::parse(&config)?;
        Ok(Self {
            type_id: type_id.into(),
            config,
        })
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<HttpConfig, AdapterError> {
        let cfg = HttpConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if cfg.url.is_empty() {
            return Err(AdapterError::Config(
                "http adapter requires a non-empty `url`".into(),
            ));
        }
        Ok(cfg)
    }
}

impl Default for HttpAdapter {
    fn default() -> Self {
        Self {
            type_id: "http".to_owned(),
            config: json!({}),
        }
    }
}

#[async_trait]
impl Adapter for HttpAdapter {
    fn type_id(&self) -> &str {
        &self.type_id
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let url = reqwest::Url::parse(&cfg.url).map_err(|e| {
            AdapterError::Probe(format!(
                "invalid url {:?}: {e}",
                strip_userinfo_str(&cfg.url)
            ))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AdapterError::Probe(format!(
                "unsupported url scheme {:?}; expected http or https",
                url.scheme()
            )));
        }
        // Probe validates shape only; it must not contact the host (and
        // therefore does not run the SSRF guard, which execute() always
        // enforces before sending).
        Ok(ProbeOk::with_details(
            format!("http adapter configured for {}", cfg.method),
            json!({ "url": url_without_userinfo(&url).to_string(), "method": cfg.method }),
        ))
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let url = reqwest::Url::parse(&cfg.url).map_err(|e| {
            AdapterError::Config(format!(
                "invalid url {:?}: {e}",
                strip_userinfo_str(&cfg.url)
            ))
        })?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AdapterError::Config(format!(
                "unsupported url scheme {:?}; expected http or https",
                url.scheme()
            )));
        }
        let method = reqwest::Method::from_bytes(cfg.method.as_bytes())
            .map_err(|e| AdapterError::Config(format!("invalid method {:?}: {e}", cfg.method)))?;

        // SSRF guard first: a blocked target is refused before Dispatched
        // and before any connection is attempted.
        let pinned = guard_url(&url, cfg.allow_private).await?;

        let mut client_builder = reqwest::Client::builder()
            // Redirects could bounce a vetted public URL onto a private
            // target, so never follow them.
            .redirect(reqwest::redirect::Policy::none())
            // Env-configured proxies would resolve and connect on our
            // behalf, bypassing the SSRF guard above; always go direct.
            .no_proxy();
        // Domain hosts: connect to the address the SSRF guard vetted
        // (reqwest 0.13 `resolve(domain, addr)`; the URL host is kept
        // for SNI/Host, and any port in the URL wins over the addr port).
        if let Some((host, vetted_addr)) = pinned {
            client_builder = client_builder.resolve(&host, vetted_addr);
        }
        if let Some(timeout) = ctx.effective_timeout(cfg.timeout_sec) {
            client_builder = client_builder.timeout(timeout);
        }
        let client = client_builder
            .build()
            .map_err(|e| AdapterError::Http(format!("failed to build http client: {e}")))?;

        let injection = json!({
            "runId": ctx.run_id.to_string(),
            "agentId": ctx.agent_id.to_string(),
            "prompt": ctx.prompt,
        });
        let body: Option<Value> = match &cfg.body_template {
            Some(Value::Object(template)) => {
                let mut merged = template.clone();
                for (k, v) in injection.as_object().expect("injection is an object") {
                    merged.insert(k.clone(), v.clone());
                }
                Some(Value::Object(merged))
            }
            Some(Value::Null) | None => {
                if method == reqwest::Method::GET || method == reqwest::Method::HEAD {
                    None
                } else {
                    Some(injection)
                }
            }
            Some(other) => Some(other.clone()),
        };

        let mut request = client.request(method, url.clone());
        for (k, v) in &cfg.headers {
            request = request.header(k, v);
        }
        if let Some(body) = &body {
            request = request.json(body);
        }

        let _ = events.send(AdapterEvent::Dispatched).await;

        let send_fut = request.send();
        let response = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                return Ok(ExecResult {
                    error: Some("cancelled".to_owned()),
                    ..ExecResult::default()
                });
            }
            res = send_fut => res.map_err(|e| AdapterError::Http(format!("request to {} failed: {e}", url_without_userinfo(&url))))?,
        };
        let status = response.status();
        let status_code = status.as_u16() as i32;
        let _ = events
            .send(AdapterEvent::Meta(json!({
                "status": status_code,
                "url": url_without_userinfo(&url).to_string(),
            })))
            .await;

        // Redact env/config secrets plus every resolved header value
        // (stored config headers may not be in ctx.config) and any URL
        // userinfo password; hold back split secrets across chunks.
        let mut http_secrets = ctx.secret_values();
        for v in cfg.headers.values() {
            push_secret(&mut http_secrets, v);
        }
        if let Some(password) = url.password() {
            push_secret(&mut http_secrets, password);
        }
        sort_secrets(&mut http_secrets);
        let mut holdback = RedactHoldback::new(http_secrets);

        let stdout_tail = Arc::new(Mutex::new(String::new()));
        let mut stream = response.bytes_stream();
        loop {
            tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => {
                    let rest = holdback.flush();
                    if !rest.is_empty() {
                        append_tail_async(&stdout_tail, &rest).await;
                    }
                    return Ok(ExecResult {
                        exit_code: Some(status_code),
                        error: Some("cancelled".to_owned()),
                        stdout_tail: stdout_tail.lock().await.clone(),
                        ..ExecResult::default()
                    });
                }
                chunk = futures::StreamExt::next(&mut stream) => {
                    match chunk {
                        None => break,
                        Some(Err(e)) => {
                            return Err(AdapterError::Http(format!("reading response body failed: {e}")));
                        }
                        Some(Ok(bytes)) => {
                            let text = holdback.push(&String::from_utf8_lossy(&bytes));
                            if text.is_empty() {
                                continue;
                            }
                            append_tail_async(&stdout_tail, &text).await;
                            if events.send(AdapterEvent::Log { stream: "stdout", chunk: text }).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        // Flush the held-back remainder (redacted).
        let rest = holdback.flush();
        if !rest.is_empty() {
            append_tail_async(&stdout_tail, &rest).await;
            let _ = events
                .send(AdapterEvent::Log {
                    stream: "stdout",
                    chunk: rest,
                })
                .await;
        }

        Ok(ExecResult {
            exit_code: Some(status_code),
            signal: None,
            timed_out: false,
            error: if status.is_success() {
                None
            } else {
                Some(format!("http status {status_code}"))
            },
            stdout_tail: stdout_tail.lock().await.clone(),
            stderr_tail: String::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Build a fresh adapter for `type_id` from `config`.
///
/// `process` and `http` map to their concrete adapters. The four Phase-2
/// vendor CLI types, the five Phase-3 types (`cursor`, `grok_local`,
/// `kimi_local`, `pi_local`, `hermes_gateway`), and the Phase-4 types
/// (`hermes_local`, `openclaw_gateway`, the `acpx_local` tombstone,
/// and `cursor_cloud`) map to their typed adapters. Every other
/// built-in type (`BUILT_IN_ADAPTER_TYPES`) falls back to a
/// [`ProcessAdapter`] built from the same config, unchanged.
/// `paperclip_runner` never falls back: it errors loud with
/// `paperclip_runner_coordinator_required` (Phase 9 contract 9.2).
/// Unknown non-built-in types are
/// an error; register a custom adapter for them instead.
pub fn adapter_from_config(type_id: &str, config: Value) -> Result<Arc<dyn Adapter>, AdapterError> {
    match type_id {
        "process" => Ok(Arc::new(ProcessAdapter::new(config)?)),
        "http" => Ok(Arc::new(HttpAdapter::new(config)?)),
        "claude_local" => Ok(Arc::new(ClaudeAdapter::new(config)?)),
        "codex_local" => Ok(Arc::new(CodexAdapter::new(config)?)),
        "gemini_local" => Ok(Arc::new(GeminiAdapter::new(config)?)),
        "opencode_local" => Ok(Arc::new(OpenCodeAdapter::new(config)?)),
        "cursor" => Ok(Arc::new(CursorAdapter::new(config)?)),
        "cursor_cloud" => Ok(Arc::new(CursorCloudAdapter::new(config)?)),
        "grok_local" => Ok(Arc::new(GrokAdapter::new(config)?)),
        "kimi_local" => Ok(Arc::new(KimiAdapter::new(config)?)),
        "pi_local" => Ok(Arc::new(PiAdapter::new(config)?)),
        "hermes_gateway" => Ok(Arc::new(HermesGatewayAdapter::new(config)?)),
        "hermes_local" => Ok(Arc::new(HermesLocalAdapter::new(config)?)),
        "openclaw_gateway" => Ok(Arc::new(OpenClawGatewayAdapter::new(config)?)),
        "acpx_local" => Ok(Arc::new(AcpxLocalAdapter::new(config)?)),
        "paperclip_runner" => Err(AdapterError::Config(
            "paperclip_runner_coordinator_required: paperclip_runner requires the native runner coordinator, which is not available in this build".to_owned(),
        )),
        "headless" => Err(AdapterError::Config(
            "An agent that connects from outside takes up its tasks by itself; nobody can start it here".to_owned(),
        )),
        other if BUILT_IN_ADAPTER_TYPES.contains(&other) => {
            tracing::warn!(
                adapter_type = other,
                "built-in CLI adapter type has no concrete adapter; falling back to ProcessAdapter"
            );
            Ok(Arc::new(ProcessAdapter::with_type_id(
                other.to_owned(),
                config,
            )?))
        }
        other => Err(AdapterError::Config(format!(
            "unknown adapter type {other:?}; register an adapter for it or use a built-in type"
        ))),
    }
}

/// Explicitly registered adapters, by type id. Registration wins over the
/// built-in factory in [`Registry::from_config`].
#[derive(Default)]
pub struct Registry {
    adapters: HashMap<String, Arc<dyn Adapter>>,
}

impl Registry {
    /// An empty registry: `from_config` still builds process/http/fallback
    /// adapters from config; only custom types need registration.
    pub fn new() -> Self {
        Self {
            adapters: HashMap::new(),
        }
    }

    pub fn register(&mut self, adapter: Arc<dyn Adapter>) {
        self.adapters.insert(adapter.type_id().to_owned(), adapter);
    }

    pub fn get(&self, type_id: &str) -> Option<Arc<dyn Adapter>> {
        self.adapters.get(type_id).cloned()
    }

    pub fn type_ids(&self) -> Vec<String> {
        self.adapters.keys().cloned().collect()
    }

    /// Resolve an adapter for `type_id`: an explicitly registered adapter
    /// wins; otherwise a fresh one is built from `config` (see
    /// [`adapter_from_config`]).
    pub fn from_config(
        &self,
        type_id: &str,
        config: Value,
    ) -> Result<Arc<dyn Adapter>, AdapterError> {
        if let Some(adapter) = self.adapters.get(type_id) {
            return Ok(Arc::clone(adapter));
        }
        adapter_from_config(type_id, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn why_a_run_works_is_not_hidden_in_what_it_says() {
        let (id, cwd) = (Uuid::nil(), PathBuf::new());
        let mut ctx = ExecCtx::new(id, id, id, Value::Null, cwd);
        for name in WAKE_ENV.into_iter().chain(["HOME"]) {
            ctx.env.insert(name.to_owned(), "standard".to_owned());
        }
        ctx.env.insert("MY_KEY".to_owned(), "k3y-value".to_owned());
        assert_eq!(ctx.secret_values(), ["k3y-value"]);
        for (key, value) in [("SWITCH", "true"), ("AWS_REGION", "eu-west-1")] {
            ctx.env.insert(key.to_owned(), value.to_owned());
        }
        // It can be a secret of the agent.
        assert!(ctx.secret_values().contains(&"eu-west-1".to_owned()));
        ctx.plain = vec!["AWS_REGION".to_owned()];
        ctx.hidden = vec!["in-a-file-too".to_owned()];
        assert_eq!(ctx.secret_values(), ["in-a-file-too", "k3y-value"]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn timeout_survives_a_lost_leader_exit_status() {
        use nix::sys::wait::{WaitStatus, waitpid};
        use nix::unistd::Pid;

        let adapter = ProcessAdapter::new(serde_json::json!({
            "command": "/bin/sleep", "args": ["8"], "timeoutSec": 0.3, "graceSec": 0.5
        }))
        .unwrap();
        let ctx = ExecCtx::new(
            Uuid::nil(),
            Uuid::nil(),
            Uuid::nil(),
            Value::Null,
            PathBuf::new(),
        );
        let (events, mut observed) = mpsc::channel(4);
        let run = tokio::spawn(async move { adapter.execute(&ctx, events).await });
        let Some(AdapterEvent::Spawn { pid }) = observed.recv().await else {
            panic!("timeout fixture did not spawn");
        };
        // Inject loss of the leader status after TERM but before the adapter's reap.
        let external_waiter =
            tokio::task::spawn_blocking(move || waitpid(Pid::from_raw(pid as i32), None));
        let output = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(external_waiter.await.unwrap(), Ok(WaitStatus::Signaled(..))),
            "fixture did not intercept exit status"
        );
        let result = output.expect("loss of exit status converted a timeout into a spawn error");
        assert!(result.timed_out);
        assert!(
            result
                .error
                .as_deref()
                .is_some_and(|error| error.starts_with("timed out after "))
        );
    }

    #[tokio::test]
    async fn guard_url_refuses_ipv4_mapped_blocked_and_metadata() {
        // IPv4-mapped IPv6 inherits the embedded IPv4 verdict. Probed
        // bypass: ::ffff:169.254.169.254 had blocked=false.
        for mapped in [
            "::ffff:169.254.169.254", // cloud metadata (link-local)
            "::ffff:169.254.254.254",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:192.168.1.1",
            "::ffff:172.16.0.1",
            "::ffff:0.0.0.0",
        ] {
            let ip: IpAddr = mapped.parse().unwrap();
            assert!(ip_is_blocked(ip), "{mapped} must be blocked");
        }
        assert!(!ip_is_blocked("::ffff:8.8.8.8".parse().unwrap()));

        // Metadata mapped literals are refused unconditionally.
        let metadata = reqwest::Url::parse("https://[::ffff:169.254.169.254]/").unwrap();
        for allow_private in [false, true] {
            let err = guard_url(&metadata, allow_private).await.unwrap_err();
            assert!(
                matches!(err, AdapterError::SsrfBlocked(_)),
                "allow_private={allow_private}: {err:?}"
            );
            assert!(err.to_string().contains("metadata"), "{err}");
        }
        // Other blocked mapped literals need allowPrivate=false.
        let private = reqwest::Url::parse("https://[::ffff:10.0.0.1]/").unwrap();
        assert!(matches!(
            guard_url(&private, false).await.unwrap_err(),
            AdapterError::SsrfBlocked(_)
        ));
        assert!(guard_url(&private, true).await.is_ok());
    }

    #[test]
    fn ip_is_blocked_covers_shared_benchmarking_and_reserved_ranges() {
        // Phase 8 review MEDIUM: CGNAT/shared, benchmarking, and
        // reserved ranges passed the std-helper-only check, breaking
        // the reject-any-non-public pin (tailnet/internal services).
        for blocked in [
            "100.64.0.1",
            "100.127.255.254",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.0.1",
            "240.0.0.1",
            "255.255.255.254",
            "::ffff:100.64.0.1",
            "2001:2::1",
            "fec0::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(ip_is_blocked(ip), "{blocked} must be blocked");
        }
        // Adjacent public addresses stay allowed (no over-blocking):
        // just outside 100.64/10, 198.18/15, and below 240/4.
        for allowed in [
            "100.63.255.255",
            "100.128.0.1",
            "198.17.0.1",
            "223.255.255.255",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!ip_is_blocked(ip), "{allowed} must be allowed");
        }
    }

    #[test]
    fn secrets_from_args_collects_grok_single_prompt() {
        // Phase 6 contract section 4.2: grok delivers the run
        // prompt as `--single=<prompt>`; an echoed prompt must be
        // redacted from tails like Gemini `--prompt` / Hermes `-q`.
        let args: Vec<String> = [
            "--cwd",
            "/tmp/work",
            "--single=SECRET PROMPT TEXT",
            "--model",
            "grok-build",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            secrets_from_args(&args),
            vec!["SECRET PROMPT TEXT".to_owned()]
        );
        // Separate-value form collects too; empty `--single=`
        // collects nothing (below the minimum secret length).
        let separate: Vec<String> = ["--single", "another secret prompt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            secrets_from_args(&separate),
            vec!["another secret prompt".to_owned()]
        );
        let empty: Vec<String> = ["--single="].iter().map(|s| s.to_string()).collect();
        assert!(secrets_from_args(&empty).is_empty());
    }

    #[test]
    fn no_secret_is_cut_in_two_wherever_it_stands() {
        let secret = "plum-tree-42-in-the-garden-of-ann";
        let secrets = vec![secret.to_owned(), "plum".to_owned(), "of-ann-é".to_owned()];
        for hold in [RedactHoldback::new, RedactHoldback::of_talk] {
            let places = (0..620).flat_map(|before| [(before, 300), (before, 4096)]);
            for (before, size) in places.chain([(0, 1), (1, 1), (9, 7), (300, 1)]) {
                let text = format!("{}{secret}{}", "é".repeat(before), "x".repeat(600));
                let mut holdback = hold(secrets.clone());
                let mut told = String::new();
                let all: Vec<char> = text.chars().collect();
                for part in all.chunks(size) {
                    told += &holdback.push(&part.iter().collect::<String>());
                }
                told += &holdback.flush();
                let wanted = format!("{}***{}", "é".repeat(before), "x".repeat(600));
                assert_eq!(told, wanted, "{before} before, {size} at once");
            }
        }
    }

    #[test]
    fn talk_waits_only_for_what_can_be_a_secret() {
        let mut talk = RedactHoldback::of_talk(vec!["plum-tree-42".to_owned()]);
        assert_eq!(talk.push("Hello"), "Hello");
        assert_eq!(talk.push(" p"), " ");
        assert_eq!(talk.push("ear, plum-tr"), "pear, ");
        assert_eq!(talk.push("ee-42!"), "***!");
        // Most of one is hidden at the end, too, and a little is not.
        assert_eq!(talk.push("A plum-tree"), "A ");
        assert_eq!(talk.flush(), "***");
        assert_eq!(talk.push("A plum"), "A ");
        assert_eq!(talk.flush(), "plum");
        // The same letters again and again do not wait for ever.
        let mut talk = RedactHoldback::of_talk(vec!["aaaa".to_owned()]);
        assert_eq!(talk.push(&"a".repeat(11)), "******");
        assert_eq!(talk.push("b"), "aaab");
        // One that ends as another begins stays whole.
        let two = ["ab-first-hunter2pa", "hunter2pa-second"].map(str::to_owned);
        let mut talk = RedactHoldback::of_talk(two.to_vec());
        assert_eq!(talk.push("It is ab-first-hunter2pa"), "It is ");
        assert_eq!(talk.flush(), "***");
        // Nor do two that overlap each other without end.
        let mut talk = RedactHoldback::of_talk(vec!["abab".to_owned(), "baba".to_owned()]);
        let told = talk.push(&"ab".repeat(MOST_HELD_BYTES));
        assert_eq!((told.as_str(), talk.pending.len()), ("***", 0));
    }
}
