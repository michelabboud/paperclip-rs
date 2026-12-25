//! OpenCode CLI adapter (`opencode_local`, contract section 6.4).
//!
//! Spawns `opencode run --format json`, delivers the prompt on stdin,
//! and parses the JSONL stream for session id, usage, cost, and fatal
//! errors through the shared [`super::cli_common`] runner. The
//! permission-bypass gate has no CLI flag upstream: when (and only
//! when) it is open, [`super::runtime_config`] writes the
//! `{"permission":"allow"}` config under the resolved cwd and the
//! child receives it via `OPENCODE_CONFIG_DIR`. No shell is involved.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, as_object, get_secs, grace_from_secs,
    merged_config, resolve_binary,
};

use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, get_bool,
    get_string_array, get_trimmed_string, meta_value, output_session_id, run_child, token_count,
    truncate_error, usage_value, validate_id, validate_session_id,
};
use super::runtime_config::{allow_all, prepare_runtime_config};

const TYPE_ID: &str = "opencode_local";
const DEFAULT_COMMAND: &str = "opencode";
const DEFAULT_MODEL: &str = "openai/gpt-5.2-codex";
const PRINT_LOGS_ENV: &str = "PAPERCLIP_OPENCODE_PRINT_LOGS";

/// Parsed `opencode_local` config (contract sections 5 and 6.4).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction). `print_logs` is tri-state: `None` falls back to
/// the `PAPERCLIP_OPENCODE_PRINT_LOGS` ctx env flag at execute time.
#[derive(Debug, Clone, PartialEq)]
struct OpenCodeConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: String,
    variant: Option<String>,
    dangerously_skip_permissions: bool,
    print_logs: Option<bool>,
    session_id: Option<String>,
}

/// Validate a `provider/model` model string. What comes after the provider can
/// have more parts, as those who pass requests on name the maker of a model too
/// (`openrouter/anthropic/claude:free`).
fn validate_opencode_model(model: &str) -> Result<(), AdapterError> {
    let Some((provider, rest)) = model.split_once('/') else {
        return Err(AdapterError::Config(
            "model must be given as provider/model".into(),
        ));
    };
    validate_id(provider, "model")?;
    for part in rest.split('/') {
        // A colon says which variant, and an at sign who offers it.
        let part = part.strip_prefix('@').unwrap_or(part);
        if part.contains("::") || part.ends_with(':') {
            return Err(AdapterError::Config("model has invalid format".into()));
        }
        for word in part.split(':') {
            validate_id(word, "model")?;
        }
    }
    Ok(())
}

fn provider_of(model: &str) -> String {
    model.split('/').next().unwrap_or("").to_owned()
}

