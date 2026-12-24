//! The commands people set up for a workspace, and running one of its jobs
//! (P12 S2; TS `packages/shared/src/workspace-commands.ts` and
//! `runWorkspaceJobForControl`).

use std::collections::{BTreeMap, HashSet};
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::time::Duration;

use paperclip_adapters::shell_job::{ShellJob, ShellOutput, run_shell_job};
use paperclip_db::workspace_operations::{OPERATION_BEAT, WorkspaceJobClaim, WorkspaceJobEnd};
use paperclip_db::{Store, StoreError, StoreResult};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::services::agent_config::is_secret_name;

/// Builds and test suites take long; a job that hangs ends some time.
const JOB_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
/// How often to try again to file how a job ended, waiting longer each time.
const FILING_RETRIES: u32 = 6;
/// What a program needs of the server's surroundings. Its keys and
/// settings are not among them.
const PASSED_ON: [&str; 13] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "LC_ALL",
    "TZ",
    "TMPDIR",
    "SystemRoot",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandKind {
    Job,
    Service,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceCommand {
    pub id: String,
    pub name: String,
    pub kind: CommandKind,
    pub command: Option<String>,
    pub disabled_reason: Option<String>,
    raw: Map<String, Value>,
}

impl WorkspaceCommand {
    /// A setting of it, or null.
    pub fn setting(&self, key: &str) -> &Value {
        self.raw.get(key).unwrap_or(&Value::Null)
    }
}

pub(super) fn filled(value: Option<&Value>) -> Option<&str> {
    let value = value.and_then(Value::as_str).map(str::trim);
    value.filter(|value| !value.is_empty())
}

fn slug(value: &str) -> Option<String> {
    let lower = value.to_lowercase();
    let words = lower.split(|c: char| !c.is_ascii_alphanumeric());
    let words: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
    (!words.is_empty()).then(|| words.join("-"))
}

/// All commands of a run configuration, with ids that differ. An entry in
/// `commands` says what it is; without any, `services` and `jobs` count.
pub fn commands(runtime: &Value) -> Vec<WorkspaceCommand> {
    let listed = |key: &str| -> Vec<Map<String, Value>> {
        let entries = runtime[key].as_array().into_iter().flatten();
        entries.filter_map(Value::as_object).cloned().collect()
    };
    let all = listed("commands");
    let entries: Vec<_> = if all.is_empty() {
        [
            ("services", CommandKind::Service),
            ("jobs", CommandKind::Job),
        ]
        .into_iter()
        .flat_map(|(key, kind)| {
            let entries = listed(key).into_iter().enumerate();
            entries.map(move |(at, entry)| (key, at, kind, entry))
        })
        .collect()
    } else {
        let kind = |entry: &Map<String, Value>| {
            let job = entry.get("kind").and_then(Value::as_str) == Some("job");
            if job {
                CommandKind::Job
            } else {
                CommandKind::Service
            }
        };
        let entries = all.into_iter().enumerate();
        entries
            .map(|(at, entry)| ("commands", at, kind(&entry), entry))
            .collect()
    };
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .map(|(key, at, kind, raw)| {
            let (prefix, fallback) = match kind {
                CommandKind::Job => ("job", "Job"),
                CommandKind::Service => ("service", "Service"),
            };
            let name = ["name", "label", "title"]
                .iter()
                .find_map(|key| filled(raw.get(*key)));
            let name = name.map_or_else(|| format!("{fallback} {}", at + 1), str::to_owned);
            let own = filled(raw.get("id")).and_then(slug);
            let mut id = own.unwrap_or_else(|| {
                slug(&name).map_or_else(
                    || format!("{prefix}:{}", at + 1),
                    |name| format!("{prefix}:{name}"),
                )
            });
            if seen.contains(&id) {
                id = format!("{id}-{key}-{}", at + 1);
            }
            seen.insert(id.clone());
            WorkspaceCommand {
                id,
                name,
                kind,
                command: filled(raw.get("command")).map(str::to_owned),
                disabled_reason: filled(raw.get("disabledReason")).map(str::to_owned),
                raw,
            }
        })
        .collect()
}

/// `{{ a.b }}` becomes the value of that name, or nothing.
pub(super) fn render(template: &str, values: &BTreeMap<&str, String>) -> String {
    let mut out = String::new();
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        rest = &rest[start..];
        let name = rest[2..].split_once("}}").map(|(name, _)| name);
        let known = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
        match name.filter(|name| !name.trim().is_empty() && name.trim().chars().all(known)) {
            Some(name) => {
                out.push_str(values.get(name.trim()).map_or("", String::as_str));
                rest = &rest[name.len() + 4..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out + rest
}

/// Who runs it, for the values a command may name.
pub struct JobActor {
    pub agent_id: Option<Uuid>,
    pub name: String,
}

/// Where a job runs and what it sees.
pub fn shell_job(
    command: &WorkspaceCommand,
    text: &str,
    workspace: &Value,
    actor: &JobActor,
    stop: CancellationToken,
) -> ShellJob {
    let (cwd, env) = surroundings(command, workspace, &values_of(workspace, actor));
    ShellJob {
        command: text.to_owned(),
        cwd,
        env,
        timeout: JOB_TIMEOUT,
        stop,
    }
}

/// What the settings of a command may name in braces.
pub(super) fn values_of(workspace: &Value, actor: &JobActor) -> BTreeMap<&'static str, String> {
    let of = |key: &str| workspace[key].as_str().unwrap_or_default().to_owned();
    BTreeMap::from([
        ("workspace.cwd", of("cwd")),
        ("workspace.branchName", of("defaultRef")),
        ("workspace.repoUrl", of("repoUrl")),
        ("workspace.repoRef", of("repoRef")),
        (
            "agent.id",
            actor.agent_id.map(|id| id.to_string()).unwrap_or_default(),
        ),
        ("agent.name", actor.name.clone()),
    ])
}

/// What any command gets to see.
pub(super) fn usual_env() -> BTreeMap<String, String> {
    PASSED_ON
        .into_iter()
        .filter_map(|key| Some((key.to_owned(), std::env::var(key).ok()?)))
        .collect()
}

/// The folder a command runs in and its environment.
pub(super) fn surroundings(
    command: &WorkspaceCommand,
    workspace: &Value,
    values: &BTreeMap<&str, String>,
) -> (PathBuf, BTreeMap<String, String>) {
    let folder = workspace["cwd"].as_str().unwrap_or_default();
    let below = render(filled(command.raw.get("cwd")).unwrap_or("."), values);
    let home = || std::env::var_os("HOME").map(PathBuf::from);
    let cwd = match below.strip_prefix("~/") {
        Some(below) => home().map_or_else(|| Path::new(folder).join(below), |h| h.join(below)),
        None if below == "~" => home().unwrap_or_else(|| PathBuf::from(folder)),
        None if below == "." => PathBuf::from(folder),
        None => Path::new(folder).join(&below),
    };
    let mut env = usual_env();
    let own = command.raw.get("env").and_then(Value::as_object);
    for (key, value) in own.into_iter().flatten() {
        // A name with one of these cannot be handed to a program.
        let fine = !key.is_empty() && !key.contains(['=', '\0']);
        // Said as a text, or as agents have it.
        let plain = (value["type"] == "plain").then_some(&value["value"]);
        let value = plain.unwrap_or(value);
        if let Some(value) = value.as_str().filter(|value| fine && !value.contains('\0')) {
            env.insert(key.clone(), render(value, values));
        }
    }
    (cwd, env)
}

fn output_facts(stdout: &ShellOutput, stderr: &ShellOutput) -> Value {
    if !stdout.truncated && !stderr.truncated {
        return json!({});
    }
    json!({
        "stdoutTruncated": stdout.truncated, "stdoutBytes": stdout.bytes,
        "stderrTruncated": stderr.truncated, "stderrBytes": stderr.bytes,
    })
}

/// Values set for the job under the name of a secret.
pub(super) fn own_secrets(command: &WorkspaceCommand) -> Vec<String> {
    let env = command.raw.get("env").and_then(Value::as_object);
    let mut found: Vec<String> = env
        .into_iter()
        .flatten()
        .filter(|(name, _)| is_secret_name(name))
        .filter_map(|(_, value)| value.as_str().or_else(|| value["value"].as_str()))
        .filter(|value| value.len() >= 4)
        .map(str::to_owned)
        .collect();
    found.sort_by_key(|value| std::cmp::Reverse(value.len()));
    found
}

/// Say from time to time that a job still goes on.
async fn beats(store: &Store, claim: &WorkspaceJobClaim, every: Duration) -> Infallible {
    loop {
        tokio::time::sleep(every).await;
        if let Err(err) = store.beat_workspace_job(claim.id()).await {
            tracing::warn!(?err, id = %claim.id(), "could not say that a job still runs");
        }
    }
}

/// Do the work and say meanwhile that it goes on. Both at once, as the work
/// may hold the connection to the database that the other one waits for.
pub(crate) async fn beating<T>(
    store: &Store,
    claim: &WorkspaceJobClaim,
    work: impl Future<Output = T>,
) -> T {
    beating_every(OPERATION_BEAT, store, claim, work).await
}

async fn beating_every<T>(
    every: Duration,
    store: &Store,
    claim: &WorkspaceJobClaim,
    work: impl Future<Output = T>,
) -> T {
    tokio::select! {
        done = work => done,
        never = beats(store, claim, every) => match never {},
    }
}

/// Run a job that is filed as running, and file its end.
pub async fn run_filed_job(
    store: &Store,
    claim: &WorkspaceJobClaim,
    command: &WorkspaceCommand,
    job: ShellJob,
) -> StoreResult<Value> {
    let secrets = own_secrets(command);
    let without = |text: String| {
        let hide = |text: String, secret: &String| text.replace(secret.as_str(), "***");
        secrets.iter().fold(text, hide)
    };
    let end = match beating(store, claim, run_shell_job(job)).await {
        Ok(done) => {
            let succeeded = done.exit_code == Some(0);
            let mut metadata = output_facts(&done.stdout, &done.stderr);
            let mut stderr = without(done.stderr.text);
            if done.timed_out {
                metadata["failureReason"] = json!("runtime_control_timeout");
                stderr.push_str("\nThe job took too long and was stopped.");
            } else if done.stopped {
                metadata["failureReason"] = json!("runtime_control_error");
                stderr.push_str("\nThe job was stopped before it ended.");
            }
            let name = &command.name;
            let system = succeeded.then(|| format!("Completed workspace job \"{name}\"\n"));
            WorkspaceJobEnd {
                succeeded,
                exit_code: done.exit_code,
                stdout: without(done.stdout.text),
                stderr,
                system: system.unwrap_or_default(),
                metadata,
            }
        }
        Err(err) => WorkspaceJobEnd {
            stderr: format!("The job could not be started: {err}"),
            metadata: json!({ "failureReason": "runtime_control_error" }),
            ..WorkspaceJobEnd::default()
        },
    };
    file_end(store, claim, &end).await
}

/// File how it ended. A busy database must not cost the result of a long
/// job.
pub(crate) async fn file_end(
    store: &Store,
    claim: &WorkspaceJobClaim,
    end: &WorkspaceJobEnd,
) -> StoreResult<Value> {
    let mut wait = Duration::from_millis(500);
    for _ in 0..FILING_RETRIES {
        match store.finish_workspace_job(claim.id(), end).await {
            Err(StoreError::Database(err)) => {
                tracing::warn!(?err, id = %claim.id(), "filing the end of a job again");
                tokio::time::sleep(wait).await;
                wait *= 2;
            }
            filed => return filed,
        }
    }
    store.finish_workspace_job(claim.id(), end).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(runtime: &Value) -> Vec<String> {
        commands(runtime)
            .into_iter()
            .map(|found| found.id)
            .collect()
    }

    #[test]
    fn commands_are_named_as_in_the_original() {
        let runtime = json!({
            "services": [{ "name": "Web App", "command": "serve" }, {}],
            "jobs": [
                { "name": "Build", "command": " make " },
                { "label": "Build" },
                { "id": "My Id", "title": "x" },
                "none",
            ],
        });
        assert_eq!(
            ids(&runtime),
            [
                "service:web-app",
                "service:service-2",
                "job:build",
                "job:build-jobs-2",
                "my-id"
            ]
        );
        let all = commands(&runtime);
        assert_eq!(all[2].command.as_deref(), Some("make"));
        assert_eq!(all[2].kind, CommandKind::Job);
        // One list that says what each is wins over the two older ones.
        let runtime = json!({
            "commands": [{ "name": "A" }, { "name": "B", "kind": "job" }],
            "jobs": [{ "name": "C" }],
        });
        assert_eq!(ids(&runtime), ["service:a", "job:b"]);
        assert!(ids(&Value::Null).is_empty());
    }

    /// The work holds the only connection when it is time to say that it
    /// goes on. It is not kept from going on by that.
    #[tokio::test]
    async fn work_goes_on_while_a_beat_waits_for_the_database() {
        let store = Store::connect_memory().await.unwrap();
        let claim = WorkspaceJobClaim::default();
        let work = async {
            let held = store.pool().acquire().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let every = Duration::from_millis(10);
        let work = beating_every(every, &store, &claim, work);
        // Well below the time after which the pool gives up.
        tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .unwrap();
        // The database is still there.
        assert!(store.live_workspace_services().await.unwrap().is_empty());
    }

    #[test]
    fn names_in_braces_are_filled_in() {
        let values = BTreeMap::from([("workspace.cwd", "/srv".to_owned())]);
        for (template, text) in [
            ("{{workspace.cwd}}/a", "/srv/a"),
            ("{{ workspace.cwd }}{{none}}!", "/srv!"),
            ("a {{ b c }} {{", "a {{ b c }} {{"),
            ("é{{{workspace.cwd}}}", "é{/srv}"),
        ] {
            assert_eq!(render(template, &values), text);
        }
    }

    #[test]
    fn a_job_gets_its_own_values_and_none_of_the_servers() {
        let runtime = json!({ "jobs": [{
            "name": "a", "command": "x", "cwd": "web",
            "env": { "ROOT": "{{workspace.cwd}}", "N": 1, "A=B": "x", "P": { "type": "plain", "value": "y" } },
        }] });
        let found = commands(&runtime).remove(0);
        let actor = JobActor {
            agent_id: None,
            name: "Board".to_owned(),
        };
        let job = shell_job(
            &found,
            "x",
            &json!({ "cwd": "/srv/site" }),
            &actor,
            Default::default(),
        );
        assert_eq!(job.cwd, Path::new("/srv/site/web"));
        assert_eq!(job.env["ROOT"], "/srv/site");
        assert_eq!(job.env["P"], "y");
        let passed = |key: &str| ["ROOT", "P"].contains(&key) || PASSED_ON.contains(&key);
        assert!(
            job.env.keys().all(|key| passed(key)),
            "{:?}",
            job.env.keys()
        );
    }
}
