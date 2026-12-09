//! Cursor CLI adapter (`cursor`, contract section 6).
//!
//! Legacy adapter: retained byte-identical so existing `cursor`
//! configurations keep executing; new configurations should use
//! `grok_local`. (Phase 6 contract section 4.6; marking only —
//! no behavior, argv, parsing, or probe change.)
//!
//! Spawns the Cursor `agent` CLI with `--output-format stream-json`
//! and parses its JSONL stream for session id, usage, cost, and
//! terminal errors through the shared [`super::cli_common`] runner.
//! The prompt travels on stdin only (never argv), and stdin is the
//! sole prompt channel. No shell is ever involved; every
//! config-derived value is one argv entry.

use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, as_object, get_secs, grace_from_secs,
    merged_config, resolve_binary,
};

use super::acp_engine::parse_engine;
use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, contains_token,
    get_bool, get_string_array, get_trimmed_string, meta_value, output_session_id, run_child,
    token_count, truncate_error, usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "cursor";
const DEFAULT_COMMAND: &str = "agent";

/// Parsed `cursor` config (contract sections 5 and 6).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction).
#[derive(Debug, Clone, PartialEq)]
struct CursorConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    mode: Option<String>,
    dangerously_skip_permissions: bool,
    session_id: Option<String>,
}

impl CursorConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "cursor")?;
        // No ACP spawn-table entry exists for this type (Phase 5
        // contract section 5.4): `engine: "acp"` (and any invalid
        // value) is a loud Config error, never silent CLI execution.
        let _ = parse_engine(&obj, TYPE_ID, false)?;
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
                Some(m)
            }
        };
        // Strict (contract section 6): upstream silently drops invalid
        // modes; Rust rejects anything but plan/ask.
        let mode = match get_trimmed_string(&obj, "mode")? {
            None => None,
            Some(m) if m == "plan" || m == "ask" => Some(m),
            Some(_) => {
                return Err(AdapterError::Config(
                    "mode must be \"plan\" or \"ask\"".into(),
                ));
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
            mode,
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
                "cursor adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Exact argv per contract section 6 (upstream `execute.ts:604`,
    /// Rust-gated): `--yolo` is emitted only under the bypass gate and
    /// only when neither operator list already carries it.
    fn build_argv(&self, cwd: &Path) -> Vec<String> {
        let mut argv: Vec<String> = vec![
            "-p".to_owned(),
            "--output-format".to_owned(),
            "stream-json".to_owned(),
            "--workspace".to_owned(),
            cwd.to_string_lossy().into_owned(),
        ];
        if let Some(session_id) = &self.session_id {
            argv.push("--resume".into());
            argv.push(session_id.clone());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(mode) = &self.mode {
            argv.push("--mode".into());
            argv.push(mode.clone());
        }
        if self.dangerously_skip_permissions
            && !contains_token(&self.args, "--yolo")
            && !contains_token(&self.extra_args, "--yolo")
        {
            argv.push("--yolo".into());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        argv
    }

    /// Vendor env additions (contract section 6): none.
    fn vendor_env(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

fn run_spec(
    cfg: &CursorConfig,
    command: String,
    cwd: PathBuf,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(&cwd),
        cwd,
        // Cursor prompt delivery is stdin only, never argv.
        stdin_bytes: Some(prompt.to_owned()),
        timeout,
        grace,
    }
}

/// Typed adapter for the Cursor CLI (`cursor`).
#[derive(Debug, Clone)]
pub struct CursorAdapter {
    config: Value,
}

impl CursorAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = CursorConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(CursorConfig, String, PathBuf), AdapterError> {
        let cfg = CursorConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for CursorAdapter {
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
        let vendor_env = cfg.vendor_env();
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &ctx.prompt,
            timeout,
            grace,
        );
        let parser = CursorParser::new(
            command,
            cwd,
            cfg.model.clone(),
            cfg.session_id.clone(),
            cfg.mode.clone(),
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
// Stream-json parser (contract section 6; upstream parse.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Error text extraction (upstream `asErrorText`): strings verbatim;
/// objects via `message`/`error`/`code`/`detail`, else JSON form.
fn error_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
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
            if !text.trim().is_empty() {
                return text;
            }
        }
    }
    String::new()
}

/// First valid u64 token count among fallback key names.
fn tok_first(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| obj.get(*k).and_then(token_count))
}

/// First finite, non-negative cost among `keys` (upstream `addCost`
/// accepts only finite `>= 0` numbers).
fn cost_first(obj: &Map<String, Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_f64))
        .filter(|c| c.is_finite() && *c >= 0.0)
}