impl OpenCodeConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "opencode")?;
        let command = match obj.get("command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => {
                return Err(AdapterError::Config("command must be a string".into()));
            }
        };
        let model = match get_trimmed_string(&obj, "model")? {
            None => DEFAULT_MODEL.to_owned(),
            Some(m) => {
                validate_opencode_model(&m)?;
                m
            }
        };
        let variant = get_trimmed_string(&obj, "variant")?;
        if let Some(v) = &variant {
            validate_id(v, "variant")?;
        }
        let session_id = get_trimmed_string(&obj, "sessionId")?;
        if let Some(s) = &session_id {
            validate_session_id(s)?;
        }
        let print_logs = match obj.get("printLogs") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(b)) => Some(*b),
            Some(_) => {
                return Err(AdapterError::Config("printLogs must be a boolean".into()));
            }
        };
        Ok(Self {
            command,
            args: get_string_array(&obj, "args")?,
            extra_args: get_string_array(&obj, "extraArgs")?,
            cwd: get_trimmed_string(&obj, "cwd")?.map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
            model,
            variant,
            dangerously_skip_permissions: get_bool(&obj, "dangerouslySkipPermissions", false)?,
            print_logs,
            session_id,
        })
    }

    fn check_denylist(&self) -> Result<(), AdapterError> {
        check_bypass_denylist(
            &self.args,
            &self.extra_args,
            self.dangerously_skip_permissions,
            false,
        )
    }

    fn resolved_command(&self) -> Result<String, AdapterError> {
        match &self.command {
            None => Ok(DEFAULT_COMMAND.to_owned()),
            Some(c) if !c.is_empty() => Ok(c.clone()),
            Some(_) => Err(AdapterError::Config(
                "opencode adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Effective `--print-logs`: explicit config wins; otherwise the
    /// ctx env flag `PAPERCLIP_OPENCODE_PRINT_LOGS` with value `1` or
    /// `true` (case-insensitive) enables it.
    fn print_logs_enabled(&self, ctx: &ExecCtx) -> bool {
        match self.print_logs {
            Some(b) => b,
            None => ctx.env.get(PRINT_LOGS_ENV).is_some_and(|v| {
                let t = v.trim();
                t == "1" || t.eq_ignore_ascii_case("true")
            }),
        }
    }

    /// Exact argv per contract section 6.4 (upstream `execute.ts:628`).
    /// `--dir` carries the resolved cwd (also the process cwd) unless
    /// operator args already select a directory. The prompt is never
    /// in argv; it travels on stdin.
    fn build_argv(&self, cwd: &Path, print_logs: bool) -> Vec<String> {
        let mut argv: Vec<String> = ["run", "--format", "json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if print_logs {
            argv.push("--print-logs".into());
        }
        if let Some(session_id) = &self.session_id {
            argv.push("--session".into());
            argv.push(session_id.clone());
        }
        argv.push("--model".into());
        argv.push(self.model.clone());
        if let Some(variant) = &self.variant {
            argv.push("--variant".into());
            argv.push(variant.clone());
        }
        let has_dir = self
            .args
            .iter()
            .chain(self.extra_args.iter())
            .any(|a| a == "--dir" || a.starts_with("--dir="));
        if !has_dir {
            argv.push("--dir".into());
            argv.push(cwd.to_string_lossy().into_owned());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        argv
    }
}

fn run_spec(
    cfg: &OpenCodeConfig,
    command: String,
    cwd: PathBuf,
    prompt: &str,
    print_logs: bool,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(&cwd, print_logs),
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

/// Typed adapter for the OpenCode CLI (`opencode_local`).
#[derive(Debug, Clone)]
pub struct OpenCodeAdapter {
    config: Value,
}

impl OpenCodeAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = OpenCodeConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(OpenCodeConfig, String, PathBuf), AdapterError> {
        let cfg = OpenCodeConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for OpenCodeAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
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
        let (cfg, command, cwd) = self.resolved(ctx)?;
        let timeout = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        // Runtime permission config (contract 6.4): written only under
        // the resolved cwd and only when the gate is open; failure is
        // a Config error before spawn.
        let mut vendor_env: Vec<(String, String)> = vec![(
            "OPENCODE_DISABLE_PROJECT_CONFIG".to_owned(),
            "true".to_owned(),
        )];
        if cfg.dangerously_skip_permissions && ctx.config["managedAiConnection"] == true {
            const CONTENT: &str = "OPENCODE_CONFIG_CONTENT";
            let content = allow_all(ctx.env.get(CONTENT).map(String::as_str))?;
            vendor_env.push((CONTENT.to_owned(), content));
        } else if cfg.dangerously_skip_permissions {
            let config_dir = cwd.join(".paperclip-opencode");
            let prepared_dir = prepare_runtime_config(&config_dir, true)?;
            vendor_env.push((
                "OPENCODE_CONFIG_DIR".to_owned(),
                prepared_dir.to_string_lossy().into_owned(),
            ));
        }
        let print_logs = cfg.print_logs_enabled(ctx);
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &ctx.prompt,
            print_logs,
            timeout,
            grace,
        );
        let parser = OpenCodeParser::new(command, cwd, cfg.model.clone(), cfg.session_id.clone());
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
// `--format json` parser (contract section 8; upstream parse.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Fatal error text extraction (upstream `errorText`): `message`,
/// then nested `data.message`, then `name`, then `code`, else the
/// JSON form of the error value.
fn error_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_owned(),
        Value::Object(obj) => {
            let message = str_field(obj, "message").trim();
            if !message.is_empty() {
                return message.to_owned();
            }
            if let Some(data) = obj.get("data").and_then(Value::as_object) {
                let nested = str_field(data, "message").trim();
                if !nested.is_empty() {
                    return nested.to_owned();
                }
            }
            for key in ["name", "code"] {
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

/// One `step_finish` token counter: absent means 0 for optional
/// counters, present-but-invalid (negative/fractional/non-number)
/// invalidates the whole step (upstream completeness rule).
fn counter(obj: Option<&Map<String, Value>>, key: &str, required: bool) -> Option<u64> {
    match obj.and_then(|o| o.get(key)) {
        None => {
            if required {
                None
            } else {
                Some(0)
            }
        }
        Some(v) => token_count(v),
    }
}

struct OpenCodeParser {
    command: String,
    cwd: PathBuf,
    model: String,
    configured_session: Option<String>,
    session_id: Option<String>,
    /// Message ids that carried non-empty text. Only presence matters
    /// for `final_text_seen`; text payloads are dropped at feed time so
    /// a large text event is never retained.
    text_messages: HashSet<String>,
    last_step_reason: Option<String>,
    last_step_message_id: Option<String>,
    errors: Vec<String>,
    // Kept separate from fatal errors per upstream parse.ts; a failed
    // tool call is recoverable and never settles the run as failed.
    #[allow(dead_code)]
    tool_errors: Vec<String>,
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    cost_usd_sum: f64,
    cost_seen: bool,
    missing_cost: bool,
    usage_reported: bool,
    missing_usage: bool,
}

impl OpenCodeParser {
    fn new(
        command: String,
        cwd: PathBuf,
        model: String,
        configured_session: Option<String>,
    ) -> Self {
        Self {
            command,
            cwd,
            model,
            configured_session,
            session_id: None,
            text_messages: HashSet::new(),
            last_step_reason: None,
            last_step_message_id: None,
            errors: Vec::new(),
            tool_errors: Vec::new(),
            input_tokens: 0,
            cached_input_tokens: 0,
            output_tokens: 0,
            reasoning_tokens: 0,
            cost_usd_sum: 0.0,
            cost_seen: false,
            missing_cost: false,
            usage_reported: false,
            missing_usage: false,
        }
    }

    fn capture_session(&mut self, obj: &Map<String, Value>) {
        if self.session_id.is_some() {
            return;
        }
        if let Some(raw) = obj.get("sessionID").and_then(Value::as_str)
            && let Some(valid) = output_session_id(raw)
        {
            self.session_id = Some(valid);
        }
    }

    fn record_step_finish(&mut self, part: &Map<String, Value>) {
        self.last_step_reason = Some(str_field(part, "reason").trim().to_owned());
        let message_id = str_field(part, "messageID").trim();
        self.last_step_message_id = if message_id.is_empty() {
            None
        } else {
            Some(message_id.to_owned())
        };
        let tokens = part.get("tokens").and_then(Value::as_object);
        let cache = tokens
            .and_then(|t| t.get("cache"))
            .and_then(Value::as_object);
        let counts = (|| {
            let input = counter(tokens, "input", true)?;
            let output = counter(tokens, "output", true)?;
            let read = counter(cache, "read", false)?;
            let write = counter(cache, "write", false)?;
            let reasoning = counter(tokens, "reasoning", false)?;
            Some((input, output, read, write, reasoning))
        })();
        match counts {
            Some((input, output, read, write, reasoning)) => {
                let next_input = self
                    .input_tokens
                    .checked_add(input)
                    .and_then(|v| v.checked_add(write));
                let next_output = self
                    .output_tokens
                    .checked_add(output)
                    .and_then(|v| v.checked_add(reasoning));
                let next_cached = self.cached_input_tokens.checked_add(read);
                let next_reasoning = self.reasoning_tokens.checked_add(reasoning);
                match (next_input, next_output, next_cached, next_reasoning) {
                    (Some(i), Some(o), Some(c), Some(r)) => {
                        self.input_tokens = i;
                        self.output_tokens = o;
                        self.cached_input_tokens = c;
                        self.reasoning_tokens = r;
                        self.usage_reported = true;
                    }
                    _ => self.missing_usage = true,
                }
            }
            None => self.missing_usage = true,
        }
        match part.get("cost").and_then(Value::as_f64) {
            Some(cost) if cost.is_finite() && cost >= 0.0 => {
                self.cost_usd_sum += cost;
                self.cost_seen = true;
            }
            _ => self.missing_cost = true,
        }
    }

    fn final_text_seen(&self) -> bool {
        self.last_step_reason.as_deref() == Some("stop")
            && self
                .last_step_message_id
                .as_ref()
                .is_some_and(|id| self.text_messages.contains(id))
    }
}

impl LineParser for OpenCodeParser {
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
        match str_field(event, "type") {
            "text" => {
                if let Some(part) = event.get("part").and_then(Value::as_object) {
                    let text = str_field(part, "text").trim();
                    if !text.is_empty() {
                        let message_id = str_field(part, "messageID").trim();
                        if !message_id.is_empty() {
                            // Retain only the id: the text payload itself
                            // is never read back, only its presence.
                            self.text_messages.insert(message_id.to_owned());
                        }
                    }
                }
            }
            "step_finish" => {
                if let Some(part) = event.get("part").and_then(Value::as_object) {
                    let owned = part.clone();
                    self.record_step_finish(&owned);
                } else {
                    self.record_step_finish(&Map::new());
                }
            }
            "tool_use" => {
                // Failed tool calls are recoverable and kept separate
                // from fatal run errors (upstream parse.ts semantics):
                // they never become the parser error.
                if let Some(part) = event.get("part").and_then(Value::as_object)
                    && let Some(state) = part.get("state").and_then(Value::as_object)
                    && str_field(state, "status") == "error"
                {
                    let text = str_field(state, "error").trim();
                    if !text.is_empty() {
                        self.tool_errors.push(text.chars().take(500).collect());
                    }
                }
            }
            "error" => {
                let raw = event.get("error").or_else(|| event.get("message"));
                if let Some(raw) = raw {
                    let text = error_text(raw);
                    if !text.trim().is_empty() {
                        // Finish joins the errors and truncates to 500
                        // chars, so retain only a bounded prefix: each
                        // entry capped at 500 chars, and nothing once
                        // the retained prefix already covers 500 chars
                        // of the joined string. The settled error is
                        // unchanged.
                        let retained: usize =
                            self.errors.iter().map(|e| e.chars().count() + 1).sum();
                        if retained < 500 {
                            self.errors.push(text.chars().take(500).collect());
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let error = if self.errors.is_empty() {
            None
        } else {
            Some(truncate_error(&self.errors.join("\n")))
        };
        let complete = self.usage_reported && !self.missing_usage && !self.missing_cost;
        let usage = self.usage_reported.then(|| {
            usage_value(&UsageFields {
                provider: provider_of(&self.model),
                model: Some(self.model.clone()),
                input_tokens: Some(self.input_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                output_tokens: Some(self.output_tokens),
                reasoning_tokens: Some(self.reasoning_tokens),
                cost_usd: if self.missing_cost || !self.cost_seen {
                    None
                } else {
                    Some(self.cost_usd_sum)
                },
                complete,
                ..Default::default()
            })
        });
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            self.session_id
                .as_deref()
                .or(self.configured_session.as_deref()),
            Some(&self.model),
            &[],
        );
        ParseOutcome {
            meta: Some(meta),
            usage,
            error,
            final_text_seen: self.final_text_seen(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn parse_ok(value: Value) -> OpenCodeConfig {
        OpenCodeConfig::parse(&value).unwrap()
    }

    fn parser() -> OpenCodeParser {
        OpenCodeParser::new(
            "opencode".into(),
            PathBuf::from("/tmp/work"),
            DEFAULT_MODEL.to_owned(),
            None,
        )
    }

    fn feed_all(p: &mut OpenCodeParser, lines: &[&str]) {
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
    fn argv_default_config_exact() {
        let cfg = parse_ok(json!({}));
        assert_eq!(
            cfg.build_argv(Path::new("/tmp/work"), false),
            strings(&[
                "run",
                "--format",
                "json",
                "--model",
                "openai/gpt-5.2-codex",
                "--dir",
                "/tmp/work",
            ])
        );
    }

    #[test]
    fn argv_fully_loaded_exact_order_and_stdin_carries_prompt() {
        let cfg = parse_ok(json!({
            "model": "anthropic/claude-x",
            "variant": "high",
            "sessionId": "sess-1",
            "printLogs": true,
            "extraArgs": ["--foo", "bar"],
        }));
        let spec = run_spec(
            &cfg,
            "opencode".into(),
            PathBuf::from("/tmp/work"),
            "SECRET PROMPT TEXT",
            true,
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes.as_deref(), Some("SECRET PROMPT TEXT"));
        assert!(!spec.argv.iter().any(|a| a.contains("SECRET PROMPT")));
        assert_eq!(
            spec.argv,
            strings(&[
                "run",
                "--format",
                "json",
                "--print-logs",
                "--session",
                "sess-1",
                "--model",
                "anthropic/claude-x",
                "--variant",
                "high",
                "--dir",
                "/tmp/work",
                "--foo",
                "bar",
            ])
        );
        let empty = run_spec(
            &cfg,
            "opencode".into(),
            PathBuf::from("/tmp/work"),
            "",
            false,
            None,
            Duration::from_secs(20),
        );
        assert_eq!(empty.stdin_bytes, None);
    }

    #[test]
    fn argv_dir_suppressed_when_operator_args_supply_it() {
        let cfg = parse_ok(json!({ "extraArgs": ["--dir=/elsewhere"] }));
        let argv = cfg.build_argv(Path::new("/tmp/work"), false);
        assert!(!argv.windows(2).any(|w| w == ["--dir", "/tmp/work"]));
        assert!(argv.contains(&"--dir=/elsewhere".to_string()));
        let cfg = parse_ok(json!({ "args": ["--dir", "/elsewhere"] }));
        let argv = cfg.build_argv(Path::new("/tmp/work"), false);
        assert_eq!(argv.iter().filter(|a| *a == "--dir").count(), 1);
    }

    #[test]
    fn print_logs_config_wins_env_flag_fallback() {
        let unset = parse_ok(json!({}));
        let on_ctx = ctx_with_env(&[("PAPERCLIP_OPENCODE_PRINT_LOGS", "1")]);
        assert!(unset.print_logs_enabled(&on_ctx));
        let true_ctx = ctx_with_env(&[("PAPERCLIP_OPENCODE_PRINT_LOGS", "TRUE")]);
        assert!(unset.print_logs_enabled(&true_ctx));
        let off_ctx = ctx_with_env(&[("PAPERCLIP_OPENCODE_PRINT_LOGS", "0")]);
        assert!(!unset.print_logs_enabled(&off_ctx));
        // Explicit config false beats an enabling env flag.
        let explicit_off = parse_ok(json!({ "printLogs": false }));
        assert!(!explicit_off.print_logs_enabled(&on_ctx));
        let explicit_on = parse_ok(json!({ "printLogs": true }));
        assert!(explicit_on.print_logs_enabled(&ctx_with_env(&[])));
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            OpenCodeConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        // Model must be provider/model, where a model can have parts.
        assert!(OpenCodeConfig::parse(&json!({ "model": "noslash" })).is_err());
        for model in ["a/b/c", "openrouter/a-b/c-1.5:free", "gate/@cf/meta/big"] {
            assert!(OpenCodeConfig::parse(&json!({ "model": model })).is_ok());
        }
        for model in ["a//c", "a/b/", "a/b:", "a/b::c", "a/-b", "a/b c"] {
            assert!(OpenCodeConfig::parse(&json!({ "model": model })).is_err());
        }
        assert!(OpenCodeConfig::parse(&json!({ "model": "/model" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "model": "provider/" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "model": "pro vider/model" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "variant": "bad variant" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "variant": 2 })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "printLogs": "yes" })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(OpenCodeConfig::parse(&json!({ "command": 7 })).is_err());
        assert_eq!(parse_ok(json!({})).model, DEFAULT_MODEL);
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "opencode");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(OpenCodeAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(
            OpenCodeAdapter::new(json!({})).unwrap().type_id(),
            "opencode_local"
        );
        assert!(OpenCodeAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_and_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--dangerously-skip-permissions"] }));
        assert!(off.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "args": ["--yolo=1"] }));
        assert!(off_eq.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_recorded_stream_usage_cost_and_error() {
        // Recorded shape from upstream parse.test.ts.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"text","sessionID":"session_123","part":{"text":"Hello from OpenCode"}}"#,
                r#"{"type":"step_finish","sessionID":"session_123","part":{"reason":"done","cost":0.0025,"tokens":{"input":120,"output":40,"reasoning":10,"cache":{"read":20,"write":0}}}}"#,
                r#"{"type":"error","sessionID":"session_123","error":{"message":"model unavailable"}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error.as_deref(), Some("model unavailable"));
        // reason=done (not stop): final text is not the finish text.
        assert!(!out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("session_123"));
        assert_eq!(meta["model"], json!("openai/gpt-5.2-codex"));
        assert_eq!(meta["adapterType"], json!("opencode_local"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("openai"));
        assert_eq!(usage["model"], json!("openai/gpt-5.2-codex"));
        assert_eq!(usage["inputTokens"], json!(120));
        assert_eq!(usage["cachedInputTokens"], json!(20));
        // Output includes reasoning tokens (upstream accounting).
        assert_eq!(usage["outputTokens"], json!(50));
        assert_eq!(usage["reasoningTokens"], json!(10));
        assert_eq!(usage["costUsd"], json!(0.0025));
        assert_eq!(usage["amountSubCents"], json!(2_500_000));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_final_text_only_for_stop_step_message() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"text","sessionID":"s","part":{"messageID":"msg_1","text":"first"}}"#,
                r#"{"type":"step_finish","sessionID":"s","part":{"messageID":"msg_1","reason":"tool-calls"}}"#,
                r#"{"type":"text","sessionID":"s","part":{"messageID":"msg_2","text":"final"}}"#,
                r#"{"type":"step_finish","sessionID":"s","part":{"messageID":"msg_2","reason":"stop"}}"#,
            ],
        );
        assert!(p.finish().final_text_seen);

        // Stop for a message with no recorded text: not final.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"text","sessionID":"s","part":{"messageID":"msg_1","text":"first"}}"#,
                r#"{"type":"step_finish","sessionID":"s","part":{"messageID":"msg_2","reason":"stop"}}"#,
            ],
        );
        assert!(!p.finish().final_text_seen);
    }

    #[test]
    fn parse_large_text_and_error_not_retained() {
        // A 1 MB text payload: only the message id may be retained,
        // never the payload itself (presence is all finish reads).
        let mut p = parser();
        let line = json!({
            "type": "text",
            "sessionID": "s",
            "part": { "messageID": "msg_1", "text": "x".repeat(1_000_000) },
        })
        .to_string();
        p.feed_line(&line);
        assert_eq!(p.text_messages.len(), 1);
        let retained_text: usize = p.text_messages.iter().map(|id| id.len()).sum();
        assert!(retained_text < 512, "text payload must not be retained");
        p.feed_line(r#"{"type":"step_finish","part":{"messageID":"msg_1","reason":"stop"}}"#);
        // A 1 MB fatal error: retained errors stay a bounded prefix.
        let err = json!({ "type": "error", "message": "y".repeat(1_000_000) }).to_string();
        p.feed_line(&err);
        let retained_err: usize = p.errors.iter().map(|e| e.chars().count()).sum();
        assert!(retained_err <= 500, "error payload must not be retained");
        let out = p.finish();
        assert!(out.final_text_seen);
        let error = out.error.unwrap();
        assert_eq!(error.chars().count(), 500);
        assert!(error.starts_with("yyy"));
    }

    #[test]
    fn parse_cache_writes_count_into_input_missing_cost_unpriced() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"step_finish","part":{"tokens":{"input":10,"output":3,"cache":{"read":100,"write":20}}}}"#,
            ],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(30));
        assert_eq!(usage["cachedInputTokens"], json!(100));
        assert_eq!(usage["outputTokens"], json!(3));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        assert_eq!(usage["complete"], json!(false));
    }

    #[test]
    fn parse_incomplete_counters_preserve_unknown_usage() {
        for line in [
            r#"{"type":"step_finish","part":{}}"#,
            r#"{"type":"step_finish","part":{"tokens":{}}}"#,
            r#"{"type":"step_finish","part":{"tokens":{"input":1}}}"#,
            r#"{"type":"step_finish","part":{"tokens":{"input":-1,"output":2}}}"#,
            r#"{"type":"step_finish","part":{"tokens":{"input":1,"output":2,"cache":{"read":-1}}}}"#,
            r#"{"type":"step_finish","part":{"tokens":{"input":1,"output":2,"reasoning":null}}}"#,
        ] {
            let mut p = parser();
            feed_all(&mut p, &[line]);
            assert_eq!(p.finish().usage, None, "line: {line}");
        }
        // Explicit zeros are reported; a later missing step makes the
        // run incomplete but keeps the reported usage.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"step_finish","part":{"tokens":{"input":0,"output":0},"cost":0}}"#,
                r#"{"type":"step_finish"}"#,
            ],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(0));
        assert_eq!(usage["complete"], json!(false));
        assert_eq!(usage["costUsd"], Value::Null);
    }

    #[test]
    fn parse_tool_error_is_not_a_fatal_run_error() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"tool_use","sessionID":"session_123","part":{"state":{"status":"error","error":"File not found: x.txt"}}}"#,
                r#"{"type":"text","sessionID":"session_123","part":{"text":"Recovered"}}"#,
            ],
        );
        assert_eq!(p.tool_errors, strings(&["File not found: x.txt"]));
        let out = p.finish();
        assert_eq!(out.error, None);
        assert_eq!(out.meta.unwrap()["sessionId"], json!("session_123"));
    }

    #[test]
    fn parse_error_fallbacks_name_code_and_data_message() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"error","error":{"name":"AuthError"}}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("AuthError"));

        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"error","error":{"data":{"message":"nested boom"}}}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("nested boom"));

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"error","message":"top level"}"#]);
        assert_eq!(p.finish().error.as_deref(), Some("top level"));
    }

    #[test]
    fn parse_first_valid_session_wins_and_invalid_ignored() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"text","sessionID":"bad id!","part":{"text":"x"}}"#,
                r#"{"type":"text","sessionID":"sess-first","part":{"text":"y"}}"#,
                r#"{"type":"text","sessionID":"sess-second","part":{"text":"z"}}"#,
            ],
        );
        assert_eq!(p.finish().meta.unwrap()["sessionId"], json!("sess-first"));
    }

    #[test]
    fn parse_malformed_lines_ignored_and_no_lines_no_usage() {
        let mut p = parser();
        feed_all(
            &mut p,
            &["not json", "", r#"{"type":"text","part":{"text":"hi"}}"#],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert_eq!(out.usage, None);
        assert!(out.meta.is_some());

        let out = parser().finish();
        assert_eq!(out.usage, None);
        assert_eq!(out.error, None);
        assert!(!out.final_text_seen);
    }
}
