//! Kimi CLI adapter (`kimi_local`, Phase 3 contract section 8).
//!
//! The CLI lane below is the default; config `engine: "acp"`
//! instead runs the shared ACP engine (`kimi acp` spawn, Phase 5
//! contract section 5) with deny-all permissions —
//! `dangerouslySkipPermissions` keeps its CLI meaning only and
//! never auto-approves ACP permission requests. Any other engine
//! value is a `Config` error at parse time. Spawns the Kimi
//! CLI with stream-json output and parses its role-based JSONL
//! stream for the resume hint and unpriced usage through the shared
//! [`super::cli_common`] runner. This is an argv-prompt vendor
//! (contract section 2 rule 4): the prompt travels as the single
//! argv element after `-p` (visible in the process table, exactly
//! as upstream `execute.ts:544`), and stdin is piped closed empty.
//! No shell is ever involved; every config-derived value is one
//! argv entry.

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
    get_string_array, get_trimmed_string, meta_value, output_session_id, run_child, truncate_error,
    usage_value, validate_model, validate_session_id,
};

const TYPE_ID: &str = "kimi_local";
const DEFAULT_COMMAND: &str = "kimi";

/// Charset `[A-Za-z0-9][A-Za-z0-9._-]{0,n-1}` validator for the
/// length-capped token-shaped values (`effort`).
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

/// Parsed `kimi_local` config (Phase 3 contract sections 5 and 8).
/// `command` is `None` when absent (vendor default applies) and
/// `Some("")` when present but empty (error at execute time, allowed
/// at construction).
#[derive(Debug, Clone, PartialEq)]
struct KimiConfig {
    command: Option<String>,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    effort: Option<String>,
    dangerously_skip_permissions: bool,
    session_id: Option<String>,
    /// What the server gives a run, and no setting.
    skills: Option<PathBuf>,
    engine: Engine,
    acp_command: Option<String>,
    acp_cancel_grace_sec: Option<f64>,
}

impl KimiConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "kimi")?;
        let command = match obj.get("command") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.trim().to_owned()),
            Some(_) => {
                return Err(AdapterError::Config("command must be a string".into()));
            }
        };
        // Engine selection (Phase 5 contract section 5.4):
        // absent/empty/`cli` runs the CLI lane below; `acp` runs the
        // ACP engine; any other value is a Config error so an
        // ACP-intended agent never silently runs the wrong engine.
        let engine = parse_engine(&obj, TYPE_ID, true)?;
        let acp_command = parse_acp_command(&obj)?;
        let acp_cancel_grace_sec = parse_acp_cancel_grace(&obj)?;
        let model = match get_trimmed_string(&obj, "model")? {
            None => None,
            Some(m) => {
                validate_model(&m)?;
                Some(m)
            }
        };
        let effort = match get_trimmed_string(&obj, "effort")? {
            None => None,
            Some(e) if valid_token(&e, 64) => Some(e),
            Some(_) => {
                return Err(AdapterError::Config("effort has invalid format".into()));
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
            effort,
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
            false,
        )
    }

    fn resolved_command(&self) -> Result<String, AdapterError> {
        match &self.command {
            None => Ok(DEFAULT_COMMAND.to_owned()),
            Some(c) if !c.is_empty() => Ok(c.clone()),
            Some(_) => Err(AdapterError::Config(
                "kimi adapter requires a non-empty `command`".into(),
            )),
        }
    }

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(20.0)))
    }

    /// Exact argv per contract section 8 (upstream CLI-lane builder
    /// `execute.ts:525`, minus not-ported `--add-dir`).
    /// `args`/`extraArgs` precede the prompt pair (upstream order).
    /// `dangerouslySkipPermissions` has no argv effect: the Kimi CLI
    /// lane has no upstream bypass flag.
    fn build_argv(&self, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = ["--output-format", "stream-json"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if let Some(session_id) = &self.session_id {
            argv.push("-r".into());
            argv.push(session_id.clone());
        }
        if let Some(model) = &self.model {
            argv.push("-m".into());
            argv.push(model.clone());
        }
        if let Some(skills) = &self.skills {
            argv.push("--skills-dir".into());
            argv.push(skills.join(".claude/skills").display().to_string());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        if !prompt.is_empty() {
            argv.push("-p".into());
            argv.push(prompt.to_owned());
        }
        argv
    }

    /// Vendor env additions (upstream `buildKimiHeadlessEnv`,
    /// `execute.ts:132`): each headless key is set only when the
    /// caller value in `ctx.env` is absent or blank-after-trim, so
    /// the caller always wins. Plus `KIMI_MODEL_THINKING_EFFORT`
    /// when `effort` is set and the caller supplied no non-blank
    /// value for it (`execute.ts:306`).
    fn vendor_env(&self, ctx: &ExecCtx) -> Vec<(String, String)> {
        fn caller_blank(ctx: &ExecCtx, key: &str) -> bool {
            ctx.env.get(key).is_none_or(|v| v.trim().is_empty())
        }
        let mut env = Vec::new();
        for (key, value) in [
            ("CI", "1"),
            ("NO_COLOR", "1"),
            ("KIMI_CODE_NO_AUTO_UPDATE", "1"),
            ("TERM", "dumb"),
        ] {
            if caller_blank(ctx, key) {
                env.push((key.to_owned(), value.to_owned()));
            }
        }
        if let Some(effort) = &self.effort
            && caller_blank(ctx, "KIMI_MODEL_THINKING_EFFORT")
        {
            env.push(("KIMI_MODEL_THINKING_EFFORT".to_owned(), effort.clone()));
        }
        env
    }
}

fn run_spec(
    cfg: &KimiConfig,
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
        // Kimi CLI has no stdin prompt mode: stdin is closed empty
        // and the prompt lives solely in the `-p` argv element.
        stdin_bytes: None,
        timeout,
        grace,
    }
}