/// Whether an assistant `message` value carries any text (upstream
/// `collectAssistantText` presence).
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

struct CursorParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    configured_mode: Option<String>,
    session_id: Option<String>,
    final_text_seen: bool,
    saw_result: bool,
    error: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    usage_seen: bool,
    cost_total: f64,
    cost_seen: bool,
}

impl CursorParser {
    fn new(
        command: String,
        cwd: PathBuf,
        configured_model: Option<String>,
        configured_session: Option<String>,
        configured_mode: Option<String>,
    ) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            configured_session,
            configured_mode,
            session_id: None,
            final_text_seen: false,
            saw_result: false,
            error: None,
            input_tokens: 0,
            output_tokens: 0,
            cached_input_tokens: 0,
            usage_seen: false,
            cost_total: 0.0,
            cost_seen: false,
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
        if self.error.is_none() && !text.trim().is_empty() {
            // Bound at store time (finish truncates again, idempotently).
            self.error = Some(truncate_error(&text));
        }
    }

    fn add_cost(&mut self, cost: Option<f64>) {
        if let Some(c) = cost {
            self.cost_total += c;
            self.cost_seen = true;
        }
    }

    /// Accumulate one usage object (contract section 6 result keys).
    fn record_result_usage(&mut self, usage: &Map<String, Value>) {
        let input = tok_first(usage, &["input_tokens", "inputTokens"]);
        let output = tok_first(usage, &["output_tokens", "outputTokens"]);
        let cached = tok_first(
            usage,
            &[
                "cached_input_tokens",
                "cachedInputTokens",
                "cache_read_input_tokens",
            ],
        );
        if input.is_some() || output.is_some() || cached.is_some() {
            self.usage_seen = true;
        }
        self.input_tokens = self.input_tokens.saturating_add(input.unwrap_or(0));
        self.output_tokens = self.output_tokens.saturating_add(output.unwrap_or(0));
        self.cached_input_tokens = self.cached_input_tokens.saturating_add(cached.unwrap_or(0));
    }

    /// Legacy `step_finish` accounting (upstream `parse.ts:175`):
    /// `part.tokens.{input,output}`, `part.tokens.cache.{read,write}`
    /// (write folds into input, upstream `:99`), and `part.cost`.
    fn record_step_finish(&mut self, event: &Map<String, Value>) {
        let part = event.get("part").and_then(Value::as_object);
        let tokens = part
            .and_then(|p| p.get("tokens").and_then(Value::as_object))
            .or_else(|| event.get("tokens").and_then(Value::as_object));
        if let Some(tokens) = tokens {
            let cache = tokens.get("cache").and_then(Value::as_object);
            let input = tok_first(tokens, &["input", "input_tokens", "inputTokens"]);
            let output = tok_first(tokens, &["output", "output_tokens", "outputTokens"]);
            let cache_read = cache.and_then(|c| tok_first(c, &["read", "cache_read_input_tokens"]));
            let cache_write =
                cache.and_then(|c| tok_first(c, &["write", "cache_creation_input_tokens"]));
            if input.is_some() || output.is_some() || cache_read.is_some() || cache_write.is_some()
            {
                self.usage_seen = true;
            }
            self.input_tokens = self
                .input_tokens
                .saturating_add(input.unwrap_or(0))
                .saturating_add(cache_write.unwrap_or(0));
            self.output_tokens = self.output_tokens.saturating_add(output.unwrap_or(0));
            self.cached_input_tokens = self
                .cached_input_tokens
                .saturating_add(cache_read.unwrap_or(0));
        } else if let Some(usage) = event.get("usage").and_then(Value::as_object) {
            self.record_result_usage(usage);
        }
        let cost = part
            .and_then(|p| cost_first(p, &["cost", "total_cost_usd", "cost_usd"]))
            .or_else(|| cost_first(event, &["cost", "total_cost_usd", "cost_usd"]));
        self.add_cost(cost);
    }
}

