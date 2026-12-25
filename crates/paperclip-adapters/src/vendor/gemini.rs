//! Gemini CLI adapter (`gemini_local`, contract section 6.3).
//!
//! Spawns the Gemini CLI with stream-json output and parses its JSONL
//! stream for session id, usage, cost, and terminal errors through the
//! shared [`super::cli_common`] runner. This is the sole vendor whose
//! CLI has no stdin prompt mode: the prompt travels as the single argv
//! element after `--prompt` (visible in the process table, exactly as
//! upstream `execute.ts:616`), and stdin is piped closed empty. No
//! shell is ever involved; every config-derived value is one argv entry.

use std::path::PathBuf;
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
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, get_bool,
    get_string_array, get_trimmed_string, meta_value, output_session_id, run_child, token_count,
    truncate_error, usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "gemini_local";
const DEFAULT_COMMAND: &str = "gemini";
/// Default model sentinel: `auto` (case-sensitive) omits `--model`.
const DEFAULT_MODEL: &str = "auto";
const TURN_LIMIT_ERROR: &str = "gemini turn limit reached";

/// Parsed `gemini_local` config (contract sections 5 and 6.3).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction). `model` is the explicit non-`auto` model only.
#[derive(Debug, Clone, PartialEq)]
struct GeminiConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    sandbox: bool,
    dangerously_skip_permissions: bool,
    session_id: Option<String>,
    /// What the server gives a run, and no setting.
    skills: Option<PathBuf>,
    engine: Engine,
    acp_command: Option<String>,
    acp_cancel_grace_sec: Option<f64>,
}

/// Whether argv carries `--approval-mode yolo` (either the separate
/// value element or the `=` form); used to dedupe the gate-emitted
/// pair so it appears exactly once when the gate is open.
fn has_approval_mode_yolo(args: &[String]) -> bool {
    args.iter().enumerate().any(|(idx, token)| {
        token == "--approval-mode=yolo"
            || (token == "--approval-mode" && args.get(idx + 1).is_some_and(|next| next == "yolo"))
    })
}

