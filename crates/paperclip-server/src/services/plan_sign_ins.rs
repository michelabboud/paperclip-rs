//! People sign in to a plan of an AI provider with its program on this server
//! (P75; TS `services/local-ai-login.ts`, `local-ai-browser-login.ts`,
//! `local-ai-credentials.ts`).
//!
//! The program works in a folder of its own, so that it neither finds nor
//! changes the sign-in of the server's user. What it shows is never logged.

use std::collections::{BTreeMap, HashMap};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use nix::libc;
use paperclip_adapters::terminal::{Terminal, TerminalJob};
use paperclip_db::plan_sign_ins::{CANCELLED, PlanSignIn, TIMED_OUT};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::sync::oneshot;
use tokio::time::{Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::agent_files::blocking;
use super::ai_account_probe::probe_usage;
use super::sign_in_screens as screens;
use crate::AppState;
use crate::auth::sha256_hex;
use crate::config::{Config, DeploymentMode};
use crate::error::ApiError;

/// So long an attempt can be used, and so long its program works on it.
const VALID: time::Duration = time::Duration::minutes(30);
const LONGEST: Duration = Duration::from_secs(15 * 60);
/// How long Claude may take to make a sign-in of a code.
const EXCHANGE: Duration = Duration::from_secs(45);
/// Its field takes what is typed at once for a paste, also the return key.
const AFTER_CODE: Duration = Duration::from_millis(150);
/// How long a program may still take when it is done, or is stopped.
const TO_END: Duration = Duration::from_secs(5);
const MOST_AT_ONCE: usize = 8;
const LONGEST_SCREEN: usize = 64 * 1024;
const LONGEST_SIGN_IN: u64 = 64 * 1024;
const LOOK: Duration = Duration::from_secs(60);
const MOST_LATE: i64 = 32;
/// A folder that belongs to no attempt is one of a deleted company, or of an
/// attempt that begins right now.
const FORGOTTEN: Duration = Duration::from_secs(60 * 60);
const FOLDERS: &str = "ai-local-logins";
const OF_CLAUDE: &str = ".credentials.json";
const AGAIN: &str = "This sign-in attempt has expired or was cancelled. Start sign-in again.";
const NOT_VERIFIED: &str = "Could not verify the local subscription. Finish browser sign-in for \
                            this connection, then try Connect again.";

/// How to sign in to a provider.
struct Program {
    name: &'static str,
    label: &'static str,
    args: &'static [&'static str],
    /// The variable with the folder of its own files.
    home: &'static str,
}

fn program_of(provider: &str) -> Option<Program> {
    const WITH_CODE: &[&str] = &["login", "--device-auth"];
    let (name, label, args, home): (_, _, &[&str], _) = match provider {
        "anthropic" => (
            "claude",
            "Claude Code",
            &["setup-token"],
            "CLAUDE_CONFIG_DIR",
        ),
        "openai" => ("codex", "Codex", WITH_CODE, "CODEX_HOME"),
        "xai" => ("grok", "Grok", WITH_CODE, "GROK_HOME"),
        _ => return None,
    };
    Some(Program {
        name,
        label,
        args,
        home,
    })
}

/// Whether people may have programs started on this server to sign in (TS
/// `supportsLocalAiLogin`).
pub(crate) fn is_offered(state: &AppState) -> bool {
    let Config {
        deployment_mode,
        deployment_exposure,
        ..
    } = &state.config;
    *deployment_mode != DeploymentMode::Authenticated
        || deployment_exposure != "public"
        || state.trusted_runtime_host.is_some()
}

/// What somebody is told of the program.
#[derive(Debug, Default, Clone)]
struct Shown {
    address: Option<String>,
    code: Option<String>,
    /// How it ended. An error is for whoever signs in.
    ended: Option<Result<(), String>>,
    /// A digest of the last sign-in that the provider took.
    verified: Option<String>,
}

/// A program at work for somebody.
#[derive(Debug)]
struct Live {
    shown: Mutex<Shown>,
    /// Takes the code of Claude, once.
    code: Mutex<Option<oneshot::Sender<String>>>,
    stop: CancellationToken,
    gone: CancellationToken,
}

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The programs that this server has at work.
#[derive(Debug, Default, Clone)]
pub struct SignIns(Arc<Mutex<HashMap<Uuid, Arc<Live>>>>);

