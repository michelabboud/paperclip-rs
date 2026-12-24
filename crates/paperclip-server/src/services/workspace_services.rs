//! Starting, watching and stopping the services set up for a workspace
//! (W2-40 S3a; TS `services/workspace-runtime.ts` and
//! `services/local-service-supervisor.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::convert::Infallible;
use std::net::{Ipv4Addr, TcpListener};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use paperclip_adapters::service_process::{ServiceIdentity, ServiceStart, log_tail, start_service};
use paperclip_db::workspace_operations::{SiteJob, WorkspaceJobEnd};
use paperclip_db::workspace_services::{
    NewWorkspaceService, ServiceEnd, ServiceSite, WorkspaceService,
};
use paperclip_db::{Store, StoreError};
use serde_json::{Map, Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::AppState;
use crate::auth::sha256_hex;
use crate::error::ApiError;
use crate::routes_project_workspaces::check_folders_allowed;
use crate::services::workspace_commands::{
    CommandKind, JobActor, WorkspaceCommand, beating, commands, file_end, filled, own_secrets,
    render, surroundings, values_of,
};
use crate::services::worktree_commands::before_services;

/// A service that is not asked whether it is ready has to live so long.
const SETTLE: Duration = Duration::from_millis(500);
/// How long one question to a service may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// For a service that says nothing else (TS has both).
const READY_TIMEOUT: Duration = Duration::from_secs(30);
const DEV_SERVER_TIMEOUT: Duration = Duration::from_secs(90);
/// The caller waits, so not longer than this, whatever is set.
const READY_TIMEOUT_MAX: Duration = Duration::from_secs(600);
const PROBE_INTERVAL: Duration = Duration::from_millis(500);
/// How often to look whether a service nobody waits for is still there.
const WATCH_INTERVAL: Duration = Duration::from_secs(5);
/// How often to ask a service that runs whether it still answers.
const HEALTH_INTERVAL: Duration = Duration::from_secs(30);
/// How long to leave a workspace alone in which a command runs. As long as
/// one of a server that crashed still counts as running.
const BUSY_INTERVAL: Duration = Duration::from_secs(60);
/// The end of a log that is told when a service does not start.
const LOG_SHOWN: u64 = 16 * 1024;
/// Exit by TERM, as when somebody ends it; and how a shell tells of it.
const SIGTERM: i32 = 15;
const TERM_EXIT_CODE: i32 = 128 + SIGTERM;

static PROBE: LazyLock<Option<reqwest::Client>> = LazyLock::new(|| {
    let client = reqwest::Client::builder().no_proxy().timeout(PROBE_TIMEOUT);
    client.build().ok()
});

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Port {
    None,
    Fixed(u16),
    Any,
}

#[derive(Debug, Clone, PartialEq)]
struct Ready {
    url: String,
    timeout: Duration,
    interval: Duration,
}

/// What the settings of a service say about it.
#[derive(Debug, Clone, PartialEq)]
struct Plan {
    port: Port,
    port_name: String,
    /// Where people find it.
    url: Option<String>,
    ready: Option<Ready>,
    stop_policy: Value,
    ephemeral: bool,
}

/// `pnpm dev` and the like build a lot before they answer.
fn is_dev_server(command: &str) -> bool {
    let words: Vec<String> = command.split_whitespace().map(str::to_lowercase).collect();
    words.windows(2).enumerate().any(|(at, two)| {
        let manager = ["pnpm", "npm", "yarn", "bun"].contains(&two[0].as_str());
        let after = words.get(at + 2).map(String::as_str);
        manager && (two[1] == "dev" || (two[1] == "run" && after == Some("dev")))
    })
}

fn plan(command: &WorkspaceCommand, text: &str) -> Result<Plan, String> {
    let name = &command.name;
    let refuse = |what: &str| format!("Workspace service \"{name}\": {what}");
    let ephemeral = match filled(Some(command.setting("lifecycle"))) {
        None | Some("shared") => false,
        Some("ephemeral") => true,
        Some(_) => return Err(refuse("its lifecycle is \"shared\" or \"ephemeral\"")),
    };
    let port = command.setting("port");
    let number = |value: &Value| -> Result<u16, String> {
        let number = value.as_u64().and_then(|port| u16::try_from(port).ok());
        number
            .filter(|port| *port > 0)
            .ok_or_else(|| refuse("port is no port number"))
    };
    let port_kind = match port {
        Value::Null => Port::None,
        Value::String(kind) if kind == "auto" => Port::Any,
        Value::Object(port) => {
            let kind = port.get("type").unwrap_or(&Value::Null);
            match (kind.as_str(), port.get("value").unwrap_or(&Value::Null)) {
                (Some("auto"), _) => Port::Any,
                (Some("fixed") | None, value) if kind.is_null() || kind.is_string() => {
                    Port::Fixed(number(value)?)
                }
                _ => return Err(refuse("port.type is \"auto\" or \"fixed\"")),
            }
        }
        value => Port::Fixed(number(value)?),
    };
    let port_name = filled(port.get("envKey")).unwrap_or("PORT").to_owned();
    if port_name.contains(['=', '\0']) {
        return Err(refuse("port.envKey is no name of a variable"));
    }
    let expose = command.setting("expose");
    if filled(expose.get("type")).is_some_and(|kind| kind != "url") {
        return Err(refuse("only expose.type \"url\" is known here"));
    }
    let readiness = command.setting("readiness");
    let asked = filled(readiness.get("urlTemplate")).map(str::to_owned);
    let ready = match filled(readiness.get("type")) {
        None => None,
        Some("http") => {
            let at_least = |key: &str, least: u64| {
                let value = readiness[key].as_f64().filter(|value| *value > 0.0);
                value.map(|value| (value as u64).max(least))
            };
            let usual = if is_dev_server(text) {
                DEV_SERVER_TIMEOUT
            } else {
                READY_TIMEOUT
            };
            let timeout = at_least("timeoutSec", 1).map_or(usual, Duration::from_secs);
            let interval =
                at_least("intervalMs", 100).map_or(PROBE_INTERVAL, Duration::from_millis);
            let url = filled(expose.get("urlTemplate")).map(str::to_owned);
            asked.clone().or(url).map(|url| Ready {
                url,
                timeout: timeout.min(READY_TIMEOUT_MAX),
                interval: interval.min(PROBE_TIMEOUT),
            })
        }
        Some(_) => return Err(refuse("only readiness.type \"http\" is known here")),
    };
    Ok(Plan {
        port: port_kind,
        port_name,
        url: filled(expose.get("urlTemplate"))
            .map(str::to_owned)
            .or(asked),
        ready,
        stop_policy: command.setting("stopPolicy").clone(),
        ephemeral,
    })
}

/// An address people can open, without a login in it.
fn address(name: &str, template: &str, values: &BTreeMap<&str, String>) -> Result<String, String> {
    let text = render(template, values);
    let url = reqwest::Url::parse(&text).ok().filter(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none()
    });
    url.map(|_| text).ok_or_else(|| {
        format!(
            "Workspace service \"{name}\": its address has to begin with http:// or https:// and \
             name no user"
        )
    })
}

