//! Whether an agent with these settings could work here (P45; TS
//! `testEnvironment` of the adapters). The program is started the way a run
//! starts it, and asked to say hello.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use paperclip_adapters::{AdapterError, ExecCtx, ExecResult, Registry};
use paperclip_db::fmt_time;
use paperclip_domain::now;
use paperclip_domain::redaction::redact_text;
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::account_requests;
use super::agent_accounts::{
    Asking, Chosen, ForAgent, Named, Places, Ready, choose, get_ready, in_the_way,
};
use super::agent_files::blocking;
use super::heartbeat::{
    config_env, ensure_home_env, env_key_skipped, resolve_user_secret_env_for, signs_in_at_home,
};
use super::routine_env::{SecretUser, add_agent_secrets};
use super::secrets::{SecretProvider, global_provider};
use super::signed_out;
use crate::AppState;
use crate::error::ApiError;
use crate::routes_ai_connections::Opener;

const HELLO: &str = "Respond with hello.";
const HELLO_TIMEOUT: f64 = 45.0;
const LONGEST_HELLO: f64 = 120.0;
const LONGEST_GRACE: f64 = 5.0;
const LONGEST_DETAIL: usize = 300;
/// So many programs answer at the same time. Others wait for their turn.
static TURNS: Semaphore = Semaphore::const_new(4);

/// The keys of providers that somebody may send along for one test.
pub(crate) const TEST_KEYS: [&str; 12] = [
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "OPENROUTER_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "XAI_API_KEY",
    "GROQ_API_KEY",
    "OPENCODE_API_KEY",
    "CURSOR_API_KEY",
    "KIMI_MODEL_API_KEY",
    "API_SERVER_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

/// A program that can be asked: how its checks begin, how it is called, and
/// which variables hold its credentials.
struct Program {
    prefix: &'static str,
    command: &'static str,
    /// What is started instead with the engine `acp`.
    acp_command: &'static str,
    keys: &'static [&'static str],
}

fn program(kind: &str) -> Option<Program> {
    const CLAUDE: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "CLAUDE_CODE_USE_BEDROCK",
        "ANTHROPIC_BEDROCK_BASE_URL",
    ];
    const OF_MANY: &[&str] = &[
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "OPENROUTER_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_GENERATIVE_AI_API_KEY",
        "XAI_API_KEY",
        "GROQ_API_KEY",
        "OPENCODE_API_KEY",
    ];
    let (prefix, command, keys): (_, _, &[&str]) = match kind {
        "claude_local" => ("claude", "claude", CLAUDE),
        "codex_local" => ("codex", "codex", &["OPENAI_API_KEY"]),
        "cursor" => ("cursor", "agent", &["CURSOR_API_KEY"]),
        "gemini_local" => ("gemini", "gemini", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]),
        "grok_local" => ("grok", "grok", &["XAI_API_KEY"]),
        "hermes_local" => ("hermes", "hermes", OF_MANY),
        "kimi_local" => ("kimi", "kimi", &["KIMI_MODEL_API_KEY"]),
        "opencode_local" => ("opencode", "opencode", OF_MANY),
        "pi_local" => ("pi", "pi", OF_MANY),
        _ => return None,
    };
    let acp_command = match kind {
        "claude_local" => "claude-agent-acp",
        "codex_local" => "codex-acp",
        _ => command,
    };
    Some(Program {
        prefix,
        command,
        acp_command,
        keys,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Serialize)]
pub(crate) struct Check {
    pub(crate) code: String,
    pub(crate) level: Level,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<&'static str>,
}

/// What was found, each check with a code that begins with the program.
struct Report {
    prefix: String,
    checks: Vec<Check>,
}

impl Report {
    fn add(&mut self, level: Level, code: &str, message: impl Into<String>) -> &mut Check {
        self.checks.push(Check {
            code: format!("{}_{code}", self.prefix),
            level,
            message: message.into(),
            detail: None,
            hint: None,
        });
        self.checks.last_mut().expect("just added")
    }