impl SignIns {
    fn get(&self, id: Uuid) -> Option<Arc<Live>> {
        lock(&self.0).get(&id).cloned()
    }

    /// One more, if there is none for this yet.
    fn add(&self, id: Uuid, live: Live) -> Result<Option<Arc<Live>>, ApiError> {
        let mut all = lock(&self.0);
        if all.contains_key(&id) {
            return Ok(None);
        }
        let at_work = all.values().filter(|live| !live.gone.is_cancelled());
        if at_work.count() >= MOST_AT_ONCE {
            return Err(ApiError::too_many_requests(
                "Many people are signing in right now. Try again shortly.",
            ));
        }
        let live = Arc::new(live);
        all.insert(id, live.clone());
        Ok(Some(live))
    }

    /// Stop one, and wait until its program is gone.
    async fn stop(&self, id: Uuid) -> Result<(), ApiError> {
        let Some(live) = self.get(id) else {
            return Ok(());
        };
        live.stop.cancel();
        let gone = tokio::time::timeout(2 * TO_END, live.gone.cancelled());
        gone.await.map_err(|_| {
            ApiError::validation("The previous sign-in is still stopping. Retry shortly.")
        })?;
        lock(&self.0).remove(&id);
        Ok(())
    }
}

fn folders(config: &Config) -> PathBuf {
    let instance = config
        .paperclip_home
        .join("instances")
        .join(&config.instance_id);
    instance.join(FOLDERS)
}

fn folder_of(config: &Config, id: Uuid) -> PathBuf {
    folders(config).join(id.to_string())
}