/// Whether something listens there. A port that is only not allowed is left
/// for the program to try.
fn is_used(port: u16) -> bool {
    [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED]
        .into_iter()
        .any(|host| {
            let tried = TcpListener::bind((host, port));
            tried.is_err_and(|err| err.kind() == std::io::ErrorKind::AddrInUse)
        })
}

fn any_port() -> std::io::Result<u16> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

async fn answers(url: &str) -> Result<(), String> {
    let client = PROBE.as_ref().ok_or("no HTTP client")?;
    let answer = client.get(url).send().await;
    let answer = answer.map_err(|err| {
        if err.is_timeout() {
            "no answer in time".to_owned()
        } else if err.is_connect() {
            "nothing listens there".to_owned()
        } else {
            "no valid answer".to_owned()
        }
    })?;
    if answer.status().is_success() {
        Ok(())
    } else {
        Err(format!("HTTP {}", answer.status().as_u16()))
    }
}

async fn is_alive(process: &ServiceIdentity) -> Result<bool, String> {
    let process = process.clone();
    let found = tokio::task::spawn_blocking(move || process.is_alive()).await;
    let found = found.map_err(|err| err.to_string())?;
    found.map_err(|err| format!("The processes of the host cannot be read: {err}"))
}

/// By which its processes are found, as it is saved with a service.
/// `settings` tells whether they changed since; it is never shown, as it is
/// made of values that may be secret. `ready` is where it is asked whether
/// it is ready.
fn saved_identity(identity: &ServiceIdentity, settings: &str, ready: Option<&str>) -> Value {
    json!({ "process": identity, "settings": settings, "ready": ready })
}

fn identity_of(service: &WorkspaceService) -> Option<(ServiceIdentity, &str)> {
    let saved = service.identity.as_ref()?;
    let identity = serde_json::from_value(saved["process"].clone()).ok()?;
    Some((identity, saved["settings"].as_str().unwrap_or_default()))
}

/// The part of an address that holds no secret.
fn place_of(url: &str) -> String {
    reqwest::Url::parse(url).map_or_else(
        |_| "its address".to_owned(),
        |url| url.origin().ascii_serialization(),
    )
}

/// Who starts it, and for whom.
pub struct Starter {
    pub actor: JobActor,
    pub run_id: Option<Uuid>,
    /// The run that is to work with it. When it is over, the stop policy of
    /// the service counts.
    pub used_by: Option<Uuid>,
    /// Whether one that runs may be ended for it.
    pub may_replace: bool,
}

/// What it takes of the server to start one.
pub struct ServiceHost<'a> {
    pub store: &'a Store,
    /// Where the logs go.
    pub home: &'a Path,
    /// Nobody waits any more until it is ready.
    pub stop: &'a CancellationToken,
}

impl<'a> From<&'a AppState> for ServiceHost<'a> {
    fn from(state: &'a AppState) -> Self {
        Self {
            store: &state.store,
            home: &state.config.paperclip_home,
            stop: &state.shutdown,
        }
    }
}

/// A service that runs.
#[derive(Debug, Clone, Copy)]
pub struct Begun {
    pub id: Uuid,
    /// It did not run before.
    pub new: bool,
}

/// One service of a workspace that is to be started.
pub struct ServiceToStart<'a> {
    pub site: ServiceSite,
    pub workspace: &'a Value,
    pub command: &'a WorkspaceCommand,
    /// Its place among the services that are set up.
    pub index: usize,
}