    fn worst(&self) -> Level {
        let levels = self.checks.iter().map(|check| check.level);
        levels.max().unwrap_or(Level::Info)
    }
}

/// What is to be tested. The settings are whole, with nothing masked.
pub(crate) struct Trial {
    pub(crate) company: Uuid,
    pub(crate) kind: &'static str,
    pub(crate) config: Value,
    /// The agent that has these settings, when it is saved.
    pub(crate) agent: Option<Uuid>,
    /// Who tests it, whose own secrets it may use.
    pub(crate) person: String,
    /// Keys only for this test.
    pub(crate) keys: BTreeMap<String, String>,
    pub(crate) account: Option<Account>,
}

/// The account of a provider that a test is to work with.
pub(crate) struct Account {
    pub(crate) named: Named,
    /// Who may use it.
    pub(crate) person: String,
    pub(crate) who: Opener,
    /// It is theirs, and the agent may not use it yet.
    pub(crate) is_trial: bool,
}

/// A folder of its own for a test, which goes with it.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        let path = std::env::temp_dir().join(format!("paperclip-test-{}", Uuid::new_v4()));
        let mut folder = std::fs::DirBuilder::new();
        // What a program writes there is not for others on this machine.
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        folder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%err, path = %self.0.display(), "the folder of a test stays");
        }
    }
}

/// A folder that the settings name. A run does not make it either.
fn folder(named: &str) -> Result<PathBuf, String> {
    let path = Path::new(named);
    if !path.is_absolute() {
        return Err("The working directory must be an absolute path".to_owned());
    }
    if !path.is_dir() {
        return Err(format!("There is no folder {}", path.display()));
    }
    Ok(path.to_owned())
}

/// The usual program, when these settings start another one instead.
fn other_program(known: &Program, config: &Value) -> Option<&'static str> {
    let named = |field: &str| config[field].as_str().map(str::trim);
    let (set, usual) = match named("engine") {
        Some("acp") => (named("acpCommand"), known.acp_command),
        _ => (named("command"), known.command),
    };
    let set = set.filter(|set| !set.is_empty())?;
    // Only the one for ACP has its arguments along.
    let set = match named("engine") {
        Some("acp") => set.split_whitespace().next()?,
        _ => set,
    };
    (Path::new(set).file_name() != Some(usual.as_ref())).then_some(usual)
}

fn short(text: &str) -> String {
    let text = redact_text(text.trim());
    match text.char_indices().nth(LONGEST_DETAIL) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text,
    }
}

/// The variables where nothing is started, and only their form is looked at.
/// So no secret is read, but something stands where it would be.
fn form_of_variables(trial: &Trial) -> BTreeMap<String, String> {
    let mut env = config_env(&trial.config);
    for (name, binding) in trial.config["env"].as_object().into_iter().flatten() {
        let is_secret = binding["type"] == "secret_ref" || binding["type"] == "user_secret_ref";
        if is_secret && !env_key_skipped(name) {
            env.insert(name.clone(), "secret".to_owned());
        }
    }
    env.extend(trial.keys.clone());
    env
}

/// The variables that a run would get, and what is missing from them.
async fn variables(
    state: &AppState,
    trial: &Trial,
    report: &mut Report,
) -> BTreeMap<String, String> {
    let mut env = config_env(&trial.config);
    let bound = trial.config["env"].as_object().into_iter().flatten();
    let bound = bound.filter(|(name, _)| !trial.keys.contains_key(*name));
    let is_secret =
        |binding: &Value| binding["type"] == "secret_ref" || binding["type"] == "user_secret_ref";
    let secrets: Map<String, Value> = bound
        .filter(|(_, binding)| is_secret(binding))
        .map(|(name, binding)| (name.clone(), binding.clone()))
        .collect();
    match trial.agent {
        _ if secrets.is_empty() => {}
        None => {
            let names: Vec<_> = secrets.keys().map(String::as_str).collect();
            let names = names.join(", ");
            report.add(
                Level::Warn,
                "secrets_not_tested",
                format!("Not tested with {names}: save the agent first."),
            );
        }
        Some(agent) => {
            let provider = global_provider(&state.config).ok();
            let secrets = Value::Object(secrets);
            if let Err(why) =
                add_secrets(state, trial, agent, provider.as_ref(), &secrets, &mut env).await
            {
                report.add(Level::Error, "secret_missing", short(&why));
            }
        }
    }
    env.extend(trial.keys.clone());
    let home = std::env::var("HOME").ok();
    ensure_home_env(&mut env, signs_in_at_home(trial.kind), home);
    env
}

