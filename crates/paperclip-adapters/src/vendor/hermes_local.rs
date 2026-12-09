//! Hermes Agent CLI adapter (`hermes_local`, Phase 4 contract
//! section 5).
//!
//! Spawns `hermes chat -q <prompt>` through the shared
//! [`super::cli_common`] runner and parses the plain-text stdout for
//! the session id, token usage, and cost (upstream
//! `execute.ts:229`/`:235`/`:239`). The prompt travels as the single
//! `-q` argv element (the fifth documented prompt-in-argv exception,
//! contract section 5.2) and stdin is piped closed empty. Upstream
//! emits `--yolo` unconditionally (`execute.ts:504`); here it is
//! emitted only under the `dangerouslySkipPermissions` gate, which
//! defaults OFF, and operator `args`/`extraArgs` carrying it are
//! rejected while the gate is closed. No shell is ever involved;
//! every config-derived value is one argv entry.

use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    Adapter, AdapterError, AdapterEvent, ExecCtx, ProbeOk, as_object, get_secs, grace_from_secs,
    merged_config, resolve_binary,
};

use super::cli_common::{
    ChildRunSpec, LineParser, ParseOutcome, UsageFields, check_bypass_denylist, contains_token,
    get_bool, get_string_array, get_trimmed_string, meta_value, output_session_id, run_child,
    usage_value, validate_model, validate_session_id,
};

pub const TYPE_ID: &str = "hermes_local";
const DEFAULT_COMMAND: &str = "hermes";
/// Default model sentinel: absent/null `model` resolves to `auto`
/// and `-m auto` is still passed (upstream `execute.ts:470` region);
/// an explicitly empty `model` omits `-m` (contract section 5.1).
const DEFAULT_MODEL: &str = "auto";

/// Parsed `hermes_local` config (contract section 5.1). `command` is
/// fully resolved at parse time (`hermesCommand` | `command` |
/// `hermes`, first non-empty trimmed wins). `model` is `None` only
/// for an explicitly empty value.
#[derive(Debug, Clone, PartialEq)]
struct HermesConfig {
    command: String,
    args: Vec<String>,
    extra_args: Vec<String>,
    cwd: Option<PathBuf>,
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
    model: Option<String>,
    provider: Option<String>,
    quiet: bool,
    toolsets: Option<String>,
    max_turns: Option<f64>,
    persist_session: bool,
    session_id: Option<String>,
    worktree_mode: bool,
    checkpoints: bool,
    verbose: bool,
    dangerously_skip_permissions: bool,
}

fn format_turns(value: f64) -> String {
    if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9.0e15 {
        format!("{}", value as i64)
    } else {
        value.to_string()
    }
}

