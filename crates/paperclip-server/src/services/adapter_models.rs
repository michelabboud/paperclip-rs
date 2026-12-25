//! Which models each kind of agent can work with (P44; TS
//! `listAdapterModels` in `adapters/registry.ts` and the `models.ts` of the
//! local adapters). Most are known; for some the provider is asked, or the
//! program that the agent runs.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use paperclip_adapters::shell_job::{ProgramJob, ShellOutcome, run_program_job};
use reqwest::header::HeaderValue;
use serde::Serialize;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use super::known_models::{ANTHROPIC, BEDROCK, CURSOR, GOOGLE, KIMI, Known, OPENAI, OPENCODE, XAI};
use super::model_http::{Lost, body_of, client, lost};

/// Lists that the one who runs the server sets, for each type.
const DECLARED: &str = "PAPERCLIP_ADAPTER_MODELS";
const OPENCODE_COMMAND: &str = "PAPERCLIP_OPENCODE_COMMAND";
const PI_COMMAND: &str = "PAPERCLIP_PI_COMMAND";
/// So long nobody is asked again, also when nothing came of it.
const FRESH: Duration = Duration::from_secs(60);
const ANTHROPIC_API: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2023-06-01";
const ANTHROPIC_TIMEOUT: Duration = Duration::from_secs(5);
const ANTHROPIC_MOST_BYTES: usize = 1_000_000;
const CURSOR_TIMEOUT: Duration = Duration::from_secs(5);
const PROGRAM_TIMEOUT: Duration = Duration::from_secs(20);
/// OpenCode can fail while a model on the same machine is at work.
const OPENCODE_PAUSES: [Duration; 2] = [Duration::from_secs(2), Duration::from_secs(4)];
const PLAIN_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
/// So soon nobody is asked again even by who wants a new list.
const PAUSE: Duration = Duration::from_secs(5);

/// What the programs get of the variables of the server, which has secrets of
/// its own there: how to run on this machine...
const OF_MACHINE: [&str; 21] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "LANG",
    "TZ",
    "TMPDIR",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_STATE_HOME",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "AWS_BEARER_TOKEN_BEDROCK",
];
/// ...and how to reach the makers of models.
const OF_MAKERS: [&str; 24] = [
    "LC_",
    "AI_GATEWAY_",
    "ANTHROPIC_",
    "AZURE_OPENAI_",
    "CEREBRAS_",
    "CURSOR_",
    "DEEPSEEK_",
    "FIREWORKS_",
    "GEMINI_",
    "GOOGLE_GENERATIVE_AI_",
    "GROQ_",
    "KIMI_",
    "LMSTUDIO_",
    "MINIMAX_",
    "MISTRAL_",
    "MOONSHOT_",
    "OLLAMA_",
    "OPENAI_",
    "OPENCODE_",
    "OPENROUTER_",
    "PI_",
    "TOGETHER_",
    "XAI_",
    "ZAI_",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Model {
    pub id: String,
    pub label: String,
}

impl Model {
    fn new(id: &str, label: &str) -> Self {
        let id = id.trim();
        let label = Some(label.trim()).filter(|label| !label.is_empty());
        Self {
            id: id.to_owned(),
            label: label.unwrap_or(id).to_owned(),
        }
    }
}

/// The model that a program on this machine is set to.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Detected {
    pub model: String,
    pub provider: String,
    pub source: &'static str,
}

struct Found {
    at: Instant,
    models: Vec<Model>,
}

/// What was found last. Whoever asks meanwhile waits for the same answer.
type Shelf = Mutex<Option<Found>>;

/// Who can be asked for a list.
#[derive(Debug, Clone, Copy)]
enum Source {
    Anthropic,
    Cursor,
    OpenCode,
    Pi,
}

pub struct AdapterModels {
    /// All that the server was started with. No `Debug`: there are secrets.
    env: BTreeMap<String, String>,
    declared: HashMap<String, Vec<Model>>,
    claude: Shelf,
    cursor: Shelf,
    opencode: Shelf,
    pi: Shelf,
    pause: Duration,
}

impl AdapterModels {
    pub fn of_server() -> Self {
        let env = std::env::vars_os();
        Self::new(
            env.filter_map(|(key, value)| {
                Some((key.into_string().ok()?, value.into_string().ok()?))
            })
            .collect(),
        )
    }