/// Wait until it is ready, or say why it will not be.
async fn until_ready(
    child: &mut tokio::process::Child,
    process: &ServiceIdentity,
    ready: Option<(&str, &Ready)>,
    stop: &CancellationToken,
) -> Result<Option<bool>, String> {
    let begun = Instant::now();
    let interval = ready.map_or(SETTLE, |(_, ready)| ready.interval);
    loop {
        let why = match ready {
            None if begun.elapsed() >= SETTLE => None,
            None => Some(String::new()),
            Some((url, _)) => answers(url).await.err(),
        };
        // Asked last, so that it is there when it is called ready.
        // What it left behind only counts when it ended well.
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())?
            && (!status.success() || !is_alive(process).await?)
        {
            return Err(match status.code() {
                Some(0) => {
                    "it ended with exit code 0. A service has to stay in the foreground, so \
                            turn off its daemon mode"
                        .to_owned()
                }
                Some(code) => format!("it ended with exit code {code}"),
                None => "it was ended by a signal".to_owned(),
            });
        }
        let Some(why) = why else {
            return Ok(ready.is_some().then_some(true));
        };
        if let Some((url, ready)) = ready
            && begun.elapsed() >= ready.timeout
        {
            let seconds = ready.timeout.as_secs();
            let place = place_of(url);
            return Err(format!(
                "{place} was not ready after {seconds} seconds ({why})"
            ));
        }
        tokio::select! {
            () = tokio::time::sleep(interval) => {}
            () = stop.cancelled() => return Err("it was stopped before it was ready".to_owned()),
        }
    }
}

/// Ask a service from time to time whether it answers, and write down what
/// changed.
async fn ask_health(store: &Store, id: Uuid, saved: &Value) -> Infallible {
    let Some(url) = saved["ready"].as_str() else {
        return std::future::pending().await;
    };
    loop {
        let healthy = answers(url).await.is_ok();
        if let Err(err) = store.note_service_health(id, saved, healthy).await {
            tracing::warn!(?err, %id, "the health of a service is not filed");
        }
        tokio::time::sleep(HEALTH_INTERVAL).await;
    }
}

/// See to a service while it runs: whether it answers, and its end when it
/// comes by itself.
fn watch(
    store: Store,
    id: Uuid,
    process: ServiceIdentity,
    saved: Value,
    child: Option<tokio::process::Child>,
) {
    tokio::spawn(async move {
        tokio::select! {
            () = until_ended(&store, id, &process, &saved, child) => {}
            never = ask_health(&store, id, &saved) => match never {},
        }
    });
}

/// Wait for the end of a service and file it.
async fn until_ended(
    store: &Store,
    id: Uuid,
    process: &ServiceIdentity,
    saved: &Value,
    child: Option<tokio::process::Child>,
) {
    let mut end = ServiceEnd::Stopped;
    if let Some(mut child) = child {
        let status = child.wait().await;
        #[cfg(unix)]
        let signal = |status: &std::process::ExitStatus| {
            std::os::unix::process::ExitStatusExt::signal(status)
        };
        #[cfg(not(unix))]
        let signal = |_: &std::process::ExitStatus| None::<i32>;
        let fine = status.is_ok_and(|status| {
            status.success()
                || signal(&status) == Some(SIGTERM)
                || status.code() == Some(TERM_EXIT_CODE)
        });
        if !fine {
            end = ServiceEnd::Failed;
            // Helpers that are left do not make it a running service.
            if let Err(err) = process.stop().await {
                tracing::warn!(%err, %id, "what a failed service left behind still runs");
            }
        }
    }
    loop {
        match is_alive(process).await {
            Ok(false) => match store.service_ended(id, Some(saved), end).await {
                Ok(_) => return,
                Err(err) => tracing::warn!(?err, %id, "the end of a service is not filed yet"),
            },
            Ok(true) => {}
            Err(err) => tracing::warn!(%err, %id, "cannot see whether a service runs"),
        }
        tokio::time::sleep(WATCH_INTERVAL).await;
    }
}

/// The folder of the logs, for the server's user alone.
fn log_folder(home: &Path) -> std::io::Result<PathBuf> {
    let folder = home.join("runtime-service-logs");
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&folder)?;
    Ok(folder)
}

/// What a service wrote since it started, without its own secrets.
fn said(command: &WorkspaceCommand, log: &Path, from: u64) -> String {
    let Ok(text) = log_tail(log, from, LOG_SHOWN) else {
        return String::new();
    };
    // The first line may begin in the middle of a secret.
    let whole = (text.len() as u64) < LOG_SHOWN;
    let text = if whole {
        text.as_str()
    } else {
        text.split_once('\n').map_or("", |(_, rest)| rest)
    };
    let hide = |text: String, secret: &String| text.replace(secret.as_str(), "***");
    own_secrets(command).iter().fold(text.to_owned(), hide)
}