/// Typed adapter for the Kimi CLI (`kimi_local`, CLI lane only).
#[derive(Debug, Clone)]
pub struct KimiAdapter {
    config: Value,
}

impl KimiAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = KimiConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(KimiConfig, String, PathBuf), AdapterError> {
        let mut cfg = KimiConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.skills = ctx.skills.clone();
        cfg.check_denylist()?;
        let command = cfg.resolved_command()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, command, cwd))
    }
}

#[async_trait]
impl Adapter for KimiAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = KimiConfig::parse(&merged_config(&self.config, &ctx.config))?;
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
        let cfg = KimiConfig::parse(&merged)?;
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
        let parser = KimiParser::new(command, cwd, cfg.model.clone());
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
// Role-based JSONL parser (upstream parse.ts)
// ---------------------------------------------------------------------------

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key).and_then(Value::as_str).unwrap_or("")
}

/// Error text extraction (upstream `errorText`): strings verbatim;
/// objects via `message`/`error`/`detail`/`code`, else JSON form.
fn error_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.trim().to_owned(),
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
            if !text.is_empty() {
                return text;
            }
        }
    }
    String::new()
}

struct KimiParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    session_id: Option<String>,
    saw_content: bool,
    final_text_seen: bool,
    error: Option<String>,
}

impl KimiParser {
    fn new(command: String, cwd: PathBuf, configured_model: Option<String>) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            session_id: None,
            saw_content: false,
            final_text_seen: false,
            error: None,
        }
    }

    fn set_error(&mut self, text: String) {
        if self.error.is_none() && !text.trim().is_empty() {
            self.error = Some(truncate_error(&text));
        }
    }
}