/// Only those that are bound to the saved agent, and of a person only their own.
async fn add_secrets(
    state: &AppState,
    trial: &Trial,
    agent: Uuid,
    provider: Option<&Arc<dyn SecretProvider>>,
    secrets: &Value,
    env: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let owner = ("agent", agent);
    resolve_user_secret_env_for(
        &state.store,
        provider,
        trial.company,
        agent,
        owner,
        None,
        Some(&trial.person),
        None,
        secrets,
        env,
    )
    .await?;
    let user = SecretUser {
        company: trial.company,
        agent,
        run: None,
        issue: None,
        person: Some(&trial.person),
        owner,
        allowed: None,
    };
    add_agent_secrets(&state.store, provider, &user, secrets, env).await
}

/// Try these settings. What is wrong with them is in the answer.
pub(crate) async fn run(state: &AppState, mut trial: Trial, stop: CancellationToken) -> Value {
    let known = program(trial.kind);
    let mut report = Report {
        prefix: match &known {
            Some(known) => known.prefix.to_owned(),
            None => trial.kind.to_owned(),
        },
        checks: Vec::new(),
    };
    report.add(
        Level::Info,
        "environment_target",
        "Probing on the Paperclip host.",
    );
    match account_of(state, &mut trial).await {
        Ok(account) => look(state, &trial, known.as_ref(), account, &mut report, stop).await,
        Err(why) => {
            let why = short(&why.to_string());
            report.add(Level::Error, "ai_connection_unavailable", why);
        }
    }
    let status = match report.worst() {
        Level::Info => "pass",
        Level::Warn => "warn",
        Level::Error => "fail",
    };
    json!({
        "adapterType": trial.kind,
        "status": status,
        "checks": report.checks,
        "testedAt": fmt_time(now()),
    })
}

/// The account it is to work with, which takes the place of its other keys.
async fn account_of(state: &AppState, trial: &mut Trial) -> Result<Option<Chosen>, ApiError> {
    let Some(Account {
        named,
        person,
        is_trial,
        ..
    }) = &trial.account
    else {
        return Ok(None);
    };
    let asking = Asking {
        company: trial.company,
        agent: match trial.agent.filter(|_| !is_trial) {
            Some(agent) => ForAgent::One(agent),
            None => ForAgent::New,
        },
        person: Some(person),
        is_local: state.config.is_local_trusted(),
        adapter: trial.kind,
        model: trial.config["model"].as_str(),
    };
    let chosen = choose(&state.store, named, &asking).await?;
    if let Some(env) = trial.config.get_mut("env") {
        chosen.without_others(env);
    }
    trial.keys.clear();
    Ok(Some(chosen))
}

/// Have the test work with an account, from a folder that goes with the test.
async fn lend(
    state: &AppState,
    trial: &Trial,
    (chosen, who): (Chosen, &Opener),
    ctx: &mut ExecCtx,
) -> Result<(Scratch, Ready), ApiError> {
    let own = std::env::var_os("HOME").map(PathBuf::from);
    let (env, config, cwd) = (ctx.env.clone(), ctx.config.clone(), ctx.cwd.clone());
    let (kind, home) = (trial.kind, own.clone());
    let folder = blocking(
        move || match in_the_way(&env, &config, kind, &cwd, home.as_deref()) {
            Some(why) => Err(why),
            None => Scratch::new().map_err(|err| {
                ApiError::internal(format!("There is no folder for the AI account: {err}"))
            }),
        },
    );
    let folder = folder.await?;
    let places = Places {
        home: &folder.0,
        talks: None,
        own_home: own.as_deref(),
        is_trusted: true,
    };
    let of = (trial.kind, trial.config["model"].as_str());
    let provider = global_provider(&state.config);
    let store = &state.store;
    let ready = get_ready(store, provider, who, trial.company, chosen, of, &places).await?;
    ready.lend(&mut ctx.env, &mut ctx.config, trial.kind);
    ctx.hidden = ready.hidden();
    ctx.plain = ready.plain();
    Ok((folder, ready))
}

