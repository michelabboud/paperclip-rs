//! Grok CLI adapter (`grok_local`, phase 6 contract section 4).
//!
//! Targets the merged Grok Build 2.0.15 `[unified]` binary (the one
//! binary behind `grok`, `agent`, and `cursor agent`): spawns it
//! with `--output-format stream-json` and parses the `assistant` /
//! `result` NDJSON lines for session id, usage, cost, and terminal
//! errors through the shared [`super::cli_common`] runner. This is
//! an argv-prompt vendor: the prompt travels as the single
//! `--single=<prompt>` element (visible in the process table) and
//! stdin is piped closed empty. `--single` / `--resume` take
//! OPTIONAL values in the 2.0.15 help, so they always use the
//! `--flag=value` form; `--single=` is passed even for an empty
//! prompt (bare omission now risks the interactive TUI). No shell
//! is ever involved; every config-derived value is one argv entry.
//! The probe runs the read-only `<command> --version` (bounded)
//! and rejects legacy non-unified binaries loudly.
//!
//! The CLI lane above is the default; config `engine: "acp"`
//! instead runs the shared ACP engine (`grok agent stdio` spawn,
//! phase 7 contract section 4.3) with deny-all permissions —
//! `dangerouslySkipPermissions` keeps its CLI meaning only and
//! never auto-approves ACP permission requests. The ACP lane
//! forwards no model/effort/permission/web-search flags (the
//! `stdio` surface takes none); those keys stay CLI-lane only.
//! Any other engine value is a `Config` error at parse time.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, as_object, get_secs, grace_from_secs,
    merged_config, resolve_binary,
};

use super::acp_engine::{
    Engine, parse_acp_cancel_grace, parse_acp_command, parse_engine, resolve_builtin,
    split_custom_command,
};
use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, contains_token,
    get_bool, get_string_array, get_trimmed_string, meta_value, output_session_id, run_child,
    token_count, truncate_error, usage_value, validate_id, validate_model, validate_session_id,
};

const TYPE_ID: &str = "grok_local";
const DEFAULT_COMMAND: &str = "grok";
/// `permissionMode` enum from the 2.0.15 `--help` (phase 6
/// contract section 4.2): free tokens are a `Config` error.
const PERMISSION_MODES: [&str; 6] = [
    "default",
    "acceptEdits",
    "auto",
    "dontAsk",
    "bypassPermissions",
    "plan",
];
/// Bounded `--version` probe timeout (contract section 4.3).
const VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// `--version` output is parsed from at most the first 4 KiB.
const VERSION_PROBE_MAX_BYTES: usize = 4096;

/// Charset `[A-Za-z0-9][A-Za-z0-9._-]{0,n-1}` validator for the
/// length-capped token-shaped values (`reasoningEffort`,
/// `permissionMode`, output `stopReason`).
fn valid_token(value: &str, max_len: usize) -> bool {
    !value.is_empty()
        && value.chars().count() <= max_len
        && value
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// Parsed `grok_local` config (phase 6 contract sections 4.2-4.4;
/// phase 7 contract section 4.3 for the ACP fields).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction). `model` is the configured model verbatim
/// (the old omit-sentinel is retired: omitting `--model` now
/// silently runs whatever the binary default says). A configured
/// model is an explicitly configured unlisted id — `grok models`
/// lists only `grok-4.7`/`4.6`/`4.5` plus routed ids (phase 7
/// section 4.1); verbatim-pass is operator intent, not a
/// listed-id claim.
#[derive(Debug, Clone, PartialEq)]
struct GrokConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    reasoning_effort: Option<String>,
    max_turns: u64,
    permission_mode: Option<String>,
    dangerously_skip_permissions: bool,
    disable_web_search: bool,
    session_id: Option<String>,
    new_session_id: Option<String>,
    fork_session: bool,
    continue_session: bool,
    engine: Engine,
    acp_command: Option<String>,
    acp_cancel_grace_sec: Option<f64>,
}

