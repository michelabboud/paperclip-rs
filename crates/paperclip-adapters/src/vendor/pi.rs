//! Pi CLI adapter (`pi_local`, Phase 3 contract section 9).
//!
//! Spawns the Pi coding agent in JSON mode and parses its event
//! stream for accumulated turn usage/cost and terminal errors
//! through the shared [`super::cli_common`] runner. Unique to Pi:
//! before spawn the adapter prepares an empty session file under
//! `<cwd>/.paperclip-pi-sessions/` (upstream uses
//! `~/.pi/paperclips`, contract section 9 divergence) and passes
//! its full path via `--session`; the Meta `sessionId` is the file
//! stem so it round-trips as config `sessionId`. This is an
//! argv-prompt vendor (contract section 2 rule 4): the prompt
//! travels as the single final argv element (visible in the
//! process table, exactly as upstream `execute.ts:700`), and stdin
//! is piped closed empty. No shell is ever involved.

use std::io::ErrorKind;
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
    get_string_array, get_trimmed_string, meta_value, run_child, token_count, truncate_error,
    usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "pi_local";
const DEFAULT_COMMAND: &str = "pi";
/// Fixed upstream tool surface (`execute.ts:692`).
const TOOLS: &str = "read,bash,edit,write,grep,find,ls";
/// Workspace-local sessions dir name under the resolved cwd.
const SESSIONS_DIR: &str = ".paperclip-pi-sessions";

/// Charset `[A-Za-z0-9][A-Za-z0-9._-]{0,n-1}` validator for the
/// length-capped token-shaped values (`thinking`).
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

/// Parsed `pi_local` config (Phase 3 contract sections 5 and 9).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction). `session_id` names the session file stem.
#[derive(Debug, Clone, PartialEq)]
struct PiConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    provider: Option<String>,
    model: Option<String>,
    thinking: Option<String>,
    dangerously_skip_permissions: bool,
    session_id: Option<String>,
}

