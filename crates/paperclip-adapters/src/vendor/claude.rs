//! Claude Code CLI adapter (`claude_local`, contract section 6.1).
//!
//! Spawns the Claude CLI with stream-json output, delivers the prompt
//! on stdin, and parses the JSONL stream for session id, usage, cost,
//! and terminal errors through the shared [`super::cli_common`] runner.
//! No shell is ever involved: prompt, model, and session values are
//! single argv entries or stdin bytes only.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, RUN_TOKEN_ENV, ToolServer, as_object,
    get_secs, grace_from_secs, merged_config, resolve_binary,
};

use super::acp_engine::{
    Engine, parse_acp_cancel_grace, parse_acp_command, parse_engine, resolve_builtin,
    split_custom_command,
};
use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, contains_token,
    get_bool, get_string_array, get_trimmed_string, meta_value, output_session_id, run_child,
    token_count, truncate_error, usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "claude_local";
const DEFAULT_COMMAND: &str = "claude";
const BYPASS_FLAG: &str = "--dangerously-skip-permissions";
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
/// Whose key it uses, as Claude says it, when that is one that is paid by use.
/// It says "none" for a plan, but also for other ways to sign in.
const KEYS: [&str; 3] = ["ANTHROPIC_API_KEY", "apiKeyHelper", "/login managed key"];
/// More models than this in one run are booked as one.
const MOST_MODELS: usize = 50;

/// Parsed `claude_local` config (contract sections 5 and 6.1). `command`
/// is `None` when the key is absent (the vendor default applies) and
/// `Some("")` when present but empty (an error at execute time, allowed
/// at construction time like `ProcessAdapter::with_type_id`).
#[derive(Debug, Clone, PartialEq)]
struct ClaudeConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    effort: Option<String>,
    chrome: bool,
    max_turns_per_run: u64,
    managed_ai_connection: bool,
    dangerously_skip_permissions: bool,
    session_id: Option<String>,
    /// What the server gives a run, and no setting.
    skills: Option<PathBuf>,
    tools: Vec<ToolServer>,
    engine: Engine,
    acp_command: Option<String>,
    acp_cancel_grace_sec: Option<f64>,
}