async fn look(
    state: &AppState,
    trial: &Trial,
    known: Option<&Program>,
    account: Option<Chosen>,
    report: &mut Report,
    stop: CancellationToken,
) {
    // Others work nowhere on this machine.
    let is_here = known.is_some() || trial.kind == "process";
    let named = trial.config["cwd"].as_str().filter(|_| is_here);
    let named = named.map(str::trim);
    let mut scratch = None;
    let cwd = match named.filter(|named| !named.is_empty()) {
        Some(named) => folder(named),
        None => Scratch::new()
            .map(|folder| scratch.insert(folder).0.clone())
            .map_err(|err| format!("There is no folder for the test: {err}")),
    };
    let cwd = match cwd {
        Ok(cwd) => cwd,
        Err(why) => {
            report.add(Level::Error, "cwd_invalid", why);
            return;
        }
    };
    if scratch.is_none() && known.is_some() {
        let words = format!("Working directory is valid: {}", cwd.display());
        report.add(Level::Info, "cwd_valid", words);
    }

    let mut ctx = ExecCtx::new(
        Uuid::new_v4(),
        trial.agent.unwrap_or_default(),
        trial.company,
        settings_of(trial),
        cwd,
    );
    ctx.env = match known {
        Some(_) => variables(state, trial, report).await,
        None => form_of_variables(trial),
    };
    let mut lent = None;
    if let (Some(chosen), Some(Account { who, .. })) = (account, &trial.account) {
        match lend(state, trial, (chosen, who), &mut ctx).await {
            Ok(ready) => lent = Some(ready),
            Err(why) => {
                let why = short(&why.to_string());
                report.add(Level::Error, "ai_connection_unavailable", why);
                return;
            }
        }
    }
    ctx.cancellation = stop;
    HELLO.clone_into(&mut ctx.prompt);

    let adapter = match Registry::new().from_config(trial.kind, ctx.config.clone()) {
        Ok(adapter) => adapter,
        Err(why) => {
            report.add(Level::Error, "config_invalid", short(&why.to_string()));
            return;
        }
    };
    let other = known.and_then(|known| other_program(known, &trial.config));
    let skip = |usual: &str, report: &mut Report| {
        let words = format!("Skipped hello probe because command is not `{usual}`.");
        report.add(Level::Info, "hello_probe_skipped_custom_command", words);
    };
    // The one for Grok is asked for its version already when looked for.
    if let Some(usual) = other.filter(|_| trial.kind == "grok_local") {
        skip(usual, report);
        return;
    }
    let _turn = match known {
        Some(_) => TURNS.acquire().await.ok(),
        None => None,
    };
    match adapter.probe(&ctx).await {
        Ok(found) => {
            let code = match known {
                Some(_) => "command_resolvable",
                None => "config_valid",
            };
            report.add(Level::Info, code, short(&found.message));
        }
        Err(why) => {
            let code = match why {
                AdapterError::Config(_) => "config_invalid",
                _ => "command_unresolvable",
            };
            report.add(Level::Error, code, short(&why.to_string()));
            return;
        }
    }
    let Some(known) = known else {
        let check = report.add(
            Level::Info,
            "hello_probe_skipped",
            "Only the settings were checked. Nothing was started or called.",
        );
        check.hint = Some("Give the agent a small task to see it work.");
        return;
    };
    let key = known.keys.iter().find(|key| ctx.env.contains_key(**key));
    match key {
        _ if lent.is_some() => report.add(
            Level::Info,
            "credentials_configured",
            "The agent works with the selected AI connection.",
        ),
        Some(key) => report.add(
            Level::Info,
            "credentials_configured",
            format!("{key} is set for this agent."),
        ),
        None => report.add(
            Level::Info,
            "login_expected",
            "No key is set for this agent, so the program has to be signed in on the host.",
        ),
    };
    if report.worst() == Level::Error {
        return;
    }
    if let Some(usual) = other {
        skip(usual, report);
        return;
    }

    let (sender, mut events) = mpsc::channel(64);
    // Nobody reads along, but a full channel would hold it up.
    let (ended, ()) = tokio::join!(adapter.execute(&ctx, sender), async {
        while events.recv().await.is_some() {}
    });
    if let Some((_, ready)) = &lent {
        let provider = global_provider(&state.config).ok();
        let kept = ready.keep_renewed(&state.store, provider.as_ref(), trial.company);
        if let Err(err) = kept.await {
            tracing::error!(company = %trial.company, %err, "a renewed sign-in is lost");
        }
        if let Ok(done) = &ended
            && !done.timed_out
            && let Some(error) = &done.error
            && let Some(code) = signed_out::code(trial.kind, error, &done.stderr_tail)
            && let Err(err) =
                account_requests::mark(&state.store, (ready, code), trial.company, None).await
        {
            tracing::error!(company = %trial.company, %err, "an account is not marked");
        }
    }
    tell(known, ended, report);
}

