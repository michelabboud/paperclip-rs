//! Codex CLI adapter (`codex_local`, contract section 6.2).
//!
//! Spawns `codex exec --json`, delivers the prompt on stdin to the
//! terminal `-` argument, injects the sandbox `-c` pair only when the
//! bypass gate is closed and the operator has not supplied an explicit
//! sandbox configuration, and parses the `--json` JSONL stream for the
//! thread session id, terminal usage, and errors through the shared
//! [`super::cli_common`] runner. No shell is ever involved.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, RUN_TOKEN_ENV, TELEMETRY_ENV, Telemetry,
    ToolServer, as_object, get_secs, grace_from_secs, merged_config, resolve_binary,
};

use super::acp_engine::{
    Engine, parse_acp_cancel_grace, parse_acp_command, parse_engine, resolve_builtin,
    split_custom_command, version_said,
};
use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, RunOutcome, UsageFields, check_bypass_denylist,
    contains_token, get_bool, get_string_array, get_trimmed_string, meta_value, output_session_id,
    run_child, token_count, truncate_error, usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "codex_local";
const DEFAULT_COMMAND: &str = "codex";
const BYPASS_FLAG: &str = "--dangerously-bypass-approvals-and-sandbox";
const SKIP_GIT_FLAG: &str = "--skip-git-repo-check";
/// Fast mode is applied only for these models (contract section 6.2).
const FAST_MODE_MODELS: [&str; 5] = [
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
];

/// The version whose settings about telemetry are known (TS
/// `codex-local/src/server/execute.ts`).
const TELLS_AS_KNOWN: &str = "codex-cli 0.170.0";
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// Tell nobody anything.
const TELLS_NOBODY: [&str; 3] = [
    "otel.exporter=\"none\"",
    "otel.trace_exporter=\"none\"",
    "otel.metrics_exporter=\"none\"",
];

/// Parsed `codex_local` config (contract sections 5 and 6.2). `command`
/// is `None` when absent (vendor default applies) and `Some("")` when
/// present but empty (error at execute time, allowed at construction).
#[derive(Debug, Clone, PartialEq)]
struct CodexConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    /// Alias-normalized model (`gpt-5.6` -> `gpt-5.6-sol`).
    model: Option<String>,
    effort: Option<String>,
    search: bool,
    fast_mode: bool,
    skip_git_repo_check: bool,
    network_access: bool,
    gate: bool,
    session_id: Option<String>,
    engine: Engine,
    acp_command: Option<String>,
    acp_cancel_grace_sec: Option<f64>,
    /// Not of the agent: the company says that.
    telemetry: Vec<String>,
    tools: Vec<ToolServer>,
}

fn normalize_model(raw: &str) -> String {
    if raw == "gpt-5.6" {
        "gpt-5.6-sol".to_owned()
    } else {
        raw.to_owned()
    }
}

/// Bypass gate precedence (contract section 6.2): the generic key wins,
/// then the primary Codex key, then the legacy alias. Default `false`
/// deliberately diverges from upstream's default-true.
fn gate_value(obj: &Map<String, Value>) -> Result<bool, AdapterError> {
    for key in [
        "dangerouslySkipPermissions",
        "dangerouslyBypassApprovalsAndSandbox",
        "dangerouslyBypassSandbox",
    ] {
        match obj.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::Bool(b)) => return Ok(*b),
            Some(_) => {
                return Err(AdapterError::Config(format!("{key} must be a boolean")));
            }
        }
    }
    Ok(false)
}

fn is_config_assignment(token: &str, key: &str) -> bool {
    config_assignment_value(token, key).is_some()
}

/// Value of a `-c key=value` / `--config=key=value` / bare `key=value`
/// argv token, with surrounding whitespace and an optional `=` after
/// the flag tolerated (mirrors the upstream policy regexes).
fn config_assignment_value(token: &str, key: &str) -> Option<String> {
    let t = token.trim();
    let t = t
        .strip_prefix("--config=")
        .or_else(|| t.strip_prefix("-c"))
        .map(|r| r.trim_start_matches('=').trim_start())
        .unwrap_or(t);
    let rest = t.strip_prefix(key)?;
    let value = rest.trim_start().strip_prefix('=')?;
    Some(value.trim().to_owned())
}

/// Whether operator args select the `danger-full-access` sandbox,
/// which is unsandboxed execution and therefore requires the bypass
/// gate even though other explicit sandbox values (e.g.
/// `workspace-write`) are legitimate operator choices.
fn has_danger_full_access_sandbox(args: &[String], extra_args: &[String]) -> bool {
    let combined: Vec<&String> = args.iter().chain(extra_args).collect();
    for (idx, token) in combined.iter().enumerate() {
        let t = token.as_str();
        if config_assignment_value(t, "sandbox_mode")
            .is_some_and(|v| v.trim_matches('"') == "danger-full-access")
        {
            return true;
        }
        let flag = t.split('=').next().unwrap_or(t);
        if flag == "--sandbox" || flag == "-s" {
            if let Some((_, value)) = t.split_once('=')
                && value == "danger-full-access"
            {
                return true;
            }
            if combined
                .get(idx + 1)
                .is_some_and(|next| next.as_str() == "danger-full-access")
            {
                return true;
            }
        }
    }
    false
}