impl HermesConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "hermes")?;
        let mut command = DEFAULT_COMMAND.to_owned();
        for key in ["hermesCommand", "command"] {
            if let Some(found) = get_trimmed_string(&obj, key)? {
                command = found;
                break;
            }
        }
        let model = match obj.get("model") {
            None | Some(Value::Null) => Some(DEFAULT_MODEL.to_owned()),
            Some(Value::String(s)) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    validate_model(trimmed)?;
                    Some(trimmed.to_owned())
                }
            }
            Some(_) => {
                return Err(AdapterError::Config("model must be a string".into()));
            }
        };
        // No provider auto-detection this phase: explicit only, and
        // "auto"/empty omit `--provider` (contract section 5.1).
        let provider = match get_trimmed_string(&obj, "provider")? {
            None => None,
            Some(p) if p == "auto" => None,
            Some(p) => Some(p),
        };
        let toolsets = match get_trimmed_string(&obj, "toolsets")? {
            Some(s) => Some(s),
            None => match obj.get("enabledToolsets") {
                Some(Value::Array(_)) => {
                    let items = get_string_array(&obj, "enabledToolsets")?;
                    if items.is_empty() {
                        None
                    } else {
                        Some(items.join(","))
                    }
                }
                _ => get_trimmed_string(&obj, "enabledToolsets")?,
            },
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
            provider,
            quiet: get_bool(&obj, "quiet", false)?,
            toolsets,
            max_turns: obj.get("maxTurnsPerRun").and_then(Value::as_f64),
            persist_session: get_bool(&obj, "persistSession", true)?,
            session_id,
            worktree_mode: get_bool(&obj, "worktreeMode", false)?,
            checkpoints: get_bool(&obj, "checkpoints", false)?,
            verbose: get_bool(&obj, "verbose", false)?,
            dangerously_skip_permissions: get_bool(&obj, "dangerouslySkipPermissions", false)?,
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

    fn resolved_cwd(&self, ctx: &ExecCtx) -> PathBuf {
        self.cwd.clone().unwrap_or_else(|| ctx.cwd.clone())
    }

    /// Grace override from `graceSec`, default 10s (upstream
    /// `shared/constants.ts:15`; contract section 5.1).
    fn grace(&self) -> Duration {
        grace_from_secs(self.grace_sec.or(Some(10.0)))
    }

    /// Exact argv per contract section 5.2. `--yolo` is emitted only
    /// under the gate and skipped when the operator already carries
    /// the token, so it appears exactly once in every case.
    fn build_argv(&self, prompt: &str) -> Vec<String> {
        let mut argv: Vec<String> = ["chat", "-q", prompt]
            .iter()
            .map(|s| s.to_string())
            .collect();
        if self.quiet {
            argv.push("-Q".into());
        }
        if let Some(model) = &self.model {
            argv.push("-m".into());
            argv.push(model.clone());
        }
        if let Some(provider) = &self.provider {
            argv.push("--provider".into());
            argv.push(provider.clone());
        }
        if let Some(toolsets) = &self.toolsets {
            argv.push("-t".into());
            argv.push(toolsets.clone());
        }
        if let Some(turns) = self.max_turns.filter(|v| *v > 0.0) {
            argv.push("--max-turns".into());
            argv.push(format_turns(turns));
        }
        if self.worktree_mode {
            argv.push("-w".into());
        }
        if self.checkpoints {
            argv.push("--checkpoints".into());
        }
        if self.verbose {
            argv.push("-v".into());
        }
        argv.push("--source".into());
        argv.push("tool".into());
        if self.dangerously_skip_permissions
            && !contains_token(&self.args, "--yolo")
            && !contains_token(&self.extra_args, "--yolo")
        {
            argv.push("--yolo".into());
        }
        if self.persist_session
            && let Some(session_id) = &self.session_id
        {
            argv.push("--resume".into());
            argv.push(session_id.clone());
        }
        argv.extend(self.args.iter().cloned());
        argv.extend(self.extra_args.iter().cloned());
        argv
    }

    /// No vendor env additions (contract section 5.4): the child env
    /// is exactly the `run_child`/ctx-env contract.
    fn vendor_env(&self) -> Vec<(String, String)> {
        let _ = self;
        Vec::new()
    }
}

fn run_spec(
    cfg: &HermesConfig,
    cwd: PathBuf,
    prompt: &str,
    timeout: Option<Duration>,
    grace: Duration,
) -> ChildRunSpec {
    ChildRunSpec {
        command: cfg.command.clone(),
        argv: cfg.build_argv(prompt),
        cwd,
        // Hermes has no stdin prompt mode: stdin is closed empty and
        // the prompt lives solely in the `-q` argv element.
        stdin_bytes: None,
        timeout,
        grace,
    }
}

/// Post-run stderr scan (contract section 5.3; upstream
/// `execute.ts:332`): the first five lines matching
/// `error|exception|traceback|failed` (case-insensitive).
fn stderr_error_text(stderr_tail: &str) -> Option<String> {
    let hits: Vec<&str> = stderr_tail
        .lines()
        .filter(|line| {
            let lower = line.to_lowercase();
            ["error", "exception", "traceback", "failed"]
                .iter()
                .any(|needle| lower.contains(needle))
        })
        .take(5)
        .collect();
    if hits.is_empty() {
        None
    } else {
        Some(hits.join("\n"))
    }
}

/// Typed adapter for the Hermes Agent CLI (`hermes_local`).
#[derive(Debug, Clone)]
pub struct HermesLocalAdapter {
    config: Value,
}

impl HermesLocalAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        let _ = HermesConfig::parse(&config)?;
        Ok(Self { config })
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<(HermesConfig, PathBuf), AdapterError> {
        let cfg = HermesConfig::parse(&merged_config(&self.config, &ctx.config))?;
        cfg.check_denylist()?;
        let cwd = cfg.resolved_cwd(ctx);
        Ok((cfg, cwd))
    }
}