impl LineParser for CursorParser {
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
                if has_message_text(event.get("message")) {
                    self.final_text_seen = true;
                }
            }
            "result" => {
                self.saw_result = true;
                if let Some(usage) = event.get("usage").and_then(Value::as_object) {
                    self.record_result_usage(usage);
                }
                let cost = cost_first(event, &["total_cost_usd", "cost_usd", "cost"]);
                self.add_cost(cost);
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
            "error" => {
                let text = first_error_text(event, &["error", "message", "detail"]);
                self.set_error(text);
            }
            "step_finish" => {
                self.record_step_finish(event);
            }
            // `assistant`/`system` (and every other type) are log-only:
            // the substrate already emits them (contract section 6).
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let has_usage = self.usage_seen || self.cost_seen;
        let usage = has_usage.then(|| {
            usage_value(&UsageFields {
                provider: "cursor".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.input_tokens),
                output_tokens: Some(self.output_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                cost_usd: self.cost_seen.then_some(self.cost_total),
                complete: self.saw_result,
                ..Default::default()
            })
        });
        let mut extras: Vec<(String, Value)> = Vec::new();
        if let Some(mode) = &self.configured_mode {
            extras.push(("mode".into(), json!(mode)));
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

    fn parse_ok(value: Value) -> CursorConfig {
        CursorConfig::parse(&value).unwrap()
    }

    fn parser() -> CursorParser {
        CursorParser::new("agent".into(), PathBuf::from("/tmp/work"), None, None, None)
    }

    fn feed_all(p: &mut CursorParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    // --- argv / stdin / env construction ---

    #[test]
    fn argv_default_config_workspace_only() {
        let cfg = parse_ok(json!({}));
        assert_eq!(
            cfg.build_argv(&PathBuf::from("/tmp/work")),
            strings(&[
                "-p",
                "--output-format",
                "stream-json",
                "--workspace",
                "/tmp/work"
            ])
        );
        assert!(cfg.vendor_env().is_empty());
    }

    #[test]
    fn argv_fully_loaded_exact_order_and_stdin_prompt() {
        let cfg = parse_ok(json!({
            "model": "gpt-5.6-sol",
            "mode": "plan",
            "sessionId": "sess-1",
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--force"],
        }));
        let spec = run_spec(
            &cfg,
            "agent".into(),
            PathBuf::from("/tmp/work"),
            "SECRET PROMPT TEXT",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes.as_deref(), Some("SECRET PROMPT TEXT"));
        assert_eq!(
            spec.argv,
            strings(&[
                "-p",
                "--output-format",
                "stream-json",
                "--workspace",
                "/tmp/work",
                "--resume",
                "sess-1",
                "--model",
                "gpt-5.6-sol",
                "--mode",
                "plan",
                "--yolo",
                "--force",
            ])
        );
        // Prompt never appears in argv.
        assert!(!spec.argv.iter().any(|a| a.contains("SECRET PROMPT")));
    }

    #[test]
    fn argv_gate_off_omits_yolo_and_yolo_deduped_when_gate_on() {
        let off = parse_ok(json!({ "mode": "ask" }));
        assert!(
            !off.build_argv(&PathBuf::from("/tmp/work"))
                .contains(&"--yolo".to_string())
        );
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        let argv = on.build_argv(&PathBuf::from("/tmp/work"));
        assert_eq!(argv.iter().filter(|a| *a == "--yolo").count(), 1);
        let on_args = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "args": ["--yolo"],
        }));
        let argv = on_args.build_argv(&PathBuf::from("/tmp/work"));
        assert_eq!(argv.iter().filter(|a| *a == "--yolo").count(), 1);
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            CursorConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(CursorConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(CursorConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(CursorConfig::parse(&json!({ "mode": "edit" })).is_err());
        assert!(CursorConfig::parse(&json!({ "mode": 7 })).is_err());
        assert!(CursorConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(CursorConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(CursorConfig::parse(&json!({ "command": 7 })).is_err());
        // Empty/blank mode is unset; plan/ask accepted verbatim.
        assert_eq!(parse_ok(json!({ "mode": "  " })).mode, None);
        assert_eq!(
            parse_ok(json!({ "mode": "ask" })).mode.as_deref(),
            Some("ask")
        );
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "agent");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(CursorAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(CursorAdapter::new(json!({})).unwrap().type_id(), "cursor");
        assert!(CursorAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_yolo_and_trust_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--yolo"] }));
        assert!(off.check_denylist().is_err());
        let off_trust = parse_ok(json!({ "args": ["--trust-workspace"] }));
        assert!(off_trust.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "extraArgs": ["--yolo=1"] }));
        assert!(off_eq.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_recorded_result_usage_cost_and_session() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"system","subtype":"init","session_id":"sess-9"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"text","text":"hello"}]}}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"hello","usage":{"input_tokens":100,"output_tokens":20,"cached_input_tokens":30},"total_cost_usd":0.42}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-9"));
        assert_eq!(meta["adapterType"], json!("cursor"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("cursor"));
        assert_eq!(usage["inputTokens"], json!(100));
        assert_eq!(usage["outputTokens"], json!(20));
        assert_eq!(usage["cachedInputTokens"], json!(30));
        assert_eq!(usage["costUsd"], json!(0.42));
        assert_eq!(usage["amountSubCents"], json!(420_000_000));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_camel_case_usage_and_first_session_wins() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"assistant","sessionId":"sess-first","message":"hi"}"#,
                r#"{"type":"result","session_id":"sess-second","usage":{"inputTokens":5,"outputTokens":2,"cache_read_input_tokens":1},"cost_usd":0.01}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.meta.unwrap()["sessionId"], json!("sess-first"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(5));
        assert_eq!(usage["cachedInputTokens"], json!(1));
        assert_eq!(usage["costUsd"], json!(0.01));
    }

    #[test]
    fn parse_step_finish_legacy_tokens_cache_and_cost() {
        // Upstream parse.ts:175 shape: part.tokens + part.tokens.cache.
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"step_finish","part":{"tokens":{"input":40,"output":8,"cache":{"read":10,"write":3}},"cost":0.07}}"#,
            ],
        );
        let out = p.finish();
        let usage = out.usage.unwrap();
        // Cache write folds into input (upstream parse.ts:99).
        assert_eq!(usage["inputTokens"], json!(43));
        assert_eq!(usage["outputTokens"], json!(8));
        assert_eq!(usage["cachedInputTokens"], json!(10));
        assert_eq!(usage["costUsd"], json!(0.07));
        // No result event: usage incomplete.
        assert_eq!(usage["complete"], json!(false));
    }

    #[test]
    fn parse_result_error_and_error_event_and_system_log_only() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","is_error":true,"error":{"message":"nested boom"}}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("nested boom"));

        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","subtype":"error","result":"plain failure"}"#],
        );
        assert_eq!(p.finish().error.as_deref(), Some("plain failure"));

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"error","error":"kaput"}"#]);
        assert_eq!(p.finish().error.as_deref(), Some("kaput"));

        // System events are log-only per contract section 6.
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"system","subtype":"error","error":"sys boom"}"#],
        );
        assert_eq!(p.finish().error, None);
    }

    #[test]
    fn parse_no_usage_without_result_or_step_and_meta_mode_extra() {
        let mut p = CursorParser::new(
            "agent".into(),
            PathBuf::from("/tmp/work"),
            Some("gpt-5.6-sol".into()),
            Some("sess-cfg".into()),
            Some("plan".into()),
        );
        feed_all(&mut p, &[r#"{"type":"assistant","message":{"text":"hi"}}"#]);
        let out = p.finish();
        assert!(out.usage.is_none());
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-cfg"));
        assert_eq!(meta["model"], json!("gpt-5.6-sol"));
        assert_eq!(meta["mode"], json!("plan"));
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
        let error = p.finish().error.unwrap();
        assert_eq!(error.chars().count(), 500);
    }
}