/// Whether operator args carry an explicit sandbox/profile configuration
/// (contract section 6.2), which suppresses the injected sandbox pair.
fn has_explicit_sandbox(args: &[String], extra_args: &[String]) -> bool {
    args.iter().chain(extra_args).any(|token| {
        let flag = token.split('=').next().unwrap_or(token);
        token == "--full-auto"
            || token == "--yolo"
            || flag == "--sandbox"
            || flag == "--profile"
            || (!token.starts_with("--") && (token.starts_with("-s") || token.starts_with("-p")))
            || is_config_assignment(token, "sandbox_mode")
            || is_config_assignment(token, "profile")
            || config_assignment_value(token, "sandbox_workspace_write.network_access")
                .is_some_and(|v| v == "false")
    })
}

impl CodexConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "codex")?;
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
        let model = match get_trimmed_string(&obj, "model")? {
            None => None,
            Some(m) => {
                validate_model(&m)?;
                Some(normalize_model(&m))
            }
        };
        let session_id = get_trimmed_string(&obj, "sessionId")?;
        if let Some(s) = &session_id {
            validate_session_id(s)?;
        }
        let effort = match get_trimmed_string(&obj, "modelReasoningEffort")? {
            Some(e) => Some(e),
            None => get_trimmed_string(&obj, "reasoningEffort")?,
        };
        Ok(Self {
            command,
            args: get_string_array(&obj, "args")?,
            extra_args: get_string_array(&obj, "extraArgs")?,
            cwd: get_trimmed_string(&obj, "cwd")?.map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
            model,
            effort,
            search: get_bool(&obj, "search", false)?,
            fast_mode: get_bool(&obj, "fastMode", false)?,
            skip_git_repo_check: get_bool(&obj, "skipGitRepoCheck", false)?,
            network_access: get_bool(&obj, "networkAccess", true)?,
            gate: gate_value(&obj)?,
            engine,
            acp_command,
            acp_cancel_grace_sec,
            session_id,
            telemetry: Vec::new(),
            tools: Vec::new(),
        })
    }

    fn check_denylist(&self) -> Result<(), AdapterError> {
        check_bypass_denylist(&self.args, &self.extra_args, self.gate, false)?;
        if !self.gate && has_danger_full_access_sandbox(&self.args, &self.extra_args) {
            return Err(AdapterError::Config(
                "operator args contain a denied permission-bypass token (danger-full-access sandbox requires the bypass gate)"
                    .to_owned(),
            ));
        }
        Ok(())
    }

    fn resolved_command(&self) -> Result<String, AdapterError> {
        match &self.command {
            None => Ok(DEFAULT_COMMAND.to_owned()),
            Some(c) if !c.is_empty() => Ok(c.clone()),
            Some(_) => Err(AdapterError::Config(
                "codex adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    fn fast_mode_applied(&self) -> bool {
        self.fast_mode
            && self
                .model
                .as_deref()
                .is_some_and(|m| FAST_MODE_MODELS.contains(&m))
    }

    /// How fast it works, where that is said: by the setting, or by arguments of
    /// one's own, which come last.
    fn service_tier(&self) -> Option<String> {
        let mut own = self.args.iter().chain(&self.extra_args).rev();
        let own = own.find_map(|token| {
            let set = token.strip_prefix("--config=").unwrap_or(token);
            let set = set.strip_prefix("-c").unwrap_or(set).trim_start();
            let (key, tier) = set.split_once('=')?;
            let tier = tier.trim().trim_matches(['"', '\'']);
            (key.trim() == "service_tier").then(|| tier.to_owned())
        });
        own.or_else(|| self.fast_mode_applied().then(|| "fast".to_owned()))
    }

    fn fast_mode_ignored_reason(&self) -> Option<String> {
        if self.fast_mode && !self.fast_mode_applied() {
            Some(format!(
                "Configured fast mode is currently only supported on {}; Paperclip will ignore it for model {}.",
                FAST_MODE_MODELS.join(", "),
                self.model.as_deref().unwrap_or("(default)")
            ))
        } else {
            None
        }
    }

    /// Exact argv per contract section 6.2. Pinned choices: `--search`
    /// precedes `exec` (mirrors the upstream unshift into the final
    /// argv), and the shell-environment `-c` block follows the `exec`
    /// pair in the contract's listed order. `env_keys` is the final
    /// child environment key set (values are never embedded in argv).
    fn build_argv(&self, env_keys: &[String]) -> Vec<String> {
        let mut argv: Vec<String> = Vec::new();
        if self.search {
            argv.push("--search".into());
        }
        argv.push("exec".into());
        argv.push("--json".into());
        argv.push("-c".into());
        argv.push("features.shell_snapshot=false".into());
        argv.push("-c".into());
        argv.push("shell_environment_policy.inherit=all".into());
        let mut keys: Vec<String> = env_keys.to_vec();
        keys.sort();
        keys.dedup();
        if !keys.is_empty() {
            argv.push("-c".into());
            argv.push(format!(
                "shell_environment_policy.include_only={}",
                serde_json::to_string(&keys).unwrap_or_else(|_| "[]".to_owned())
            ));
        }
        let combined_has = |token: &str| {
            contains_token(&self.args, token) || contains_token(&self.extra_args, token)
        };
        if self.skip_git_repo_check && !combined_has(SKIP_GIT_FLAG) {
            argv.push(SKIP_GIT_FLAG.into());
        }
        let explicit_sandbox = has_explicit_sandbox(&self.args, &self.extra_args);
        if !self.gate && !explicit_sandbox {
            argv.push("-c".into());
            argv.push("sandbox_mode=\"workspace-write\"".into());
            argv.push("-c".into());
            argv.push(format!(
                "sandbox_workspace_write.network_access={}",
                self.network_access
            ));
        }
        if self.gate && !combined_has(BYPASS_FLAG) {
            argv.push(BYPASS_FLAG.into());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(effort) = &self.effort {
            argv.push("-c".into());
            argv.push(format!(
                "model_reasoning_effort={}",
                serde_json::to_string(effort).unwrap_or_else(|_| "\"\"".to_owned())
            ));
        }
        if self.fast_mode_applied() {
            argv.push("-c".into());
            argv.push("service_tier=\"fast\"".into());
            argv.push("-c".into());
            argv.push("features.fast_mode=true".into());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        // Last, so that nothing above says otherwise.
        for tools in &self.tools {
            let name = tools.name;
            for (key, value) in [
                ("url", tools.url.as_str()),
                ("bearer_token_env_var", RUN_TOKEN_ENV),
                // Nobody is there to allow them, and they do no more than the
                // run may do with its token anyway.
                ("default_tools_approval_mode", "approve"),
            ] {
                argv.push("-c".into());
                argv.push(format!("mcp_servers.{name}.{key}={}", json!(value)));
            }
        }
        for setting in &self.telemetry {
            argv.push("-c".into());
            argv.push(setting.clone());
        }
        match &self.session_id {
            Some(session_id) => {
                argv.push("resume".into());
                argv.push(session_id.clone());
                argv.push("-".into());
            }
            None => argv.push("-".into()),
        }
        argv
    }
}

/// Keys the child will actually have (contract section 6.2): `ctx.env`
/// keys, `PATH` when the runner will set it (from ctx or the server
/// process), and the three `PAPERCLIP_*_ID` values the runner sets.
fn child_env_keys(ctx: &ExecCtx) -> Vec<String> {
    let mut keys: Vec<String> = ctx.env.keys().cloned().collect();
    if !ctx.env.contains_key("PATH") && std::env::var_os("PATH").is_some() {
        keys.push("PATH".into());
    }
    keys.push("PAPERCLIP_RUN_ID".into());
    keys.push("PAPERCLIP_AGENT_ID".into());
    keys.push("PAPERCLIP_COMPANY_ID".into());
    if ctx.telemetry.is_some() {
        keys.retain(|key| !TELEMETRY_ENV.contains(&key.as_str()));
    }
    keys
}

/// Whether the program is the version that is known.
async fn tells_as_known(ctx: &ExecCtx, command: &str, cwd: &Path) -> Result<bool, AdapterError> {
    let mut probe = tokio::process::Command::new(command);
    probe.current_dir(cwd);
    if let Some(path) = std::env::var_os("PATH") {
        probe.env("PATH", path);
    }
    // It needs no secret for that.
    for name in ["PATH", "HOME", "CODEX_HOME"] {
        if let Some(value) = ctx.env.get(name) {
            probe.env(name, value);
        }
    }
    let said = version_said(ctx, probe, "Codex", VERSION_TIMEOUT).await?;
    Ok(said.is_some_and(|(said, _)| said.trim() == TELLS_AS_KNOWN))
}

/// The same run, but it tells nobody what it does.
fn silent(ctx: &ExecCtx) -> ExecCtx {
    let mut ctx = ctx.clone();
    ctx.env
        .retain(|name, _| !TELEMETRY_ENV.contains(&name.as_str()));
    ctx.telemetry = Some(Telemetry {
        settings: TELLS_NOBODY.map(str::to_owned).to_vec(),
        is_on: false,
    });
    ctx
}

fn run_spec(
    cfg: &CodexConfig,
    command: String,
    cwd: PathBuf,
    env_keys: &[String],
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(env_keys),
        cwd,
        stdin_bytes: if prompt.is_empty() {
            None
        } else {
            Some(prompt.to_owned())
        },
        timeout,
        grace,
    }
}

/// Typed adapter for the Codex CLI (`codex_local`).
#[derive(Debug, Clone)]
pub struct CodexAdapter {
    config: Value,
}

impl CodexAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = CodexConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(CodexConfig, String, PathBuf), AdapterError> {
        let cfg = CodexConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for CodexAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = CodexConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if matches!(cfg.engine, Engine::Acp) {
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
        match resolve_binary(&command, path_env) {
            Some(path) => Ok(ProbeOk::with_details(
                format!("command {command} found"),
                json!({
                    "command": command,
                    "path": path.to_string_lossy(),
                    "adapterType": TYPE_ID,
                }),
            )),
            None => Err(AdapterError::Probe(format!(
                "command {command:?} not found on PATH"
            ))),
        }
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<crate::ExecResult, AdapterError> {
        let merged = merged_config(&self.config, &ctx.config);
        let cfg = CodexConfig::parse(&merged)?;
        if matches!(cfg.engine, Engine::Acp) {
            let spec = resolve_builtin(TYPE_ID, ctx, cfg.acp_command.as_deref()).await?;
            // The ACP engine reads sessionId/timeoutSec/
            // acpCancelGraceSec from `ctx.config`; pass the merged
            // config so adapter-level values take effect exactly as
            // they do on the CLI lane.
            let mut acp_ctx = ctx.clone();
            acp_ctx.config = merged;
            // By its full name, and only where it can be fast.
            if let Some(config) = acp_ctx.config.as_object_mut() {
                config.insert("model".to_owned(), json!(cfg.model));
                config.insert("fastMode".to_owned(), json!(cfg.fast_mode_applied()));
            }
            return super::acp_engine::execute(&acp_ctx, &spec, events).await;
        }
        let (mut cfg, command, cwd) = self.resolved(ctx)?;
        cfg.tools = ctx.tools.clone();
        let is_on = ctx.telemetry.as_ref().is_some_and(|it| it.is_on);
        let held_back;
        let ctx = if is_on && !tells_as_known(ctx, &command, &cwd).await? {
            let word = format!(
                "[paperclip] Nothing is sent to the company's observability service: only \
                 {TELLS_AS_KNOWN} is known to keep back what it should.\n"
            );
            let said = AdapterEvent::Log {
                stream: "stderr",
                chunk: word,
            };
            let _ = events.send(said).await;
            held_back = silent(ctx);
            &held_back
        } else {
            ctx
        };
        if let Some(telemetry) = &ctx.telemetry {
            cfg.telemetry.clone_from(&telemetry.settings);
        }
        let timeout = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        let env_keys = child_env_keys(ctx);
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &env_keys,
            &ctx.prompt,
            timeout,
            grace,
        );
        let flags = Arc::new(Mutex::new(ProtocolFlags::default()));
        let parser = CodexParser::new(
            command,
            cwd,
            cfg.model.clone(),
            cfg.session_id.clone(),
            cfg.fast_mode_ignored_reason(),
            Arc::clone(&flags),
        );
        let mut run = run_child(ctx, spec, &[], events.clone(), parser).await?;
        let snapshot = *flags.lock().unwrap_or_else(|e| e.into_inner());
        if run.parse.error.is_none()
            && let Some(message) = harness_crash_error(
                snapshot,
                run.outcome.exit_code,
                run.outcome.timed_out,
                run.outcome.cancelled,
                false,
            )
        {
            run.parse.error = Some(message);
        }
        // That has another price.
        if let Some(tier) = cfg.service_tier()
            && let Some(usage) = &mut run.parse.usage
        {
            usage["serviceTier"] = json!(tier);
        }
        if let Some(meta) = &run.parse.meta {
            let _ = events.send(AdapterEvent::Meta(meta.clone())).await;
        }
        if let Some(usage) = &run.parse.usage {
            let _ = events.send(AdapterEvent::Usage(usage.clone())).await;
        }
        Ok(RunOutcome {
            outcome: run.outcome,
            parse: run.parse,
            timeout: run.timeout,
        }
        .into_exec_result())
    }
}

// ---------------------------------------------------------------------------
// `--json` parser (contract section 8; upstream parse.ts)
// ---------------------------------------------------------------------------

/// Protocol milestones shared between the parser (running in the stdout
/// reader task) and `execute` (harness-crash synthesis needs the exit
/// code, which `LineParser::finish` never sees).
#[derive(Debug, Default, Clone, Copy)]
struct ProtocolFlags {
    saw_protocol: bool,
    saw_terminal: bool,
}

/// Upstream `isCodexHarnessCrash`: a nonzero exit after protocol events
/// started but before any terminal event means the process died under
/// the agent. Timeout/cancel/parser-error settlements keep precedence.
fn harness_crash_error(
    flags: ProtocolFlags,
    exit_code: Option<i32>,
    timed_out: bool,
    cancelled: bool,
    has_parser_error: bool,
) -> Option<String> {
    if timed_out || cancelled || has_parser_error {
        return None;
    }
    let code = exit_code?;
    if code == 0 {
        return None;
    }
    if flags.saw_protocol && !flags.saw_terminal {
        Some(format!(
            "codex exited without terminal event (exit code {code})"
        ))
    } else {
        None
    }
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

struct CodexParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    fast_mode_ignored_reason: Option<String>,
    flags: Arc<Mutex<ProtocolFlags>>,
    session_id: Option<String>,
    final_text_seen: bool,
    error_message: Option<String>,
    /// Raw terminal usage `(input, cached, output)`; stored input is
    /// input minus cached at finish (upstream accounting).
    usage: (u64, u64, u64),
    /// The part of the input that was written to the cache. Older versions do
    /// not say it.
    written: Option<u64>,
    usage_reported: bool,
    usage_complete: bool,
}

impl CodexParser {
    fn new(
        command: String,
        cwd: PathBuf,
        configured_model: Option<String>,
        configured_session: Option<String>,
        fast_mode_ignored_reason: Option<String>,
        flags: Arc<Mutex<ProtocolFlags>>,
    ) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            configured_session,
            fast_mode_ignored_reason,
            flags,
            session_id: None,
            final_text_seen: false,
            error_message: None,
            usage: (0, 0, 0),
            written: None,
            usage_reported: false,
            usage_complete: false,
        }
    }

    fn note(&self, saw_terminal_event: bool) {
        let mut guard = self.flags.lock().unwrap_or_else(|e| e.into_inner());
        guard.saw_protocol = true;
        if saw_terminal_event {
            guard.saw_terminal = true;
        }
    }
}

impl LineParser for CodexParser {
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
        let ty = str_field(event, "type");
        if ty.is_empty() {
            return;
        }
        let is_terminal = matches!(ty, "error" | "turn.completed" | "turn.failed");
        self.note(is_terminal);
        if is_terminal {
            let usage = event.get("usage").and_then(Value::as_object);
            let input = usage
                .and_then(|u| u.get("input_tokens"))
                .and_then(token_count);
            let output = usage
                .and_then(|u| u.get("output_tokens"))
                .and_then(token_count);
            let cached = match usage.and_then(|u| u.get("cached_input_tokens")) {
                None => Some(0),
                Some(v) => token_count(v),
            };
            match (input, output, cached) {
                (Some(i), Some(o), Some(c)) if c <= i => {
                    self.usage = (i, c, o);
                    let written = usage.and_then(|u| u.get("cache_write_input_tokens"));
                    self.written = written.and_then(token_count);
                    self.usage_reported = true;
                    self.usage_complete = true;
                }
                _ => self.usage_complete = false,
            }
        }
        match ty {
            "turn.started" => self.usage_complete = false,
            "thread.started" => {
                if let Some(raw) = event.get("thread_id").and_then(Value::as_str)
                    && let Some(valid) = output_session_id(raw)
                {
                    self.session_id = Some(valid);
                }
            }
            "error" => {
                let msg = str_field(event, "message").trim();
                if !msg.is_empty() {
                    // Bound at store time (finish truncates again,
                    // idempotently) so a large error payload is not
                    // retained whole until finish.
                    self.error_message = Some(truncate_error(msg));
                }
            }
            "item.completed" => {
                if let Some(item) = event.get("item").and_then(Value::as_object)
                    && str_field(item, "type") == "agent_message"
                    && !str_field(item, "text").trim().is_empty()
                {
                    self.final_text_seen = true;
                }
            }
            "turn.failed" => {
                if let Some(msg) = event
                    .get("error")
                    .and_then(Value::as_object)
                    .map(|e| str_field(e, "message").trim())
                    .filter(|m| !m.is_empty())
                {
                    self.error_message = Some(truncate_error(msg));
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let error = self.error_message.as_deref().map(truncate_error);
        let session = self
            .session_id
            .as_deref()
            .or(self.configured_session.as_deref());
        let usage = if self.usage_reported {
            let mut usage = usage_value(&UsageFields {
                provider: "openai".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.usage.0.saturating_sub(self.usage.1)),
                cached_input_tokens: Some(self.usage.1),
                output_tokens: Some(self.usage.2),
                cache_creation_input_tokens: self.written,
                cost_usd: None,
                complete: self.usage_complete,
                ..Default::default()
            });
            // It tells what the whole session used, also of the runs before.
            // The server knows those, and takes them off.
            if let Some(session) = session {
                usage["sessionTotals"] = json!({
                    "session": session,
                    "inputTokens": usage["inputTokens"],
                    "cachedInputTokens": usage["cachedInputTokens"],
                    "outputTokens": usage["outputTokens"],
                    "cacheCreationInputTokens": usage["cacheCreationInputTokens"],
                });
            }
            Some(usage)
        } else {
            None
        };
        let mut extras: Vec<(String, Value)> = Vec::new();
        if let Some(reason) = &self.fast_mode_ignored_reason {
            extras.push(("fastModeIgnoredReason".into(), json!(reason)));
        }
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            session,
            self.configured_model.as_deref(),
            &extras,
        );
        ParseOutcome {
            meta: Some(meta),
            usage,
            error,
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

    fn parse_ok(value: Value) -> CodexConfig {
        CodexConfig::parse(&value).unwrap()
    }

    fn parser() -> (CodexParser, Arc<Mutex<ProtocolFlags>>) {
        let flags = Arc::new(Mutex::new(ProtocolFlags::default()));
        (
            CodexParser::new(
                "codex".into(),
                PathBuf::from("/tmp/work"),
                Some("gpt-5.5".into()),
                None,
                None,
                Arc::clone(&flags),
            ),
            flags,
        )
    }

    fn feed_all(p: &mut CodexParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    // --- argv / stdin construction ---

    #[test]
    fn argv_default_exact() {
        let cfg = parse_ok(json!({}));
        assert_eq!(
            cfg.build_argv(&strings(&["PATH"])),
            strings(&[
                "exec",
                "--json",
                "-c",
                "features.shell_snapshot=false",
                "-c",
                "shell_environment_policy.inherit=all",
                "-c",
                "shell_environment_policy.include_only=[\"PATH\"]",
                "-c",
                "sandbox_mode=\"workspace-write\"",
                "-c",
                "sandbox_workspace_write.network_access=true",
                "-",
            ])
        );
    }

    #[test]
    fn argv_gate_on_bypass_no_sandbox_pair() {
        let cfg = parse_ok(json!({ "dangerouslyBypassApprovalsAndSandbox": true }));
        let argv = cfg.build_argv(&strings(&["PATH"]));
        assert!(argv.contains(&BYPASS_FLAG.to_string()));
        assert!(!argv.iter().any(|a| a.contains("sandbox_mode")));
        assert_eq!(argv.last().map(String::as_str), Some("-"));
    }

    #[test]
    fn argv_network_access_false() {
        let cfg = parse_ok(json!({ "networkAccess": false }));
        let argv = cfg.build_argv(&strings(&["PATH"]));
        assert!(
            argv.iter()
                .any(|a| a == "sandbox_workspace_write.network_access=false")
        );
    }

    #[test]
    fn argv_search_pinned_before_exec() {
        let cfg = parse_ok(json!({ "search": true }));
        let argv = cfg.build_argv(&strings(&["PATH"]));
        assert_eq!(&argv[..3], ["--search", "exec", "--json"]);
    }

    #[test]
    fn argv_model_alias_normalized() {
        let cfg = parse_ok(json!({ "model": "gpt-5.6" }));
        let argv = cfg.build_argv(&strings(&["PATH"]));
        assert!(argv.windows(2).any(|w| w == ["--model", "gpt-5.6-sol"]));
    }

    #[test]
    fn argv_effort_primary_and_fallback() {
        let primary = parse_ok(json!({ "modelReasoningEffort": "low", "reasoningEffort": "high" }));
        assert!(
            primary
                .build_argv(&strings(&["PATH"]))
                .iter()
                .any(|a| a == "model_reasoning_effort=\"low\"")
        );
        let fallback = parse_ok(json!({ "reasoningEffort": "high" }));
        assert!(
            fallback
                .build_argv(&strings(&["PATH"]))
                .iter()
                .any(|a| a == "model_reasoning_effort=\"high\"")
        );
    }

    #[test]
    fn argv_fast_mode_applied_and_ignored_reason() {
        let applied = parse_ok(json!({ "model": "gpt-5.5", "fastMode": true }));
        let argv = applied.build_argv(&strings(&["PATH"]));
        assert!(argv.iter().any(|a| a == "service_tier=\"fast\""));
        assert!(argv.iter().any(|a| a == "features.fast_mode=true"));
        assert_eq!(applied.fast_mode_ignored_reason(), None);

        let ignored = parse_ok(json!({ "model": "gpt-5", "fastMode": true }));
        let argv = ignored.build_argv(&strings(&["PATH"]));
        assert!(!argv.iter().any(|a| a.contains("service_tier")));
        let reason = ignored.fast_mode_ignored_reason().unwrap();
        assert!(reason.contains("gpt-5.6-sol"), "reason: {reason}");
        assert!(reason.ends_with("model gpt-5."), "reason: {reason}");

        let no_model = parse_ok(json!({ "fastMode": true }));
        assert!(!no_model.fast_mode_applied());
        assert!(
            no_model
                .fast_mode_ignored_reason()
                .unwrap()
                .ends_with("model (default).")
        );
    }

    #[test]
    fn how_fast_it_works_is_said_by_the_setting_or_by_arguments() {
        let tier = |config: Value| CodexConfig::parse(&config).unwrap().service_tier();
        assert_eq!(tier(json!({})), None);
        let model = FAST_MODE_MODELS[0];
        let fast = json!({ "model": model, "fastMode": true });
        assert_eq!(tier(fast).as_deref(), Some("fast"));
        for (args, said) in [
            (json!(["-c", "service_tier=\"fast\""]), "fast"),
            (json!(["--config=service_tier=flex"]), "flex"),
            (json!(["-cservice_tier='priority'"]), "priority"),
        ] {
            let told = tier(json!({ "model": model, "fastMode": true, "extraArgs": args }));
            assert_eq!(told.as_deref(), Some(said));
        }
    }

    #[test]
    fn what_is_written_to_the_cache_is_told() {
        let (mut p, _) = parser();
        let done = r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":30,"cache_write_input_tokens":40,"output_tokens":20}}"#;
        feed_all(&mut p, &[done]);
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(70));
        assert_eq!(usage["cacheCreationInputTokens"], json!(40));
        assert!(usage.get("sessionTotals").is_none(), "{usage}");
    }

    #[test]
    fn argv_resume_terminal_and_skip_git_dedupe() {
        let cfg = parse_ok(json!({
            "sessionId": "sess-9",
            "skipGitRepoCheck": true,
            "extraArgs": ["--skip-git-repo-check"],
        }));
        let argv = cfg.build_argv(&strings(&["PATH"]));
        assert_eq!(argv.iter().filter(|a| *a == SKIP_GIT_FLAG).count(), 1);
        assert_eq!(&argv[argv.len() - 3..], ["resume", "sess-9", "-"]);
    }

    #[test]
    fn argv_explicit_sandbox_suppresses_pair() {
        for extra in [
            json!(["-c", "sandbox_mode=read-only"]),
            json!(["sandbox_mode=read-only"]),
            json!(["--profile", "x"]),
            json!(["--profile=x"]),
            json!(["-c", "sandbox_workspace_write.network_access=false"]),
        ] {
            let cfg = parse_ok(json!({ "extraArgs": extra }));
            let argv = cfg.build_argv(&strings(&["PATH"]));
            assert!(
                !argv.iter().any(|a| a == "sandbox_mode=\"workspace-write\""),
                "argv: {argv:?}"
            );
        }
    }

    #[test]
    fn argv_env_keys_sorted_deduped_and_empty_omits_include_only() {
        let cfg = parse_ok(json!({}));
        let argv = cfg.build_argv(&strings(&["B", "A", "B"]));
        assert!(
            argv.iter()
                .any(|a| a == "shell_environment_policy.include_only=[\"A\",\"B\"]")
        );

        let bare = cfg.build_argv(&[]);
        assert!(bare.iter().any(|a| a == "features.shell_snapshot=false"));
        assert!(
            bare.iter()
                .any(|a| a == "shell_environment_policy.inherit=all")
        );
        assert!(!bare.iter().any(|a| a.contains("include_only")));
    }

    #[test]
    fn the_tools_of_the_server_come_without_the_token() {
        let mut cfg = parse_ok(json!({}));
        let url = "http://localhost:1/api/mcp/project-tools".to_owned();
        let name = ToolServer::PROJECTS;
        cfg.tools.push(ToolServer { name, url });
        let argv = cfg.build_argv(&[]);
        for setting in [
            "mcp_servers.paperclip_projects.url=\"http://localhost:1/api/mcp/project-tools\"",
            "mcp_servers.paperclip_projects.bearer_token_env_var=\"PAPERCLIP_RUN_TOKEN\"",
            "mcp_servers.paperclip_projects.default_tools_approval_mode=\"approve\"",
        ] {
            assert!(argv.windows(2).any(|it| it == ["-c", setting]), "{argv:?}");
        }
    }

    #[test]
    fn what_the_company_says_about_telemetry_comes_last() {
        let mut cfg = parse_ok(json!({
            "extraArgs": ["-c", "otel.exporter=\"other\""], "sessionId": "s1",
        }));
        cfg.telemetry = strings(&["otel.exporter=\"none\""]);
        let argv = cfg.build_argv(&[]);
        assert_eq!(
            argv[argv.len() - 7..],
            strings(&[
                "-c",
                "otel.exporter=\"other\"",
                "-c",
                "otel.exporter=\"none\"",
                "resume",
                "s1",
                "-",
            ])
        );
    }

    #[test]
    fn what_a_program_starts_does_not_see_whom_it_tells() {
        let id = uuid::Uuid::now_v7();
        let mut ctx = ExecCtx::new(id, id, id, json!({}), PathBuf::from("/tmp"));
        let name = "OTEL_EXPORTER_OTLP_LOGS_HEADERS";
        for key in [name, "MINE"] {
            ctx.env.insert(key.to_owned(), "secret".to_owned());
        }
        let sees = |ctx: &ExecCtx, key: &str| child_env_keys(ctx).iter().any(|one| one == key);
        // As before, when the company says nothing.
        assert!(sees(&ctx, name));
        ctx.telemetry = Some(Telemetry::default());
        assert!(sees(&ctx, "MINE") && !sees(&ctx, name));
        let silent = silent(&ctx);
        assert!(!silent.env.contains_key(name) && silent.env.contains_key("MINE"));
        assert_eq!(silent.telemetry.unwrap().settings, TELLS_NOBODY);
    }

    #[test]
    fn stdin_carries_prompt_and_never_argv() {
        let cfg = parse_ok(json!({ "model": "gpt-5.5" }));
        let spec = run_spec(
            &cfg,
            "codex".into(),
            PathBuf::from("/tmp/work"),
            &strings(&["PATH"]),
            "SECRET PROMPT TEXT",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes.as_deref(), Some("SECRET PROMPT TEXT"));
        assert!(!spec.argv.iter().any(|a| a.contains("SECRET PROMPT")));
        assert_eq!(spec.argv.last().map(String::as_str), Some("-"));
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(CodexConfig::parse(&json!({ "model": 3 })).is_err());
        assert!(CodexConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(CodexConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(CodexConfig::parse(&json!({ "search": "yes" })).is_err());
        assert!(CodexConfig::parse(&json!({ "fastMode": 1 })).is_err());
        assert!(CodexConfig::parse(&json!({ "networkAccess": "no" })).is_err());
        assert!(CodexConfig::parse(&json!({ "command": 7 })).is_err());
        assert!(CodexConfig::parse(&json!({ "extraArgs": [1] })).is_err());
    }

    #[test]
    fn gate_precedence_and_aliases() {
        assert!(!parse_ok(json!({})).gate);
        assert!(parse_ok(json!({ "dangerouslyBypassSandbox": true })).gate);
        assert!(parse_ok(json!({ "dangerouslyBypassApprovalsAndSandbox": true })).gate);
        // Generic key wins over both Codex aliases.
        assert!(
            !parse_ok(json!({
                "dangerouslySkipPermissions": false,
                "dangerouslyBypassApprovalsAndSandbox": true,
            }))
            .gate
        );
        assert!(CodexConfig::parse(&json!({ "dangerouslyBypassSandbox": "yes" })).is_err());
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "codex");
        let empty = parse_ok(json!({ "command": " " }));
        assert!(empty.resolved_command().is_err());
    }

    #[test]
    fn denylist_gate_off_rejects_gate_on_dedupes() {
        let off = parse_ok(json!({ "extraArgs": ["--dangerously-bypass-approvals-and-sandbox"] }));
        assert!(off.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslyBypassApprovalsAndSandbox": true,
            "extraArgs": ["--dangerously-bypass-approvals-and-sandbox"],
        }));
        assert!(on.check_denylist().is_ok());
        let argv = on.build_argv(&strings(&["PATH"]));
        assert_eq!(argv.iter().filter(|a| *a == BYPASS_FLAG).count(), 1);
        // danger-full-access sandbox requires the gate; other explicit
        // sandbox values remain legitimate operator choices.
        let danger = parse_ok(json!({ "extraArgs": ["--sandbox", "danger-full-access"] }));
        assert!(danger.check_denylist().is_err());
        let danger_eq = parse_ok(json!({ "extraArgs": ["--sandbox=danger-full-access"] }));
        assert!(danger_eq.check_denylist().is_err());
        let danger_cfg =
            parse_ok(json!({ "extraArgs": ["-c", "sandbox_mode=danger-full-access"] }));
        assert!(danger_cfg.check_denylist().is_err());
        let danger_on = parse_ok(json!({
            "dangerouslyBypassApprovalsAndSandbox": true,
            "extraArgs": ["--sandbox", "danger-full-access"],
        }));
        assert!(danger_on.check_denylist().is_ok());
        let workspace = parse_ok(json!({ "extraArgs": ["--sandbox", "workspace-write"] }));
        assert!(workspace.check_denylist().is_ok());
    }

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_completed_turn_usage_and_session() {
        let (mut p, flags) = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"thread.started","thread_id":"thr-123"}"#,
                r#"{"type":"turn.started"}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"done"}}"#,
                r#"{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":30,"output_tokens":20}}"#,
            ],
        );
        let snapshot = *flags.lock().unwrap();
        assert!(snapshot.saw_protocol && snapshot.saw_terminal);
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("thr-123"));
        assert_eq!(meta["model"], json!("gpt-5.5"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("openai"));
        assert_eq!(usage["inputTokens"], json!(70));
        assert_eq!(usage["cachedInputTokens"], json!(30));
        assert_eq!(usage["outputTokens"], json!(20));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        assert_eq!(usage["complete"], json!(true));
        assert!(usage.get("cacheCreationInputTokens").is_none());
        let totals = &usage["sessionTotals"];
        assert_eq!(totals["inputTokens"], json!(70), "{totals}");
        assert!(totals["session"].is_string(), "{totals}");
    }

    #[test]
    fn parse_invalid_usage_not_reported() {
        let (mut p, _) = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"thread.started","thread_id":"t1"}"#,
                // cached > input: usage is not complete, not reported.
                r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":30,"output_tokens":5}}"#,
            ],
        );
        assert_eq!(p.finish().usage, None);

        let (mut p2, _) = parser();
        feed_all(
            &mut p2,
            &[r#"{"type":"turn.completed","usage":{"input_tokens":1.5,"output_tokens":5}}"#],
        );
        assert_eq!(p2.finish().usage, None);
    }

    #[test]
    fn parse_error_events() {
        let (mut p, _) = parser();
        feed_all(&mut p, &[r#"{"type":"error","message":"boom"}"#]);
        assert_eq!(p.finish().error.as_deref(), Some("boom"));

        let (mut p2, _) = parser();
        feed_all(
            &mut p2,
            &[r#"{"type":"turn.failed","error":{"message":"turn broke"}}"#],
        );
        assert_eq!(p2.finish().error.as_deref(), Some("turn broke"));
    }

    #[test]
    fn parse_large_error_message_not_retained() {
        let (mut p, _) = parser();
        let line = json!({ "type": "error", "message": "x".repeat(1_000_000) }).to_string();
        p.feed_line(&line);
        let retained = p
            .error_message
            .as_deref()
            .map(|m| m.chars().count())
            .unwrap_or(0);
        assert!(retained <= 500, "error payload must not be retained");
        let out = p.finish();
        let error = out.error.unwrap();
        assert_eq!(error.chars().count(), 500);
        assert!(error.starts_with("xxx"));
    }

    #[test]
    fn harness_crash_rule() {
        let (mut p, flags) = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"thread.started","thread_id":"t1"}"#,
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"hi"}}"#,
            ],
        );
        let snapshot = *flags.lock().unwrap();
        assert!(snapshot.saw_protocol && !snapshot.saw_terminal);
        assert_eq!(
            harness_crash_error(snapshot, Some(1), false, false, false).as_deref(),
            Some("codex exited without terminal event (exit code 1)")
        );
        // Exit 0, terminal seen, timeout, and no-protocol cases: no crash.
        assert_eq!(
            harness_crash_error(snapshot, Some(0), false, false, false),
            None
        );
        assert_eq!(
            harness_crash_error(snapshot, Some(1), true, false, false),
            None
        );
        let terminal = ProtocolFlags {
            saw_protocol: true,
            saw_terminal: true,
        };
        assert_eq!(
            harness_crash_error(terminal, Some(1), false, false, false),
            None
        );
        let silent = ProtocolFlags::default();
        assert_eq!(
            harness_crash_error(silent, Some(2), false, false, false),
            None
        );
        // Parser outcome itself carries no crash error (no exit code seen).
        assert_eq!(p.finish().error, None);
    }

    #[test]
    fn parse_malformed_and_invalid_session_ignored() {
        let (mut p, flags) = parser();
        feed_all(
            &mut p,
            &[
                "plain log line",
                "",
                r#"{"type":"thread.started","thread_id":"bad id!"}"#,
                r#"{"no_type":true}"#,
            ],
        );
        let snapshot = *flags.lock().unwrap();
        assert!(snapshot.saw_protocol && !snapshot.saw_terminal);
        let out = p.finish();
        assert_eq!(out.error, None);
        assert_eq!(out.usage, None);
        assert!(out.meta.unwrap().get("sessionId").is_none());
    }

    #[test]
    fn parse_turn_started_resets_complete_but_keeps_reported_usage() {
        let (mut p, _) = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"turn.completed","usage":{"input_tokens":10,"cached_input_tokens":0,"output_tokens":5}}"#,
                r#"{"type":"turn.started"}"#,
            ],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["complete"], json!(false));
        assert_eq!(usage["inputTokens"], json!(10));
    }
}