/// It is there already when somebody comes back to an attempt.
fn make_folder(folder: &Path, provider: &str) -> std::io::Result<()> {
    let mut private = std::fs::DirBuilder::new();
    private.recursive(true).mode(0o700).create(folder)?;
    if provider != "openai" {
        return Ok(());
    }
    // Else it could put the sign-in into the keyring of the server's user.
    match private_file(&folder.join("config.toml")) {
        Ok(mut file) => file.write_all(b"cli_auth_credentials_store = \"file\"\n"),
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut how = std::fs::OpenOptions::new();
    how.write(true).create_new(true).mode(0o600).open(path)
}

fn remove_folder(folder: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(folder) {
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// Take away what an attempt got. The next look finds what stays here.
async fn clear(config: &Config, id: Uuid) {
    let folder = folder_of(config, id);
    let done = blocking(move || remove_folder(&folder).map_err(|err| cannot(&err)));
    if let Err(err) = done.await {
        tracing::error!(attempt = %id, %err, "what is left of a sign-in stays for now");
    }
}

fn cannot(err: &std::io::Error) -> ApiError {
    ApiError::internal(format!("The folder of a sign-in: {err}"))
}

/// Begin to sign in, or go on with what the person began for the same account.
pub(crate) async fn start(
    state: &AppState,
    (company, person, provider): (Uuid, &str, &str),
    intent: &Value,
    restart: bool,
) -> Result<PlanSignIn, ApiError> {
    const OTHER: &str = "Another sign-in is still open. Finish it, or choose Start sign-in again \
                         to replace a local attempt.";
    let program = program_of(provider).ok_or_else(|| {
        ApiError::validation("Signing in to this provider is not available on this server.")
    })?;
    let store = &state.store;
    if let Some(waits) = store
        .waiting_plan_sign_in(company, person, provider)
        .await?
    {
        if waits.is_open() && !restart {
            if !is_same(&waits.intent, intent) {
                return Err(ApiError::validation(OTHER));
            }
            run(state, &waits, &program).await?;
            return Ok(waits);
        }
        give_up(state, waits.id, CANCELLED).await?;
    }
    let id = Uuid::new_v4();
    let folder = folder_of(&state.config, id);
    let of = provider.to_owned();
    blocking(move || make_folder(&folder, &of).map_err(|err| cannot(&err))).await?;
    let until = OffsetDateTime::now_utc() + VALID;
    let begun = store.begin_plan_sign_in(id, (company, person, provider), intent, until);
    let begun = match begun.await {
        Ok(Some(begun)) => begun,
        other => {
            clear(&state.config, id).await;
            other?;
            return Err(ApiError::validation(OTHER));
        }
    };
    if let Err(err) = run(state, &begun, &program).await {
        give_up(state, id, CANCELLED).await?;
        return Err(err);
    }
    Ok(begun)
}

/// Whether two are for the same account. A name can still change.
pub(crate) fn is_same(one: &Value, other: &Value) -> bool {
    let agents = |of: &Value| {
        let ids = of["agentIds"].as_array().into_iter().flatten();
        let mut ids: Vec<String> = ids.map(ToString::to_string).collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    };
    let same = ["provider", "ownership", "connectionId", "allAgents"];
    same.iter().all(|key| one[*key] == other[*key]) && agents(one) == agents(other)
}

/// Stop the program of an attempt that nobody can use any more, and take away
/// what it got.
async fn give_up(state: &AppState, id: Uuid, status: &str) -> Result<bool, ApiError> {
    state.sign_ins.stop(id).await?;
    let ended = state.store.end_plan_sign_in(id, status).await?;
    clear(&state.config, id).await;
    Ok(ended)
}

/// Whether there was anything left to call off.
pub(crate) async fn cancel(state: &AppState, id: Uuid) -> Result<bool, ApiError> {
    give_up(state, id, CANCELLED).await
}

/// Have the program work for an attempt, unless it does already.
async fn run(state: &AppState, of: &PlanSignIn, program: &Program) -> Result<(), ApiError> {
    let (sender, code) = oneshot::channel();
    let live = Live {
        shown: Mutex::default(),
        code: Mutex::new(Some(sender).filter(|_| of.provider == "anthropic")),
        stop: state.shutdown.child_token(),
        gone: CancellationToken::new(),
    };
    let Some(live) = state.sign_ins.add(of.id, live)? else {
        return Ok(());
    };
    let folder = folder_of(&state.config, of.id);
    let (there, provider) = (folder.clone(), of.provider.clone());
    let made = blocking(move || make_folder(&there, &provider).map_err(|err| cannot(&err)));
    if let Err(err) = made.await {
        live.gone.cancel();
        lock(&state.sign_ins.0).remove(&of.id);
        return Err(err);
    }
    let mut env = state.adapter_models.for_sign_in();
    for (key, value) in [("TERM", "xterm-256color"), ("BROWSER", "true")] {
        env.insert(key.to_owned(), value.to_owned());
    }
    let home = folder.to_string_lossy().into_owned();
    env.insert(program.home.to_owned(), home);
    let work = Work {
        provider: of.provider.clone(),
        label: program.label,
        job: TerminalJob {
            program: program.name.into(),
            args: program.args.iter().map(|&arg| arg.to_owned()).collect(),
            cwd: folder,
            env,
        },
        live,
        code,
    };
    state.workspace_jobs.spawn(work.done());
    Ok(())
}

struct Work {
    provider: String,
    label: &'static str,
    job: TerminalJob,
    live: Arc<Live>,
    code: oneshot::Receiver<String>,
}

impl Work {
    async fn done(self) {
        // Also when this breaks off.
        let _gone = self.live.gone.clone().drop_guard();
        let live = self.live.clone();
        let ended = self.sign_in().await;
        let mut shown = lock(&live.shown);
        shown.ended = Some(ended);
    }

    async fn sign_in(self) -> Result<(), String> {
        const ENDED: &str = "Sign-in ended before the account was connected. Start sign-in again.";
        let Self {
            provider,
            label,
            job,
            live,
            code,
        } = self;
        let terminal = Terminal::start(&job).map_err(|err| {
            tracing::warn!(%err, program = label, "a program to sign in with does not start");
            let name = job.program.display();
            if err.kind() == ErrorKind::NotFound {
                format!(
                    "Browser sign-in requires {label}. Install it on this execution host and \
                     ensure {name} is on Paperclip's PATH, then start sign-in again."
                )
            } else {
                format!("{label} could not be started on this host.")
            }
        })?;
        let mut session = Session {
            terminal,
            screen: Vec::new(),
            until: Instant::now() + LONGEST,
        };
        let done = match provider.as_str() {
            "anthropic" => session.with_claude(&live, code, &job.cwd).await,
            "xai" => session.with_grok(&live).await,
            _ => session.with_codex(&live).await,
        };
        let is_over = done.is_ok();
        let within = if is_over { TO_END } else { Duration::ZERO };
        let status = session.terminal.end(within).await;
        match done {
            Err(why) => Err(why.unwrap_or_else(|| ENDED.to_owned())),
            // Its token is there, however it goes on from here.
            Ok(()) if provider == "anthropic" => Ok(()),
            Ok(()) if status.is_ok_and(|status| status.success()) => Ok(()),
            Ok(()) => Err(ENDED.to_owned()),
        }
    }
}

/// Why it did not come to a sign-in, when there is more to say than that.
type Ended = Result<(), Option<String>>;

struct Session {
    terminal: Terminal,
    screen: Vec<u8>,
    until: Instant,
}

impl Session {
    /// Read more of the screen. False when the program is gone.
    async fn more(&mut self, live: &Live) -> Result<bool, Option<String>> {
        let read = tokio::select! {
            () = live.stop.cancelled() => return Err(None),
            () = tokio::time::sleep_until(self.until) => return Err(None),
            read = self.terminal.read() => read,
        };
        let read = read.map_err(|err| {
            tracing::warn!(%err, "the terminal of a sign-in cannot be read");
            None::<String>
        })?;
        self.screen.extend_from_slice(&read);
        let over = self.screen.len().saturating_sub(LONGEST_SCREEN);
        self.screen.drain(..over);
        Ok(!read.is_empty())
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.screen).into_owned()
    }

    /// Read on until the program is gone.
    async fn rest(&mut self, live: &Live) -> Ended {
        while self.more(live).await? {
            self.screen.clear();
        }
        Ok(())
    }

    async fn with_codex(&mut self, live: &Live) -> Ended {
        while self.more(live).await? {
            if let Some((address, code)) = screens::of_codex(&self.text()) {
                let mut shown = lock(&live.shown);
                (shown.address, shown.code) = (Some(address), Some(code));
                break;
            }
        }
        self.rest(live).await
    }

    async fn with_grok(&mut self, live: &Live) -> Ended {
        const DOWN: &[u8] = b"\x1b[B";
        let mut has_chosen = false;
        while self.more(live).await? {
            let text = self.text();
            let choice = screens::menu_of_grok(&text).filter(|_| !has_chosen);
            if let Some(down) = choice {
                has_chosen = true;
                self.screen.clear();
                self.type_in(&DOWN.repeat(down)).await?;
                self.type_in(b"\r").await?;
            } else if let Some((address, code)) = screens::of_grok(&text) {
                let mut shown = lock(&live.shown);
                (shown.address, shown.code) = (Some(address), code);
                break;
            }
        }
        self.rest(live).await
    }

    async fn type_in(&self, text: &[u8]) -> Ended {
        let typed = tokio::time::timeout(TO_END, self.terminal.write(text)).await;
        match typed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                tracing::warn!(%err, "nothing can be typed for a sign-in");
                Err(None)
            }
            Err(_) => Err(None),
        }
    }

    async fn with_claude(
        &mut self,
        live: &Live,
        code: oneshot::Receiver<String>,
        folder: &Path,
    ) -> Ended {
        let address = loop {
            if !self.more(live).await? {
                return Err(None);
            }
            if let Some(address) = screens::of_claude(&self.text()) {
                break address;
            }
        };
        let state = reqwest::Url::parse(&address).ok().and_then(|address| {
            let mut pairs = address.query_pairs();
            pairs
                .find(|(name, _)| name == "state")
                .map(|(_, state)| state.into_owned())
        });
        lock(&live.shown).address = Some(address);
        let mut code = std::pin::pin!(code);
        // It draws on while somebody signs in.
        let code = loop {
            tokio::select! {
                code = &mut code => break code.map_err(|_| None::<String>)?,
                more = self.more(live) => if !more? {
                    return Err(None);
                },
            }
        };
        if let (Some(state), Some((_, of))) = (&state, code.split_once('#'))
            && state != of
        {
            return Err(Some(
                "That code belongs to a different sign-in. Start sign-in again and paste the \
                 code from the new tab."
                    .to_owned(),
            ));
        }
        let text = self.text();
        let takes_pastes = text.rfind("\x1b[?2004h") > text.rfind("\x1b[?2004l");
        self.screen.clear();
        let typed = if takes_pastes {
            format!("\x1b[200~{code}\x1b[201~")
        } else {
            code
        };
        self.type_in(typed.as_bytes()).await?;
        tokio::time::sleep(AFTER_CODE).await;
        self.type_in(b"\r").await?;
        self.until = Instant::now() + EXCHANGE;
        loop {
            let is_there = match self.more(live).await {
                Err(None) if !live.stop.is_cancelled() => {
                    return Err(Some(
                        "Claude did not confirm the code in time. Start sign-in again to get a \
                         new code."
                            .to_owned(),
                    ));
                }
                other => other?,
            };
            let text = self.text();
            if screens::is_refused_by_claude(&text) {
                return Err(Some(
                    "Claude could not finish sign-in. Start sign-in again and use the code from \
                     the new sign-in tab."
                        .to_owned(),
                ));
            }
            if let Some(token) = screens::token_of_claude(&text) {
                self.screen.clear();
                return keep_token(folder, &token);
            }
            if !is_there {
                return Err(None);
            }
        }
    }
}