/// Start a service, or keep it when it runs with these settings and
/// answers. `Err` says why it does not run.
pub async fn start(
    host: &ServiceHost<'_>,
    what: &ServiceToStart<'_>,
    starter: &Starter,
) -> Result<Begun, String> {
    let store = host.store;
    let (command, name) = (what.command, &what.command.name);
    let text = command
        .command
        .as_deref()
        .ok_or_else(|| format!("Workspace service \"{name}\" is missing command"))?;
    let refuse = |why: String| format!("Workspace service \"{name}\" did not start: {why}");
    let database = |err: StoreError| {
        tracing::error!(?err, service = %command.id, "service not saved");
        refuse("it could not be saved".to_owned())
    };
    let plan = plan(command, text)?;
    let mut values = values_of(what.workspace, &starter.actor);
    // Without who starts it, and without the surroundings of the server.
    let settings = {
        let keys = ["cwd", "env", "port", "readiness", "expose"].map(|key| command.setting(key));
        let of = ["cwd", "defaultRef", "repoUrl", "repoRef"].map(|key| &what.workspace[key]);
        sha256_hex(&json!([text, keys, of]).to_string())
    };

    let known = store.services_of(what.site).await.map_err(database)?;
    let before = known
        .into_iter()
        .find(|service| service.command_id.as_deref() == Some(command.id.as_str()));
    let last_port = before.as_ref().and_then(|before| before.port);
    // The one that runs, with whether it was started like this.
    let mut running = None;
    if let Some(before) = &before
        && before.live
        && let Some((identity, same)) = identity_of(before)
        && is_alive(&identity).await.map_err(refuse)?
    {
        // One that was for a single run is not taken over by the next.
        let another = before.used_by.is_some() && before.used_by != starter.used_by;
        let next = plan.ephemeral && starter.used_by.is_some() && another;
        running = Some((before, same == settings && !next));
    }
    // What people started stays theirs, also when a run works with it.
    let of_people = running.is_some_and(|(before, _)| before.used_by.is_none());
    let used_by = starter.used_by.filter(|_| !of_people);
    if let Some((before, true)) = running {
        let port = before
            .port
            .map_or_else(String::new, |port| port.to_string());
        values.insert("port", port);
        let healthy = match &plan.ready {
            Some(ready) => Some(answers(&address(name, &ready.url, &values)?).await.is_ok()),
            None => None,
        };
        if healthy != Some(false) {
            store
                .service_runs(before.id, healthy)
                .await
                .map_err(database)?;
            let kept = store.keep_service(before.id, used_by, &plan.stop_policy, plan.ephemeral);
            kept.await.map_err(database)?;
            let (id, new) = (before.id, false);
            return Ok(Begun { id, new });
        }
    }
    if running.is_some() && !starter.may_replace {
        return Err(refuse(
            "it runs already, and an agent does not replace what a project shares".to_owned(),
        ));
    }

    // All that can be known is looked at before the one that runs is ended.
    let own = |port: u16| running.is_some() && last_port == Some(port);
    let port = match plan.port {
        Port::None => None,
        Port::Fixed(port) if own(port) || !is_used(port) => Some(port),
        Port::Fixed(port) => return Err(refuse(in_use(port))),
        // The one people know, when it can be had.
        Port::Any => {
            let last = last_port.filter(|port| own(*port) || !is_used(*port));
            let port = last.map_or_else(any_port, Ok);
            Some(port.map_err(|err| refuse(format!("there is no free port: {err}")))?)
        }
    };
    values.insert(
        "port",
        port.map_or_else(String::new, |port| port.to_string()),
    );
    let (cwd, mut env) = surroundings(command, what.workspace, &values);
    if let Some(port) = port {
        env.insert(plan.port_name, port.to_string());
    }
    if !tokio::fs::metadata(&cwd)
        .await
        .is_ok_and(|found| found.is_dir())
    {
        return Err(refuse("the folder it runs in is not there".to_owned()));
    }
    let url = plan
        .url
        .map(|url| address(name, &url, &values))
        .transpose()?;
    let ready = plan.ready;
    let asked = ready
        .as_ref()
        .map(|ready| address(name, &ready.url, &values));
    let asked = asked.transpose()?;
    let mut identity = ServiceIdentity::new().map_err(|err| refuse(err.to_string()))?;

    if let Some((before, _)) = running {
        stop(store, before).await?;
        if let Some(port) = port.filter(|port| is_used(*port)) {
            return Err(refuse(in_use(port)));
        }
    }
    let new = NewWorkspaceService {
        command_id: command.id.clone(),
        name: name.clone(),
        command: text.to_owned(),
        cwd: cwd.to_string_lossy().into_owned(),
        reuse_key: format!("{}:{}", what.site.id(), command.id),
        config_index: what.index,
        port,
        url,
        stop_policy: plan.stop_policy,
        ephemeral: plan.ephemeral,
        owner_agent_id: starter.actor.agent_id,
        run_id: starter.run_id,
        used_by,
        // Whatever happens from here on, it can be found again.
        identity: saved_identity(&identity, &settings, asked.as_deref()),
    };
    let id = store
        .start_workspace_service(what.site, &new)
        .await
        .map_err(database)?;
    let failed = async |why: String| {
        if let Err(err) = store.service_ended(id, None, ServiceEnd::Failed).await {
            tracing::error!(?err, %id, "a service that did not start is not filed as failed");
        }
        refuse(why)
    };
    let home = host.home.to_owned();
    let (shell, marked) = (text.to_owned(), identity.clone());
    let started = tokio::task::spawn_blocking(move || {
        let log = log_folder(&home)?.join(format!("{id}.log"));
        let start = ServiceStart {
            command: shell,
            cwd,
            env,
            log,
        };
        Ok::<_, std::io::Error>((start_service(&start, &marked)?, start.log))
    });
    let (mut started, log) = match started.await.map_err(std::io::Error::other) {
        Ok(Ok(started)) => started,
        Ok(Err(err)) | Err(err) => return Err(failed(err.to_string()).await),
    };
    identity.leader = Some(started.leader);
    let saved = saved_identity(&identity, &settings, asked.as_deref());
    let noted = store.note_service_process(id, started.leader.pid, &saved);
    let ran = match noted.await {
        Ok(()) => {
            let ready = asked.as_deref().zip(ready.as_ref());
            until_ready(&mut started.child, &identity, ready, host.stop).await
        }
        Err(err) => Err(database(err)),
    };
    let ran = match ran {
        Ok(healthy) => match store.service_runs(id, healthy).await {
            Ok(true) => Ok(()),
            Ok(false) => Err("somebody else changed it meanwhile".to_owned()),
            Err(err) => Err(database(err)),
        },
        Err(why) => Err(why),
    };
    let Err(why) = ran else {
        watch(store.clone(), id, identity, saved, Some(started.child));
        return Ok(Begun { id, new: true });
    };
    if let Err(err) = identity.stop().await {
        // Still there, so still shown, and to be stopped.
        watch(store.clone(), id, identity, saved, Some(started.child));
        return Err(refuse(format!("{why}, and it could not be ended: {err}")));
    }
    // Nobody else waits for it.
    let _ = started.child.try_wait();
    let said = said(command, &log, started.log_from);
    let why = failed(why).await;
    let said = said.trim();
    Err(if said.is_empty() {
        why
    } else {
        format!("{why}\n{said}")
    })
}