impl ClaudeConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "claude")?;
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
        let model = get_trimmed_string(&obj, "model")?;
        if let Some(m) = &model {
            validate_model(m)?;
        }
        let session_id = get_trimmed_string(&obj, "sessionId")?;
        if let Some(s) = &session_id {
            validate_session_id(s)?;
        }
        let effort = match get_trimmed_string(&obj, "effort")? {
            None => None,
            Some(e) if EFFORTS.contains(&e.as_str()) => Some(e),
            Some(e) => {
                return Err(AdapterError::Config(format!(
                    "effort {e:?} must be one of low, medium, high, xhigh, max"
                )));
            }
        };
        let max_turns_per_run = match obj.get("maxTurnsPerRun") {
            None | Some(Value::Null) => 0,
            Some(v) => {
                let f = v.as_f64().ok_or_else(|| {
                    AdapterError::Config("maxTurnsPerRun must be a number".into())
                })?;
                if !f.is_finite() || f.fract() != 0.0 || f < 0.0 || f > 9_007_199_254_740_992.0 {
                    return Err(AdapterError::Config(
                        "maxTurnsPerRun must be a finite integer >= 0".into(),
                    ));
                }
                f as u64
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
            effort,
            chrome: get_bool(&obj, "chrome", false)?,
            max_turns_per_run,
            managed_ai_connection: get_bool(&obj, "managedAiConnection", false)?,
            dangerously_skip_permissions: get_bool(&obj, "dangerouslySkipPermissions", false)?,
            engine,
            acp_command,
            acp_cancel_grace_sec,
            session_id,
            skills: None,
            tools: Vec::new(),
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
                "claude adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Exact argv per contract section 6.1 (upstream `execute.ts:883`
    /// minus the instructions file, which is not ported).
    /// The prompt is never part of argv; it travels on stdin.
    fn build_argv(&self) -> Vec<String> {
        let mut argv: Vec<String> = ["--print", "--output-format", "stream-json", "--verbose"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if self.managed_ai_connection {
            argv.push("--setting-sources".into());
            argv.push("user".into());
        }
        if let Some(session_id) = &self.session_id {
            argv.push("--resume".into());
            argv.push(session_id.clone());
        }
        if self.dangerously_skip_permissions
            && !contains_token(&self.args, BYPASS_FLAG)
            && !contains_token(&self.extra_args, BYPASS_FLAG)
        {
            argv.push(BYPASS_FLAG.into());
        }
        if self.chrome {
            argv.push("--chrome".into());
        }
        if let Some(model) = &self.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(effort) = &self.effort {
            argv.push("--effort".into());
            argv.push(effort.clone());
        }
        if self.max_turns_per_run > 0 {
            argv.push("--max-turns".into());
            argv.push(self.max_turns_per_run.to_string());
        }
        if !self.tools.is_empty() {
            // The program puts the token in, and no other server than those
            // named here is there for a run.
            let authorization = format!("Bearer ${{{RUN_TOKEN_ENV}}}");
            let servers: serde_json::Map<String, Value> = (self.tools.iter())
                .map(|tools| {
                    let server = json!({
                        "type": "http",
                        "url": tools.url,
                        "headers": { "Authorization": authorization },
                    });
                    (tools.name.to_owned(), server)
                })
                .collect();
            argv.push("--mcp-config".into());
            argv.push(json!({ "mcpServers": servers }).to_string());
            argv.push("--strict-mcp-config".into());
            // Nobody is there to allow them, and they do no more than the run
            // may do with its token anyway. Others in the settings are added.
            let names = (self.tools.iter()).map(|tools| format!("mcp__{}", tools.name));
            let names: Vec<_> = names.collect();
            argv.push(format!("--allowedTools={}", names.join(",")));
        }
        if let Some(skills) = &self.skills {
            // One word, as the flag takes all words up to the next one.
            argv.push(format!("--add-dir={}", skills.display()));
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        argv
    }
}

fn run_spec(
    cfg: &ClaudeConfig,
    command: String,
    cwd: PathBuf,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command,
        argv: cfg.build_argv(),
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

/// Typed adapter for the Claude Code CLI (`claude_local`).
#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    config: Value,
}

impl ClaudeAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = ClaudeConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(ClaudeConfig, String, PathBuf), AdapterError> {
        let mut cfg = ClaudeConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.skills = ctx.skills.clone();
        cfg.tools = ctx.tools.clone();
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for ClaudeAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = ClaudeConfig::parse(&merged_config(&self.config, &ctx.config))?;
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
        let cfg = ClaudeConfig::parse(&merged)?;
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
        let spec = run_spec(
            &cfg,
            command.clone(),
            cwd.clone(),
            &ctx.prompt,
            timeout,
            grace,
        );
        let parser = ClaudeParser::new(command, cwd, cfg.model.clone(), cfg.session_id.clone());
        let run = run_child(ctx, spec, &[], events.clone(), parser).await?;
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

fn tok(obj: &Map<String, Value>, key: &str) -> u64 {
    obj.get(key).and_then(token_count).unwrap_or(0)
}

/// A model id from vendor output is only used when it passes the same
/// charset validation as configured models; anything else is ignored.
fn output_model(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else if validate_model(trimmed).is_ok() {
        Some(trimmed.to_owned())
    } else {
        None
    }
}

fn capture_session(slot: &mut Option<String>, obj: &Map<String, Value>) {
    if let Some(raw) = obj.get("session_id").and_then(Value::as_str)
        && let Some(valid) = output_session_id(raw)
    {
        *slot = Some(valid);
    }
}

/// Error messages from a terminal result's `errors[]` (upstream
/// `extractClaudeErrorMessages`): strings verbatim, objects via
/// `message`/`error`/`code`, otherwise the JSON form.
fn error_messages(obj: &Map<String, Value>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(Value::Array(items)) = obj.get("errors") {
        for item in items {
            match item {
                Value::String(s) => {
                    let t = s.trim();
                    if !t.is_empty() {
                        // Only the first entry can surface (as the
                        // 500-char-truncated detail), so bound copies
                        // to a 500-char prefix at extraction.
                        out.push(t.chars().take(500).collect());
                    }
                }
                Value::Object(entry) => {
                    let msg = ["message", "error", "code"]
                        .iter()
                        .map(|k| str_field(entry, k).trim())
                        .find(|m| !m.is_empty());
                    match msg {
                        Some(m) => out.push(m.chars().take(500).collect()),
                        None => {
                            if let Ok(rendered) = serde_json::to_string(item) {
                                out.push(rendered.chars().take(500).collect());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    out
}

/// Terminal-result failure detection (upstream
/// `claudeResultIndicatesAuthFailure` conditions plus the human-readable
/// `describeClaudeFailure` message shape).
fn result_error(obj: &Map<String, Value>) -> Option<String> {
    let is_error = obj.get("is_error") == Some(&Value::Bool(true));
    let subtype_raw = str_field(obj, "subtype").trim().to_owned();
    let subtype = subtype_raw.to_ascii_lowercase();
    let auth_status = ["api_error_status", "error_status"].iter().any(|k| {
        obj.get(*k)
            .and_then(Value::as_i64)
            .is_some_and(|n| n == 401 || n == 403)
    });
    let error_field = str_field(obj, "error").trim();
    let errors = error_messages(obj);
    if !is_error
        && !subtype.starts_with("error")
        && !auth_status
        && error_field.is_empty()
        && errors.is_empty()
    {
        return None;
    }
    // The settled error is truncated to 500 chars below, so the
    // detail only ever needs a 500-char prefix of its source; copying
    // a large `result` payload whole would retain it transiently for
    // no observable gain. A pure prefix cap keeps the settled error
    // byte-identical.
    let detail = {
        let result_text = str_field(obj, "result").trim();
        if !result_text.is_empty() {
            result_text.chars().take(500).collect::<String>()
        } else if let Some(first) = errors.first() {
            first.clone()
        } else {
            error_field.chars().take(500).collect()
        }
    };
    let mut parts = vec!["Claude run failed".to_owned()];
    if !subtype_raw.is_empty() {
        parts.push(format!("subtype={subtype_raw}"));
    }
    if !detail.is_empty() {
        parts.push(detail);
    }
    Some(truncate_error(&parts.join(": ")))
}

/// Sum a `modelUsage` ledger (upstream `claudeModelUsageTotals`):
/// `(input, cached, output, summed_cost_if_all_priced, entry_count)`.
/// Returns `None` when no non-empty entry is present.
fn model_usage_totals(obj: &Map<String, Value>) -> Option<(u64, u64, u64, Option<f64>, usize)> {
    let Some(Value::Object(by_model)) = obj.get("modelUsage") else {
        return None;
    };
    let mut totals = (0u64, 0u64, 0u64);
    let mut cost_sum = 0.0f64;
    let mut all_priced = !by_model.is_empty();
    let mut saw_entry = false;
    for entry in by_model.values() {
        let Some(entry) = entry.as_object() else {
            all_priced = false;
            continue;
        };
        if entry.is_empty() {
            continue;
        }
        saw_entry = true;
        totals.0 += tok(entry, "inputTokens") + tok(entry, "cacheCreationInputTokens");
        totals.1 += tok(entry, "cacheReadInputTokens");
        totals.2 += tok(entry, "outputTokens");
        match entry.get("costUSD").and_then(Value::as_f64) {
            Some(c) if c.is_finite() && c >= 0.0 => cost_sum += c,
            _ => all_priced = false,
        }
    }
    if !saw_entry {
        return None;
    }
    Some((
        totals.0,
        totals.1,
        totals.2,
        if all_priced { Some(cost_sum) } else { None },
        by_model.len(),
    ))
}

/// Tokens and price of each model, when there are several and all have a price
/// (TS `claudeModelReceipts`).
fn usage_by_model(event: &Map<String, Value>) -> Option<Value> {
    let by_model = event.get("modelUsage")?.as_object()?;
    if !(2..=MOST_MODELS).contains(&by_model.len()) {
        return None;
    }
    let mut receipts = Vec::new();
    for (model, entry) in by_model {
        let entry = entry.as_object()?;
        let cost = entry.get("costUSD")?.as_f64()?;
        if !cost.is_finite() || cost < 0.0 || validate_model(model).is_err() {
            return None;
        }
        receipts.push(json!({
            "model": model,
            "usage": {
                "inputTokens": tok(entry, "inputTokens") + tok(entry, "cacheCreationInputTokens"),
                "cachedInputTokens": tok(entry, "cacheReadInputTokens"),
                "outputTokens": tok(entry, "outputTokens"),
            },
            "costUsd": cost,
        }));
    }
    Some(Value::Array(receipts))
}

/// Scalars extracted from a terminal `result` event at feed time.
/// The parser must not retain the whole event `Value`: its `result`
/// text (and any other bulk fields) can be arbitrarily large, while
/// finish-time only ever reads cost, usage totals, and the error.
#[derive(Debug, Clone, PartialEq)]
struct FinalResultSummary {
    total_cost_usd: Option<f64>,
    /// `(input, cached, output, summed_cost_if_all_priced, entry_count)`
    /// from `modelUsage`, when a non-empty entry was present.
    model_totals: Option<(u64, u64, u64, Option<f64>, usize)>,
    /// `(input, cached, output)` from the result's `usage` object,
    /// present iff that object was present.
    usage_tokens: Option<(u64, u64, u64)>,
    /// What each model of several cost, when all of them say it.
    by_model: Option<Value>,
    error: Option<String>,
}

impl FinalResultSummary {
    fn from_event(event: &Map<String, Value>) -> Self {
        Self {
            total_cost_usd: event
                .get("total_cost_usd")
                .and_then(Value::as_f64)
                .filter(|c| c.is_finite()),
            model_totals: model_usage_totals(event),
            by_model: usage_by_model(event),
            usage_tokens: event.get("usage").and_then(Value::as_object).map(|usage| {
                (
                    tok(usage, "input_tokens") + tok(usage, "cache_creation_input_tokens"),
                    tok(usage, "cache_read_input_tokens"),
                    tok(usage, "output_tokens"),
                )
            }),
            error: result_error(event),
        }
    }
}

struct ClaudeParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    configured_session: Option<String>,
    session_id: Option<String>,
    init_model: Option<String>,
    key_source: Option<&'static str>,
    /// Per `message.id` max usage `(input, cached, output, written)`, where what
    /// was written to the cache is part of the input (upstream
    /// dedupes repeated assistant events for the same message by max).
    message_usage: HashMap<String, (u64, u64, u64, u64)>,
    observed: (u64, u64, u64, u64),
    /// Which models those messages are of: helpers can have another.
    models: BTreeSet<String>,
    anonymous: u64,
    final_result: Option<FinalResultSummary>,
    final_text_seen: bool,
}

impl ClaudeParser {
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
            init_model: None,
            key_source: None,
            message_usage: HashMap::new(),
            observed: (0, 0, 0, 0),
            models: BTreeSet::new(),
            anonymous: 0,
            final_result: None,
            final_text_seen: false,
        }
    }

    fn usage_model(&self) -> Option<String> {
        self.init_model
            .clone()
            .or_else(|| self.configured_model.clone())
    }
}

impl LineParser for ClaudeParser {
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
        match str_field(event, "type") {
            "system" if str_field(event, "subtype") == "init" => {
                capture_session(&mut self.session_id, event);
                if let Some(m) = output_model(str_field(event, "model")) {
                    self.init_model = Some(m);
                }
                let source = str_field(event, "apiKeySource");
                if let Some(key) = KEYS.into_iter().find(|key| *key == source) {
                    self.key_source = Some(key);
                }
            }
            "assistant" => {
                capture_session(&mut self.session_id, event);
                let Some(message) = event.get("message").and_then(Value::as_object) else {
                    return;
                };
                if let Some(usage) = message.get("usage").and_then(Value::as_object)
                    && !usage.is_empty()
                {
                    let next = (
                        tok(usage, "input_tokens") + tok(usage, "cache_creation_input_tokens"),
                        tok(usage, "cache_read_input_tokens"),
                        tok(usage, "output_tokens"),
                        tok(usage, "cache_creation_input_tokens"),
                    );
                    if next != (0, 0, 0, 0)
                        && let Some(model) = output_model(str_field(message, "model"))
                    {
                        self.models.insert(model);
                    }
                    let id = {
                        let raw = str_field(message, "id").trim();
                        if raw.is_empty() {
                            let key = format!("anonymous:{}", self.anonymous);
                            self.anonymous += 1;
                            key
                        } else {
                            raw.to_owned()
                        }
                    };
                    let prev = self.message_usage.get(&id).copied().unwrap_or_default();
                    let merged = (
                        prev.0.max(next.0),
                        prev.1.max(next.1),
                        prev.2.max(next.2),
                        prev.3.max(next.3),
                    );
                    self.observed.0 += merged.0.saturating_sub(prev.0);
                    self.observed.1 += merged.1.saturating_sub(prev.1);
                    self.observed.2 += merged.2.saturating_sub(prev.2);
                    self.observed.3 += merged.3.saturating_sub(prev.3);
                    self.message_usage.insert(id, merged);
                }
                if let Some(Value::Array(content)) = message.get("content") {
                    for block in content {
                        let Some(block) = block.as_object() else {
                            continue;
                        };
                        if str_field(block, "type") == "text"
                            && !str_field(block, "text").trim().is_empty()
                        {
                            self.final_text_seen = true;
                        }
                    }
                }
            }
            "result" => {
                capture_session(&mut self.session_id, event);
                self.final_result = Some(FinalResultSummary::from_event(event));
            }
            _ => {}
        }
    }

    fn finish(self) -> ParseOutcome {
        let error = self
            .final_result
            .as_ref()
            .and_then(|summary| summary.error.clone());
        let mut usage = self.build_usage();
        if let (Some(usage), Some(key)) = (&mut usage, self.key_source) {
            usage["apiKeySource"] = json!(key);
        }
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            self.session_id
                .as_deref()
                .or(self.configured_session.as_deref()),
            self.usage_model().as_deref(),
            &[],
        );
        ParseOutcome {
            meta: Some(meta),
            usage,
            error,
            final_text_seen: self.final_text_seen,
        }
    }
}

impl ClaudeParser {
    fn build_usage(&self) -> Option<Value> {
        let total_cost = self
            .final_result
            .as_ref()
            .and_then(|summary| summary.total_cost_usd);
        let mut fields = UsageFields {
            provider: "anthropic".into(),
            complete: self.final_result.is_some(),
            ..Default::default()
        };
        if let Some(summary) = self.final_result.as_ref() {
            if let Some((input, cached, output, summed_cost, models)) = summary.model_totals {
                fields.input_tokens = Some(input);
                fields.cache_read_input_tokens = Some(cached);
                fields.output_tokens = Some(output);
                fields.cost_usd = total_cost.or(summed_cost);
                fields.model = if models > 1 {
                    Some("mixed".into())
                } else {
                    self.usage_model()
                };
                let mut usage = usage_value(&fields);
                if let Some(by_model) = &summary.by_model {
                    usage["usageByModel"] = by_model.clone();
                }
                return Some(usage);
            }
            if let Some((input, cached, output)) = summary.usage_tokens {
                fields.input_tokens = Some(input);
                fields.cache_read_input_tokens = Some(cached);
                fields.output_tokens = Some(output);
                fields.cost_usd = total_cost;
                fields.model = self.usage_model();
                return Some(usage_value(&fields));
            }
            if !self.message_usage.is_empty() {
                fields.cost_usd = total_cost;
                return Some(self.observed_usage(fields));
            }
            fields.cost_usd = total_cost;
            fields.model = self.usage_model();
            return Some(usage_value(&fields));
        }
        if self.message_usage.is_empty() && total_cost.is_none() {
            return None;
        }
        fields.cost_usd = total_cost;
        Some(self.observed_usage(fields))
    }

    /// What the messages say, when the end does not.
    fn observed_usage(&self, mut fields: UsageFields) -> Value {
        let only = self.models.first().filter(|_| self.models.len() == 1);
        fields.model = self.usage_model().or_else(|| only.cloned());
        fields.input_tokens = Some(self.observed.0);
        fields.cache_read_input_tokens = Some(self.observed.1);
        fields.output_tokens = Some(self.observed.2);
        fields.cache_creation_input_tokens = Some(self.observed.3);
        let mut usage = usage_value(&fields);
        // No one price is right for them.
        if self.models.len() > 1 {
            usage["models"] = json!(self.models);
        }
        usage
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn parse_ok(value: Value) -> ClaudeConfig {
        ClaudeConfig::parse(&value).unwrap()
    }

    fn parser() -> ClaudeParser {
        ClaudeParser::new("claude".into(), PathBuf::from("/tmp/work"), None, None)
    }

    fn feed_all(p: &mut ClaudeParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    // --- argv / stdin construction ---

    #[test]
    fn argv_default_config() {
        let cfg = parse_ok(json!({}));
        assert_eq!(
            cfg.build_argv(),
            strings(&["--print", "--output-format", "stream-json", "--verbose"])
        );
    }

    #[test]
    fn argv_has_the_folder_of_the_skills_as_one_word() {
        let mut cfg = parse_ok(json!({ "skills": "/etc", "extraArgs": ["--foo"] }));
        assert!(cfg.skills.is_none());
        cfg.skills = Some("/run".into());
        assert_eq!(cfg.build_argv()[4..], ["--add-dir=/run", "--foo"]);
    }

    #[test]
    fn argv_fully_loaded_exact_order() {
        let cfg = parse_ok(json!({
            "model": "claude-opus-5-5",
            "effort": "high",
            "chrome": true,
            "maxTurnsPerRun": 3,
            "managedAiConnection": true,
            "dangerouslySkipPermissions": true,
            "sessionId": "sess-1",
            "extraArgs": ["--foo", "bar"],
        }));
        assert_eq!(
            cfg.build_argv(),
            strings(&[
                "--print",
                "--output-format",
                "stream-json",
                "--verbose",
                "--setting-sources",
                "user",
                "--resume",
                "sess-1",
                "--dangerously-skip-permissions",
                "--chrome",
                "--model",
                "claude-opus-5-5",
                "--effort",
                "high",
                "--max-turns",
                "3",
                "--foo",
                "bar",
            ])
        );
    }

    #[test]
    fn argv_bypass_gate_off_by_default_and_deduped_when_on() {
        let off = parse_ok(json!({}));
        assert!(!off.build_argv().contains(&BYPASS_FLAG.to_string()));

        let on_with_dup = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--dangerously-skip-permissions"],
        }));
        let argv = on_with_dup.build_argv();
        assert_eq!(argv.iter().filter(|a| *a == BYPASS_FLAG).count(), 1);
    }

    #[test]
    fn argv_resume_and_max_turns_zero_omitted() {
        let cfg = parse_ok(json!({ "sessionId": "abc-1", "maxTurnsPerRun": 0 }));
        let argv = cfg.build_argv();
        assert!(argv.windows(2).any(|w| w == ["--resume", "abc-1"]));
        assert!(!argv.iter().any(|a| a == "--max-turns"));
        assert!(!argv.iter().any(|a| a == "--model"));
    }

    #[test]
    fn stdin_carries_prompt_and_never_argv() {
        let cfg = parse_ok(json!({ "model": "claude-opus-5-5" }));
        let spec = run_spec(
            &cfg,
            "claude".into(),
            PathBuf::from("/tmp/work"),
            "SECRET PROMPT TEXT",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes.as_deref(), Some("SECRET PROMPT TEXT"));
        assert!(!spec.argv.iter().any(|a| a.contains("SECRET PROMPT")));

        let empty = run_spec(
            &cfg,
            "claude".into(),
            PathBuf::from("/tmp/work"),
            "",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(empty.stdin_bytes, None);
    }

    #[test]
    fn the_tools_of_the_server_come_without_the_token() {
        let mut cfg = parse_ok(json!({ "extraArgs": ["--foo"] }));
        let url = "http://localhost:1/api/mcp/project-tools";
        for name in [ToolServer::PROJECTS, ToolServer::ASSIGNED] {
            let url = url.into();
            cfg.tools.push(ToolServer { name, url });
        }
        let argv = cfg.build_argv();
        assert_eq!(argv[4], "--mcp-config");
        let told: Value = serde_json::from_str(&argv[5]).unwrap();
        let server = &told["mcpServers"]["paperclip_projects"];
        assert_eq!(server["url"], url);
        assert_eq!(server, &told["mcpServers"]["paperclip-assigned"]);
        let authorization = &server["headers"]["Authorization"];
        assert_eq!(authorization, "Bearer ${PAPERCLIP_RUN_TOKEN}");
        assert_eq!(
            argv[6..],
            [
                "--strict-mcp-config",
                "--allowedTools=mcp__paperclip_projects,mcp__paperclip-assigned",
                "--foo"
            ]
        );
    }

    // --- config validation ---

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            ClaudeConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(ClaudeConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "sessionId": "-leading" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "chrome": "yes" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "effort": "turbo" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "effort": 2 })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "maxTurnsPerRun": -1 })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "maxTurnsPerRun": 2.5 })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "maxTurnsPerRun": "3" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "args": "--flag" })).is_err());
        assert!(ClaudeConfig::parse(&json!({ "command": 7 })).is_err());
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "claude");
        // Empty at construction is allowed; resolved/execute rejects it.
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(ClaudeAdapter::new(json!({})).is_ok());
        assert!(ClaudeAdapter::new(json!({ "command": " " })).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_and_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--dangerously-skip-permissions"] }));
        assert!(off.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "args": ["--yolo=1"] }));
        assert!(off_eq.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--dangerously-skip-permissions"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    // --- parsing recorded upstream-shaped output ---

    #[test]
    fn parse_priced_result_with_model_usage() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"system","subtype":"init","session_id":"sess-abc","model":"claude-opus-5-5"}"#,
                r#"{"type":"assistant","session_id":"sess-abc","message":{"id":"msg_1","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":7},"content":[{"type":"text","text":"hello"}]}}"#,
                // Duplicate id with smaller usage must not double count
                // (and modelUsage totals below are authoritative anyway).
                r#"{"type":"assistant","session_id":"sess-abc","message":{"id":"msg_1","usage":{"input_tokens":1,"output_tokens":1},"content":[]}}"#,
                r#"{"type":"result","subtype":"success","is_error":false,"session_id":"sess-abc","total_cost_usd":0.25,"modelUsage":{"claude-opus-5-5":{"inputTokens":20,"cacheCreationInputTokens":5,"cacheReadInputTokens":2,"outputTokens":9,"costUSD":0.25}},"usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":7}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-abc"));
        assert_eq!(meta["model"], json!("claude-opus-5-5"));
        assert_eq!(meta["adapterType"], json!("claude_local"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("anthropic"));
        assert_eq!(usage["model"], json!("claude-opus-5-5"));
        assert_eq!(usage["inputTokens"], json!(25));
        assert_eq!(usage["cacheReadInputTokens"], json!(2));
        assert_eq!(usage["outputTokens"], json!(9));
        assert_eq!(usage["costUsd"], json!(0.25));
        assert_eq!(usage["amountSubCents"], json!(250_000_000));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn the_key_that_was_used_is_told() {
        for (said, told) in [
            ("/login managed key", json!("/login managed key")),
            ("none", Value::Null),
            ("something new", Value::Null),
        ] {
            let mut p = parser();
            let begin = json!({ "type": "system", "subtype": "init", "apiKeySource": said });
            let end = json!({ "type": "result", "is_error": false, "total_cost_usd": 0.5 });
            feed_all(&mut p, &[&begin.to_string(), &end.to_string()]);
            assert_eq!(p.finish().usage.unwrap()["apiKeySource"], told, "{said}");
        }
    }

    #[test]
    fn parse_multi_model_mixed_and_total_cost_wins() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","is_error":false,"session_id":"s1","total_cost_usd":1.5,"modelUsage":{"m-a":{"inputTokens":10,"cacheCreationInputTokens":0,"cacheReadInputTokens":0,"outputTokens":5,"costUSD":0.1},"m-b":{"inputTokens":20,"cacheCreationInputTokens":0,"cacheReadInputTokens":3,"outputTokens":6,"costUSD":0.15}}}"#,
            ],
        );
        let out = p.finish();
        let usage = out.usage.unwrap();
        assert_eq!(usage["model"], json!("mixed"));
        assert_eq!(usage["inputTokens"], json!(30));
        assert_eq!(usage["outputTokens"], json!(11));
        assert_eq!(usage["costUsd"], json!(1.5));
        assert_eq!(usage["amountSubCents"], json!(1_500_000_000));
        let by_model = usage["usageByModel"].as_array().unwrap();
        assert_eq!(by_model.len(), 2);
        assert_eq!(by_model[1]["model"], json!("m-b"));
        assert_eq!(by_model[1]["costUsd"], json!(0.15));
        assert_eq!(by_model[1]["usage"]["cachedInputTokens"], json!(3));
    }

    #[test]
    fn parse_result_without_model_usage_uses_result_usage() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","is_error":false,"session_id":"s1","total_cost_usd":0.5,"usage":{"input_tokens":3,"cache_creation_input_tokens":4,"cache_read_input_tokens":1,"output_tokens":2}}"#,
            ],
        );
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(7));
        assert_eq!(usage["cacheReadInputTokens"], json!(1));
        assert_eq!(usage["outputTokens"], json!(2));
        assert_eq!(usage["costUsd"], json!(0.5));
    }

    #[test]
    fn parse_401_result_is_error() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"result","is_error":true,"api_error_status":401,"result":"Unauthorized","session_id":"s1"}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(
            out.error.as_deref(),
            Some("Claude run failed: Unauthorized")
        );
    }

    #[test]
    fn parse_error_subtype_and_errors_array() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"type":"result","subtype":"error_max_turns","errors":["turn limit hit"]}"#],
        );
        let out = p.finish();
        assert_eq!(
            out.error.as_deref(),
            Some("Claude run failed: subtype=error_max_turns: turn limit hit")
        );
    }

    #[test]
    fn parse_observed_usage_without_result() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"type":"assistant","session_id":"s9","message":{"id":"m1","usage":{"input_tokens":10,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":7},"content":[{"type":"text","text":"hi"}]}}"#,
                r#"{"type":"assistant","session_id":"s9","message":{"id":"m1","usage":{"input_tokens":12,"cache_creation_input_tokens":5,"cache_read_input_tokens":2,"output_tokens":9},"content":[]}}"#,
                r#"{"type":"assistant","session_id":"s9","message":{"id":"m2","usage":{"input_tokens":1,"output_tokens":2},"content":[]}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        let usage = out.usage.unwrap();
        // m1 max-dedupe (17,2,9) + m2 (1,0,2).
        assert_eq!(usage["inputTokens"], json!(18));
        assert_eq!(usage["cacheCreationInputTokens"], json!(5));
        assert_eq!(usage["cacheReadInputTokens"], json!(2));
        assert_eq!(usage["outputTokens"], json!(11));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        assert_eq!(usage["complete"], json!(false));
    }

    #[test]
    fn what_the_messages_of_several_models_used_says_so() {
        let message = |id: &str, model: &str, used: u64| {
            json!({
                "type": "assistant",
                "message": { "id": id, "model": model, "usage": { "input_tokens": used }, "content": [] },
            })
            .to_string()
        };
        let init = r#"{"type":"system","subtype":"init","model":"claude-opus-5-5[1m]"}"#;
        let mut p = parser();
        p.feed_line(init);
        p.feed_line(&message("m1", "claude-opus-5-5", 3));
        p.feed_line(&message("m2", "claude-haiku-5-5", 0));
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["model"], json!("claude-opus-5-5"));
        assert!(usage.get("models").is_none(), "{usage}");
        let mut p = parser();
        p.feed_line(init);
        p.feed_line(&message("m1", "claude-opus-5-5", 3));
        p.feed_line(&message("m2", "claude-haiku-5-5", 4));
        let usage = p.finish().usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(7));
        assert_eq!(
            usage["models"],
            json!(["claude-haiku-5-5", "claude-opus-5-5"])
        );
    }

    #[test]
    fn parse_malformed_and_invalid_session_ignored() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                "not json at all",
                "",
                r#"{"type":"assistant","message":{"content":[]}}"#,
                r#"{"type":"system","subtype":"init","session_id":"bad id!","model":"bad model"}"#,
                r#"{"type":"result","is_error":false,"usage":{"input_tokens":-1,"output_tokens":1.5}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        let meta = out.meta.unwrap();
        assert!(meta.get("sessionId").is_none());
        assert!(meta.get("model").is_none());
        // Fractional/negative tokens are treated as absent (0).
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(0));
        assert_eq!(usage["outputTokens"], json!(0));
    }

    #[test]
    fn parse_large_result_text_is_not_retained() {
        // The result event text is inlined here (a 1 MB string field):
        // the parser must extract only scalars and drop the bulk, so
        // retained state stays small regardless of result size. On the
        // old whole-`Value` retention this Debug length was ~1 MB.
        let mut p = parser();
        let line = json!({
            "type": "result",
            "is_error": false,
            "session_id": "s1",
            "result": "x".repeat(1_000_000),
            "total_cost_usd": 0.5,
            "usage": {
                "input_tokens": 3,
                "cache_creation_input_tokens": 4,
                "cache_read_input_tokens": 1,
                "output_tokens": 2,
            },
        })
        .to_string();
        p.feed_line(&line);
        assert!(
            format!("{:?}", p.final_result).len() < 512,
            "large result text must not be retained"
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        let usage = out.usage.unwrap();
        assert_eq!(usage["inputTokens"], json!(7));
        assert_eq!(usage["cacheReadInputTokens"], json!(1));
        assert_eq!(usage["outputTokens"], json!(2));
        assert_eq!(usage["costUsd"], json!(0.5));
        assert_eq!(usage["complete"], json!(true));
    }

    #[test]
    fn parse_large_error_result_text_truncated_and_not_retained() {
        let mut p = parser();
        let line = json!({
            "type": "result",
            "is_error": true,
            "session_id": "s1",
            "result": "y".repeat(1_000_000),
        })
        .to_string();
        p.feed_line(&line);
        // Retained error is truncate_error-bounded (<=500 chars), so
        // Debug stays well under 1 KB despite the 1 MB result text.
        assert!(format!("{:?}", p.final_result).len() < 640);
        let out = p.finish();
        let error = out.error.unwrap();
        assert!(error.starts_with("Claude run failed: "));
        assert!(error.chars().count() <= 500);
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