/// Keep the token of Claude where the program itself would. It is short.
fn keep_token(folder: &Path, token: &str) -> Ended {
    let text = json!({ "claudeAiOauth": { "accessToken": token } }).to_string();
    let kept =
        private_file(&folder.join(OF_CLAUDE)).and_then(|mut file| file.write_all(text.as_bytes()));
    kept.map_err(|err| {
        tracing::error!(%err, "a sign-in to Claude cannot be kept");
        None
    })
}

/// A file with a sign-in, when nobody else can have written it.
fn read_private(path: &Path) -> Option<String> {
    let mut how = std::fs::OpenOptions::new();
    let file = how
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let file = file.open(path).ok()?;
    let what = file.metadata().ok()?;
    let is_private = what.is_file()
        && what.mode() & 0o077 == 0
        && what.uid() == path.parent()?.metadata().ok()?.uid()
        && what.len() <= LONGEST_SIGN_IN;
    let mut text = String::new();
    file.take(LONGEST_SIGN_IN)
        .read_to_string(&mut text)
        .ok()
        .filter(|_| is_private)?;
    Some(text)
}

/// What a program got, in the form in which it is kept.
fn found_in(folder: &Path, provider: &str) -> Option<String> {
    let is_set = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    let name = if provider == "anthropic" {
        OF_CLAUDE
    } else {
        "auth.json"
    };
    let text = read_private(&folder.join(name))?;
    let told: Value = serde_json::from_str(&text).ok()?;
    match provider {
        "anthropic" => {
            let token = told["claudeAiOauth"]["accessToken"].as_str()?;
            (!token.is_empty()).then(|| token.to_owned())
        }
        "openai" => {
            let tokens = &told["tokens"];
            let mut all = ["access_token", "refresh_token", "id_token"].iter();
            let is_whole = all.all(|name| is_set(&tokens[*name]));
            let kept = json!({
                "tokens": {
                    "access_token": tokens["access_token"],
                    "refresh_token": tokens["refresh_token"],
                    "id_token": tokens["id_token"],
                    "account_id": tokens["account_id"],
                },
                "last_refresh": told["last_refresh"],
            });
            is_whole.then(|| kept.to_string())
        }
        _ => {
            let one = told.as_object().filter(|all| all.len() == 1)?;
            let one = one.values().next()?;
            (is_set(&one["key"]) && is_set(&one["refresh_token"])).then_some(text)
        }
    }
}