/// The settings as a run would have them, but as a short talk of its own.
fn settings_of(trial: &Trial) -> Value {
    let mut config = trial.config.clone();
    if let Some(config) = config.as_object_mut() {
        config.remove("sessionId");
        let seconds = config.remove("helloProbeTimeoutSec");
        let seconds = seconds.and_then(|seconds| seconds.as_f64());
        let seconds = seconds.unwrap_or(HELLO_TIMEOUT).clamp(1.0, LONGEST_HELLO);
        config.insert("timeoutSec".to_owned(), json!(seconds));
        // Nor does it hold up others for long when it does not stop.
        let graces: &[&str] = match program(trial.kind) {
            Some(_) => &["graceSec", "acpCancelGraceSec"],
            None => &[],
        };
        for grace in graces {
            let set = config.entry(*grace).or_insert_with(|| json!(LONGEST_GRACE));
            let is_short = set.as_f64().is_some_and(|seconds| seconds <= LONGEST_GRACE);
            // What is no valid setting for ACP is told.
            let is_wrong = *grace == "acpCancelGraceSec"
                && !set.is_null()
                && set.as_f64().is_none_or(|seconds| seconds > 120.0);
            if !is_short && !is_wrong {
                *set = json!(LONGEST_GRACE);
            }
        }
        // The gateway itself is signed in to with a field of its own.
        if trial.kind == "hermes_gateway"
            && let Some(key) = trial.keys.get("API_SERVER_KEY")
        {
            config.insert("apiKey".to_owned(), json!(key));
        }
    }
    config
}

/// Why a program could not say hello, as far as its words tell.
fn reason(words: &str) -> (&'static str, Level, &'static str, &'static str) {
    let words = words.to_lowercase();
    let has = |some: &[&str]| some.iter().any(|one| words.contains(one));
    if has(&["usage limit", "session limit", "limit reached", "quota"]) {
        return (
            "usage_limited",
            Level::Warn,
            "hit the usage limit of its account.",
            "The sign-in works. Wait for the limit to reset, then test again.",
        );
    }
    if has(&[
        "not logged in",
        "log in",
        "login",
        "sign in",
        "unauthorized",
        "unauthenticated",
        "authentication",
        "invalid api key",
        "api key not",
        "invalid x-api-key",
        "401",
    ]) {
        return (
            "auth_required",
            Level::Warn,
            "is installed, but not signed in.",
            "Sign in to the program on the host, or set its API key for this agent.",
        );
    }
    if has(&["rate limit", "overloaded", "429", "503", "529"]) {
        return (
            "transient_upstream",
            Level::Warn,
            "could not reach a free model just now.",
            "This is usually temporary. Wait a moment and test again.",
        );
    }
    (
        "failed",
        Level::Error,
        "did not answer.",
        "Run the program by hand in the same folder and ask it to respond with hello.",
    )
}