#[async_trait]
impl Adapter for HermesLocalAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let (cfg, _) = self.resolved(ctx)?;
        let command = &cfg.command;
        let path_env = ctx.env.get("PATH").map(String::as_str);
        match resolve_binary(command, path_env) {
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
        let (cfg, cwd) = self.resolved(ctx)?;
        let timeout = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        let vendor_env = cfg.vendor_env();
        let spec = run_spec(&cfg, cwd.clone(), &ctx.prompt, timeout, grace);
        let parser = HermesParser::new(
            cfg.command.clone(),
            cwd,
            cfg.model.clone(),
            cfg.provider.clone(),
            cfg.persist_session,
        );
        let mut run = run_child(ctx, spec, &vendor_env, events.clone(), parser).await?;
        // The stdout line parser never sees stderr: settle a
        // non-zero exit from the stderr scan here (contract
        // section 5.3). Timeout/cancel still win downstream.
        if !run.outcome.timed_out
            && !run.outcome.cancelled
            && run.outcome.exit_code.is_some_and(|code| code != 0)
            && run.parse.error.is_none()
            && let Some(text) = stderr_error_text(&run.outcome.stderr_tail)
        {
            run.parse.error = Some(text);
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
// Plain-text parser (contract section 5.3; upstream parseHermesOutput)
// ---------------------------------------------------------------------------

/// First digit run in `text` as `(value, rest-after-run)`.
fn parse_number_after(text: &str) -> Option<(u64, &str)> {
    let start = text.find(|c: char| c.is_ascii_digit())?;
    let rest = &text[start..];
    let len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    let (digits, after) = rest.split_at(len);
    digits.parse::<u64>().ok().map(|value| (value, after))
}

/// Byte index just past the first word-boundary occurrence of
/// `word` in `text` (boundaries are non-alphanumeric or edges).
fn word_end(text: &str, word: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    for (idx, _) in text.match_indices(word) {
        let before_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let after = idx + word.len();
        let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return Some(after);
        }
    }
    None
}

/// Token usage per upstream `TOKEN_USAGE_REGEX` (`execute.ts:235`):
/// a count after `token(s)`, an `input`/`in` keyword, a count, then
/// an `output`/`out` keyword. First match per line wins.
fn parse_token_usage(line: &str) -> Option<(u64, u64)> {
    let lower = line.to_lowercase();
    let tok_end = word_end(&lower, "tokens").or_else(|| word_end(&lower, "token"))?;
    let (input, after_input) = parse_number_after(&lower[tok_end..])?;
    let in_end = word_end(after_input, "input").or_else(|| word_end(after_input, "in"))?;
    let (output, after_output) = parse_number_after(&after_input[in_end..])?;
    word_end(after_output, "output").or_else(|| word_end(after_output, "out"))?;
    Some((input, output))
}

/// Cost per upstream `COST_REGEX` (`execute.ts:239`): `cost` or
/// `spent`, optional `:`/whitespace/`$`, then a decimal number.
fn parse_cost(line: &str) -> Option<f64> {
    let lower = line.to_lowercase();
    let mut starts: Vec<usize> = Vec::new();
    for word in ["cost", "spent"] {
        if let Some(idx) = lower.find(word) {
            starts.push(idx + word.len());
        }
    }
    starts.sort_unstable();
    for start in starts {
        let rest = &lower[start..];
        let rest = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
        let rest = rest.strip_prefix('$').unwrap_or(rest);
        let len = rest
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .count();
        if len == 0 {
            continue;
        }
        if let Ok(value) = rest[..len].parse::<f64>()
            && value.is_finite()
        {
            return Some(value);
        }
    }
    None
}

/// Primary session line (`^session_id:\s*(\S+)`, upstream
/// `execute.ts:229`), validated; invalid ids are ignored.
fn capture_session_primary(trimmed: &str) -> Option<String> {
    let rest = trimmed.strip_prefix("session_id:")?;
    let token = rest.split_whitespace().next()?;
    output_session_id(token)
}

/// Legacy session form (`session[_ ](?:id|saved)[:\s]+(id)`,
/// upstream `execute.ts:232`), validated.
fn capture_session_legacy(line: &str) -> Option<String> {
    let lower = line.to_lowercase();
    for needle in ["session_id", "session saved", "session id"] {
        let Some(idx) = lower.find(needle) else {
            continue;
        };
        let rest = &lower[idx + needle.len()..];
        let rest = rest.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
        let run: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .collect();
        if let Some(valid) = output_session_id(&run) {
            return Some(valid);
        }
    }
    None
}

struct HermesParser {
    command: String,
    cwd: PathBuf,
    configured_model: Option<String>,
    provider: Option<String>,
    persist_session: bool,
    session_id: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<f64>,
    saw_text: bool,
}

impl HermesParser {
    fn new(
        command: String,
        cwd: PathBuf,
        configured_model: Option<String>,
        provider: Option<String>,
        persist_session: bool,
    ) -> Self {
        Self {
            command,
            cwd,
            configured_model,
            provider,
            persist_session,
            session_id: None,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            saw_text: false,
        }
    }
}

impl LineParser for HermesParser {
    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            self.saw_text = true;
        }
        if self.persist_session && self.session_id.is_none() {
            // Primary form first; the legacy scan only fills in when
            // the primary form captures nothing on this line.
            self.session_id =
                capture_session_primary(trimmed).or_else(|| capture_session_legacy(line));
        }
        if self.input_tokens.is_none()
            && let Some((input, output)) = parse_token_usage(line)
        {
            self.input_tokens = Some(input);
            self.output_tokens = Some(output);
        }
        if self.cost_usd.is_none() {
            self.cost_usd = parse_cost(line);
        }
    }

    fn finish(self) -> ParseOutcome {
        let has_usage =
            self.input_tokens.is_some() || self.output_tokens.is_some() || self.cost_usd.is_some();
        let usage = has_usage.then(|| {
            usage_value(&UsageFields {
                provider: self.provider.clone().unwrap_or_else(|| "auto".to_owned()),
                model: self.configured_model.clone(),
                input_tokens: self.input_tokens,
                output_tokens: self.output_tokens,
                cost_usd: self.cost_usd,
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
            error: None,
            final_text_seen: self.saw_text,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    fn parse_ok(value: Value) -> HermesConfig {
        HermesConfig::parse(&value).unwrap()
    }

    fn parser() -> HermesParser {
        HermesParser::new(
            "hermes".into(),
            PathBuf::from("/tmp/work"),
            Some("auto".into()),
            None,
            true,
        )
    }

    fn feed_all(p: &mut HermesParser, lines: &[&str]) {
        for line in lines {
            p.feed_line(line);
        }
    }

    fn ctx(config: Value) -> ExecCtx {
        ExecCtx::new(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            config,
            PathBuf::from("/tmp/work"),
        )
    }

    // --- argv / stdin construction ---

    #[test]
    fn argv_default_prompt_in_q_stdin_closed_empty() {
        let cfg = parse_ok(json!({}));
        let spec = run_spec(
            &cfg,
            PathBuf::from("/tmp/work"),
            "hello prompt",
            None,
            Duration::from_secs(10),
        );
        assert_eq!(spec.stdin_bytes, None);
        assert_eq!(
            spec.argv,
            strings(&[
                "chat",
                "-q",
                "hello prompt",
                "-m",
                "auto",
                "--source",
                "tool"
            ])
        );
    }

    #[test]
    fn argv_fully_loaded_exact_order() {
        let cfg = parse_ok(json!({
            "model": "hermes-x",
            "provider": "openrouter",
            "quiet": true,
            "toolsets": "web,code",
            "maxTurnsPerRun": 3,
            "worktreeMode": true,
            "checkpoints": true,
            "verbose": true,
            "dangerouslySkipPermissions": true,
            "sessionId": "sess-1",
            "args": ["--flag"],
            "extraArgs": ["tail"],
        }));
        assert_eq!(
            cfg.build_argv("p"),
            strings(&[
                "chat",
                "-q",
                "p",
                "-Q",
                "-m",
                "hermes-x",
                "--provider",
                "openrouter",
                "-t",
                "web,code",
                "--max-turns",
                "3",
                "-w",
                "--checkpoints",
                "-v",
                "--source",
                "tool",
                "--yolo",
                "--resume",
                "sess-1",
                "--flag",
                "tail",
            ])
        );
    }

    #[test]
    fn argv_provider_auto_and_empty_omitted_model_empty_omits_m() {
        let auto = parse_ok(json!({ "provider": "auto" }));
        assert!(!auto.build_argv("p").iter().any(|a| a == "--provider"));
        let empty_model = parse_ok(json!({ "model": "  " }));
        assert_eq!(
            empty_model.build_argv("p"),
            strings(&["chat", "-q", "p", "--source", "tool"])
        );
        let zero_turns = parse_ok(json!({ "maxTurnsPerRun": 0 }));
        assert!(
            !zero_turns
                .build_argv("p")
                .iter()
                .any(|a| a == "--max-turns")
        );
    }

    #[test]
    fn argv_toolsets_string_wins_enabled_toolsets_array_joined() {
        let joined = parse_ok(json!({ "enabledToolsets": ["web", "code"] }));
        assert_eq!(joined.toolsets.as_deref(), Some("web,code"));
        let both = parse_ok(json!({
            "toolsets": "solo",
            "enabledToolsets": ["web"],
        }));
        assert_eq!(both.toolsets.as_deref(), Some("solo"));
    }

    #[test]
    fn argv_yolo_gate_off_absent_gate_on_exactly_once_deduped() {
        let off = parse_ok(json!({}));
        assert!(!off.build_argv("p").iter().any(|a| a == "--yolo"));
        let on = parse_ok(json!({ "dangerouslySkipPermissions": true }));
        assert_eq!(
            on.build_argv("p").iter().filter(|a| *a == "--yolo").count(),
            1
        );
        let dup = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        let argv = dup.build_argv("p");
        assert_eq!(argv.iter().filter(|a| *a == "--yolo").count(), 1);
        assert_eq!(argv.last().map(String::as_str), Some("--yolo"));
    }

    #[test]
    fn argv_persist_false_suppresses_resume() {
        let cfg = parse_ok(json!({
            "sessionId": "sess-1",
            "persistSession": false,
        }));
        assert!(!cfg.build_argv("p").iter().any(|a| a == "--resume"));
        let on = parse_ok(json!({ "sessionId": "sess-1" }));
        let argv = on.build_argv("p");
        assert!(argv.windows(2).any(|w| w == ["--resume", "sess-1"]));
    }

    // --- config / denylist / env ---

    #[test]
    fn config_command_precedence_first_non_empty_wins() {
        assert_eq!(parse_ok(json!({})).command, "hermes");
        assert_eq!(parse_ok(json!({ "command": "h2" })).command, "h2");
        assert_eq!(
            parse_ok(json!({ "hermesCommand": "h1", "command": "h2" })).command,
            "h1"
        );
        assert_eq!(
            parse_ok(json!({ "hermesCommand": "  ", "command": "h2" })).command,
            "h2"
        );
    }

    #[test]
    fn config_rejects_wrong_types_and_bad_ids() {
        assert!(HermesConfig::parse(&json!({ "model": 3 })).is_err());
        assert!(HermesConfig::parse(&json!({ "model": "has space" })).is_err());
        assert!(HermesConfig::parse(&json!({ "quiet": "yes" })).is_err());
        assert!(HermesConfig::parse(&json!({ "args": [1] })).is_err());
        assert!(HermesConfig::parse(&json!({ "sessionId": "bad id" })).is_err());
        assert!(HermesConfig::parse(&json!({ "command": 3 })).is_err());
        assert!(HermesConfig::parse(&json!("nope")).is_err());
    }

    #[test]
    fn denylist_rejects_yolo_when_gate_closed_accepts_when_open() {
        let closed = parse_ok(json!({ "args": ["--yolo"] }));
        assert!(closed.check_denylist().is_err());
        let closed_extra = parse_ok(json!({ "extraArgs": ["--yolo=1"] }));
        assert!(closed_extra.check_denylist().is_err());
        let open = parse_ok(json!({
            "dangerouslySkipPermissions": true,
            "extraArgs": ["--yolo"],
        }));
        assert!(open.check_denylist().is_ok());
        assert!(
            parse_ok(json!({ "args": ["--verbose"] }))
                .check_denylist()
                .is_ok()
        );
    }

    #[test]
    fn env_no_vendor_additions_ctx_env_contract_only() {
        let cfg = parse_ok(json!({ "dangerouslySkipPermissions": true }));
        assert!(cfg.vendor_env().is_empty());
        let mut run_ctx = ctx(json!({}));
        run_ctx.env.insert("MY_VAR".into(), "my-value".into());
        assert!(cfg.vendor_env().is_empty());
        assert_eq!(cfg.grace(), Duration::from_secs(10));
        let custom = parse_ok(json!({ "graceSec": 4 }));
        assert_eq!(custom.grace(), Duration::from_secs(4));
    }

    #[test]
    fn adapter_new_from_config_and_type_id() {
        let adapter = HermesLocalAdapter::new(json!({})).unwrap();
        assert_eq!(adapter.type_id(), "hermes_local");
        let via_from = HermesLocalAdapter::from_config(json!({ "model": "m1" })).unwrap();
        assert_eq!(via_from.type_id(), TYPE_ID);
        assert!(HermesLocalAdapter::new(json!({ "quiet": 1 })).is_err());
    }

    // --- recorded-stdout parsing ---

    #[test]
    fn parse_recorded_session_tokens_and_cost() {
        let mut p = parser();
        feed_all(
            &mut p,
            &[
                "answer text",
                "session_id: sess-123",
                "tokens: 120 input, 45 output",
                "cost: $0.0123",
            ],
        );
        let out = p.finish();
        let meta = out.meta.expect("meta");
        assert_eq!(meta["sessionId"], json!("sess-123"));
        assert_eq!(meta["adapterType"], json!("hermes_local"));
        assert_eq!(meta["command"], json!("hermes"));
        assert_eq!(meta["model"], json!("auto"));
        let usage = out.usage.expect("usage");
        assert_eq!(usage["inputTokens"], json!(120));
        assert_eq!(usage["outputTokens"], json!(45));
        assert_eq!(usage["costUsd"], json!(0.0123));
        assert_eq!(usage["amountSubCents"], json!(12_300_000));
        assert_eq!(usage["provider"], json!("auto"));
        assert_eq!(usage["complete"], json!(true));
        assert!(out.error.is_none());
    }

    #[test]
    fn parse_legacy_session_and_first_valid_wins() {
        let mut p = parser();
        feed_all(&mut p, &["Session saved: abc-9", "session_id: later-1"]);
        let out = p.finish();
        assert_eq!(out.meta.unwrap()["sessionId"], json!("abc-9"));
    }

    #[test]
    fn parse_invalid_session_rejected_and_garbage_has_no_usage() {
        let mut p = parser();
        feed_all(&mut p, &["session_id: -bad", "plain text only"]);
        let out = p.finish();
        assert!(out.meta.unwrap().get("sessionId").is_none());
        let mut p = parser();
        feed_all(&mut p, &["nothing here", "session_id: good-1"]);
        let out = p.finish();
        assert_eq!(out.meta.unwrap()["sessionId"], json!("good-1"));
        assert!(out.usage.is_none());
    }

    #[test]
    fn parse_persist_false_suppresses_session_emission() {
        let mut p = HermesParser::new(
            "hermes".into(),
            PathBuf::from("/tmp/work"),
            None,
            None,
            false,
        );
        feed_all(&mut p, &["session_id: sess-1", "tokens: 1 input, 2 output"]);
        let out = p.finish();
        assert!(out.meta.unwrap().get("sessionId").is_none());
        assert!(out.usage.is_some());
    }

    #[test]
    fn parse_cost_only_and_spent_form() {
        let mut p = parser();
        feed_all(&mut p, &["spent $1.5 total"]);
        let out = p.finish();
        let usage = out.usage.expect("usage");
        assert_eq!(usage["costUsd"], json!(1.5));
        assert!(usage.get("inputTokens").is_none());
    }

    #[test]
    fn stderr_scan_first_five_matching_lines() {
        let tail = "ok\nhas Error here\ntraceback line\nFAILURE failed\nexception x\nerror two\nerror three\nnotes";
        assert_eq!(
            stderr_error_text(tail).as_deref(),
            Some("has Error here\ntraceback line\nFAILURE failed\nexception x\nerror two")
        );
        assert_eq!(stderr_error_text("clean output"), None);
    }

    // --- fake-executable execute (temp dir only, unix) ---

    #[cfg(unix)]
    fn write_fake_hermes(dir: &std::path::Path) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("fake-hermes");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > \"$FAKE_DIR/argv.txt\"\n\
             cat > \"$FAKE_DIR/stdin.txt\"\n\
             if [ \"$FAKE_FAIL\" = \"1\" ]; then\n\
             printf 'boom error happened\\n' >&2\n\
             exit 3\n\
             fi\n\
             printf 'answer\\nsession_id: sess-42\\ntokens: 120 input, 45 output\\n'\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        script
    }

    #[cfg(unix)]
    fn temp_test_dir(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hermes-local-test-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg(unix)]
    async fn run_fake(
        adapter: &HermesLocalAdapter,
        mut run_ctx: ExecCtx,
    ) -> (crate::ExecResult, Vec<AdapterEvent>) {
        let (tx, mut rx) = mpsc::channel(64);
        let collector = tokio::spawn(async move {
            let mut events = Vec::new();
            while let Some(event) = rx.recv().await {
                events.push(event);
            }
            events
        });
        let result = adapter.execute(&run_ctx, tx).await.unwrap();
        let events = collector.await.unwrap();
        run_ctx.env.clear();
        (result, events)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_fake_argv_prompt_single_element_and_empty_stdin() {
        let dir = temp_test_dir("ok");
        let script = write_fake_hermes(&dir);
        let adapter =
            HermesLocalAdapter::new(json!({ "hermesCommand": script.to_string_lossy() })).unwrap();
        let mut run_ctx = ctx(json!({}));
        run_ctx.cwd = dir.clone();
        run_ctx.prompt = "hello prompt".into();
        run_ctx
            .env
            .insert("FAKE_DIR".into(), dir.to_string_lossy().into_owned());
        let (result, events) = run_fake(&adapter, run_ctx).await;
        assert_eq!(result.exit_code, Some(0));
        assert!(result.error.is_none());
        let argv = std::fs::read_to_string(dir.join("argv.txt")).unwrap();
        let lines: Vec<&str> = argv.lines().collect();
        assert_eq!(lines[..3], ["chat", "-q", "hello prompt"]);
        assert_eq!(std::fs::read_to_string(dir.join("stdin.txt")).unwrap(), "");
        let meta = events.iter().find_map(|e| match e {
            AdapterEvent::Meta(value) => Some(value.clone()),
            _ => None,
        });
        assert_eq!(meta.unwrap()["sessionId"], json!("sess-42"));
        let usage = events.iter().find_map(|e| match e {
            AdapterEvent::Usage(value) => Some(value.clone()),
            _ => None,
        });
        assert_eq!(usage.unwrap()["inputTokens"], json!(120));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_fake_stderr_error_surfaces_on_nonzero_exit() {
        let dir = temp_test_dir("fail");
        let script = write_fake_hermes(&dir);
        let adapter =
            HermesLocalAdapter::new(json!({ "hermesCommand": script.to_string_lossy() })).unwrap();
        let mut run_ctx = ctx(json!({}));
        run_ctx.cwd = dir.clone();
        run_ctx.prompt = "p".into();
        run_ctx
            .env
            .insert("FAKE_DIR".into(), dir.to_string_lossy().into_owned());
        run_ctx.env.insert("FAKE_FAIL".into(), "1".into());
        let (result, _events) = run_fake(&adapter, run_ctx).await;
        assert_eq!(result.exit_code, Some(3));
        assert_eq!(result.error.as_deref(), Some("boom error happened"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn execute_fake_prompt_echo_redacted_from_logs_tails_and_error() {
        let dir = temp_test_dir("echo");
        let script = dir.join("fake-hermes-echo");
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             printf '%s\\n' \"$3\"\n\
             printf 'fatal error: %s\\n' \"$3\" >&2\n\
             exit 3\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
        let prompt = "SECRET-PROMPT-SENTINEL-1234";
        // Collection point: the `-q` argv value must be collected as a
        // secret, or the echo below reaches logs verbatim.
        let cfg = parse_ok(json!({}));
        assert!(
            crate::secrets_from_args(&cfg.build_argv(prompt))
                .iter()
                .any(|s| s == prompt)
        );
        let adapter =
            HermesLocalAdapter::new(json!({ "hermesCommand": script.to_string_lossy() })).unwrap();
        let mut run_ctx = ctx(json!({}));
        run_ctx.cwd = dir.clone();
        run_ctx.prompt = prompt.into();
        let (result, events) = run_fake(&adapter, run_ctx).await;
        assert_eq!(result.exit_code, Some(3));
        let error = result.error.clone().unwrap();
        assert!(!error.contains(prompt), "error leaked prompt: {error}");
        assert!(error.contains("***"), "error not redacted: {error}");
        assert!(!result.stdout_tail.contains(prompt));
        assert!(!result.stderr_tail.contains(prompt));
        assert!(result.stdout_tail.contains("***"));
        assert!(result.stderr_tail.contains("***"));
        for event in &events {
            if let AdapterEvent::Log { chunk, .. } = event {
                assert!(!chunk.contains(prompt), "log leaked prompt: {chunk}");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