/// The sign-in of an attempt, when the provider takes it.
pub(crate) async fn verified(state: &AppState, of: &PlanSignIn) -> Result<String, ApiError> {
    let not_yet = || ApiError::validation(NOT_VERIFIED);
    let (folder, provider) = (folder_of(&state.config, of.id), of.provider.clone());
    let found = blocking(move || Ok::<_, ApiError>(found_in(&folder, &provider))).await?;
    let found = found.ok_or_else(not_yet)?;
    let digest = sha256_hex(&found);
    let live = state.sign_ins.get(of.id);
    if let Some(live) = &live
        && lock(&live.shown).verified.as_ref() == Some(&digest)
    {
        return Ok(found);
    }
    let is_taken = match of.provider.as_str() {
        // It may only be used for answers, so that there is nothing to ask. The
        // program got it for a code just now.
        "anthropic" => true,
        "openai" => {
            let usage = probe_usage(&state.ai_account_reader, "openai", &found).await;
            usage["status"] == "ok"
        }
        _ => {
            let told: Value = serde_json::from_str(&found).unwrap_or_default();
            let one = told.as_object().and_then(|all| all.values().next());
            let key = one.and_then(|one| one["key"].as_str()).unwrap_or_default();
            let verifier = state.ai_key_verifier.clone();
            verifier
                .verify("xai".to_owned(), key.to_owned())
                .await
                .is_ok()
        }
    };
    if !is_taken {
        return Err(not_yet());
    }
    if let Some(live) = &live {
        lock(&live.shown).verified = Some(digest);
    }
    Ok(found)
}