impl GrokConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "grok")?;
        // Engine selection (phase 7 contract section 4.3; landed
        // on the fake-harness spike pass, phase 6 section 4.5
        // discipline): absent/empty/`cli` runs the CLI lane below;
        // `acp` runs the ACP engine (`grok agent stdio`); any other
        // value is a Config error so an ACP-intended agent never
        // silently runs the wrong engine. The real-server
        // handshake stays coordinator-check territory (contract
        // 4.4) — nothing here claims it proven.
        let engine = parse_engine(&obj, TYPE_ID, true)?;
        let acp_command = parse_acp_command(&obj)?;
        let acp_cancel_grace_sec = parse_acp_cancel_grace(&obj)?;
        let command = match obj.get("command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => {
                return Err(AdapterError::Config("command must be a string".into()));
            }
        };
        // No sentinel: a configured model passes verbatim as
        // operator intent — an explicitly configured unlisted id
        // (`grok models` lists only `grok-4.7`/`4.6`/`4.5` plus
        // routed ids; phase 7 section 4.1); absent omits
        // `--model` and the binary default applies.
        let model = match get_trimmed_string(&obj, "model")? {
            None => None,
            Some(m) => {
                validate_model(&m)?;
                Some(m)
            }
        };
        let reasoning_effort = match get_trimmed_string(&obj, "reasoningEffort")? {
            None => None,
            Some(e) if valid_token(&e, 64) => Some(e),
            Some(_) => {
                return Err(AdapterError::Config(
                    "reasoningEffort has invalid format".into(),
                ));
            }
        };
        let permission_mode = match get_trimmed_string(&obj, "permissionMode")? {
            None => None,
            Some(p) if PERMISSION_MODES.contains(&p.as_str()) => Some(p),
            Some(_) => {
                return Err(AdapterError::Config(format!(
                    "permissionMode must be one of {}",
                    PERMISSION_MODES.join(", ")
                )));
            }
        };
        // `maxTurns` wins; `maxTurnsPerRun` is the accepted alias
        // (contract section 7). Only the effective key is validated:
        // a shadowed alias of the wrong type is ignored like any
        // other unknown key.
        let max_turns_key =
            if obj.contains_key("maxTurns") && !matches!(obj.get("maxTurns"), Some(Value::Null)) {
                "maxTurns"
            } else {
                "maxTurnsPerRun"
            };
        let max_turns = parse_max_turns(&obj, max_turns_key)?;
        // Gate alias precedence (contract section 7):
        // `dangerouslySkipPermissions` if present (non-null), else
        // `alwaysApprove` if present (non-null), else false.
        let dangerously_skip_permissions = if obj.contains_key("dangerouslySkipPermissions")
            && !matches!(obj.get("dangerouslySkipPermissions"), Some(Value::Null))
        {
            get_bool(&obj, "dangerouslySkipPermissions", false)?
        } else if obj.contains_key("alwaysApprove")
            && !matches!(obj.get("alwaysApprove"), Some(Value::Null))
        {
            get_bool(&obj, "alwaysApprove", false)?
        } else {
            false
        };
        let session_id = get_trimmed_string(&obj, "sessionId")?;
        if let Some(s) = &session_id {
            validate_session_id(s)?;
        }
        // Session split (back-compatible): `sessionId` keeps meaning
        // resume; `newSessionId` starts a new conversation
        // (`-s/--session-id`, must not already exist);
        // `continueSession` resumes the most recent session.
        let new_session_id = get_trimmed_string(&obj, "newSessionId")?;
        if let Some(s) = &new_session_id {
            validate_id(s, "newSessionId")?;
        }
        let fork_session = get_bool(&obj, "forkSession", false)?;
        let continue_session = get_bool(&obj, "continueSession", false)?;
        if continue_session && (session_id.is_some() || new_session_id.is_some()) {
            return Err(AdapterError::Config(
                "continueSession conflicts with sessionId/newSessionId".into(),
            ));
        }
        if fork_session && session_id.is_none() && new_session_id.is_none() {
            return Err(AdapterError::Config(
                "forkSession requires sessionId or newSessionId".into(),
            ));
        }
        // A bypass permission mode must never ride outside the gate.
        if permission_mode.as_deref() == Some("bypassPermissions") && !dangerously_skip_permissions
        {
            return Err(AdapterError::Config(
                "permissionMode \"bypassPermissions\" requires \
                 dangerouslySkipPermissions or alwaysApprove to be enabled"
                    .into(),
            ));
        }
        Ok(Self {
            command,
            args: get_string_array(&obj, "args")?,
            extra_args: get_string_array(&obj, "extraArgs")?,
            cwd: get_trimmed_string(&obj, "cwd")?.map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
            model,
            reasoning_effort,
            max_turns,
            permission_mode,
            dangerously_skip_permissions,
            // Upstream-parity restriction default (contract sections
            // 2 rule 3 and 7): unlike the bypass gates, this one
            // stays true.
            disable_web_search: get_bool(&obj, "disableWebSearch", true)?,
            session_id,
            new_session_id,
            fork_session,
            continue_session,
            engine,
            acp_command,
            acp_cancel_grace_sec,
        })
    }

    fn check_denylist(&self) -> Result<(), AdapterError> {
        check_bypass_denylist(
            &self.args,
            &self.extra_args,
            self.dangerously_skip_permissions,
            false,
        )?;
        // The shared `DENIED_BYPASS_FLAGS` already contains
        // `--always-approve`, so the loop below is defense in depth
        // (same error shape: list+index, never the token value)
        // rather than the sole enforcement of this rule.
        if !self.dangerously_skip_permissions {
            for (list_name, list) in [("args", &self.args), ("extraArgs", &self.extra_args)] {
                for (idx, token) in list.iter().enumerate() {
                    let flag = token.split('=').next().unwrap_or(token);
                    if flag == "--always-approve" {
                        return Err(AdapterError::Config(format!(
                            "{list_name}[{idx}] contains a denied permission-bypass token"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    fn resolved_command(&self) -> Result<String, AdapterError> {
        match &self.command {
            None => Ok(DEFAULT_COMMAND.to_owned()),
            Some(c) if !c.is_empty() => Ok(c.clone()),
            Some(_) => Err(AdapterError::Config(
                "grok adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Exact argv per phase 6 contract section 4.2, left to right.
    /// Both operator lists are appended (documented divergence from
    /// upstream's mutually-exclusive pick). `--resume` and
    /// `--single` take optional values in the 2.0.15 help, so they
    /// use `--flag=value` form; `--single=` is always emitted.
    fn build_argv(&self, cwd: &Path, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = vec![
            "--cwd".to_owned(),
            cwd.to_string_lossy().into_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
        ];
        if let Some(session_id) = &self.session_id {
            argv.push(format!("--resume={session_id}"));
        }
        if let Some(new_session_id) = &self.new_session_id {
            argv.push("--session-id".into());
            argv.push(new_session_id.clone());
        }
        if self.fork_session {
            argv.push("--fork-session".into());
        }
        if self.continue_session {
            argv.push("--continue".into());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(effort) = &self.reasoning_effort {
            argv.push("--reasoning-effort".into());
            argv.push(effort.clone());
        }
        if self.max_turns > 0 {
            argv.push("--max-turns".into());
            argv.push(self.max_turns.to_string());
        }
        if let Some(permission_mode) = &self.permission_mode {
            argv.push("--permission-mode".into());
            argv.push(permission_mode.clone());
        }
        if self.dangerously_skip_permissions
            && !contains_token(&self.args, "--always-approve")
            && !contains_token(&self.extra_args, "--always-approve")
        {
            argv.push("--always-approve".into());
        }
        if self.disable_web_search {
            argv.push("--disable-web-search".into());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        // Always `--single=<prompt>`, even empty: omitting the flag
        // risks the interactive TUI on the unified binary.
        argv.push(format!("--single={prompt}"));
        argv
    }

    /// Vendor env additions (contract section 7): none.
    fn vendor_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// Finite integer `>= 0` max-turns value; absent/null yields 0
/// (omitted). String numbers are a `Config` error (no coercion).
fn parse_max_turns(obj: &Map<String, Value>, key: &str) -> Result<u64, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Number(n)) => {
            let value = n
                .as_f64()
                .filter(|f| f.is_finite() && *f >= 0.0 && f.fract() == 0.0 && *f <= u64::MAX as f64)
                .ok_or_else(|| {
                    AdapterError::Config(format!("{key} must be a non-negative integer"))
                })?;
            Ok(value as u64)
        }
        Some(_) => Err(AdapterError::Config(format!(
            "{key} must be a non-negative integer"
        ))),
    }
}

fn run_spec(
    cfg: &GrokConfig,
    command: String,
    cwd: PathBuf,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    let argv = cfg.build_argv(&cwd, prompt);
    ChildRunSpec {
        command,
        argv,
        cwd,
        // Grok has no stdin prompt mode in this lane: stdin is piped
        // closed empty and the prompt lives solely in `--single`.
        stdin_bytes: None,
        timeout,
        grace,
    }
}

/// Typed adapter for the Grok CLI (`grok_local`).
#[derive(Debug, Clone)]
pub struct GrokAdapter {
    config: Value,
}

impl GrokAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = GrokConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(GrokConfig, String, PathBuf), AdapterError> {
        let cfg = GrokConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for GrokAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = GrokConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if matches!(cfg.engine, Engine::Acp) {
            // Shape-only ACP probe (phase 7 contract section 4.3):
            // validate a custom command's tokens, spawn nothing.
            // The CLI `--version` probe below is byte-unchanged.
            if let Some(custom) = &cfg.acp_command {
                split_custom_command(custom)?;
            }
            return Ok(ProbeOk::with_details(
                "acp command configured".to_owned(),
                json!({"adapterType": TYPE_ID, "engine": "acp"}),
            ));
        }
        let (_, command, _) = self.resolved(ctx)?;
        let path_env = ctx.env.get("PATH").map(String::as_str);
        let Some(path) = resolve_binary(&command, path_env) else {
            return Err(AdapterError::Probe(format!(
                "command {command:?} not found on PATH"
            )));
        };
        // Bounded read-only `--version` probe (contract section
        // 4.3): PATH existence alone cannot tell legacy 1.0.x from
        // the unified 2.0.15 binary this adapter's parser targets.
        // Never spawns a prompt; env_clear + PATH + ctx.env only.
        let mut cmd = tokio::process::Command::new(&path);
        cmd.arg("--version")
            .kill_on_drop(true)
            .env_clear()
            .stdin(std::process::Stdio::null());
        let probe_path = ctx
            .env
            .get("PATH")
            .cloned()
            .or_else(|| std::env::var("PATH").ok());
        if let Some(p) = probe_path {
            cmd.env("PATH", p);
        }
        for (key, value) in &ctx.env {
            cmd.env(key, value);
        }
        let output = tokio::time::timeout(VERSION_PROBE_TIMEOUT, cmd.output())
            .await
            .map_err(|_| {
                AdapterError::Probe(format!(
                    "command {command:?} --version probe timed out after 2s"
                ))
            })?
            .map_err(|e| {
                AdapterError::Probe(format!("command {command:?} --version probe failed: {e}"))
            })?;
        if !output.status.success() {
            return Err(AdapterError::Probe(format!(
                "command {command:?} --version probe failed with {}",
                output.status
            )));
        }
        let text = bounded_probe_text(&output.stdout, &output.stderr);
        match parse_version_output(&text) {
            VersionVerdict::Unified(version) => Ok(ProbeOk::with_details(
                format!("command {command} found"),
                json!({
                    "command": command,
                    "path": path.to_string_lossy(),
                    "adapterType": TYPE_ID,
                    "version": version,
                }),
            )),
            VersionVerdict::Legacy(version) => Err(AdapterError::Probe(format!(
                "command {command:?} ({version}) is a legacy grok binary; \
                 grok_local requires the unified grok binary"
            ))),
            VersionVerdict::Unparseable => Err(AdapterError::Probe(format!(
                "command {command:?} --version output was not recognized as a grok version"
            ))),
        }
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<crate::ExecResult, AdapterError> {
        let merged = merged_config(&self.config, &ctx.config);
        let cfg = GrokConfig::parse(&merged)?;
        if matches!(cfg.engine, Engine::Acp) {
            let spec = resolve_builtin(TYPE_ID, &ctx.cwd, cfg.acp_command.as_deref()).await?;
            // The ACP engine reads sessionId/timeoutSec/
            // acpCancelGraceSec from `ctx.config`; pass the merged
            // config so adapter-level values take effect exactly as
            // they do on the CLI lane.
            let mut acp_ctx = ctx.clone();
            acp_ctx.config = merged;
            return super::acp_engine::execute(&acp_ctx, &spec, events).await;
        }
        let (cfg, command, cwd) = self.resolved(ctx)?;
        let timeout = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        let vendor_env = cfg.vendor_env();
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &ctx.prompt,
            timeout,
            grace,
        );
        let parser = GrokParser::new(
            command,
            cwd,
            cfg.model.clone(),
            cfg.session_id
                .clone()
                .or_else(|| cfg.new_session_id.clone()),
        );
        let run = run_child(ctx, spec, &vendor_env, events.clone(), parser).await?;
        if let Some(meta) = &run.parse.meta {
            let _ = events.send(AdapterEvent::Meta(meta.clone())).await;
        }
        if let Some(usage) = &run.parse.usage {
            let _ = events.send(AdapterEvent::Usage(usage.clone())).await;
        }
        Ok(run.into_exec_result())
    }
}

// ---------------------------------------------------------------------------
// `--version` verdict (contract section 4.3)
// ---------------------------------------------------------------------------

/// Classification of bounded `--version` output.
enum VersionVerdict {
    /// `grok 2.0.15 (...) [unified]` or JSON `channel:"unified"`.
    Unified(String),
    /// A recognizable `grok <version>` line without the unified
    /// channel marker (legacy 1.0.x binary).
    Legacy(String),
    /// Nothing recognizable as a grok version.
    Unparseable,
}

/// Merge probe stdout+stderr, bounded to the first
/// `VERSION_PROBE_MAX_BYTES` bytes without splitting a UTF-8
/// codepoint (`String::truncate` panics off a char boundary).
fn bounded_probe_text(stdout: &[u8], stderr: &[u8]) -> String {
    let mut text = String::from_utf8_lossy(stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(stderr));
    if text.len() > VERSION_PROBE_MAX_BYTES {
        let mut end = VERSION_PROBE_MAX_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Classify `--version` text. The unified shapes observed in
/// forensics are `grok 2.0.15 (f5c6f2a85b5a, public 1.0.106)
/// [unified]` and `{"currentVersion":"2.0.15 ...","channel":
/// "unified"}`; any other `grok <digits...>` line is legacy.
fn parse_version_output(text: &str) -> VersionVerdict {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if text.contains("[unified]") || compact.contains("\"channel\":\"unified\"") {
        let version = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("")
            .to_owned();
        return VersionVerdict::Unified(version);
    }
    if let Some(line) = text.lines().map(str::trim).find(|l| {
        l.strip_prefix("grok ")
            .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
    }) {
        return VersionVerdict::Legacy(line.to_owned());
    }
    VersionVerdict::Unparseable
}

// ---------------------------------------------------------------------------
// Stream-json parser (phase 6 contract section 4.1)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Error text extraction (upstream `errorText`): strings verbatim;
/// objects via `message`/`error`/`detail`/`code`, else JSON form.
fn error_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Object(obj) => {
            for key in ["message", "error", "detail", "code"] {
                let text = str_field(obj, key).trim();
                if !text.is_empty() {
                    return text.to_owned();
                }
            }
            serde_json::to_string(value).unwrap_or_default()
        }
        _ => String::new(),
    }
}

fn first_error_text(obj: &Map<String, Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(v) = obj.get(*key) {
            let text = error_text(v);
            if !text.trim().is_empty() {
                return text;
            }
        }
    }
    String::new()
}

/// First token count among `keys` (snake_case and camelCase spellings).
fn tok_first(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| obj.get(*k).and_then(token_count))
}

/// First finite, non-negative cost among `keys`.
fn cost_first(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_f64))
        .filter(|c| c.is_finite() && *c >= 0.0)
}

/// Whether an assistant `message` value carries any text: a string,
/// an object with `text`, or content parts of type `text` /
/// `output_text` (mirrors the cursor parser's detection).
fn has_message_text(value: Option<&Value>) -> bool {
    match value {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(items)) => items.iter().any(|i| has_message_text(Some(i))),
        Some(Value::Object(obj)) => {
            if !str_field(obj, "text").trim().is_empty() {
                return true;
            }
            match obj.get("content") {
                Some(Value::Array(parts)) => parts.iter().any(|part| match part {
                    Value::Object(p) => {
                        matches!(str_field(p, "type").trim(), "output_text" | "text")
                            && !str_field(p, "text").trim().is_empty()
                    }
                    Value::String(s) => !s.trim().is_empty(),
                    _ => false,
                }),
                Some(nested) => has_message_text(Some(nested)),
                None => false,
            }
        }
        _ => false,
    }
}

const SESSION_KEYS: [&str; 3] = ["session_id", "sessionId", "sessionID"];

struct GrokParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    session_id: Option<String>,
    request_id: Option<String>,
    stop_reason: Option<String>,
    saw_result: bool,
    final_text_seen: bool,
    error: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cost_total: f64,
    cost_seen: bool,
}

impl GrokParser {
    fn new(
        command: String,
        cwd: PathBuf,
        configured_model: Option<String>,
        configured_session: Option<String>,
    ) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            configured_session,
            session_id: None,
            request_id: None,
            stop_reason: None,
            saw_result: false,
            final_text_seen: false,
            error: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            cost_total: 0.0,
            cost_seen: false,
        }
    }

    fn set_error(&mut self, text: String) {
        if self.error.is_none() && !text.trim().is_empty() {
            // Bound at store time (finish truncates again, idempotently).
            self.error = Some(truncate_error(&text));
        }
    }

    /// First valid session id on any line wins permanently (cursor
    /// parser pattern); later ids never replace it.
    fn capture_session(&mut self, obj: &Map<String, Value>) {
        if self.session_id.is_some() {
            return;
        }
        for key in SESSION_KEYS {
            if let Some(raw) = obj.get(key).and_then(Value::as_str)
                && let Some(valid) = output_session_id(raw)
            {
                self.session_id = Some(valid);
                return;
            }
        }
    }

    /// Accumulate one usage object: tokens add, cost sums (cursor
    /// `result` pattern, not the retired grok replace-on-`end`).
    /// Falls back to event-level token/cost fields when the event
    /// carries no `usage` object.
    fn record_result(&mut self, event: &Map<String, Value>) {
        self.saw_result = true;
        if let Some(raw) = event
            .get("requestId")
            .or_else(|| event.get("request_id"))
            .and_then(Value::as_str)
            && let Some(valid) = output_session_id(raw)
        {
            self.request_id = Some(valid);
        }
        let stop = str_field(event, "stopReason").trim();
        if valid_token(stop, 64) {
            self.stop_reason = Some(stop.to_owned());
        }
        let usage = event.get("usage").and_then(Value::as_object);
        let input = usage
            .and_then(|u| tok_first(u, &["input_tokens", "inputTokens"]))
            .or_else(|| tok_first(event, &["input_tokens", "inputTokens"]));
        let output = usage
            .and_then(|u| tok_first(u, &["output_tokens", "outputTokens"]))
            .or_else(|| tok_first(event, &["output_tokens", "outputTokens"]));
        let cached = usage
            .and_then(|u| {
                tok_first(
                    u,
                    &[
                        "cached_input_tokens",
                        "cachedInputTokens",
                        "cache_read_input_tokens",
                        "cacheReadTokens",
                    ],
                )
            })
            .or_else(|| tok_first(event, &["cached_input_tokens", "cache_read_input_tokens"]));
        self.input_tokens = self.input_tokens.saturating_add(input.unwrap_or(0));
        self.output_tokens = self.output_tokens.saturating_add(output.unwrap_or(0));
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached.unwrap_or(0));
        if let Some(cost) = cost_first(event, &["total_cost_usd", "cost_usd", "cost"]) {
            self.cost_total += cost;
            self.cost_seen = true;
        }
        if !str_field(event, "result").trim().is_empty() && !self.final_text_seen {
            self.final_text_seen = true;
        }
        let is_error = event.get("is_error") == Some(&Value::Bool(true))
            || str_field(event, "subtype")
                .trim()
                .eq_ignore_ascii_case("error");
        if is_error {
            let text = first_error_text(event, &["error", "message", "result"]);
            self.set_error(text);
        }
    }
}

impl LineParser for GrokParser {
    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };
        let Some(event) = value.as_object() else {
            return;
        };
        self.capture_session(event);
        match str_field(event, "type").trim() {
            // `thinking` (and `system`/`user`/`tool_call`/`retry`)
            // are log-only: the substrate already emits them.
            "thinking" => {}
            "assistant" => {
                if has_message_text(event.get("message"))
                    || !str_field(event, "text").trim().is_empty()
                    || !str_field(event, "content").trim().is_empty()
                    || !str_field(event, "data").trim().is_empty()
                {
                    self.final_text_seen = true;
                }
            }
            "result" => self.record_result(event),
            "error" => {
                let text = first_error_text(event, &["error", "message", "detail", "data"]);
                self.set_error(text);
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        // No `result` line means no Usage at all (the retired
        // no-`end` rule, preserved on the new vocabulary).
        let usage = self.saw_result.then(|| {
            usage_value(&UsageFields {
                provider: "grok".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.input_tokens),
                output_tokens: Some(self.output_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                cost_usd: self.cost_seen.then_some(self.cost_total),
                complete: self.saw_result && self.error.is_none(),
                ..Default::default()
            })
        });
        let mut extras: Vec<(String, Value)> = Vec::new();
        if let Some(request_id) = &self.request_id {
            extras.push(("requestId".into(), json!(request_id)));
        }
        if let Some(stop_reason) = &self.stop_reason {
            extras.push(("stopReason".into(), json!(stop_reason)));
        }
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            self.session_id
                .as_deref()
                .or(self.configured_session.as_deref()),
            self.configured_model.as_deref(),
            &extras,
        );
        ParseOutcome {
            meta: Some(meta),
            usage,
            error: self.error.map(|e| truncate_error(&e)),
            final_text_seen: self.final_text_seen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn parse_ok(value: Value) -> GrokConfig {
        GrokConfig::parse(&value).unwrap()
    }

    fn parser() -> GrokParser {
        GrokParser::new("grok".into(), PathBuf::from("/tmp/work"), None, None)
    }

    fn feed_all(p: &mut GrokParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    // --- argv / stdin / env construction ---

    #[test]
    fn argv_default_config_cwd_format_and_websearch_off() {
        let cfg = parse_ok(json!({}));
        // Upstream-parity restriction default: disableWebSearch=true.
        assert!(cfg.disable_web_search);
        assert!(!cfg.dangerously_skip_permissions);
        assert_eq!(
            cfg.build_argv(&PathBuf::from("/tmp/work"), ""),
            strings(&[
                "--cwd",
                "/tmp/work",
                "--output-format",
                "stream-json",
                "--disable-web-search",
                "--single=",
            ])
        );
        assert!(cfg.vendor_env().is_empty());
    }

    #[test]
    fn argv_fully_loaded_exact_order_prompt_last_and_stdin_empty() {
        let cfg = parse_ok(json!({
            "model": "grok-4",
            "reasoningEffort": "high",
            "maxTurns": 5,
            "permissionMode": "default",
            "dangerouslySkipPermissions": true,
            "sessionId": "sess-1",
            "extraArgs": ["--foo", "bar"],
        }));
        let spec = run_spec(
            &cfg,
            "grok".into(),
            PathBuf::from("/tmp/work"),
            "SECRET PROMPT TEXT",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes, None);
        assert_eq!(
            spec.argv,
            strings(&[
                "--cwd",
                "/tmp/work",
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
                "--always-approve",
                "--disable-web-search",
                "--foo",
                "bar",
                "--single=SECRET PROMPT TEXT",
            ])
        );
    }

    #[test]
    fn argv_both_operator_lists_appended_and_empty_prompt_keeps_single_eq() {
        let cfg = parse_ok(json!({
            "args": ["--from-args"],
            "extraArgs": ["--from-extra"],
            "disableWebSearch": false,
        }));
        let argv = cfg.build_argv(&PathBuf::from("/tmp/work"), "");
        assert!(argv.contains(&"--from-args".to_string()));
        assert!(argv.contains(&"--from-extra".to_string()));
        // Optional-value flag: `--single=` always present, never a
        // bare value-less `--single`, never omitted.
        assert_eq!(argv.last().map(String::as_str), Some("--single="));
        assert!(!argv.iter().any(|a| a == "--single"));
        assert!(!argv.contains(&"--disable-web-search".to_string()));
    }

    #[test]
    fn argv_model_sentinel_retired_grok_build_passes_verbatim() {
        // Phase 7 section 4.1: `grok-build` is NOT in `grok models`
        // (only grok-4.7/4.6/4.5 plus routed ids). Verbatim-pass is
        // retained as operator intent for an explicitly configured
        // unlisted id, not a listed-id claim; assertion unchanged.
        let cfg = parse_ok(json!({ "model": "grok-build" }));
        assert_eq!(cfg.model.as_deref(), Some("grok-build"));
        let argv = cfg.build_argv(&PathBuf::from("/tmp/work"), "hi");
        assert!(
            argv.windows(2).any(|w| w == ["--model", "grok-build"]),
            "argv: {argv:?}"
        );
        assert!(!argv.iter().any(|a| a == "--always-approve"));
        // Absent model still omits the flag (binary default).
        let bare = parse_ok(json!({}));
        assert!(
            !bare
                .build_argv(&PathBuf::from("/tmp/work"), "hi")
                .iter()
                .any(|a| a == "--model")
        );
    }

    #[test]
    fn argv_session_split_new_fork_continue() {
        let cfg = parse_ok(json!({
            "newSessionId": "11111111-2222-3333-4444-555555555555",
            "forkSession": true,
        }));
        let argv = cfg.build_argv(&PathBuf::from("/tmp/work"), "hi");
        assert!(
            argv.windows(2)
                .any(|w| { w == ["--session-id", "11111111-2222-3333-4444-555555555555"] }),
            "argv: {argv:?}"
        );
        assert!(argv.contains(&"--fork-session".to_string()));
        assert!(!argv.iter().any(|a| a.starts_with("--resume")));

        let cont = parse_ok(json!({ "continueSession": true }));
        let argv = cont.build_argv(&PathBuf::from("/tmp/work"), "hi");
        assert!(argv.contains(&"--continue".to_string()));
    }

    #[test]
    fn argv_always_approve_deduped_when_gate_on() {
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--always-approve"],
        }));
        let argv = on.build_argv(&PathBuf::from("/tmp/work"), "");
        assert_eq!(argv.iter().filter(|a| *a == "--always-approve").count(), 1);
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            GrokConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(GrokConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(GrokConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(GrokConfig::parse(&json!({ "reasoningEffort": "bad effort!" })).is_err());
        assert!(GrokConfig::parse(&json!({ "reasoningEffort": "" })).is_ok());
        assert!(GrokConfig::parse(&json!({ "permissionMode": "bad mode!" })).is_err());
        assert!(GrokConfig::parse(&json!({ "disableWebSearch": "yes" })).is_err());
        assert!(GrokConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(GrokConfig::parse(&json!({ "alwaysApprove": 1 })).is_err());
        assert!(GrokConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(GrokConfig::parse(&json!({ "command": 7 })).is_err());
        // Sentinel retired: "Grok-Build" is just an explicitly
        // configured unlisted id passed verbatim (phase 7 section
        // 4.1 — `grok models` lists only grok-4.7/4.6/4.5 plus
        // routed ids; verbatim-pass is operator intent, not a
        // listed-id claim).
        assert_eq!(
            parse_ok(json!({ "model": "Grok-Build" })).model.as_deref(),
            Some("Grok-Build")
        );
        // permissionMode is enum-validated (help values only).
        assert!(GrokConfig::parse(&json!({ "permissionMode": "turbo" })).is_err());
        for mode in PERMISSION_MODES {
            let cfg = json!({ "permissionMode": mode, "dangerouslySkipPermissions": true });
            assert!(GrokConfig::parse(&cfg).is_ok(), "mode {mode}");
        }
    }

    #[test]
    fn config_session_split_conflicts_and_bypass_gate() {
        // continueSession conflicts with both session keys.
        assert!(
            GrokConfig::parse(&json!({
                "continueSession": true, "sessionId": "sess-1"
            }))
            .is_err()
        );
        assert!(
            GrokConfig::parse(&json!({
                "continueSession": true, "newSessionId": "sess-2"
            }))
            .is_err()
        );
        // forkSession requires a session key.
        assert!(GrokConfig::parse(&json!({ "forkSession": true })).is_err());
        assert!(
            GrokConfig::parse(&json!({
                "forkSession": true, "sessionId": "sess-1"
            }))
            .is_ok()
        );
        assert!(GrokConfig::parse(&json!({ "newSessionId": "bad id" })).is_err());
        assert!(GrokConfig::parse(&json!({ "forkSession": 1 })).is_err());
        // bypassPermissions outside the gate is a Config error;
        // either gate key open admits it.
        assert!(
            GrokConfig::parse(&json!({
                "permissionMode": "bypassPermissions"
            }))
            .is_err()
        );
        assert!(
            GrokConfig::parse(&json!({
                "permissionMode": "bypassPermissions",
                "dangerouslySkipPermissions": true,
            }))
            .is_ok()
        );
        assert!(
            GrokConfig::parse(&json!({
                "permissionMode": "bypassPermissions",
                "alwaysApprove": true,
            }))
            .is_ok()
        );
    }

    #[test]
    fn config_engine_matrix_grok_acp() {
        // Default/absent/null and explicit cli stay CLI.
        assert_eq!(parse_ok(json!({})).engine, Engine::Cli);
        assert_eq!(parse_ok(json!({ "engine": "cli" })).engine, Engine::Cli);
        assert_eq!(parse_ok(json!({ "engine": null })).engine, Engine::Cli);
        // acp is accepted (spawn arm landed on the fake spike
        // pass); CLI-only keys keep their validation on this lane.
        let acp = parse_ok(json!({
            "engine": "acp",
            "acpCommand": "grok agent stdio",
            "acpCancelGraceSec": 5,
            "sessionId": "sess-1",
        }));
        assert_eq!(acp.engine, Engine::Acp);
        assert_eq!(acp.acp_command.as_deref(), Some("grok agent stdio"));
        assert_eq!(acp.acp_cancel_grace_sec, Some(5.0));
        assert_eq!(parse_ok(json!({ "engine": "acp" })).engine, Engine::Acp);
        assert_eq!(
            parse_ok(json!({ "engine": "acp", "acpCancelGraceSec": 0 })).acp_cancel_grace_sec,
            Some(0.0)
        );
        assert_eq!(
            parse_ok(json!({ "engine": "acp", "acpCancelGraceSec": 120 })).acp_cancel_grace_sec,
            Some(120.0)
        );
        // Invalid engine values are loud Config errors (exact-case).
        for bad in [
            json!({ "engine": "ACP" }),
            json!({ "engine": "turbo" }),
            json!({ "engine": 3 }),
            json!({ "engine": "acp", "acpCommand": "" }),
            json!({ "engine": "acp", "acpCommand": "   " }),
            json!({ "engine": "acp", "acpCommand": 3 }),
            json!({ "engine": "acp", "acpCancelGraceSec": 121 }),
            json!({ "engine": "acp", "acpCancelGraceSec": -1 }),
            json!({ "engine": "acp", "acpCancelGraceSec": "5" }),
        ] {
            assert!(
                matches!(GrokConfig::parse(&bad), Err(AdapterError::Config(_))),
                "expected Config error for {bad}"
            );
        }
        // The loud-reject message for unsupported vendors is the
        // parse_engine helper's, unchanged (cursor still rejects).
        assert!(GrokAdapter::new(json!({ "engine": "acp" })).is_ok());
        assert!(GrokAdapter::new(json!({ "engine": "turbo" })).is_err());
    }

    #[test]
    fn version_verdict_unified_legacy_unparseable() {
        assert!(matches!(
            parse_version_output("grok 2.0.15 (f5c6f2a85b5a, public 1.0.106) [unified]\n"),
            VersionVerdict::Unified(_)
        ));
        assert!(matches!(
            parse_version_output(
                "{\"currentVersion\":\"2.0.15 (f5c6f2a85b5a, public 1.0.106)\",\"channel\":\"unified\"}"
            ),
            VersionVerdict::Unified(_)
        ));
        assert!(matches!(
            parse_version_output("grok 1.0.100 (abc123)\n"),
            VersionVerdict::Legacy(_)
        ));
        assert!(matches!(
            parse_version_output("hello\n"),
            VersionVerdict::Unparseable
        ));
        assert!(matches!(
            parse_version_output(""),
            VersionVerdict::Unparseable
        ));
    }

    #[test]
    fn bounded_probe_text_never_splits_codepoint_at_cap() {
        // One ASCII byte shifts the 2-byte `é` run so byte 4096
        // falls inside a codepoint: a plain truncate(4096) panics.
        let stdout = format!("x{}", "é".repeat(3000));
        let text = bounded_probe_text(stdout.as_bytes(), b"");
        assert!(text.len() <= VERSION_PROBE_MAX_BYTES, "len: {}", text.len());
        assert!(text.is_char_boundary(text.len()));
        assert!(text.starts_with("xé"));
        // Short output passes through unchanged (stdout+stderr).
        assert_eq!(
            bounded_probe_text(b"grok 2.0.15", b" [unified]"),
            "grok 2.0.15 [unified]"
        );
    }

    #[test]
    fn config_max_turns_and_alias_precedence() {
        assert_eq!(parse_ok(json!({})).max_turns, 0);
        assert_eq!(parse_ok(json!({ "maxTurns": 3 })).max_turns, 3);
        assert_eq!(parse_ok(json!({ "maxTurnsPerRun": 4 })).max_turns, 4);
        // maxTurns wins over the alias.
        assert_eq!(
            parse_ok(json!({ "maxTurns": 3, "maxTurnsPerRun": 4 })).max_turns,
            3
        );
        assert!(GrokConfig::parse(&json!({ "maxTurns": -1 })).is_err());
        assert!(GrokConfig::parse(&json!({ "maxTurns": 1.5 })).is_err());
        assert!(GrokConfig::parse(&json!({ "maxTurns": "3" })).is_err());
        assert!(GrokConfig::parse(&json!({ "maxTurnsPerRun": -2 })).is_err());
    }

    #[test]
    fn config_gate_alias_precedence() {
        assert!(!parse_ok(json!({})).dangerously_skip_permissions);
        assert!(parse_ok(json!({ "alwaysApprove": true })).dangerously_skip_permissions);
        // Explicit dangerouslySkipPermissions wins over alwaysApprove.
        assert!(
            !parse_ok(json!({
                "dangerouslySkipPermissions": false,
                "alwaysApprove": true,
            }))
            .dangerously_skip_permissions
        );
        assert!(
            parse_ok(json!({
                "dangerouslySkipPermissions": true,
                "alwaysApprove": false,
            }))
            .dangerously_skip_permissions
        );
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "grok");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(GrokAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(GrokAdapter::new(json!({})).unwrap().type_id(), "grok_local");
        assert!(GrokAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_always_approve_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--always-approve"] }));
        assert!(off.check_denylist().is_err());
        let off_args = parse_ok(json!({ "args": ["--always-approve"] }));
        assert!(off_args.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "extraArgs": ["--always-approve=true"] }));
        assert!(off_eq.check_denylist().is_err());
        // Shared denylist tokens stay denied under this gate too.
        let off_yolo = parse_ok(json!({ "extraArgs": ["--yolo"] }));
        assert!(off_yolo.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--always-approve"],
        }));
        assert!(on.check_denylist().is_ok());
        let ok = parse_ok(json!({ "extraArgs": ["--model", "x"] }));
        assert!(ok.check_denylist().is_ok());
    }

    // --- parsing stream-json-shaped output (phase 6 section 4.1) ---

    #[test]
    fn parse_recorded_result_usage_cost_session_and_meta_extras() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"system","subtype":"init","sessionId":"sess-7"}"#,
                r#"{"type":"thinking","thinking":"planning"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
                r#"{"type":"result","subtype":"success","sessionId":"sess-7","requestId":"req-3","stopReason":"end_turn","usage":{"input_tokens":120,"output_tokens":25,"cache_read_input_tokens":40},"total_cost_usd":0.09}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-7"));
        assert_eq!(meta["adapterType"], json!("grok_local"));
        assert_eq!(meta["requestId"], json!("req-3"));
        assert_eq!(meta["stopReason"], json!("end_turn"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("grok"));
        assert_eq!(usage["inputTokens"], json!(120));
        assert_eq!(usage["outputTokens"], json!(25));
        assert_eq!(usage["cachedInputTokens"], json!(40));
        assert_eq!(usage["costUsd"], json!(0.09));
        assert_eq!(usage["amountSubCents"], json!(90_000_000));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_live_captured_shape_cache_read_tokens_and_request_id() {
        // Sanitized shapes from the consented Phase 7 close-out
        // 4.4(A) real-binary capture (values redacted): snake_case
        // session_id/request_id, camelCase usage with
        // cacheReadTokens, no stopReason, no cost field.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"system","subtype":"init","session_id":"sess-live-1"}"#,
                r#"{"type":"assistant","session_id":"sess-live-1","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"sess-live-1","request_id":"req-live-9","result":"ok","usage":{"inputTokens":97869,"outputTokens":40,"cacheReadTokens":4399,"cacheWriteTokens":0,"reasoningTokens":38}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-live-1"));
        assert_eq!(meta["requestId"], json!("req-live-9"));
        assert!(meta.get("stopReason").is_none());
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(97869));
        assert_eq!(usage["outputTokens"], json!(40));
        assert_eq!(usage["cachedInputTokens"], json!(4399));
        assert!(usage["costUsd"].is_null());
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_results_accumulate_not_replace_first_session_wins() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","sessionId":"sess-1","usage":{"input_tokens":10,"output_tokens":3,"cache_read_input_tokens":2},"total_cost_usd":0.5}"#,
                r#"{"type":"result","sessionId":"sess-2","usage":{"inputTokens":99,"outputTokens":7,"cachedInputTokens":1},"total_cost_usd":0.25}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.meta.unwrap()["sessionId"], json!("sess-1"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(109));
        assert_eq!(usage["outputTokens"], json!(10));
        assert_eq!(usage["cachedInputTokens"], json!(3));
        assert_eq!(usage["costUsd"], json!(0.75));
    }

    #[test]
    fn parse_no_result_no_usage_and_error_makes_incomplete() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#],
        );
        assert!(p.finish().usage.is_none());

        // Legacy vocabulary is dead: a `text`/`end` stream yields
        // no usage (the probe rejects such binaries anyway).
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"text","data":"hi"}"#,
                r#"{"type":"end","sessionId":"sess-1","usage":{"input_tokens":5,"output_tokens":1}}"#,
            ],
        );
        assert!(p.finish().usage.is_none());

        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","sessionId":"sess-1","usage":{"input_tokens":5,"output_tokens":1}}"#,
                r#"{"type":"error","error":{"message":"boom after end"}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error.as_deref(), Some("boom after end"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(5));
        assert_eq!(usage["complete"], json!(false));
    }

    #[test]
    fn parse_error_shapes_and_meta_validation() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"error","data":{"message":"nested boom"}}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("nested boom"));

        // Invalid requestId and over-long stopReason are omitted
        // from Meta extras rather than emitted raw.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","sessionId":"sess-1","requestId":"bad id!","stopReason":"not a reason!!","usage":{"input_tokens":1,"output_tokens":1}}"#,
            ],
        );
        let meta = p.finish().meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-1"));
        assert!(meta.get("requestId").is_none());
        assert!(meta.get("stopReason").is_none());
    }

    #[test]
    fn parse_large_error_not_retained() {
        let mut p = parser();
        let line = json!({
            "type": "error",
            "error": "x".repeat(1_000_000),
        })
        .to_string();
        p.feed_line(&line);
        let retained = p.error.as_deref().map(|m| m.chars().count()).unwrap_or(0);
        assert!(retained <= 500, "error payload must not be retained");
        let error = p.finish().error.unwrap();
        assert_eq!(error.chars().count(), 500);
    }
}