fn in_use(port: u16) -> String {
    format!("port {port} is in use. Stop what uses it, or set another port or \"auto\"")
}

/// End a service. It is shown as stopped only when it is gone.
pub async fn stop(store: &Store, service: &WorkspaceService) -> Result<(), String> {
    let name = &service.name;
    if let Some((identity, _)) = identity_of(service) {
        identity
            .stop()
            .await
            .map_err(|err| format!("Workspace service \"{name}\" could not be stopped: {err}"))?;
    }
    let filed = store.service_ended(service.id, None, ServiceEnd::Stopped);
    filed.await.map(|_| ()).map_err(|err| {
        tracing::error!(?err, id = %service.id, "a stopped service is not filed");
        format!("Workspace service \"{name}\" was stopped, but that could not be saved")
    })
}

/// End all of a workspace that is being closed. Its files do not go while
/// something may write there.
pub async fn stop_all(store: &Store, site: ServiceSite) -> Result<(), String> {
    let known = store.services_of(site).await.map_err(|err| {
        tracing::error!(?err, id = %site.id(), "services not read");
        "Its services could not be read".to_owned()
    })?;
    for service in known.iter().filter(|service| service.live) {
        stop(store, service).await?;
    }
    Ok(())
}

/// Whether something may start there: not in what is not whole, nor on a
/// branch that nobody agreed to who may name commands. Said of the working
/// copies of tasks only.
pub fn check_usable(workspace: &Value) -> Result<(), &'static str> {
    if workspace["taskGone"] == true {
        return Err("The task of this workspace is gone, so nothing starts there any more.");
    }
    if workspace["making"] == true {
        return Err(
            "This workspace is not made yet, or its folder was gone. The next run of its task \
             makes it. Try again after that.",
        );
    }
    if workspace["agreed"] == false {
        return Err(
            "Nobody who may name commands agreed to the branch of this workspace. Somebody who \
             may configure agents has to save the workspace settings of its task once more, and \
             a run has to begin in it.",
        );
    }
    Ok(())
}

/// Find the services again that an earlier server started. Those that are
/// gone are filed as stopped.
pub async fn find_again(store: &Store) -> Result<(), StoreError> {
    for service in store.live_workspace_services().await? {
        let id = service.id;
        let process = identity_of(&service).map(|(identity, _)| identity);
        let alive = match &process {
            Some(process) => is_alive(process).await,
            None => Ok(false),
        };
        match (alive, process, service.identity) {
            (Ok(true), Some(process), Some(saved)) => {
                store.service_runs(id, None).await?;
                watch(store.clone(), id, process, saved, None);
            }
            // Unless a run started it again since.
            (Ok(_), _, saved) => {
                let ended = store.service_ended(id, saved.as_ref(), ServiceEnd::Stopped);
                ended.await?;
            }
            // Not known, so it stays as it is and can be stopped by hand.
            (Err(err), ..) => tracing::error!(%err, %id, "cannot see whether a service runs"),
        }
    }
    Ok(())
}

/// Start the services again that should run and do not, as after a start of
/// the host. Those of one workspace after those of another; what fails is
/// told in the operations of its workspace. Where a command runs, it is tried
/// again later.
pub async fn start_wanted(state: AppState) {
    let mut left: Option<Vec<Uuid>> = None;
    loop {
        // Asked each time, as a project can be deleted meanwhile.
        let wanted = match state.store.workspaces_with_wanted_services().await {
            Ok(wanted) => wanted,
            Err(err) => {
                tracing::error!(?err, "could not look which services should run");
                tokio::select! {
                    () = tokio::time::sleep(BUSY_INTERVAL) => continue,
                    () = state.shutdown.cancelled() => return,
                }
            }
        };
        let mut busy = Vec::new();
        for site in wanted {
            let workspace_id = site.id();
            if left
                .as_ref()
                .is_some_and(|left| !left.contains(&workspace_id))
            {
                continue;
            }
            if state.shutdown.is_cancelled() {
                return;
            }
            match start_wanted_in(&state, site).await {
                Ok(true) => {}
                Ok(false) => busy.push(workspace_id),
                Err(err) => {
                    tracing::error!(%err, %workspace_id, "could not start the services that should run");
                }
            }
        }
        if busy.is_empty() {
            return;
        }
        left = Some(busy);
        tokio::select! {
            () = tokio::time::sleep(BUSY_INTERVAL) => {}
            () = state.shutdown.cancelled() => return,
        }
    }
}