/// How far somebody is.
pub(crate) async fn look(state: &AppState, of: &PlanSignIn) -> Result<Value, ApiError> {
    let expired = |why: &str| json!({ "status": "expired", "error": why });
    if of.saved.is_some() {
        return Ok(expired("This sign-in already connected the account."));
    }
    if of.status == CANCELLED {
        return Ok(expired(
            "This sign-in attempt was cancelled or replaced by a newer one. Start sign-in again.",
        ));
    }
    if !of.is_open() {
        return Ok(json!({ "status": "expired" }));
    }
    match verified(state, of).await {
        Ok(_) => return Ok(json!({ "status": "ready" })),
        Err(err) if err.status().is_server_error() => return Err(err),
        Err(_) => {}
    }
    let mut told = json!({ "status": "sign_in_required" });
    let Some(live) = state.sign_ins.get(of.id) else {
        told["error"] = json!("The server restarted during sign-in. Start sign-in again.");
        return Ok(told);
    };
    let shown = lock(&live.shown).clone();
    for (key, value) in [("authorizationUrl", shown.address), ("code", shown.code)] {
        if let Some(value) = value {
            told[key] = json!(value);
        }
    }
    match shown.ended {
        Some(Err(why)) => told["error"] = json!(why),
        Some(Ok(())) => told["error"] = json!(NOT_VERIFIED),
        None => {}
    }
    Ok(told)
}

/// Give Claude the code that its page showed.
pub(crate) fn give_code(state: &AppState, of: &PlanSignIn, code: String) -> Result<(), ApiError> {
    const NONE: &str = "This sign-in attempt cannot accept a code. Start sign-in again.";
    let none = || ApiError::validation(NONE);
    if !of.is_open() {
        return Err(ApiError::validation(AGAIN));
    }
    let live = state.sign_ins.get(of.id).ok_or_else(none)?;
    {
        let shown = lock(&live.shown);
        if shown.address.is_none() || shown.ended.is_some() {
            return Err(none());
        }
    }
    let takes = lock(&live.code).take().ok_or_else(none)?;
    takes.send(code).map_err(|_| none())
}

/// What an attempt had goes once its account is saved.
pub(crate) async fn finish(state: &AppState, id: Uuid) {
    if let Err(err) = state.sign_ins.stop(id).await {
        tracing::warn!(attempt = %id, %err, "the program of a sign-in is still there");
        return;
    }
    clear(&state.config, id).await;
}

pub(crate) fn over() -> ApiError {
    ApiError::validation(AGAIN)
}

/// End what nobody finished, for as long as the server runs.
pub async fn watch(state: AppState) {
    let mut tick = tokio::time::interval(LOOK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = state.shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        if let Err(err) = tidy(&state).await {
            tracing::error!(%err, "sign-ins that are over are not cleared away");
        }
    }
}