impl GeminiConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "gemini")?;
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
            Some(m) if m == DEFAULT_MODEL => None,
            Some(m) => {
                validate_model(&m)?;
                Some(m)
            }
        };
        let session_id = get_trimmed_string(&obj, "sessionId")?;
        if let Some(s) = &session_id {
            validate_session_id(s)?;
        }
        Ok(Self {
            command,
            args: get_string_array(&obj, "args")?,
            extra_args: get_string_array(&obj, "extraArgs")?,
            cwd: get_trimmed_string(&obj, "cwd")?.map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
            model,
            sandbox: get_bool(&obj, "sandbox", false)?,
            dangerously_skip_permissions: get_bool(&obj, "dangerouslySkipPermissions", false)?,
            engine,
            acp_command,
            acp_cancel_grace_sec,
            session_id,
            skills: None,
        })
    }

    fn check_denylist(&self) -> Result<(), AdapterError> {
        check_bypass_denylist(
            &self.args,
            &self.extra_args,
            self.dangerously_skip_permissions,
            true,
        )
    }

    fn resolved_command(&self) -> Result<String, AdapterError> {
        match &self.command {
            None => Ok(DEFAULT_COMMAND.to_owned()),
            Some(c) if !c.is_empty() => Ok(c.clone()),
            Some(_) => Err(AdapterError::Config(
                "gemini adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Exact argv per contract section 6.3 (upstream `execute.ts:605`,
    /// Rust-gated). The prompt is the final element pair only when
    /// non-empty; `args`/`extraArgs` precede it (upstream order).
    fn build_argv(&self, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = ["--output-format", "stream-json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(session_id) = &self.session_id {
            argv.push("--resume".into());
            argv.push(session_id.clone());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if self.dangerously_skip_permissions
            && !has_approval_mode_yolo(&self.args)
            && !has_approval_mode_yolo(&self.extra_args)
        {
            argv.push("--approval-mode".into());
            argv.push("yolo".into());
        }
        if self.sandbox {
            argv.push("--sandbox".into());
        } else {
            argv.push("--sandbox=none".into());
        }
        if let Some(skills) = &self.skills {
            // Else it may not read them.
            argv.push(format!("--include-directories={}", skills.display()));
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        if !prompt.is_empty() {
            argv.push("--prompt".into());
            argv.push(prompt.to_owned());
        }
        argv
    }

    /// Vendor env additions (contract section 6.3): `NO_BROWSER=1` and
    /// `COLORTERM=truecolor` only when the caller did not already set
    /// them (`TERM` is never set by the adapter), plus
    /// `GEMINI_CLI_TRUST_WORKSPACE=true` only under the bypass gate.
    fn vendor_env(&self, ctx: &ExecCtx) -> Vec<(String, String)> {
        let mut env = Vec::new();
        if !ctx.env.contains_key("NO_BROWSER") {
            env.push(("NO_BROWSER".to_owned(), "1".to_owned()));
        }
        if !ctx.env.contains_key("COLORTERM") {
            env.push(("COLORTERM".to_owned(), "truecolor".to_owned()));
        }
        if self.dangerously_skip_permissions {
            env.push(("GEMINI_CLI_TRUST_WORKSPACE".to_owned(), "true".to_owned()));
        }
        env
    }
}

fn run_spec(
    cfg: &GeminiConfig,
    command: String,
    cwd: PathBuf,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(prompt),
        cwd,
        // Gemini has no stdin prompt mode: stdin is closed empty and
        // the prompt lives solely in the `--prompt` argv element.
        stdin_bytes: None,
        timeout,
        grace,
    }
}

/// Typed adapter for the Gemini CLI (`gemini_local`).
#[derive(Debug, Clone)]
pub struct GeminiAdapter {
    config: Value,
}

impl GeminiAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = GeminiConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(GeminiConfig, String, PathBuf), AdapterError> {
        let mut cfg = GeminiConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.skills = ctx.skills.clone();
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for GeminiAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = GeminiConfig::parse(&merged_config(&self.config, &ctx.config))?;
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
        let cfg = GeminiConfig::parse(&merged)?;
        if matches!(cfg.engine, Engine::Acp) {
            let spec = resolve_builtin(TYPE_ID, ctx, cfg.acp_command.as_deref()).await?;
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
        let vendor_env = cfg.vendor_env(ctx);
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &ctx.prompt,
            timeout,
            grace,
        );
        let parser = GeminiParser::new(command, cwd, cfg.model.clone(), cfg.session_id.clone());
        let mut run = run_child(ctx, spec, &vendor_env, events.clone(), parser).await?;
        // Exit 53 is the Gemini turn-limit exit (upstream
        // `isGeminiTurnLimitResult`); the line parser cannot see the
        // exit code, so settle it here unless a more specific parser
        // error already exists. Timeout/cancel still win downstream.
        if run.outcome.exit_code == Some(53) && run.parse.error.is_none() {
            run.parse.error = Some(TURN_LIMIT_ERROR.to_owned());
        }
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
// Stream-json parser (contract section 8; upstream parse.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// First valid u64 token count among fallback key names; absent,
/// negative, fractional, or non-number values fall through (contract
/// section 8 token rule via [`token_count`]).
fn tok_first(obj: &Map<String, Value>, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(token_count))
        .unwrap_or(0)
}

/// Whether a message-shaped value carries any text (upstream
/// `collectMessageText` presence): a non-empty string, an object
/// `text`, or object content parts of type `output_text`/`text`/
/// `content` with text.
fn has_message_text(value: &Value) -> bool {
    match value {
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(items) => items.iter().any(has_message_text),
        Value::Object(obj) => {
            if !str_field(obj, "text").trim().is_empty() {
                return true;
            }
            match obj.get("content") {
                Some(Value::Array(parts)) => parts.iter().any(|part| match part {
                    Value::Object(p) => {
                        matches!(
                            str_field(p, "type").trim(),
                            "output_text" | "text" | "content"
                        ) && (!str_field(p, "text").trim().is_empty()
                            || !str_field(p, "content").trim().is_empty())
                    }
                    Value::String(s) => !s.trim().is_empty(),
                    _ => false,
                }),
                Some(nested) => has_message_text(nested),
                None => false,
            }
        }
        _ => false,
    }
}

/// Error text extraction (upstream `asErrorText`): strings verbatim;
/// objects via `message`/`error`/`code`/`detail`, else JSON form.
fn error_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_owned(),
        Value::Object(obj) => {
            for key in ["message", "error", "code", "detail"] {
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
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

const SESSION_KEYS: [&str; 5] = [
    "session_id",
    "sessionId",
    "sessionID",
    "checkpoint_id",
    "thread_id",
];

const TURN_LIMIT_REASONS: [&str; 4] = [
    "turn_limit",
    "max_turns",
    "max_turns_exhausted",
    "turn_limit_exhausted",
];

struct GeminiParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    session_id: Option<String>,
    final_text_seen: bool,
    text_seen: bool,
    error: Option<String>,
    cost_usd: Option<f64>,
    result_seen: bool,
    turn_limit_seen: bool,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    tool_use_prompt_tokens: Option<u64>,
}

impl GeminiParser {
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
            final_text_seen: false,
            text_seen: false,
            error: None,
            cost_usd: None,
            result_seen: false,
            turn_limit_seen: false,
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            tool_use_prompt_tokens: None,
        }
    }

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

    fn set_error(&mut self, text: String) {
        if !text.trim().is_empty() {
            // Bound at store time (finish truncates again,
            // idempotently) so a large error payload is not retained
            // whole until finish.
            self.error = Some(truncate_error(&text));
        }
    }

    /// Upstream `accumulateUsage` accounting (contract section 8):
    /// input is uncached prompt tokens, output is candidates plus
    /// thoughts (floored by the reported total when larger), cache
    /// reads stay disjoint, and `toolUsePromptTokenCount` is excluded
    /// from billing totals but retained for Meta. A reported price is
    /// invalidated when later usage arrives unpriced.
    fn record_accounting(&mut self, event: &Map<String, Value>, usage_raw: Option<&Value>) {
        let before = (
            self.input_tokens,
            self.cached_input_tokens,
            self.output_tokens,
        );
        if let Some(usage_obj) = usage_raw.and_then(Value::as_object) {
            let nested = usage_obj
                .get("usageMetadata")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty());
            let source: &Map<String, Value> = nested.unwrap_or(usage_obj);
            let cached = tok_first(
                source,
                &[
                    "cached_input_tokens",
                    "cachedInputTokens",
                    "cachedContentTokenCount",
                    "cached",
                ],
            );
            let prompt = tok_first(source, &["input_tokens", "inputTokens", "promptTokenCount"]);
            let tool_input = tok_first(source, &["toolUsePromptTokenCount"]);
            if tool_input > 0 || source.contains_key("toolUsePromptTokenCount") {
                let slot = self.tool_use_prompt_tokens.get_or_insert(0);
                *slot = slot.saturating_add(tool_input);
            }
            let base_input = match source.get("input").and_then(token_count) {
                Some(v) => v,
                None => prompt.saturating_sub(cached),
            };
            self.input_tokens = self.input_tokens.saturating_add(base_input);
            self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached);
            let response = tok_first(
                source,
                &["output_tokens", "outputTokens", "candidatesTokenCount"],
            );
            let thoughts = tok_first(source, &["thoughtsTokenCount"]);
            let total = tok_first(source, &["total_tokens", "totalTokenCount"]);
            let total_floor = total.saturating_sub(prompt).saturating_sub(tool_input);
            self.output_tokens = self
                .output_tokens
                .saturating_add(response.saturating_add(thoughts).max(total_floor));
        }
        let reported = ["total_cost_usd", "cost_usd", "cost"]
            .iter()
            .find_map(|k| event.get(*k).and_then(Value::as_f64))
            .filter(|c| c.is_finite() && *c >= 0.0);
        if let Some(cost) = reported {
            self.cost_usd = Some(cost);
        } else if (
            self.input_tokens,
            self.cached_input_tokens,
            self.output_tokens,
        ) != before
        {
            self.cost_usd = None;
        }
    }

    fn accrue_text(&mut self, present: bool) {
        if present {
            self.text_seen = true;
            self.final_text_seen = true;
        }
    }
}

impl LineParser for GeminiParser {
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
            "assistant" => {
                let present = event.get("message").is_some_and(has_message_text);
                self.accrue_text(present);
            }
            "message" => {
                if str_field(event, "role")
                    .trim()
                    .eq_ignore_ascii_case("assistant")
                    && let Some(content) = event.get("content")
                {
                    let present = has_message_text(content);
                    self.accrue_text(present);
                }
            }
            "result" => {
                self.result_seen = true;
                let usage_raw = event
                    .get("usage")
                    .or_else(|| event.get("usageMetadata"))
                    .or_else(|| event.get("stats"));
                self.record_accounting(event, usage_raw);
                // Result text is a fallback only: it marks final text
                // seen when no text event ever arrived.
                let result_text = ["result", "text", "response"]
                    .iter()
                    .map(|k| str_field(event, k).trim())
                    .find(|t| !t.is_empty());
                if result_text.is_some() && !self.text_seen {
                    self.final_text_seen = true;
                }
                let status = str_field(event, "status").trim().to_ascii_lowercase();
                let is_error = event.get("is_error") == Some(&Value::Bool(true))
                    || str_field(event, "subtype")
                        .trim()
                        .eq_ignore_ascii_case("error")
                    || status == "error"
                    || status == "failed";
                if is_error {
                    let text = first_error_text(event, &["error", "message", "result"]);
                    self.set_error(text);
                }
                let turn_limited = [
                    "status",
                    "stopReason",
                    "stop_reason",
                    "errorCode",
                    "error_code",
                ]
                .iter()
                .any(|k| {
                    TURN_LIMIT_REASONS
                        .contains(&str_field(event, k).trim().to_ascii_lowercase().as_str())
                });
                if turn_limited {
                    self.turn_limit_seen = true;
                }
            }
            "error" => {
                let text = first_error_text(event, &["error", "message", "detail"]);
                self.set_error(text);
            }
            "system" => {
                if str_field(event, "subtype")
                    .trim()
                    .eq_ignore_ascii_case("error")
                {
                    let text = first_error_text(event, &["error", "message", "detail"]);
                    self.set_error(text);
                }
            }
            "text" => {
                let present = event.get("part").is_some_and(|part| {
                    part.as_object()
                        .is_some_and(|p| !str_field(p, "text").trim().is_empty())
                });
                self.accrue_text(present);
            }
            "step_finish" => {
                let usage_raw = event.get("usage").or_else(|| event.get("usageMetadata"));
                self.record_accounting(event, usage_raw);
            }
            _ => {
                if event.contains_key("usage") || event.contains_key("usageMetadata") {
                    let usage_raw = event.get("usage").or_else(|| event.get("usageMetadata"));
                    self.record_accounting(event, usage_raw);
                }
            }
        }
    }

    fn finish(self) -> ParseOutcome {
        let error = match (&self.error, self.turn_limit_seen) {
            (Some(e), _) => Some(truncate_error(e)),
            (None, true) => Some(TURN_LIMIT_ERROR.to_owned()),
            (None, false) => None,
        };
        let has_usage = self.input_tokens > 0
            || self.cached_input_tokens > 0
            || self.output_tokens > 0
            || self.cost_usd.is_some();
        let usage = has_usage.then(|| {
            usage_value(&UsageFields {
                provider: "google".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.input_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                output_tokens: Some(self.output_tokens),
                cost_usd: self.cost_usd,
                complete: self.result_seen,
                ..Default::default()
            })
        });
        let mut extras: Vec<(String, Value)> = Vec::new();
        if let Some(tool_tokens) = self.tool_use_prompt_tokens {
            extras.push(("toolUsePromptTokenCount".into(), json!(tool_tokens)));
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

    fn parse_ok(value: Value) -> GeminiConfig {
        GeminiConfig::parse(&value).unwrap()
    }

    fn parser() -> GeminiParser {
        GeminiParser::new("gemini".into(), PathBuf::from("/tmp/work"), None, None)
    }

    fn feed_all(p: &mut GeminiParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    fn ctx_with_env(pairs: &[(&str, &str)]) -> ExecCtx {
        let mut ctx = ExecCtx::new(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            json!({}),
            PathBuf::from("/tmp/work"),
        );
        for (k, v) in pairs {
            ctx.env.insert((*k).to_owned(), (*v).to_owned());
        }
        ctx
    }

    // --- argv / stdin construction ---

    #[test]
    fn argv_default_config_sandbox_none_no_model_no_prompt() {
        let cfg = parse_ok(json!({}));
        assert_eq!(
            cfg.build_argv(""),
            strings(&["--output-format", "stream-json", "--sandbox=none"])
        );
    }

    #[test]
    fn argv_has_the_folder_of_the_skills() {
        let mut cfg = parse_ok(json!({}));
        cfg.skills = Some("/run".into());
        assert_eq!(cfg.build_argv("")[3..], ["--include-directories=/run"]);
    }

    #[test]
    fn argv_fully_loaded_exact_order_prompt_last_and_stdin_empty() {
        let cfg = parse_ok(json!({
            "model": "gemini-2.5-pro",
            "sandbox": true,
            "dangerouslySkipPermissions": true,
            "sessionId": "sess-1",
            "extraArgs": ["--foo", "bar"],
        }));
        let spec = run_spec(
            &cfg,
            "gemini".into(),
            PathBuf::from("/tmp/work"),
            "SECRET PROMPT TEXT",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes, None);
        assert_eq!(
            spec.argv,
            strings(&[
                "--output-format",
                "stream-json",
                "--resume",
                "sess-1",
                "--model",
                "gemini-2.5-pro",
                "--approval-mode",
                "yolo",
                "--sandbox",
                "--foo",
                "bar",
                "--prompt",
                "SECRET PROMPT TEXT",
            ])
        );
    }

    #[test]
    fn argv_auto_model_omitted_and_gate_off_omits_yolo() {
        let cfg = parse_ok(json!({ "model": "auto" }));
        assert_eq!(cfg.model, None);
        let argv = cfg.build_argv("hi");
        assert!(!argv.iter().any(|a| a == "--model"));
        assert!(!argv.iter().any(|a| a == "--approval-mode"));
        // Omitted prompt pair when prompt is empty.
        assert!(!cfg.build_argv("").iter().any(|a| a == "--prompt"));
    }

    #[test]
    fn argv_sandbox_toggle_and_yolo_dedupe_when_gate_on() {
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--approval-mode", "yolo"],
        }));
        let argv = on.build_argv("");
        assert_eq!(argv.iter().filter(|a| *a == "--approval-mode").count(), 1);
        let on_eq = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--approval-mode=yolo"],
        }));
        assert_eq!(
            on_eq
                .build_argv("")
                .iter()
                .filter(|a| *a == "--approval-mode=yolo")
                .count(),
            1
        );
        let sandboxed = parse_ok(json!({ "sandbox": true }));
        let argv = sandboxed.build_argv("");
        assert!(argv.contains(&"--sandbox".to_string()));
        assert!(!argv.contains(&"--sandbox=none".to_string()));
    }

    #[test]
    fn vendor_env_defaults_trust_only_under_gate() {
        let off = parse_ok(json!({}));
        let ctx = ctx_with_env(&[]);
        assert_eq!(
            off.vendor_env(&ctx),
            vec![
                ("NO_BROWSER".to_owned(), "1".to_owned()),
                ("COLORTERM".to_owned(), "truecolor".to_owned()),
            ]
        );
        let on = parse_ok(json!({ "dangerouslySkipPermissions": true }));
        assert!(
            on.vendor_env(&ctx)
                .contains(&("GEMINI_CLI_TRUST_WORKSPACE".to_owned(), "true".to_owned()))
        );
        // Caller-set values win; TERM is never set by the adapter.
        let ctx = ctx_with_env(&[
            ("NO_BROWSER", "0"),
            ("COLORTERM", "24bit"),
            ("TERM", "screen"),
        ]);
        assert!(off.vendor_env(&ctx).is_empty());
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            GeminiConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(GeminiConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(GeminiConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(GeminiConfig::parse(&json!({ "sandbox": "yes" })).is_err());
        assert!(GeminiConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(GeminiConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(GeminiConfig::parse(&json!({ "command": 7 })).is_err());
        // "auto" is case-sensitive: "Auto" is a (valid-charset) model.
        assert_eq!(
            parse_ok(json!({ "model": "Auto" })).model.as_deref(),
            Some("Auto")
        );
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "gemini");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(GeminiAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(
            GeminiAdapter::new(json!({})).unwrap().type_id(),
            "gemini_local"
        );
        assert!(GeminiAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_yolo_forms_and_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--approval-mode", "yolo"] }));
        assert!(off.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "args": ["--approval-mode=yolo"] }));
        assert!(off_eq.check_denylist().is_err());
        let off_yolo = parse_ok(json!({ "extraArgs": ["--yolo"] }));
        assert!(off_yolo.check_denylist().is_err());
        // Non-yolo approval modes pass through.
        let ok_mode = parse_ok(json!({ "extraArgs": ["--approval-mode", "default"] }));
        assert!(ok_mode.check_denylist().is_ok());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--approval-mode", "yolo"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_recorded_v038_stream_with_stats_totals() {
        // Recorded shape from upstream parse.test.ts (v0.38 schema).
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"init","session_id":"session-abc","model":"auto-gemini-3"}"#,
                r#"{"type":"message","role":"user","content":"Respond with hello."}"#,
                r#"{"type":"message","role":"assistant","content":"hello.","delta":true}"#,
                r#"{"type":"result","status":"success","stats":{"total_tokens":9468,"input_tokens":9095,"output_tokens":29,"cached":8132,"duration_ms":4616}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("session-abc"));
        assert_eq!(meta["adapterType"], json!("gemini_local"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("google"));
        assert_eq!(usage["inputTokens"], json!(963));
        assert_eq!(usage["cachedInputTokens"], json!(8132));
        assert_eq!(usage["outputTokens"], json!(373));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_usage_metadata_candidates_plus_thoughts_and_cost() {
        let mut p = GeminiParser::new(
            "gemini".into(),
            PathBuf::from("/tmp/work"),
            Some("gemini-2.5-pro".into()),
            None,
        );
        feed_all(
            &mut p,
            &[
                r#"{"type":"message","role":"assistant","content":"done"}"#,
                r#"{"type":"result","status":"success","total_cost_usd":0.5,"usageMetadata":{"promptTokenCount":100,"cachedContentTokenCount":80,"candidatesTokenCount":10,"thoughtsTokenCount":5,"toolUsePromptTokenCount":7,"totalTokenCount":115}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        let usage = out.usage.unwrap();
        assert_eq!(usage["model"], json!("gemini-2.5-pro"));
        // Input excludes cached and tool-use tokens (Meta-only).
        assert_eq!(usage["inputTokens"], json!(20));
        assert_eq!(usage["cachedInputTokens"], json!(80));
        assert_eq!(usage["outputTokens"], json!(15));
        assert_eq!(usage["costUsd"], json!(0.5));
        assert_eq!(usage["amountSubCents"], json!(500_000_000));
        let meta = out.meta.unwrap();
        assert_eq!(meta["toolUsePromptTokenCount"], json!(7));
    }

    #[test]
    fn parse_price_invalidated_by_later_unpriced_usage_zero_retained() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"step_finish","usage":{"input_tokens":10,"output_tokens":2},"cost":1.25}"#,
                r#"{"type":"result","status":"success","usage":{"input_tokens":20,"output_tokens":3}}"#,
            ],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(30));
        assert_eq!(usage["outputTokens"], json!(5));
        assert_eq!(usage["costUsd"], Value::Null);

        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","status":"success","total_cost_usd":0}"#],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["costUsd"], json!(0.0));
        assert_eq!(usage["amountSubCents"], json!(0));
    }

    #[test]
    fn parse_result_status_error_and_type_error_and_system_error() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","status":"error","error":"boom"}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("boom"));

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"error","error":{"message":"kaput"}}"#]);
        assert_eq!(p.finish().error.as_deref(), Some("kaput"));

        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"system","subtype":"error","error":"sys boom"}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("sys boom"));

        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","is_error":true,"error":{"message":"nested boom"}}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("nested boom"));
    }

    #[test]
    fn parse_large_error_result_not_retained() {
        let mut p = parser();
        let line = json!({
            "type": "result",
            "is_error": true,
            "result": "x".repeat(1_000_000),
        })
        .to_string();
        p.feed_line(&line);
        let retained = p.error.as_deref().map(|m| m.chars().count()).unwrap_or(0);
        assert!(retained <= 500, "error payload must not be retained");
        let out = p.finish();
        let error = out.error.unwrap();
        assert_eq!(error.chars().count(), 500);
        assert!(error.starts_with("xxx"));
    }

    #[test]
    fn parse_turn_limit_structured_reason_is_error() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","status":"success","stopReason":"turn_limit"}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some(TURN_LIMIT_ERROR));
    }

    #[test]
    fn parse_legacy_assistant_and_result_text_fallback() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"assistant","message":{"content":[{"type":"output_text","text":"legacy hello"}]}}"#,
                r#"{"type":"result","subtype":"success","result":"legacy hello"}"#,
            ],
        );
        let out = p.finish();
        assert!(out.final_text_seen);
        assert_eq!(out.error, None);

        // Result text alone (no text events) still counts as final text.
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","subtype":"success","result":"only result"}"#],
        );
        assert!(p.finish().final_text_seen);
    }

    #[test]
    fn parse_first_valid_session_wins_and_invalid_ignored() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"init","session_id":"bad id!"}"#,
                r#"{"type":"init","sessionId":"sess-first"}"#,
                r#"{"type":"init","session_id":"sess-second"}"#,
            ],
        );
        let meta = p.finish().meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-first"));
    }

    #[test]
    fn parse_malformed_negative_and_fractional_tokens_absent() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                "not json at all",
                "",
                r#"{"type":"message","role":"assistant","content":"hi"}"#,
                r#"{"type":"result","status":"success","usageMetadata":{"promptTokenCount":-5,"candidatesTokenCount":1.5}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        // Zero valid tokens and no cost: no Usage event (contract 8).
        assert_eq!(out.usage, None);
    }

    #[test]
    fn parse_no_lines_still_has_meta_no_usage() {
        let out = parser().finish();
        assert!(out.meta.is_some());
        assert_eq!(out.usage, None);
        assert_eq!(out.error, None);
        assert!(!out.final_text_seen);
    }
}