/// A workspace with one of its services that should run and does not.
struct Missing {
    workspace: Value,
    command: WorkspaceCommand,
    index: usize,
}

/// The first one that is not in `tried`, by what is saved now.
async fn next_missing(
    store: &Store,
    site: ServiceSite,
    tried: &HashSet<String>,
) -> Result<Option<Missing>, StoreError> {
    let Some(workspace) = store.service_workspace(site).await? else {
        return Ok(None);
    };
    if workspace["cwd"].is_null() || check_usable(&workspace).is_err() {
        return Ok(None);
    }
    let known = store.services_of(site).await?;
    let runs = |id: &str| {
        let mut live = known.iter().filter(|service| service.live);
        live.any(|service| service.command_id.as_deref() == Some(id))
    };
    let config = &workspace["runtimeConfig"];
    let all = commands(&config["workspaceRuntime"]);
    let found = services(&all)
        .into_iter()
        .enumerate()
        .find(|(at, command)| {
            let state = config["serviceStates"][at.to_string()].as_str();
            state.or(config["desiredState"].as_str()) == Some("running")
                && command.disabled_reason.is_none()
                && !tried.contains(&command.id)
                && !runs(&command.id)
        });
    let found = found.map(|(index, command)| (index, command.clone()));
    Ok(found.map(|(index, command)| Missing {
        workspace,
        command,
        index,
    }))
}

/// Whether it was seen to; not while a command runs there.
async fn start_wanted_in(state: &AppState, site: ServiceSite) -> Result<bool, ApiError> {
    let store = &state.store;
    let workspace_id = site.id();
    let mut tried = HashSet::new();
    let Some(first) = next_missing(store, site, &tried).await? else {
        return Ok(true);
    };
    let folder = first.workspace["cwd"].as_str();
    check_folders_allowed(state, folder).await?;
    let new = SiteJob {
        phase: "workspace_provision",
        command: "workspace command start".to_owned(),
        cwd: folder.unwrap_or_default().to_owned(),
        metadata: json!({ "action": "start", "reason": "server_start" }),
        control: None,
    };
    let Some(claim) = store.start_site_job(site, &new).await? else {
        return Ok(false);
    };
    let starter = Starter {
        actor: JobActor {
            agent_id: None,
            name: "Paperclip".to_owned(),
        },
        run_id: None,
        used_by: None,
        may_replace: false,
    };
    let work = async {
        let mut failed = Vec::new();
        let (company, stop) = (site.company_id(), &state.shutdown);
        // It was free to change until it was claimed.
        let first = match next_missing(store, site, &tried).await {
            Ok(Some(first)) => first,
            Ok(None) => return failed,
            Err(err) => {
                tracing::error!(?err, %workspace_id, "workspace not read again");
                return vec!["The workspace could not be read".to_owned()];
            }
        };
        let ready = before_services(&first.workspace, &starter.actor, company, stop);
        if let (_, Err(why)) = ready.await {
            return vec![why];
        }
        // Read again before each: one can take minutes, and people change
        // their minds and settings meanwhile.
        loop {
            let next = match next_missing(store, site, &tried).await {
                Ok(Some(_)) if state.shutdown.is_cancelled() => {
                    failed.push("The server is stopping".to_owned());
                    break;
                }
                Ok(Some(next)) => next,
                Ok(None) => break,
                Err(err) => {
                    tracing::error!(?err, %workspace_id, "workspace not read again");
                    failed.push("The workspace could not be read".to_owned());
                    break;
                }
            };
            tried.insert(next.command.id.clone());
            let what = ServiceToStart {
                site,
                workspace: &next.workspace,
                command: &next.command,
                index: next.index,
            };
            // One that fails does not keep the others from it.
            failed.extend(start(&state.into(), &what, &starter).await.err());
        }
        failed
    };
    let failed = beating(store, &claim, work).await;
    let end = if failed.is_empty() {
        WorkspaceJobEnd {
            succeeded: true,
            exit_code: Some(0),
            system: "Started the services that should run.\n".to_owned(),
            ..WorkspaceJobEnd::default()
        }
    } else {
        let count = failed.len();
        tracing::warn!(%workspace_id, count, "services that should run did not start");
        WorkspaceJobEnd {
            stderr: failed.join("\n"),
            metadata: json!({ "failureReason": "runtime_control_error" }),
            ..WorkspaceJobEnd::default()
        }
    };
    file_end(store, &claim, &end).await?;
    Ok(true)
}

/// The services that are set up, in their order.
pub fn services(all: &[WorkspaceCommand]) -> Vec<&WorkspaceCommand> {
    let service = |command: &&WorkspaceCommand| command.kind == CommandKind::Service;
    all.iter().filter(service).collect()
}

/// The state of a service in a worktree that nobody started or stopped yet. A
/// run gets it; the server does not start it for people.
pub const NEW: &str = "new";

/// The state of a service that has none of its own. Where others have theirs
/// it was set up after them, so nobody stopped it.
fn usual_state<'a>(config: &'a Value, unsaid: &'a str) -> Option<&'a str> {
    match config["desiredState"].as_str() {
        Some("stopped") if config["serviceStates"].is_object() => Some(unsaid),
        usual => usual,
    }
}

/// Which services should run after an action on some of `count`, and in one
/// word. One that is left to people stays so (TS
/// `buildWorkspaceRuntimeDesiredStatePatch`).
pub fn wanted(
    config: &Value,
    count: usize,
    changed: &[usize],
    run: bool,
) -> (&'static str, Map<String, Value>) {
    wanted_or(config, count, changed, run, "stopped")
}