    pub fn new(env: BTreeMap<String, String>) -> Self {
        let declared = match env.get(DECLARED).map(|raw| raw.trim()) {
            None | Some("") => HashMap::new(),
            Some(raw) => declared(raw).unwrap_or_else(|why| {
                tracing::error!("{DECLARED} is ignored: {why}");
                HashMap::new()
            }),
        };
        Self {
            env,
            declared,
            claude: Shelf::default(),
            cursor: Shelf::default(),
            opencode: Shelf::default(),
            pi: Shelf::default(),
            pause: PAUSE,
        }
    }

    fn set(&self, key: &str) -> Option<&str> {
        let value = self.env.get(key)?.trim();
        (!value.is_empty()).then_some(value)
    }

    fn uses_bedrock(&self) -> bool {
        matches!(self.set("CLAUDE_CODE_USE_BEDROCK"), Some("1" | "true"))
            || self.set("ANTHROPIC_BEDROCK_BASE_URL").is_some()
    }

    /// Whether there is anybody to ask for a new list.
    pub fn is_refreshable(&self, kind: &str) -> bool {
        if self.declared.contains_key(kind) {
            return false;
        }
        match kind {
            "claude_local" => !self.uses_bedrock() && self.set("ANTHROPIC_API_KEY").is_some(),
            "cursor" | "opencode_local" | "pi_local" => true,
            _ => false,
        }
    }

    /// The models of a type of adapter. `refresh` asks again at once where that
    /// starts no program.
    pub async fn list(
        self: &Arc<Self>,
        kind: &str,
        refresh: bool,
        stop: &CancellationToken,
    ) -> Vec<Model> {
        if let Some(declared) = self.declared.get(kind) {
            return declared.clone();
        }
        let source = match kind {
            "claude_local" if self.uses_bedrock() => {
                return in_claude_order(all_of(BEDROCK));
            }
            "claude_local" if self.set("ANTHROPIC_API_KEY").is_some() => Some(Source::Anthropic),
            "cursor" => Some(Source::Cursor),
            "opencode_local" => Some(Source::OpenCode),
            "pi_local" => Some(Source::Pi),
            _ => None,
        };
        if let Some(source) = source {
            // On its own, so that it is remembered also when whoever asked does
            // not wait for it.
            let (this, stop) = (Arc::clone(self), stop.clone());
            let asked = Instant::now();
            let found =
                tokio::spawn(async move { this.found(source, refresh, asked, &stop).await });
            match found.await {
                Ok(found) if !found.is_empty() => return found,
                Ok(_) => {}
                Err(err) => tracing::error!(%err, kind, "the models were not found out"),
            }
        }
        let known = all_of(known(kind));
        match kind {
            "claude_local" => in_claude_order(known),
            _ => known,
        }
    }

    async fn found(
        &self,
        source: Source,
        refresh: bool,
        asked: Instant,
        stop: &CancellationToken,
    ) -> Vec<Model> {
        let (shelf, fresh) = match source {
            Source::Anthropic if refresh => (&self.claude, self.pause),
            Source::Anthropic => (&self.claude, FRESH),
            Source::Cursor => (&self.cursor, FRESH),
            Source::OpenCode => (&self.opencode, FRESH),
            Source::Pi => (&self.pi, FRESH),
        };
        let mut shelf = shelf.lock().await;
        if let Some(found) = &*shelf
            && (found.at >= asked || found.at.elapsed() < fresh)
        {
            return found.models.clone();
        }
        let mut models = match source {
            Source::Anthropic => self.of_anthropic().await,
            Source::Cursor => self.of_cursor(stop).await,
            Source::OpenCode => self.of_opencode(stop).await,
            Source::Pi => self.of_pi(stop).await,
        };
        if models.is_empty()
            && let Some(old) = shelf.take()
        {
            models = old.models;
        }
        *shelf = Some(Found {
            at: Instant::now(),
            models: models.clone(),
        });
        models
    }

    pub async fn detect(&self, kind: &str) -> Option<Detected> {
        if kind != "hermes_local" {
            return None;
        }
        let path = self.home()?.join(".hermes").join("config.yaml");
        model_of_hermes(&tokio::fs::read_to_string(path).await.ok()?)
    }