async fn tidy(state: &AppState) -> Result<(), ApiError> {
    for id in state.store.late_plan_sign_ins(MOST_LATE).await? {
        if let Err(err) = give_up(state, id, TIMED_OUT).await {
            tracing::warn!(attempt = %id, %err, "a sign-in whose time is up is still there");
        }
    }
    let all = folders(&state.config);
    let left = blocking(move || left_in(&all).map_err(|err| cannot(&err))).await?;
    for (id, age) in left {
        if state.sign_ins.get(id).is_none()
            && age > FORGOTTEN
            && !state.store.is_plan_sign_in_waiting(id).await?
        {
            clear(&state.config, id).await;
        }
    }
    Ok(())
}

/// The attempts that have a folder, and how old these are.
fn left_in(all: &Path) -> std::io::Result<BTreeMap<Uuid, Duration>> {
    let entries = match std::fs::read_dir(all) {
        Ok(entries) => entries,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(err) => return Err(err),
    };
    let mut left = BTreeMap::new();
    for entry in entries {
        let entry = entry?;
        let id = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        // It can go meanwhile.
        let changed = entry.metadata().and_then(|what| what.modified());
        if let (Some(id), Ok(changed)) = (id, changed) {
            let age = SystemTime::now().duration_since(changed);
            left.insert(id, age.unwrap_or_default());
        }
    }
    Ok(left)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Make this attempt one that began long ago.
    pub(crate) async fn time_is_up(state: &AppState, id: &str) {
        sqlx::query(
            "UPDATE plan_sign_ins SET expires_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(id.to_owned())
        .execute(state.store.pool())
        .await
        .unwrap();
        tidy(state).await.unwrap();
    }

    pub(crate) fn has_folder(state: &AppState, id: &str) -> bool {
        folders(&state.config).join(id).exists()
    }

    #[test]
    fn two_are_for_the_same_account() {
        let one = json!({ "provider": "openai", "ownership": "shared", "name": "A",
                          "connectionId": null, "allAgents": false, "agentIds": ["a", "b"] });
        let mut other = one.clone();
        other["name"] = json!("B");
        other["agentIds"] = json!(["b", "a"]);
        assert!(is_same(&one, &other));
        for (key, value) in [
            ("agentIds", json!(["a"])),
            ("ownership", json!("personal")),
            ("connectionId", json!("c")),
        ] {
            let mut third = one.clone();
            third[key] = value;
            assert!(!is_same(&one, &third), "{key}");
        }
    }

    #[test]
    fn only_a_whole_and_private_file_is_a_sign_in() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let folder = std::env::temp_dir().join(format!("paperclip-p75-{}", Uuid::new_v4()));
        make_folder(&folder, "openai").unwrap();
        assert_eq!(folder.metadata().unwrap().mode() & 0o777, 0o700);
        // Coming back to it is fine.
        make_folder(&folder, "openai").unwrap();
        let file = folder.join("auth.json");
        let write = |text: &Value| {
            let _ = std::fs::remove_file(&file);
            let mut to = private_file(&file).unwrap();
            to.write_all(text.to_string().as_bytes()).unwrap();
        };
        let mut told = json!({
            "tokens": { "access_token": "a", "refresh_token": "r", "account_id": "c" },
            "last_refresh": "2026-12-25T00:00:00Z", "OPENAI_API_KEY": "k",
        });
        write(&told);
        assert_eq!(found_in(&folder, "openai"), None);
        told["tokens"]["id_token"] = json!("i");
        write(&told);
        let kept: Value = serde_json::from_str(&found_in(&folder, "openai").unwrap()).unwrap();
        assert_eq!(kept["tokens"], told["tokens"]);
        assert!(kept.get("OPENAI_API_KEY").is_none());
        std::fs::set_permissions(&file, PermissionsExt::from_mode(0o644)).unwrap();
        assert_eq!(found_in(&folder, "openai"), None);

        write(&json!({ "x::1": { "key": "k", "refresh_token": "r" } }));
        assert!(found_in(&folder, "xai").is_some());
        write(&json!({ "x::1": { "key": "k" } }));
        assert_eq!(found_in(&folder, "xai"), None);
        write(&json!({ "claudeAiOauth": { "accessToken": "t" } }));
        std::fs::rename(&file, folder.join("other")).unwrap();
        symlink(folder.join("other"), folder.join(OF_CLAUDE)).unwrap();
        assert_eq!(found_in(&folder, "anthropic"), None);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
