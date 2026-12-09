//! Grok CLI adapter (`grok_local`, contract section 7).
//!
//! Spawns the Grok CLI with `--output-format streaming-json` and
//! parses its stream for session id, usage, cost, and terminal
//! errors through the shared [`super::cli_common`] runner. This is
//! one of the argv-prompt vendors (contract section 2 rule 4): the
//! prompt travels as the single argv element after `--single`
//! (visible in the process table, exactly as upstream
//! `execute.ts:588`), and stdin is piped closed empty. No shell is
//! ever involved; every config-derived value is one argv entry.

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

const TYPE_ID: &str = "grok_local";
const DEFAULT_COMMAND: &str = "grok";
/// Default model sentinel: `grok-build` (case-sensitive,
/// upstream `grok-local/src/index.ts:4`) omits `--model`.
const DEFAULT_MODEL: &str = "grok-build";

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

/// Parsed `grok_local` config (contract sections 5 and 7).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction). `model` is the explicit non-`grok-build` model only.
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
}

impl GrokConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "grok")?;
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
            Some(m) if m == DEFAULT_MODEL => None,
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
            Some(p) if valid_token(&p, 128) => Some(p),
            Some(_) => {
                return Err(AdapterError::Config(
                    "permissionMode has invalid format".into(),
                ));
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
        })
    }

    fn check_denylist(&self) -> Result<(), AdapterError> {
        check_bypass_denylist(
            &self.args,
            &self.extra_args,
            self.dangerously_skip_permissions,
            false,
        )?;
        // Contract section 5.3 adds `--always-approve` to the shared
        // denylist (adapters-core lane); until that lands, enforce
        // the same rule here with the same error shape (list+index,
        // never the token value) so the gate cannot be evaded.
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

    /// Exact argv per contract section 7 (upstream `execute.ts:572`,
    /// Rust-gated), left to right. Both operator lists are appended
    /// (documented divergence from upstream's mutually-exclusive pick).
    fn build_argv(&self, cwd: &Path, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = vec![
            "--cwd".to_owned(),
            cwd.to_string_lossy().into_owned(),
            "--output-format".to_owned(),
            "streaming-json".to_owned(),
        ];
        if let Some(session_id) = &self.session_id {
            argv.push("--resume".into());
            argv.push(session_id.clone());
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
        if !prompt.is_empty() {
            argv.push("--single".into());
            argv.push(prompt.to_owned());
        }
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
        let parser = GrokParser::new(command, cwd, cfg.model.clone(), cfg.session_id.clone());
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
// Streaming-json parser (contract section 7; upstream parse.ts)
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

struct GrokParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    session_id: Option<String>,
    request_id: Option<String>,
    stop_reason: Option<String>,
    end_seen: bool,
    final_text_seen: bool,
    error: Option<String>,
    input_tokens: u64,
    output_tokens: u64,
    cached_input_tokens: u64,
    cost_usd: Option<f64>,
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
            end_seen: false,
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
            // Bound at store time (finish truncates again, idempotently).
            self.error = Some(truncate_error(&text));
        }
    }

    /// The `end` event is the only accounting source (upstream
    /// `parse.ts:66`): values replace prior ones, last `end` wins. A
    /// missing/invalid field keeps the prior value (upstream
    /// `asNumber` fallback), except cost, which only a finite number
    /// replaces.
    fn record_end(&mut self, event: &Map<String, Value>) {
        self.end_seen = true;
        if let Some(raw) = event.get("sessionId").and_then(Value::as_str)
            && let Some(valid) = output_session_id(raw)
        {
            self.session_id = Some(valid);
        }
        if let Some(raw) = event.get("requestId").and_then(Value::as_str)
            && let Some(valid) = output_session_id(raw)
        {
            self.request_id = Some(valid);
        }
        let stop = str_field(event, "stopReason").trim();
        if valid_token(stop, 64) {
            self.stop_reason = Some(stop.to_owned());
        }
        if let Some(usage) = event.get("usage").and_then(Value::as_object) {
            if let Some(v) = usage.get("input_tokens").and_then(token_count) {
                self.input_tokens = v;
            }
            if let Some(v) = usage.get("output_tokens").and_then(token_count) {
                self.output_tokens = v;
            }
            if let Some(v) = usage.get("cache_read_input_tokens").and_then(token_count) {
                self.cached_input_tokens = v;
            }
        }
        if let Some(cost) = event
            .get("total_cost_usd")
            .and_then(Value::as_f64)
            .filter(|c| c.is_finite())
        {
            self.cost_usd = Some(cost);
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
        match str_field(event, "type").trim() {
            // `thought` is log-only; `text` additionally marks final
            // text seen. Accounting lives solely on `end`.
            "thought" => {}
            "text" => {
                if !str_field(event, "data").trim().is_empty() {
                    self.final_text_seen = true;
                }
            }
            "end" => self.record_end(event),
            "error" => {
                let text = first_error_text(event, &["error", "message", "detail", "data"]);
                self.set_error(text);
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let usage = self.end_seen.then(|| {
            usage_value(&UsageFields {
                provider: "grok".into(),
                model: self.configured_model.clone(),
                input_tokens: Some(self.input_tokens),
                output_tokens: Some(self.output_tokens),
                cached_input_tokens: Some(self.cached_input_tokens),
                cost_usd: self.cost_usd,
                complete: self.end_seen && self.error.is_none(),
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
                "streaming-json",
                "--disable-web-search",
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
                "streaming-json",
                "--resume",
                "sess-1",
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
                "--single",
                "SECRET PROMPT TEXT",
            ])
        );
    }

    #[test]
    fn argv_both_operator_lists_appended_and_empty_prompt_omits_single() {
        let cfg = parse_ok(json!({
            "args": ["--from-args"],
            "extraArgs": ["--from-extra"],
            "disableWebSearch": false,
        }));
        let argv = cfg.build_argv(&PathBuf::from("/tmp/work"), "");
        assert!(argv.contains(&"--from-args".to_string()));
        assert!(argv.contains(&"--from-extra".to_string()));
        assert!(!argv.iter().any(|a| a == "--single"));
        assert!(!argv.contains(&"--disable-web-search".to_string()));
    }

    #[test]
    fn argv_grok_build_sentinel_omits_model_gate_off_omits_approve() {
        let cfg = parse_ok(json!({ "model": "grok-build" }));
        assert_eq!(cfg.model, None);
        let argv = cfg.build_argv(&PathBuf::from("/tmp/work"), "hi");
        assert!(!argv.iter().any(|a| a == "--model"));
        assert!(!argv.iter().any(|a| a == "--always-approve"));
        // Omitted prompt pair when prompt is empty.
        assert!(
            !cfg.build_argv(&PathBuf::from("/tmp/work"), "")
                .iter()
                .any(|a| a == "--single")
        );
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
        // Sentinel is case-sensitive: "Grok-Build" is a real model.
        assert_eq!(
            parse_ok(json!({ "model": "Grok-Build" })).model.as_deref(),
            Some("Grok-Build")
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

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_recorded_end_usage_cost_session_and_meta_extras() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"thought","data":"planning"}"#,
                r#"{"type":"text","data":"hello"}"#,
                r#"{"type":"end","sessionId":"sess-7","requestId":"req-3","stopReason":"end_turn","usage":{"input_tokens":120,"output_tokens":25,"cache_read_input_tokens":40},"total_cost_usd":0.09}"#,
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
    fn parse_last_end_replaces_accounting_not_accumulates() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"end","sessionId":"sess-1","usage":{"input_tokens":10,"output_tokens":3,"cache_read_input_tokens":2},"total_cost_usd":0.5}"#,
                r#"{"type":"end","sessionId":"sess-2","usage":{"input_tokens":99,"output_tokens":7,"cache_read_input_tokens":1},"total_cost_usd":0.25}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.meta.unwrap()["sessionId"], json!("sess-2"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(99));
        assert_eq!(usage["outputTokens"], json!(7));
        assert_eq!(usage["cachedInputTokens"], json!(1));
        assert_eq!(usage["costUsd"], json!(0.25));
    }

    #[test]
    fn parse_no_end_no_usage_and_error_makes_incomplete() {
        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"text","data":"hi"}"#]);
        assert!(p.finish().usage.is_none());

        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"end","sessionId":"sess-1","usage":{"input_tokens":5,"output_tokens":1}}"#,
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
                r#"{"type":"end","sessionId":"sess-1","requestId":"bad id!","stopReason":"not a reason!!"}"#,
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