impl PiConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "pi")?;
        let command = match obj.get("command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => {
                return Err(AdapterError::Config("command must be a string".into()));
            }
        };
        let provider = match get_trimmed_string(&obj, "provider")? {
            None => None,
            Some(p) => {
                validate_model(&p)?;
                Some(p)
            }
        };
        let model = match get_trimmed_string(&obj, "model")? {
            None => None,
            Some(m) => {
                validate_model(&m)?;
                Some(m)
            }
        };
        let thinking = match get_trimmed_string(&obj, "thinking")? {
            None => None,
            Some(t) if valid_token(&t, 64) => Some(t),
            Some(_) => {
                return Err(AdapterError::Config("thinking has invalid format".into()));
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
            provider,
            model,
            thinking,
            dangerously_skip_permissions: get_bool(&obj, "dangerouslySkipPermissions", false)?,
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
                "pi adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Prepare the session file before spawn (contract section 9):
    /// create `<cwd>/.paperclip-pi-sessions/` on demand, then create
    /// `<stem>.jsonl` empty with create-new semantics (upstream
    /// `flag: "wx"`, `execute.ts:603`). `AlreadyExists` is tolerated
    /// (resume); any other IO error is a `Config` error before
    /// spawn — never a silent fallback path. Returns the file path
    /// and its stem (the Meta `sessionId`).
    fn prepare_session_file(
        &self,
        cwd: &Path,
        run_id: uuid::Uuid,
    ) -> Result<(PathBuf, String), AdapterError> {
        let dir = cwd.join(SESSIONS_DIR);
        std::fs::create_dir_all(&dir).map_err(|e| {
            AdapterError::Config(format!(
                "failed to create pi sessions directory {}: {e}",
                dir.display()
            ))
        })?;
        let stem = self
            .session_id
            .clone()
            .unwrap_or_else(|| run_id.to_string());
        let path = dir.join(format!("{stem}.jsonl"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(_) => Ok((path, stem)),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok((path, stem)),
            Err(e) => Err(AdapterError::Config(format!(
                "failed to create pi session file {}: {e}",
                path.display()
            ))),
        }
    }

    /// Exact argv per contract section 9 (upstream `execute.ts:682`,
    /// minus not-ported `--append-system-prompt`/`--skill`/
    /// `--extension` layers). `dangerouslySkipPermissions` has no
    /// argv effect: Pi has no upstream bypass flag and the `--tools`
    /// surface is fixed.
    fn build_argv(&self, session_file: &Path, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = ["--mode", "json", "-p"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(provider) = &self.provider {
            argv.push("--provider".into());
            argv.push(provider.clone());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(thinking) = &self.thinking {
            argv.push("--thinking".into());
            argv.push(thinking.clone());
        }
        argv.push("--tools".into());
        argv.push(TOOLS.to_owned());
        argv.push("--session".into());
        argv.push(session_file.to_string_lossy().into_owned());
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        if !prompt.is_empty() {
            argv.push(prompt.to_owned());
        }
        argv
    }

    /// Vendor env additions: none (contract section 9).
    fn vendor_env(&self, _ctx: &ExecCtx) -> Vec<(String, String)> {
        Vec::new()
    }
}

fn run_spec(
    cfg: &PiConfig,
    command: String,
    cwd: PathBuf,
    session_file: &Path,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(session_file, prompt),
        cwd,
        // Pi has no stdin prompt mode: stdin is closed empty and
        // the prompt lives solely as the final argv element.
        stdin_bytes: None,
        timeout,
        grace,
    }
}

/// Typed adapter for the Pi CLI (`pi_local`).
#[derive(Debug, Clone)]
pub struct PiAdapter {
    config: Value,
}

impl PiAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = PiConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(PiConfig, String, PathBuf), AdapterError> {
        let cfg = PiConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for PiAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        // Probe resolves the binary only; it must not create the
        // sessions directory or session file as a side effect.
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
        let (session_file, session_stem) = cfg.prepare_session_file(&cwd, ctx.run_id)?;
        let timeout = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        let vendor_env = cfg.vendor_env(ctx);
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &session_file,
            &ctx.prompt,
            timeout,
            grace,
        );
        let parser = PiParser::new(
            command,
            cwd,
            cfg.model.clone(),
            cfg.provider.clone(),
            session_stem,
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
// JSON event parser (upstream parse.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// First valid u64 token count among fallback key names; absent,
/// negative, fractional, or non-number values fall through (contract
/// token rule via [`token_count`]).
fn tok_first(obj: &Map<String, Value>, keys: &[&str]) -> u64 {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(token_count))
        .unwrap_or(0)
}

/// Whether an assistant message carries text content (string or
/// `text` parts), mirroring upstream `extractTextContent` presence.
fn has_assistant_text(message: &Map<String, Value>) -> bool {
    match message.get("content") {
        Some(Value::String(s)) => !s.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(|part| match part {
            Value::Object(p) => {
                str_field(p, "type").trim() == "text" && !str_field(p, "text").trim().is_empty()
            }
            Value::String(s) => !s.trim().is_empty(),
            _ => false,
        }),
        _ => false,
    }
}

struct PiParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_provider: Option<String>,
    session_stem: String,
    saw_agent_end: bool,
    saw_turn_usage: bool,
    final_text_seen: bool,
    error: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cost_usd: Option<f64>,
}

impl PiParser {
    fn new(
        command: String,
        cwd: PathBuf,
        configured_model: Option<String>,
        configured_provider: Option<String>,
        session_stem: String,
    ) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            configured_provider,
            session_stem,
            saw_agent_end: false,
            saw_turn_usage: false,
            final_text_seen: false,
            error: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            cost_usd: None,
        }
    }

    fn set_error(&mut self, text: String) {
        if self.error.is_none() && !text.trim().is_empty() {
            self.error = Some(truncate_error(&text));
        }
    }

    /// Terminal assistant failure (upstream `parse.ts:79`): an
    /// assistant message with `stopReason == "error"` carries the
    /// failure in `errorMessage` (or the upstream default text).
    fn check_terminal_message(&mut self, message: &Value) {
        let Some(obj) = message.as_object() else {
            return;
        };
        if str_field(obj, "role").trim() != "assistant"
            || str_field(obj, "stopReason").trim() != "error"
        {
            return;
        }
        let text = str_field(obj, "errorMessage").trim();
        self.set_error(if text.is_empty() {
            "Pi provider request failed.".to_owned()
        } else {
            text.to_owned()
        });
    }

    /// Accumulate one usage object (upstream `parse.ts:131`):
    /// input is `input` plus `cacheWrite`, output is `output`,
    /// cached is `cacheRead` (snake/camel fallbacks included), and
    /// cost comes from `cost.total` — a missing, non-finite, or
    /// negative cost contributes 0 to the sum.
    fn record_usage(&mut self, usage: &Map<String, Value>) {
        self.saw_turn_usage = true;
        self.input_tokens = self
            .input_tokens
            .saturating_add(tok_first(usage, &["input", "inputTokens", "input_tokens"]))
            .saturating_add(tok_first(usage, &["cacheWrite", "cache_write"]));
        self.output_tokens = self.output_tokens.saturating_add(tok_first(
            usage,
            &["output", "outputTokens", "output_tokens"],
        ));
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(tok_first(
            usage,
            &[
                "cacheRead",
                "cachedInputTokens",
                "cached_input_tokens",
                "cache_read_input_tokens",
            ],
        ));
        let cost = usage
            .get("cost")
            .and_then(Value::as_object)
            .and_then(|c| c.get("total"))
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite() && *c >= 0.0);
        if let Some(cost) = cost {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
    }
}