    /// The home of the one who runs the server.
    pub(crate) fn home(&self) -> Option<PathBuf> {
        let home = PathBuf::from(self.set("HOME")?);
        home.is_absolute().then_some(home)
    }

    async fn of_anthropic(&self) -> Vec<Model> {
        match self.asked_anthropic().await {
            Ok(found) if !found.is_empty() => {
                in_claude_order(once(found.into_iter().chain(all_of(ANTHROPIC))))
            }
            Ok(_) => Vec::new(),
            Err(why) => {
                tracing::warn!(?why, "Anthropic did not tell its models");
                Vec::new()
            }
        }
    }

    async fn asked_anthropic(&self) -> Result<Vec<Model>, Lost> {
        let key = self.set("ANTHROPIC_API_KEY").ok_or(Lost::Failed)?;
        let base = self.set("ANTHROPIC_BASE_URL").unwrap_or(ANTHROPIC_API);
        let url = format!("{}/v1/models", base.trim_end_matches('/'));
        let mut key = HeaderValue::from_str(key).map_err(|_| Lost::Failed)?;
        key.set_sensitive(true);
        let request = client(ANTHROPIC_TIMEOUT)?
            .get(url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("x-api-key", key);
        let response = request.send().await.map_err(lost)?;
        if !response.status().is_success() {
            return Err(Lost::Failed);
        }
        let body = body_of(response, ANTHROPIC_MOST_BYTES).await?;
        let all = body["data"].as_array().into_iter().flatten();
        let one = |one: &Value| {
            let name = one["display_name"].as_str().unwrap_or_default();
            Some(Model::new(one["id"].as_str()?, name))
        };
        Ok(once(all.filter_map(one)))
    }

    async fn of_cursor(&self, stop: &CancellationToken) -> Vec<Model> {
        let Some(done) = self.runs("agent", &["models"], CURSOR_TIMEOUT, stop).await else {
            return Vec::new();
        };
        let all = format!("{}\n{}", done.stdout.text, done.stderr.text);
        if done.exit_code != Some(0) && lists_in(&all).is_empty() {
            return Vec::new();
        }
        let found = cursor_models(&done.stdout.text, &all);
        if found.is_empty() {
            return found;
        }
        once(found.into_iter().chain(all_of(CURSOR)))
    }

    async fn of_opencode(&self, stop: &CancellationToken) -> Vec<Model> {
        let command = self.set(OPENCODE_COMMAND).unwrap_or("opencode");
        let pauses = OPENCODE_PAUSES.into_iter().map(Some).chain([None]);
        for pause in pauses {
            let done = self.runs(command, &["models"], PROGRAM_TIMEOUT, stop).await;
            match done {
                Some(done) if done.exit_code == Some(0) => {
                    return opencode_models(&done.stdout.text);
                }
                Some(done) if !done.stopped => {}
                _ => return Vec::new(),
            }
            if let Some(pause) = pause {
                tokio::select! {
                    () = tokio::time::sleep(pause) => {}
                    () = stop.cancelled() => return Vec::new(),
                }
            }
        }
        tracing::warn!("`opencode models` failed");
        Vec::new()
    }

    async fn of_pi(&self, stop: &CancellationToken) -> Vec<Model> {
        let command = self.set(PI_COMMAND).unwrap_or("pi");
        let done = self.runs(command, &["--list-models"], PROGRAM_TIMEOUT, stop);
        match done.await {
            Some(done) if done.exit_code == Some(0) => {
                let (older, newer) = (&done.stdout.text, &done.stderr.text);
                pi_models(if newer.is_empty() { older } else { newer })
            }
            Some(_) => {
                tracing::warn!("`pi --list-models` failed");
                Vec::new()
            }
            None => Vec::new(),
        }
    }

    /// Run a program of the one who runs the server. None when it is not there.
    async fn runs(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        stop: &CancellationToken,
    ) -> Option<ShellOutcome> {
        let done = run_program_job(ProgramJob {
            program: program.to_owned(),
            args: args.iter().map(|&arg| arg.to_owned()).collect(),
            // Not where others could leave settings for it.
            cwd: self.home().unwrap_or_else(|| PathBuf::from("/")),
            env: self.for_programs(),
            timeout,
            stop: stop.clone(),
        });
        done.await
            .inspect_err(|err| tracing::debug!(%err, program, "not asked for its models"))
            .ok()
    }

    /// For a program with which somebody signs in: how to run here, and none of
    /// the keys of the server.
    pub(crate) fn for_sign_in(&self) -> BTreeMap<String, String> {
        let is_theirs = |key: &str| {
            let is_key = key == "AWS_BEARER_TOKEN_BEDROCK";
            !is_key && (OF_MACHINE.contains(&key) || key.starts_with("LC_"))
        };
        let own = self.env.iter().filter(|(key, _)| is_theirs(key));
        let mut env: BTreeMap<_, _> = own
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if self.set("PATH").is_none() {
            env.insert("PATH".to_owned(), PLAIN_PATH.to_owned());
        }
        env
    }

    fn for_programs(&self) -> BTreeMap<String, String> {
        let is_theirs = |key: &str| {
            let is_makers = OF_MAKERS.iter().any(|maker| key.starts_with(maker));
            is_makers || OF_MACHINE.contains(&key)
        };
        let mut env: BTreeMap<_, _> = self
            .env
            .iter()
            .filter(|(key, _)| is_theirs(key))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        if self.set("PATH").is_none() {
            env.insert("PATH".to_owned(), PLAIN_PATH.to_owned());
        }
        // Another name for the same key, which OpenCode looks for.
        const THEIRS: &str = "GOOGLE_GENERATIVE_AI_API_KEY";
        if self.set(THEIRS).is_none()
            && let Some(key) = self.set("GEMINI_API_KEY")
        {
            env.insert(THEIRS.to_owned(), key.to_owned());
        }
        env.insert(
            "OPENCODE_DISABLE_PROJECT_CONFIG".to_owned(),
            "true".to_owned(),
        );
        env
    }
}

fn known(kind: &str) -> Known {
    match kind {
        "claude_local" => ANTHROPIC,
        "codex_local" => OPENAI,
        "cursor" => CURSOR,
        "gemini_local" => GOOGLE,
        "grok_local" => XAI,
        "kimi_local" => KIMI,
        "opencode_local" => OPENCODE,
        _ => &[],
    }
}

/// How many models are known without asking.
pub fn count(kind: &str) -> usize {
    known(kind).len()
}

/// The models known without asking.
pub fn known_of(kind: &str) -> Vec<Model> {
    all_of(known(kind))
}

fn all_of(known: Known) -> Vec<Model> {
    known
        .iter()
        .map(|(id, label)| Model::new(id, label))
        .collect()
}

/// Each once, as it came first.
fn once(models: impl IntoIterator<Item = Model>) -> Vec<Model> {
    let mut seen = BTreeSet::new();
    let is_new = |model: &Model| !model.id.is_empty() && seen.insert(model.id.clone());
    models.into_iter().filter(is_new).collect()
}

fn declared(raw: &str) -> Result<HashMap<String, Vec<Model>>, String> {
    let all: Value = serde_json::from_str(raw).map_err(|err| format!("no valid JSON: {err}"))?;
    let all = all.as_object().ok_or("must be an object of lists")?;
    let mut lists = HashMap::new();
    for (kind, list) in all {
        let list = list.as_array().ok_or(format!("{kind} must be a list"))?;
        let one = |one: &Value| {
            let id = one["id"].as_str().filter(|id| !id.trim().is_empty())?;
            Some(Model::new(id, one["label"].as_str().unwrap_or_default()))
        };
        let list: Option<Vec<_>> = list.iter().map(one).collect();
        let list = list.ok_or(format!("each model of {kind} needs an id"))?;
        if !list.is_empty() {
            lists.insert(kind.clone(), list);
        }
    }
    Ok(lists)
}

// -- What the programs write --------------------------------------------------

/// What follows each "available models:", there or on the next line.
fn lists_in(text: &str) -> Vec<&str> {
    // Only ASCII changes, so places stay the same.
    let small = text.to_ascii_lowercase();
    let after = |(at, head): (usize, &str)| {
        let rest = &text[at + head.len()..];
        let rest = rest.strip_prefix(['s', 'S']).unwrap_or(rest);
        let list = rest.strip_prefix(':')?.trim_start();
        Some(list.lines().next().unwrap_or_default())
    };
    small
        .match_indices("available model")
        .filter_map(after)
        .collect()
}

fn cursor_models(stdout: &str, all: &str) -> Vec<Model> {
    let mut found = Vec::new();
    let mut add = |raw: &str| {
        let quotes = |c: char| matches!(c, '"' | '\'' | '`');
        let mut id = raw.trim().trim_matches(quotes);
        // Such as "(default)".
        if let Some((name, _)) = id.split_once('(').filter(|_| id.trim_end().ends_with(')')) {
            id = name;
        }
        let id = id.trim();
        let is_plain = |c: char| c.is_ascii_alphanumeric() || "._/-".contains(c);
        if id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(is_plain) {
            found.push(Model::new(id, id));
        }
    };
    if let Ok(body) = serde_json::from_str::<Value>(stdout) {
        for list in [&body, &body["models"], &body["data"]] {
            for one in list.as_array().into_iter().flatten() {
                add(one.as_str().or(one["id"].as_str()).unwrap_or_default());
            }
        }
    }
    for list in lists_in(all) {
        list.split(',').for_each(&mut add);
    }
    for line in all.lines().map(str::trim) {
        let line = match line.strip_prefix(['-', '*']) {
            Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim(),
            _ => line,
        };
        if !line.contains(' ') {
            add(line);
        }
    }
    once(found)
}

fn opencode_models(stdout: &str) -> Vec<Model> {
    let one = |line: &str| {
        let id = line.split_whitespace().next()?;
        let (provider, model) = id.split_once('/')?;
        (!provider.is_empty() && !model.is_empty()).then(|| Model::new(id, id))
    };
    by_name(once(stdout.lines().filter_map(one)))
}

/// The first two columns, which have two or more spaces between them. A head
/// can have a warning over it.
fn pi_models(output: &str) -> Vec<Model> {
    let is_head = |line: &str| line.contains("provider") || line.contains("model");
    let head = output.lines().next().is_some_and(is_head);
    let one = |line: &str| {
        let columns = line.trim().split("  ").map(str::trim);
        let mut columns = columns.filter(|column| !column.is_empty());
        let (provider, model) = (columns.next()?, columns.next()?);
        let id = format!("{provider}/{model}");
        ((provider, model) != ("provider", "model")).then(|| Model::new(&id, &id))
    };
    by_name(once(output.lines().skip(head.into()).filter_map(one)))
}

/// As a person sorts: small and capital letters alike, 9 before 10.
fn by_name(mut models: Vec<Model>) -> Vec<Model> {
    const SIGNS: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    models.sort_by_cached_key(|model| {
        let mut parts: Vec<(u8, u64)> = Vec::new();
        let mut was_digit = false;
        for c in model.id.chars().flat_map(char::to_lowercase) {
            let digit = c.to_digit(10).map(u64::from);
            if was_digit
                && let Some(digit) = digit
                && let Some((_, number)) = parts.last_mut()
            {
                *number = number.saturating_mul(10).saturating_add(digit);
                continue;
            }
            was_digit = digit.is_some();
            parts.push(match (digit, SIGNS.find(c)) {
                (Some(digit), _) => (1, digit),
                (None, Some(place)) => (0, place as u64),
                (None, None) => (2, u64::from(u32::from(c))),
            });
        }
        parts
    });
    models
}

/// The settings of Hermes are read line by line, as TS does: `model:` and what
/// is further in below it.
fn model_of_hermes(settings: &str) -> Option<Detected> {
    let (mut model, mut provider) = (String::new(), String::new());
    let mut inside = false;
    for line in settings.lines().map(str::trim_end) {
        if line == "model:" {
            inside = true;
            continue;
        }
        let is_further_in = line.starts_with(char::is_whitespace);
        if !is_further_in && !line.is_empty() && !line.starts_with('#') {
            inside = false;
        }
        let Some((key, value)) = line.split_once(':').filter(|_| inside) else {
            continue;
        };
        let value = value.split('#').next().unwrap_or_default().trim();
        let quotes = ['"', '\''];
        let value = value.strip_prefix(quotes).unwrap_or(value);
        let value = value.strip_suffix(quotes).unwrap_or(value).to_owned();
        match key.trim() {
            "default" => model = value,
            "provider" => provider = value,
            _ => {}
        }
    }
    (!model.is_empty()).then_some(Detected {
        model,
        provider,
        source: "config",
    })
}

// -- The order of Claude's models ---------------------------------------------

const FAMILIES: [&str; 5] = ["fable", "mythos", "opus", "sonnet", "haiku"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Release {
    family: usize,
    version: (u32, u32),
    /// A certain state of it, not just its name.
    is_pinned: bool,
    day: u32,
}

fn number(text: &str) -> Option<u32> {
    let is_number = !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse().ok().filter(|_| is_number)
}

fn release(id: &str) -> Option<Release> {
    let id = id.trim().to_lowercase();
    let mut id = id.strip_suffix("[1m]").unwrap_or(&id);
    // As AWS calls them: us.anthropic.claude-sonnet-4-5-20250929-v2:0
    if let Some((region, rest)) = id.split_once(".anthropic.")
        && region.bytes().all(|byte| byte.is_ascii_lowercase())
    {
        id = rest;
    }
    let (mut is_pinned, mut day) = (false, 0);
    if let Some((rest, revision)) = id.rsplit_once("-v") {
        let (major, minor) = revision.split_once(':').unwrap_or((revision, "0"));
        if number(major).is_some() && number(minor).is_some() {
            (id, is_pinned) = (rest, true);
        }
    }
    if let Some((rest, date)) = id.rsplit_once('-')
        && date.len() == 8
        && let Some(date) = number(date)
    {
        (id, is_pinned, day) = (rest, true, date);
    }
    let id = id.strip_suffix("-latest").unwrap_or(id);
    let parts: Vec<&str> = id.strip_prefix("claude-")?.split('-').collect();
    let (family, major, minor) = match parts[..] {
        [a, b] if number(a).is_some() => (b, a, "0"),
        [a, b] => (a, b, "0"),
        [a, b, c] if number(a).is_some() => (c, a, b),
        [a, b, c] => (a, b, c),
        _ => return None,
    };
    Some(Release {
        family: FAMILIES.iter().position(|&one| one == family)?,
        version: (number(major)?, number(minor)?),
        is_pinned,
        day,
    })
}

/// The newest of each family first, then the older ones, then what has a name
/// of another kind, as it came.
fn in_claude_order(mut models: Vec<Model>) -> Vec<Model> {
    let mut newest = [(0, 0); FAMILIES.len()];
    for release in models.iter().filter_map(|model| release(&model.id)) {
        let newest = &mut newest[release.family];
        *newest = release.version.max(*newest);
    }
    models.sort_by_cached_key(|model| match release(&model.id) {
        None => (2, None),
        Some(one) => {
            let is_old = one.version != newest[one.family];
            let place = (
                one.family,
                Reverse(one.version),
                one.is_pinned,
                Reverse(one.day),
            );
            (u8::from(is_old), Some(place))
        }
    });
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(models: &[Model]) -> Vec<&str> {
        models.iter().map(|model| model.id.as_str()).collect()
    }

    fn with(env: &[(&str, &str)]) -> Arc<AdapterModels> {
        let own = |(key, value): &(&str, &str)| ((*key).to_owned(), (*value).to_owned());
        let mut models = AdapterModels::new(env.iter().map(own).collect());
        models.pause = Duration::ZERO;
        Arc::new(models)
    }

    async fn listed(models: &Arc<AdapterModels>, kind: &str, refresh: bool) -> Vec<Model> {
        models.list(kind, refresh, &CancellationToken::new()).await
    }

    /// A folder with a program that notes each time it runs.
    #[cfg(unix)]
    struct Machine(PathBuf);

    #[cfg(unix)]
    impl Machine {
        fn new(program: &str, does: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let folder = std::env::temp_dir().join(format!("p44-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&folder).unwrap();
            let path = folder.join(program);
            let text = format!("#!/bin/sh\necho \"$@\" >> runs\n{does}\n");
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self(folder)
        }

        fn models(&self, more: &[(&str, &str)]) -> Arc<AdapterModels> {
            let home = self.0.to_str().unwrap();
            let path = format!("{home}:/usr/bin:/bin");
            let mut env = vec![("HOME", home), ("PATH", path.as_str())];
            env.extend_from_slice(more);
            with(&env)
        }

        fn runs(&self) -> Vec<String> {
            let runs = std::fs::read_to_string(self.0.join("runs")).unwrap_or_default();
            runs.lines().map(str::to_owned).collect()
        }
    }

    #[cfg(unix)]
    impl Drop for Machine {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn claude_is_shown_newest_first() {
        let some = [
            "claude-3-5-haiku-latest",
            "other",
            "claude-opus-4-8",
            "claude-sonnet-5",
            "claude-opus-5-5-20260901",
            "claude-opus-5-5",
            "claude-opus-5-5-20261001",
            "claude-haiku-4-5",
            "claude-new-5",
        ];
        let models = some.map(|id| Model::new(id, "")).into();
        let sorted = in_claude_order(models);
        assert_eq!(
            ids(&sorted),
            [
                "claude-opus-5-5",
                "claude-opus-5-5-20261001",
                "claude-opus-5-5-20260901",
                "claude-sonnet-5",
                "claude-haiku-4-5",
                "claude-opus-4-8",
                "claude-3-5-haiku-latest",
                "other",
                "claude-new-5",
            ]
        );
        let aws = release("us.anthropic.claude-sonnet-4-5-20250929-v2:0").unwrap();
        assert_eq!((aws.family, aws.version, aws.day), (3, (4, 5), 20250929));
        assert_eq!(in_claude_order(all_of(ANTHROPIC)), all_of(ANTHROPIC));
    }

    #[test]
    fn the_programs_are_understood() {
        let text = "Available models: auto, gpt-9 (default)\n- composer-2\nnot a model\n";
        let found = cursor_models(text, text);
        assert_eq!(ids(&found), ["auto", "gpt-9", "composer-2"]);
        let text = r#"{"models":["a-1",{"id":"b-2"}],"data":[{"name":"c"}]}"#;
        assert_eq!(ids(&cursor_models(text, text)), ["a-1", "b-2"]);
        let text = "Available models:\n  composer-2 (default), gpt-9\n";
        assert_eq!(ids(&cursor_models(text, text)), ["composer-2", "gpt-9"]);

        let text = "b/two\na/m-10 x\na/m-9\nB/One\nnothing\n/x\ny/\na/m-9\n";
        let found = opencode_models(text);
        assert_eq!(ids(&found), ["a/m-9", "a/m-10", "B/One", "b/two"]);

        let text = "Warning: old\nprovider  model\nzai  glm-5\n";
        assert_eq!(ids(&pi_models(text)), ["zai/glm-5"]);
        let text = "provider   model    context\nzai   glm-5    200K\nxai  grok-4   1M\nalone\n";
        assert_eq!(ids(&pi_models(text)), ["xai/grok-4", "zai/glm-5"]);
    }

    #[test]
    fn hermes_tells_its_model() {
        let text = "other:\n  default: no\nmodel:\n  default: \"glm-5\" # mine\n\n# note\n  \
                    provider: zai\n  api_key: hidden\nlast:\n  provider: no\n";
        let found = model_of_hermes(text).unwrap();
        assert_eq!((&*found.model, &*found.provider), ("glm-5", "zai"));
        assert_eq!(found.source, "config");
        assert_eq!(model_of_hermes("model:\n  provider: zai\n"), None);
        assert_eq!(model_of_hermes("model: glm-5\n"), None);
    }

    #[tokio::test]
    async fn who_runs_the_server_has_the_last_word() {
        let lists = r#"{"claude_local":[{"id":"mine"},{"id":"b","label":"B"}],"cursor":[]}"#;
        let models = with(&[(DECLARED, lists), ("ANTHROPIC_API_KEY", "k")]);
        let found = listed(&models, "claude_local", true).await;
        assert_eq!(found, [Model::new("mine", "mine"), Model::new("b", "B")]);
        assert!(!models.is_refreshable("claude_local"));
        assert!(models.is_refreshable("cursor"));

        let wrong = with(&[(DECLARED, r#"{"codex_local":[{"label":"no id"}]}"#)]);
        let found = listed(&wrong, "codex_local", false).await;
        assert_eq!(found.len(), count("codex_local"));

        let aws = with(&[("CLAUDE_CODE_USE_BEDROCK", "1"), ("ANTHROPIC_API_KEY", "k")]);
        let found = listed(&aws, "claude_local", false).await;
        assert_eq!(found, in_claude_order(all_of(BEDROCK)));
        assert!(!aws.is_refreshable("claude_local"));
    }

    #[tokio::test]
    async fn anthropic_is_asked_with_the_key_of_the_server() {
        use axum::http::HeaderMap;
        let asked = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let counted = asked.clone();
        let answer = move |headers: HeaderMap| async move {
            assert_eq!(headers["x-api-key"], "the-key");
            assert_eq!(headers["anthropic-version"], ANTHROPIC_VERSION);
            // The third time it is out of order.
            match counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                2 => serde_json::json!({ "error": "no" }).to_string(),
                _ => serde_json::json!({ "data": [
                    { "id": "claude-opus-9", "display_name": "Claude Opus 9" }, { "id": 4 },
                    { "id": "claude-opus-5-5", "display_name": "Their name" },
                ] })
                .to_string(),
            }
        };
        let app = axum::Router::new().route("/v1/models", axum::routing::get(answer));
        let door = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", door.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(door, app).await.unwrap() });
        let models = with(&[
            ("ANTHROPIC_API_KEY", "the-key"),
            ("ANTHROPIC_BASE_URL", base.as_str()),
        ]);
        assert!(models.is_refreshable("claude_local"));
        let count = || asked.load(std::sync::atomic::Ordering::SeqCst);
        let first = listed(&models, "claude_local", false).await;
        assert!(first.contains(&Model::new("claude-opus-9", "Claude Opus 9")));
        assert!(first.contains(&Model::new("claude-opus-5-5", "Their name")));
        assert_eq!(first.len(), all_of(ANTHROPIC).len() + 1);
        assert_eq!(listed(&models, "claude_local", false).await, first);
        assert_eq!(count(), 1);
        listed(&models, "claude_local", true).await;
        assert_eq!(listed(&models, "claude_local", true).await, first);
        assert_eq!(count(), 3);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_program_is_run_once_and_without_our_secrets() {
        let machine = Machine::new(
            "pi",
            "env > seen\necho 'provider  model' >&2\necho 'zai  glm-5' >&2",
        );
        let models = machine.models(&[
            ("PAPERCLIP_SIGNING_SECRET", "ours"),
            ("DATABASE_URL", "ours"),
            ("VERCEL_OIDC_TOKEN", "ours"),
            ("ZAI_API_KEY", "theirs"),
        ]);
        let both = tokio::join!(
            listed(&models, "pi_local", false),
            listed(&models, "pi_local", true)
        );
        assert_eq!(ids(&both.0), ["zai/glm-5"]);
        assert_eq!(both.0, both.1);
        assert_eq!(machine.runs(), ["--list-models"]);
        let seen = std::fs::read_to_string(machine.0.join("seen")).unwrap();
        assert!(seen.contains("ZAI_API_KEY=theirs") && !seen.contains("ours"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_answer_is_kept_also_when_nobody_waits_for_it() {
        let machine = Machine::new("opencode", "sleep 1; echo a/one");
        let models = machine.models(&[]);
        for _ in 0..3 {
            let soon = Duration::from_millis(100);
            let left = tokio::time::timeout(soon, listed(&models, "opencode_local", false));
            assert!(left.await.is_err());
        }
        let found = listed(&models, "opencode_local", false).await;
        assert_eq!(ids(&found), ["a/one"]);
        assert_eq!(machine.runs(), ["models"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn without_an_answer_the_known_models_are_shown() {
        let machine = Machine::new("agent", "echo broken; exit 1");
        let models = machine.models(&[]);
        for _ in 0..2 {
            let found = listed(&models, "cursor", false).await;
            assert_eq!(found, all_of(CURSOR));
        }
        // Not again each time that somebody looks.
        assert_eq!(machine.runs().len(), 1);
        // It is not on this machine, so nobody waits for it.
        let command = [(OPENCODE_COMMAND, "/not/there")];
        let found = listed(&machine.models(&command), "opencode_local", false).await;
        assert_eq!(found, all_of(OPENCODE));
        assert!(listed(&models, "openclaw_gateway", false).await.is_empty());
    }
}