/// The same, with the state of those nobody said anything of.
fn wanted_or(
    config: &Value,
    count: usize,
    changed: &[usize],
    run: bool,
    unsaid: &str,
) -> (&'static str, Map<String, Value>) {
    let states = &config["serviceStates"];
    let usual = usual_state(config, unsaid).unwrap_or(unsaid);
    let mut next = Map::new();
    for at in 0..count {
        let key = at.to_string();
        let mut state = states[&key].as_str().unwrap_or(usual);
        if state != "manual" && changed.contains(&at) {
            state = if run { "running" } else { "stopped" };
        }
        next.insert(key, json!(state));
    }
    let any = |state: &str| next.values().any(|value| value == state);
    let word = if any("running") {
        "running"
    } else if any("manual") {
        "manual"
    } else {
        "stopped"
    };
    (word, next)
}

/// The settings after services were set up anew. Which should run is saved by
/// their place, so each takes its state along to its new one; one that is new
/// waits until somebody starts it.
pub fn carried(before: &Value, config: Value) -> Value {
    carried_with(before, config, "stopped")
}

/// The same, with the state of those that are new.
fn carried_with(before: &Value, mut config: Value, new: &str) -> Value {
    if before["desiredState"].is_null() && before["serviceStates"].is_null() {
        return config;
    }
    let usual = usual_state(before, new).unwrap_or("stopped");
    let all = commands(&before["workspaceRuntime"]);
    let known: HashMap<&str, &str> = services(&all)
        .into_iter()
        .enumerate()
        .map(|(at, command)| {
            let state = before["serviceStates"][at.to_string()].as_str();
            (command.id.as_str(), state.unwrap_or(usual))
        })
        .collect();
    let all = commands(&config["workspaceRuntime"]);
    let all = services(&all);
    let states = all.iter().enumerate().map(|(at, command)| {
        let state = known.get(command.id.as_str()).copied();
        (at.to_string(), json!(state.unwrap_or(new)))
    });
    let states: Map<String, Value> = states.collect();
    let (word, states) = wanted(&json!({ "serviceStates": states }), all.len(), &[], false);
    config["desiredState"] = json!(word);
    config["serviceStates"] = json!(states);
    config
}

/// Set up other services in the settings of a working copy, or with null those
/// of the project's workspace again. Each takes along whether it should run.
pub fn set_runtime(config: &mut Value, of_project: &Value, runtime: &Value) {
    let counts = |runtime: &Value| {
        let own = Some(runtime).filter(|own| own.is_object());
        own.unwrap_or(of_project).clone()
    };
    let mut before = config.clone();
    before["workspaceRuntime"] = counts(&config["workspaceRuntime"]);
    let after = json!({ "workspaceRuntime": counts(runtime) });
    let after = carried_with(&before, after, NEW);
    for key in ["desiredState", "serviceStates"] {
        config[key] = after[key].clone();
    }
    config["workspaceRuntime"] = runtime.clone();
}