impl LineParser for PiParser {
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
        let event_type = str_field(event, "type").trim();
        // Terminal-message errors first (upstream checks these
        // before lifecycle handling for every envelope kind).
        match event_type {
            "agent_end" => {
                if let Some(messages) = event.get("messages").and_then(Value::as_array) {
                    for message in messages {
                        self.check_terminal_message(message);
                    }
                }
            }
            "message_end" | "turn_end" => {
                if let Some(message) = event.get("message") {
                    self.check_terminal_message(message);
                }
            }
            _ => {}
        }
        match event_type {
            "agent_end" => {
                self.saw_agent_end = true;
                if let Some(messages) = event.get("messages").and_then(Value::as_array)
                    && let Some(last) = messages.last().and_then(Value::as_object)
                    && str_field(last, "role").trim() == "assistant"
                    && has_assistant_text(last)
                {
                    self.final_text_seen = true;
                }
            }
            "turn_end" => {
                if let Some(message) = event.get("message").and_then(Value::as_object) {
                    if has_assistant_text(message) {
                        self.final_text_seen = true;
                    }
                    if let Some(usage) = message.get("usage").and_then(Value::as_object) {
                        self.record_usage(usage);
                    }
                }
            }
            "auto_retry_end" => {
                if event.get("success") != Some(&Value::Bool(true)) {
                    let text = str_field(event, "finalError").trim();
                    self.set_error(if text.is_empty() {
                        "Pi exhausted automatic retries without producing a response.".to_owned()
                    } else {
                        text.to_owned()
                    });
                }
            }
            "error" => {
                let text = str_field(event, "message").trim();
                if !text.is_empty() {
                    self.set_error(text.to_owned());
                }
            }
            "usage" => {
                if let Some(usage) = event.get("usage").and_then(Value::as_object) {
                    self.record_usage(usage);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let usage = self.saw_turn_usage.then(|| {
            usage_value(&UsageFields {
                provider: "pi".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.input_tokens),
                output_tokens: Some(self.output_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                cost_usd: self.cost_usd,
                complete: self.saw_agent_end,
                ..Default::default()
            })
        });
        let mut extras: Vec<(String, Value)> = Vec::new();
        if let Some(provider) = &self.configured_provider {
            extras.push(("provider".into(), json!(provider)));
        }
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            Some(&self.session_stem),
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

    fn parse_ok(value: Value) -> PiConfig {
        PiConfig::parse(&value).unwrap()
    }

    fn parser() -> PiParser {
        PiParser::new(
            "pi".into(),
            PathBuf::from("/tmp/work"),
            None,
            None,
            "run-stem".into(),
        )
    }

    fn feed_all(p: &mut PiParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    fn temp_workdir(label: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("paperclip-pi-{label}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const SESSION_PATH: &str = "/tmp/work/.paperclip-pi-sessions/run-1.jsonl";

    // --- argv / stdin / session-file construction ---

    #[test]
    fn argv_default_config_exact_and_stdin_empty() {
        let cfg = parse_ok(json!({}));
        let spec = run_spec(
            &cfg,
            "pi".into(),
            PathBuf::from("/tmp/work"),
            Path::new(SESSION_PATH),
            "",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes, None);
        assert_eq!(
            spec.argv,
            strings(&[
                "--mode",
                "json",
                "-p",
                "--tools",
                "read,bash,edit,write,grep,find,ls",
                "--session",
                SESSION_PATH,
            ])
        );
        // No vendor env additions.
        let ctx = ExecCtx::new(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            json!({}),
            PathBuf::from("/tmp/work"),
        );
        assert!(cfg.vendor_env(&ctx).is_empty());
    }

    #[test]
    fn argv_fully_loaded_exact_order_prompt_final_element() {
        let cfg = parse_ok(json!({
            "provider": "openai",
            "model": "gpt-x",
            "thinking": "high",
            "sessionId": "sess-1",
            "args": ["--verbose"],
            "extraArgs": ["--foo", "bar"],
        }));
        assert_eq!(
            cfg.build_argv(Path::new(SESSION_PATH), "SECRET PROMPT TEXT"),
            strings(&[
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
                SESSION_PATH,
                "--verbose",
                "--foo",
                "bar",
                "SECRET PROMPT TEXT",
            ])
        );
        // Gate open has no argv effect (no upstream bypass flag).
        let gated = parse_ok(json!({ "dangerouslySkipPermissions": true }));
        assert_eq!(
            gated.build_argv(Path::new(SESSION_PATH), ""),
            parse_ok(json!({})).build_argv(Path::new(SESSION_PATH), "")
        );
    }

    #[test]
    fn session_file_created_with_run_id_stem_and_resume_tolerates_exists() {
        let work = temp_workdir("fresh");
        let run_id = uuid::Uuid::new_v4();
        let cfg = parse_ok(json!({}));
        let (path, stem) = cfg.prepare_session_file(&work, run_id).unwrap();
        assert_eq!(stem, run_id.to_string());
        assert_eq!(
            path,
            work.join(".paperclip-pi-sessions")
                .join(format!("{run_id}.jsonl"))
        );
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        // Second prepare (resume) tolerates AlreadyExists.
        let (path2, stem2) = cfg.prepare_session_file(&work, run_id).unwrap();
        assert_eq!((path2, stem2), (path, stem));
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn session_file_named_by_config_session_id_round_trips() {
        let work = temp_workdir("resume");
        let cfg = parse_ok(json!({ "sessionId": "sess-9" }));
        let (path, stem) = cfg
            .prepare_session_file(&work, uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(stem, "sess-9");
        assert!(path.ends_with("sess-9.jsonl"));
        // Feeding the stem back as sessionId resolves the same file.
        let (path2, _) = cfg
            .prepare_session_file(&work, uuid::Uuid::new_v4())
            .unwrap();
        assert_eq!(path2, path);
        let _ = std::fs::remove_dir_all(&work);
    }

    #[test]
    fn session_file_io_failure_is_config_error() {
        let work = temp_workdir("blocked");
        // A regular file where the sessions dir must be created.
        std::fs::write(work.join(".paperclip-pi-sessions"), b"not a dir").unwrap();
        let cfg = parse_ok(json!({}));
        assert!(matches!(
            cfg.prepare_session_file(&work, uuid::Uuid::new_v4()),
            Err(AdapterError::Config(_))
        ));
        let _ = std::fs::remove_dir_all(&work);
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            PiConfig::parse(&json!({ "provider": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(PiConfig::parse(&json!({ "provider": "with space" })).is_err());
        assert!(PiConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(PiConfig::parse(&json!({ "model": 3 })).is_err());
        assert!(PiConfig::parse(&json!({ "thinking": "with space" })).is_err());
        assert!(PiConfig::parse(&json!({ "thinking": 2 })).is_err());
        let too_long = "a".repeat(65);
        assert!(PiConfig::parse(&json!({ "thinking": too_long })).is_err());
        assert!(PiConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(PiConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(PiConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(PiConfig::parse(&json!({ "command": 7 })).is_err());
        // Not-ported layer keys are ignored, never synthesized.
        let cfg = parse_ok(json!({
            "instructionsFilePath": "/tmp/x.md",
            "appendSystemPrompt": "tpl",
        }));
        assert!(
            !cfg.build_argv(Path::new(SESSION_PATH), "")
                .iter()
                .any(|a| a == "--append-system-prompt" || a == "--skill")
        );
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "pi");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(PiAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(PiAdapter::new(json!({})).unwrap().type_id(), "pi_local");
        assert!(PiAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_and_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--yolo"] }));
        assert!(off.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "args": ["--trust-workspace"] }));
        assert!(off_eq.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    #[test]
    fn parse_recorded_turn_end_accumulation_and_agent_end_complete() {
        // Recorded shapes from upstream parse.ts: input includes
        // cacheWrite; cost from usage.cost.total per turn.
        let mut p = PiParser::new(
            "pi".into(),
            PathBuf::from("/tmp/work"),
            Some("gpt-x".into()),
            Some("openai".into()),
            "run-stem".into(),
        );
        feed_all(
            &mut p,
            &[
                r#"{"type":"agent_start"}"#,
                r#"{"type":"turn_end","message":{"role":"assistant","content":"working","usage":{"input":100,"cacheRead":10,"cacheWrite":5,"output":20,"cost":{"total":0.01,"input":0.008,"output":0.002}}}}"#,
                r#"{"type":"turn_end","message":{"role":"assistant","content":"done","usage":{"input":50,"cacheRead":0,"cacheWrite":0,"output":30,"cost":{"total":0.02}}}}"#,
                r#"{"type":"agent_end","messages":[{"role":"assistant","content":"done"}]}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("run-stem"));
        assert_eq!(meta["adapterType"], json!("pi_local"));
        assert_eq!(meta["provider"], json!("openai"));
        assert_eq!(meta["model"], json!("gpt-x"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("pi"));
        assert_eq!(usage["inputTokens"], json!(155));
        assert_eq!(usage["outputTokens"], json!(50));
        assert_eq!(usage["cachedInputTokens"], json!(10));
        assert_eq!(usage["costUsd"], json!(0.03));
        assert_eq!(usage["amountSubCents"], json!(30_000_000));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_snake_case_usage_keys_and_missing_cost_unpriced() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"turn_end","message":{"role":"assistant","usage":{"input_tokens":7,"output_tokens":3,"cache_read_input_tokens":2}}}"#,
            ],
        );
        let out = p.finish();
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(7));
        assert_eq!(usage["outputTokens"], json!(3));
        assert_eq!(usage["cachedInputTokens"], json!(2));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        // No agent_end seen: incomplete.
        assert_eq!(usage["complete"], json!(false));
        assert!(out.meta.unwrap().get("provider").is_none());
    }

    #[test]
    fn parse_no_usage_no_usage_event_but_meta_stem_present() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"agent_end","messages":[{"role":"assistant","content":"hi"}]}"#],
        );
        let out = p.finish();
        assert!(out.usage.is_none());
        assert_eq!(out.meta.unwrap()["sessionId"], json!("run-stem"));
    }

    #[test]
    fn parse_terminal_error_envelopes_first_wins() {
        // stopReason=error inside turn_end.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"turn_end","message":{"role":"assistant","stopReason":"error","errorMessage":"provider down"}}"#,
            ],
        );
        assert_eq!(p.finish().error.as_deref(), Some("provider down"));

        // stopReason=error inside agent_end messages, default text.
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"agent_end","messages":[{"role":"assistant","stopReason":"error"}]}"#],
        );
        assert_eq!(
            p.finish().error.as_deref(),
            Some("Pi provider request failed.")
        );

        // First error wins across envelopes.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"message_end","message":{"role":"assistant","stopReason":"error","errorMessage":"first boom"}}"#,
                r#"{"type":"auto_retry_end","success":false,"finalError":"second boom"}"#,
            ],
        );
        assert_eq!(p.finish().error.as_deref(), Some("first boom"));
    }

    #[test]
    fn parse_auto_retry_end_failure_and_success() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"auto_retry_end","success":false,"finalError":"retries exhausted"}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("retries exhausted"));

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"auto_retry_end","success":true}"#]);
        assert_eq!(p.finish().error, None);

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"auto_retry_end","success":false}"#]);
        assert_eq!(
            p.finish().error.as_deref(),
            Some("Pi exhausted automatic retries without producing a response.")
        );
    }

    #[test]
    fn parse_garbage_only_no_usage_no_error() {
        let mut p = parser();
        feed_all(&mut p, &["not json", "", r#"{"type":"turn_start"}"#]);
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.usage.is_none());
        assert!(!out.final_text_seen);
    }
}