/// Whether it said hello. Some programs repeat what they were asked, which
/// does not count.
fn says_hello(output: &str) -> bool {
    let is_asked = |line: &str| {
        line.contains(HELLO)
            || serde_json::from_str::<Value>(line).is_ok_and(|line| line["type"] == "user")
    };
    let mut answers = output.lines().filter(|line| !is_asked(line));
    answers.any(|line| line.to_lowercase().contains("hello"))
}

fn tell(known: &Program, ended: Result<ExecResult, AdapterError>, report: &mut Report) {
    let name = known.command;
    let (words, all) = match ended {
        Ok(done) if done.timed_out => {
            let words = format!("`{name}` did not answer in time.");
            let check = report.add(Level::Warn, "hello_probe_timed_out", words);
            check.hint = Some("Test again. If it stays so, run the program by hand.");
            return;
        }
        Ok(ExecResult {
            error: None,
            stdout_tail,
            ..
        }) => {
            match says_hello(&stdout_tail) {
                true => {
                    let words = format!("`{name}` said hello.");
                    report.add(Level::Info, "hello_probe_passed", words);
                }
                false => {
                    let words = format!("`{name}` ran, but did not say hello as asked.");
                    report.add(Level::Warn, "hello_probe_unexpected_output", words);
                }
            }
            return;
        }
        Ok(done) => {
            let error = done.error.unwrap_or_default();
            let all = format!("{error}\n{}\n{}", done.stderr_tail, done.stdout_tail);
            (error, all)
        }
        Err(why) => (why.to_string(), why.to_string()),
    };
    let (code, level, what, hint) = reason(&all);
    let check = report.add(
        level,
        &format!("hello_probe_{code}"),
        format!("`{name}` {what}"),
    );
    check.detail = Some(short(&words)).filter(|words| !words.is_empty());
    check.hint = Some(hint);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_counts_only_as_an_answer() {
        assert!(says_hello("{\"type\":\"result\",\"result\":\"Hello!\"}"));
        assert!(!says_hello(
            "{\"type\":\"user\",\"message\":\"say hello\"}\nRespond with hello.\nNo."
        ));
    }

    #[test]
    fn a_program_that_does_not_stop_is_stopped_soon() {
        let graces = |config: Value| {
            let trial = Trial {
                company: Uuid::nil(),
                kind: "claude_local",
                config,
                agent: None,
                person: String::new(),
                keys: BTreeMap::new(),
                account: None,
            };
            let config = settings_of(&trial);
            (
                config["graceSec"].clone(),
                config["acpCancelGraceSec"].clone(),
            )
        };
        let short = json!(LONGEST_GRACE);
        assert_eq!(graces(json!({})), (short.clone(), short.clone()));
        let long = json!({ "graceSec": 600, "acpCancelGraceSec": 90 });
        assert_eq!(graces(long), (short.clone(), short.clone()));
        let odd = json!({ "graceSec": "100", "acpCancelGraceSec": 500 });
        assert_eq!(graces(odd), (short, json!(500)));
        let less = json!({ "graceSec": 1, "acpCancelGraceSec": 2 });
        assert_eq!(graces(less), (json!(1), json!(2)));
    }

    #[test]
    fn the_reason_is_told_from_the_words() {
        for (words, code) in [
            ("Claude usage limit reached", "usage_limited"),
            ("Invalid API key · Please run /login", "auth_required"),
            ("HTTP 529: Overloaded", "transient_upstream"),
            ("Segmentation fault", "failed"),
        ] {
            assert_eq!(reason(words).0, code, "{words}");
        }
    }
}