impl LineParser for KimiParser {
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
        let role = str_field(event, "role").trim().to_ascii_lowercase();
        match role.as_str() {
            "assistant" | "tool_calls" | "tool" => {
                self.saw_content = true;
                if role == "assistant" && !str_field(event, "content").trim().is_empty() {
                    self.final_text_seen = true;
                }
            }
            "meta" => {
                if str_field(event, "type").trim() == "session.resume_hint" {
                    if self.session_id.is_none()
                        && let Some(raw) = event.get("session_id").and_then(Value::as_str)
                        && let Some(valid) = output_session_id(raw)
                    {
                        self.session_id = Some(valid);
                    }
                    self.saw_content = true;
                }
            }
            _ => {
                let typ = str_field(event, "type").trim().to_ascii_lowercase();
                if role == "error" || typ == "error" {
                    let text = first_error_text(event, &["error", "message", "content", "detail"]);
                    self.set_error(text);
                }
            }
        }
    }

    fn finish(self) -> ParseOutcome {
        // Upstream always emits an unpriced usageComplete result
        // (`execute.ts:722`); garbage-only output emits no Usage.
        let usage = self.saw_content.then(|| {
            usage_value(&UsageFields {
                provider: "moonshot".into(),
                model: self.configured_model.clone(),
                complete: true,
                ..Default::default()
            })
        });
        let meta = meta_value(
            TYPE_ID,
            &self.command,
            &self.cwd,
            self.session_id.as_deref(),
            self.configured_model.as_deref(),
            &[],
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

    fn parse_ok(value: Value) -> KimiConfig {
        KimiConfig::parse(&value).unwrap()
    }

    fn parser() -> KimiParser {
        KimiParser::new("kimi".into(), PathBuf::from("/tmp/work"), None)
    }

    fn feed_all(p: &mut KimiParser, lines: &[&str]) {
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
    fn argv_default_config_no_prompt_pair_and_stdin_empty() {
        let cfg = parse_ok(json!({}));
        let spec = run_spec(
            &cfg,
            "kimi".into(),
            PathBuf::from("/tmp/work"),
            "",
            None,
            Duration::from_secs(20),
        );
        assert_eq!(spec.stdin_bytes, None);
        assert_eq!(spec.argv, strings(&["--output-format", "stream-json"]));
    }

    #[test]
    fn argv_fully_loaded_exact_order_args_before_prompt_pair() {
        let cfg = parse_ok(json!({
            "model": "kimi-k2",
            "sessionId": "sess-1",
            "args": ["--verbose"],
            "extraArgs": ["--foo", "bar"],
        }));
        assert_eq!(
            cfg.build_argv("SECRET PROMPT TEXT"),
            strings(&[
                "--output-format",
                "stream-json",
                "-r",
                "sess-1",
                "-m",
                "kimi-k2",
                "--verbose",
                "--foo",
                "bar",
                "-p",
                "SECRET PROMPT TEXT",
            ])
        );
        // Gate open has no argv effect (no upstream bypass flag).
        let gated = parse_ok(json!({ "dangerouslySkipPermissions": true }));
        assert_eq!(
            gated.build_argv("hi"),
            strings(&["--output-format", "stream-json", "-p", "hi"])
        );
    }

    #[test]
    fn vendor_env_headless_defaults_and_effort_caller_wins() {
        let cfg = parse_ok(json!({ "effort": "high" }));
        let ctx = ctx_with_env(&[]);
        assert_eq!(
            cfg.vendor_env(&ctx),
            vec![
                ("CI".to_owned(), "1".to_owned()),
                ("NO_COLOR".to_owned(), "1".to_owned()),
                ("KIMI_CODE_NO_AUTO_UPDATE".to_owned(), "1".to_owned()),
                ("TERM".to_owned(), "dumb".to_owned()),
                ("KIMI_MODEL_THINKING_EFFORT".to_owned(), "high".to_owned()),
            ]
        );
        // Caller non-blank values win for every key incl. effort.
        let ctx = ctx_with_env(&[
            ("CI", "true"),
            ("TERM", "xterm"),
            ("KIMI_MODEL_THINKING_EFFORT", "low"),
        ]);
        let env = cfg.vendor_env(&ctx);
        assert!(!env.iter().any(|(k, _)| k == "CI" || k == "TERM"));
        assert!(!env.iter().any(|(k, _)| k == "KIMI_MODEL_THINKING_EFFORT"));
        // Caller blank-after-trim values are overridden.
        let ctx = ctx_with_env(&[("CI", "  "), ("KIMI_MODEL_THINKING_EFFORT", "")]);
        let env = cfg.vendor_env(&ctx);
        assert!(env.contains(&("CI".to_owned(), "1".to_owned())));
        assert!(env.contains(&("KIMI_MODEL_THINKING_EFFORT".to_owned(), "high".to_owned())));
        // No effort configured: no effort env emitted.
        let bare = parse_ok(json!({}));
        let env = bare.vendor_env(&ctx_with_env(&[]));
        assert!(!env.iter().any(|(k, _)| k == "KIMI_MODEL_THINKING_EFFORT"));
    }

    // --- config validation ---

    #[test]
    fn engine_acp_accepted_cli_and_absent_allowed() {
        assert!(KimiConfig::parse(&json!({})).is_ok());
        assert!(KimiConfig::parse(&json!({ "engine": "" })).is_ok());
        assert!(KimiConfig::parse(&json!({ "engine": "cli" })).is_ok());
        assert!(KimiConfig::parse(&json!({ "engine": " cli " })).is_ok());
        // Phase 5 section 5.4: `acp` now selects the ACP engine
        // branch instead of the Phase 3/4 loud rejection. The live
        // fake-agent run is in `tests/acp_client.rs`.
        let acp = KimiConfig::parse(&json!({ "engine": "acp" })).expect("acp parses");
        assert_eq!(acp.engine, Engine::Acp);
        match KimiConfig::parse(&json!({ "engine": "ACP" })) {
            Err(AdapterError::Config(m)) => assert_eq!(
                m,
                "kimi_local engine has invalid value; set engine \"cli\" or \"acp\" or remove it"
            ),
            other => panic!("expected Config error, got {other:?}"),
        }
        assert!(KimiConfig::parse(&json!({ "engine": "turbo" })).is_err());
        assert!(KimiConfig::parse(&json!({ "engine": 3 })).is_err());
        assert!(KimiAdapter::new(json!({ "engine": "acp" })).is_ok());
    }

    #[test]
    fn config_validation_matrix() {
        assert!(matches!(
            KimiConfig::parse(&json!({ "model": 3 })),
            Err(AdapterError::Config(_))
        ));
        assert!(KimiConfig::parse(&json!({ "model": "with space" })).is_err());
        assert!(KimiConfig::parse(&json!({ "effort": "with space" })).is_err());
        assert!(KimiConfig::parse(&json!({ "effort": 2 })).is_err());
        let too_long = "a".repeat(65);
        assert!(KimiConfig::parse(&json!({ "effort": too_long })).is_err());
        assert!(KimiConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(KimiConfig::parse(&json!({ "dangerouslySkipPermissions": 1 })).is_err());
        assert!(KimiConfig::parse(&json!({ "extraArgs": [1] })).is_err());
        assert!(KimiConfig::parse(&json!({ "command": 7 })).is_err());
        // Unknown keys incl. `--add-dir`/`--skills-dir` config shapes are
        // ignored, never synthesized into argv.
        let mut cfg = parse_ok(json!({ "addDir": "/etc", "skillsDir": "/tmp/skills" }));
        assert_eq!(cfg.build_argv("").len(), 2);
        // The skills are what the server gives a run.
        cfg.skills = Some("/run".into());
        let argv = cfg.build_argv("");
        assert_eq!(argv[2..], ["--skills-dir", "/run/.claude/skills"]);
    }

    #[test]
    fn command_default_and_empty_rules() {
        assert_eq!(parse_ok(json!({})).resolved_command().unwrap(), "kimi");
        let cfg = parse_ok(json!({ "command": "  " }));
        assert!(matches!(
            cfg.resolved_command(),
            Err(AdapterError::Config(_))
        ));
        assert!(KimiAdapter::new(json!({ "command": " " })).is_ok());
        assert_eq!(KimiAdapter::new(json!({})).unwrap().type_id(), "kimi_local");
        assert!(KimiAdapter::from_config(json!({})).is_ok());
    }

    #[test]
    fn denylist_gate_off_rejects_and_gate_on_allows() {
        let off = parse_ok(json!({ "extraArgs": ["--yolo"] }));
        assert!(off.check_denylist().is_err());
        let off_eq = parse_ok(json!({ "args": ["--dangerously-skip-permissions"] }));
        assert!(off_eq.check_denylist().is_err());
        let on = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        assert!(on.check_denylist().is_ok());
    }

    #[test]
    fn parse_recorded_stream_assistant_tool_and_resume_hint() {
        // Recorded shapes from upstream parse.ts (kimi 0.27.0).
        let mut p = KimiParser::new(
            "kimi".into(),
            PathBuf::from("/tmp/work"),
            Some("kimi-k2".into()),
        );
        feed_all(
            &mut p,
            &[
                r#"{"role":"meta","type":"session.resume_hint","session_id":"sess-9","command":"kimi -r sess-9"}"#,
                r#"{"role":"assistant","content":"Let me check."}"#,
                r#"{"role":"assistant","tool_calls":[{"type":"function","id":"c1","function":{"name":"read_file","arguments":"{}"}}]}"#,
                r#"{"role":"tool","tool_call_id":"c1","content":"ok"}"#,
                r#"{"role":"assistant","content":"done"}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(out.final_text_seen);
        let meta = out.meta.unwrap();
        assert_eq!(meta["sessionId"], json!("sess-9"));
        assert_eq!(meta["adapterType"], json!("kimi_local"));
        assert_eq!(meta["model"], json!("kimi-k2"));
        let usage = out.usage.unwrap();
        assert_eq!(usage["provider"], json!("moonshot"));
        assert_eq!(usage["model"], json!("kimi-k2"));
        assert_eq!(usage["costUsd"], Value::Null);
        assert!(usage.get("amountSubCents").is_none());
        assert_eq!(usage["complete"], json!(true));
        assert!(usage.get("inputTokens").is_none());
    }

    #[test]
    fn parse_meta_hint_alone_sets_content_and_first_valid_session_wins() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"role":"meta","type":"session.resume_hint","session_id":"first-1"}"#,
                r#"{"role":"meta","type":"session.resume_hint","session_id":"second-2"}"#,
            ],
        );
        let out = p.finish();
        assert!(out.usage.is_some());
        assert_eq!(out.meta.unwrap()["sessionId"], json!("first-1"));
    }

    #[test]
    fn parse_garbage_only_no_usage_no_session() {
        let mut p = parser();
        feed_all(&mut p, &["not json", "", r#"{"unrelated":true}"#]);
        let out = p.finish();
        assert_eq!(out.error, None);
        assert!(!out.final_text_seen);
        assert!(out.usage.is_none());
        assert!(out.meta.unwrap().get("sessionId").is_none());
    }

    #[test]
    fn parse_invalid_hint_session_ignored() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[r#"{"role":"meta","type":"session.resume_hint","session_id":"bad id"}"#],
        );
        let out = p.finish();
        assert!(out.meta.unwrap().get("sessionId").is_none());
    }

    #[test]
    fn parse_error_role_and_type_first_wins() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                r#"{"role":"error","message":"boom one"}"#,
                r#"{"type":"error","error":{"message":"boom two"}}"#,
            ],
        );
        let out = p.finish();
        assert_eq!(out.error.as_deref(), Some("boom one"));
        assert!(out.usage.is_none());

        let mut p = parser();
        feed_all(&mut p, &[r#"{"type":"error","error":"plain failure"}"#]);
        assert_eq!(p.finish().error.as_deref(), Some("plain failure"));
    }
}