/// The same after an action on the services with these ids, by the settings as
/// they are now.
pub fn wanted_after(
    config: &Value,
    changed: &[String],
    run: bool,
    in_worktree: bool,
) -> (&'static str, Map<String, Value>) {
    let all = commands(&config["workspaceRuntime"]);
    let all = services(&all);
    let places = all.iter().enumerate();
    let places = places.filter(|(_, command)| changed.contains(&command.id));
    let places: Vec<usize> = places.map(|(at, _)| at).collect();
    let unsaid = if in_worktree { NEW } else { "stopped" };
    wanted_or(config, all.len(), &places, run, unsaid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn planned(service: Value) -> Result<Plan, String> {
        let command = commands(&json!({ "services": [service] })).remove(0);
        let text = command.command.clone().unwrap_or_default();
        plan(&command, &text)
    }

    #[test]
    fn the_settings_of_the_original_are_understood() {
        let found = planned(json!({
            "name": "web", "command": "pnpm dev --bind lan", "port": { "type": "auto" },
            "readiness": { "type": "http", "urlTemplate": "http://127.0.0.1:{{port}}" },
            "expose": { "type": "url", "urlTemplate": "https://a.example.com" },
            "lifecycle": "shared", "reuseScope": "execution_workspace",
            "stopPolicy": { "type": "manual" },
        }))
        .unwrap();
        assert_eq!(found.port, Port::Any);
        assert_eq!(found.port_name, "PORT");
        assert_eq!(found.url.as_deref(), Some("https://a.example.com"));
        let ready = found.ready.unwrap();
        assert_eq!(ready.url, "http://127.0.0.1:{{port}}");
        assert_eq!(ready.timeout, DEV_SERVER_TIMEOUT);
        for (port, expected) in [
            (json!(3100), Port::Fixed(3100)),
            (json!({ "value": 81, "envKey": "WEB" }), Port::Fixed(81)),
            (json!("auto"), Port::Any),
            (Value::Null, Port::None),
        ] {
            let found = planned(json!({ "command": "x", "port": port })).unwrap();
            assert_eq!(found.port, expected);
        }
        let ready =
            json!({ "type": "http", "urlTemplate": "x", "timeoutSec": 9999, "intervalMs": 1 });
        let found = planned(json!({ "command": "x", "readiness": ready }));
        let ready = found.unwrap().ready.unwrap();
        assert_eq!(ready.timeout, READY_TIMEOUT_MAX);
        assert_eq!(ready.interval, Duration::from_millis(100));
    }

    #[test]
    fn a_setting_that_is_not_known_is_refused_by_its_name() {
        for (service, named) in [
            (json!({ "lifecycle": "forever" }), "lifecycle"),
            (json!({ "port": 0 }), "port"),
            (json!({ "port": 70000 }), "port"),
            (
                json!({ "port": { "type": "range", "value": 1 } }),
                "port.type",
            ),
            (
                json!({ "port": { "value": 1, "envKey": "A=B" } }),
                "port.envKey",
            ),
            (
                json!({ "expose": { "type": "tailscale_https" } }),
                "expose.type",
            ),
            (json!({ "readiness": { "type": "tcp" } }), "readiness.type"),
        ] {
            let why = planned(service).unwrap_err();
            assert!(why.contains(named), "{why}");
        }
    }

    #[test]
    fn an_address_is_one_people_can_open() {
        let values = BTreeMap::from([("port", "81".to_owned())]);
        let of = |template: &str| address("a", template, &values);
        assert_eq!(
            of("http://localhost:{{port}}/a").unwrap(),
            "http://localhost:81/a"
        );
        for bad in [
            "javascript:alert(1)",
            "file:///etc",
            "{{port}}",
            "https://a:b@c.de",
            "",
        ] {
            assert!(of(bad).is_err(), "{bad}");
        }
        let place = place_of("https://host.test:81/health?token=very-hidden");
        assert_eq!(place, "https://host.test:81");
    }

    #[test]
    fn a_dev_server_gets_more_time() {
        for (command, dev) in [
            ("pnpm dev", true),
            ("cd web && npm run dev -- --host", true),
            ("yarn build", false),
            ("npm run develop", false),
            ("dev", false),
        ] {
            assert_eq!(is_dev_server(command), dev, "{command}");
        }
    }

    #[test]
    fn what_should_run_follows_what_was_done() {
        let config = json!({ "desiredState": "running", "serviceStates": { "1": "manual" } });
        let (word, states) = wanted(&config, 3, &[0, 1], false);
        assert_eq!(word, "running");
        let expected = json!({ "0": "stopped", "1": "manual", "2": "running" });
        assert_eq!(json!(states), expected);
        let (word, _) = wanted(&config, 3, &[0, 1, 2], false);
        assert_eq!(word, "manual");
        let (word, states) = wanted(&Value::Null, 2, &[1], true);
        assert_eq!(word, "running");
        assert_eq!(json!(states), json!({ "0": "stopped", "1": "running" }));
        assert_eq!(wanted(&Value::Null, 0, &[], false).0, "stopped");
    }

    #[test]
    fn a_service_keeps_its_state_when_others_come_and_go() {
        let before = json!({
            "workspaceRuntime": { "services": [{ "name": "web" }, { "name": "wipe" }, { "name": "hand" }] },
            "desiredState": "running",
            "serviceStates": { "0": "running", "1": "stopped", "2": "manual" },
        });
        let to = |names: &[&str]| {
            let services: Vec<Value> = names.iter().map(|name| json!({ "name": name })).collect();
            let after = json!({ "workspaceRuntime": { "services": services } });
            let after = carried(&before, after);
            (
                after["desiredState"].clone(),
                after["serviceStates"].clone(),
            )
        };
        assert_eq!(
            to(&["wipe", "hand"]),
            (json!("manual"), json!({ "0": "stopped", "1": "manual" }))
        );
        assert_eq!(
            to(&["new", "wipe", "web"]),
            (
                json!("running"),
                json!({ "0": "stopped", "1": "stopped", "2": "running" })
            )
        );
        assert_eq!(to(&[]), (json!("stopped"), json!({})));
        // One that came to the project after the states were saved.
        let services = json!({ "services": [{ "name": "web" }, { "name": "late" }] });
        for (states, late) in [(json!({ "0": "stopped" }), NEW), (Value::Null, "stopped")] {
            let mut config = json!({ "desiredState": "stopped", "serviceStates": states });
            set_runtime(&mut config, &services, &services);
            let expected = json!({ "0": "stopped", "1": late });
            assert_eq!(config["serviceStates"], expected);
        }
        assert_eq!(carried(&json!({}), json!({ "a": 1 })), json!({ "a": 1 }));

        // An action that took long goes by the names, not by the old places.
        let now = json!({
            "workspaceRuntime": { "services": [{ "name": "wipe" }, { "name": "web" }] },
            "desiredState": "stopped",
            "serviceStates": { "0": "stopped", "1": "stopped" },
        });
        // In a worktree, one nobody said anything of is not stopped.
        let mut unsaid = now.clone();
        for key in ["desiredState", "serviceStates"] {
            unsaid[key] = Value::Null;
        }
        let (_, states) = wanted_after(&unsaid, &["service:web".to_owned()], true, true);
        assert!(states.values().any(|state| state == NEW), "{states:?}");
        unsaid["desiredState"] = json!("stopped");
        unsaid["serviceStates"] = json!({ "1": "stopped" });
        let (_, states) = wanted_after(&unsaid, &["service:web".to_owned()], true, true);
        assert_eq!(json!(states), json!({ "0": NEW, "1": "running" }));
        let (word, states) = wanted_after(&now, &["service:web".to_owned()], true, false);
        assert_eq!(word, "running");
        assert_eq!(json!(states), json!({ "0": "stopped", "1": "running" }));
    }
}
