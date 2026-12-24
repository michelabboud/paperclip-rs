//! The commands that prepare the worktree of a task and tear it down (W2-40
//! E4; TS `provisionExecutionWorktree` and `cleanupExecutionWorkspaceArtifacts`
//! in `services/workspace-runtime.ts`).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use paperclip_adapters::shell_job::{ShellJob, run_shell_job};
use paperclip_db::Store;
use paperclip_db::execution_workspace_close::WorkspaceToClose;
use paperclip_db::project_workspaces::TaskFolder;
use paperclip_db::workspace_operations::{NewTaskWorkspaceJob, WorkspaceJobClaim, WorkspaceJobEnd};
use paperclip_db::workspace_services::ServiceSite;
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::routes_project_workspaces::shown_address;
use crate::services::run_folder::{RunFolderError, TOO_LONG};
use crate::services::task_worktree::TaskTree;
use crate::services::workspace_commands::{
    JobActor, WorkspaceCommand, commands, file_end, run_filed_job, usual_env,
};
use crate::services::workspace_services::stop_all;

/// Somebody waits for a workspace to be closed.
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// The same before its services start.
const BEFORE_SERVICES_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How often to look whether another command in the same worktree is done.
const LOOK_AGAIN: Duration = Duration::from_secs(1);

/// Whose worktree is prepared, and for what.
pub struct Prepare<'a> {
    pub run: &'a HeartbeatRun,
    pub agent: &'a Agent,
    pub issue: &'a Issue,
    pub of_project: &'a TaskFolder,
    pub tree: &'a TaskTree,
    /// When the run would be taken for lost.
    pub until: Instant,
}

/// A path, as one word of a shell.
fn quoted(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

/// A script of the project (`./x`, `bash ./x`) is taken from the project's
/// own folder: the one in the worktree is what the task makes of it (TS
/// `resolveRepoManagedWorkspaceCommand`).
fn from_repository(command: &str, repository: &Path) -> String {
    let command = command.trim();
    let shell = ["bash", "sh", "zsh"].into_iter().find_map(|shell| {
        let rest = command.strip_prefix(shell)?;
        rest.starts_with(char::is_whitespace)
            .then(|| (shell, rest.trim_start()))
    });
    let (shell, rest) = shell.unwrap_or(("", command));
    let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\''));
    let inner = quote.map_or(rest, |quote| &rest[quote.len_utf8()..]);
    let end = inner
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
        .unwrap_or(inner.len());
    let (script, after) = inner.split_at(end);
    let after = match quote {
        Some(quote) => after.strip_prefix(quote),
        None => Some(after),
    };
    let after = after.filter(|after| after.is_empty() || after.starts_with(char::is_whitespace));
    let found = script
        .strip_prefix("./")
        .map(|script| repository.join(script))
        .filter(|script| script.is_file());
    match (found.as_ref().and_then(|found| found.to_str()), after) {
        (Some(found), Some(after)) => {
            let space = if shell.is_empty() { "" } else { " " };
            format!("{shell}{space}{}{after}", quoted(found))
        }
        _ => command.to_owned(),
    }
}

/// What a command gets to see. None of it is part of the command itself.
fn environment(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    let mut env = usual_env();
    for (name, value) in values {
        env.insert(format!("PAPERCLIP_{name}"), value.replace('\0', ""));
    }
    env
}

/// The name it is filed under.
fn named(name: &str, command: &str) -> WorkspaceCommand {
    let job = json!({ "jobs": [{ "name": name, "command": command }] });
    commands(&job).remove(0)
}

/// Take the worktree, when the command that runs in it is done.
pub(super) async fn taken(
    store: &Store,
    job: &NewTaskWorkspaceJob,
    stop: &CancellationToken,
) -> Result<WorkspaceJobClaim, RunFolderError> {
    loop {
        if stop.is_cancelled() {
            return Err(RunFolderError::Cancelled);
        }
        if let Some(claim) = store.start_task_workspace_job(job).await? {
            return Ok(claim);
        }
        tokio::select! {
            () = stop.cancelled() => {}
            () = tokio::time::sleep(LOOK_AGAIN) => {}
        }
    }
}

fn exit_of(done: &Value) -> String {
    match (&done["exitCode"], &done["metadata"]["failureReason"]) {
        (Value::Number(code), _) => format!("it ended with the exit code {code}"),
        (_, reason) if reason == "runtime_control_timeout" => "it took too long".to_owned(),
        _ => "it was stopped, or could not be started".to_owned(),
    }
}

/// Run what the project set up for its worktrees. A run does not begin in
/// one where that failed. `cwd` is the folder of the project.
pub async fn prepare(
    store: &Store,
    what: &Prepare<'_>,
    command: &str,
    cwd: &Path,
    stop: &CancellationToken,
) -> Result<(), RunFolderError> {
    let Prepare {
        run,
        agent,
        issue,
        of_project,
        tree,
        until,
    } = what;
    let made = &tree.made;
    let folder = made.folder.to_string_lossy();
    let new = NewTaskWorkspaceJob {
        company_id: issue.company_id,
        workspace_id: tree.id,
        run_id: Some(run.id),
        issue_id: Some(issue.id),
        phase: "workspace_provision",
        command: command.to_owned(),
        cwd: folder.clone().into_owned(),
        metadata: json!({ "branchName": made.branch }),
        closing: false,
        control: None,
    };
    let claim = tokio::time::timeout_at(*until, taken(store, &new, stop)).await;
    let claim = claim.map_err(|_| RunFolderError::Refused(TOO_LONG.to_owned()))??;
    // Another run can have prepared it meanwhile.
    let first = tree.first && !store.is_worktree_prepared(tree.id).await?;
    let repository = made.repository.to_string_lossy();
    let id = |id: Option<Uuid>| id.map(|id| id.to_string()).unwrap_or_default();
    let url = of_project.repo_url.as_deref().map(shown_address);
    let env = environment(&[
        ("WORKSPACE_CWD", &folder),
        ("WORKSPACE_PATH", &folder),
        ("WORKSPACE_WORKTREE_PATH", &folder),
        ("WORKSPACE_BRANCH", &made.branch),
        ("WORKSPACE_BASE_CWD", &cwd.to_string_lossy()),
        ("WORKSPACE_REPO_ROOT", &repository),
        ("WORKSPACE_SOURCE", "project_primary"),
        ("WORKSPACE_REPO_REF", &made.base),
        ("WORKSPACE_REPO_URL", &url.unwrap_or_default()),
        ("WORKSPACE_CREATED", if first { "true" } else { "false" }),
        ("PROJECT_ID", &id(issue.project_id)),
        ("PROJECT_WORKSPACE_ID", &of_project.workspace_id.to_string()),
        ("AGENT_ID", &agent.id.to_string()),
        ("AGENT_NAME", &agent.name),
        ("COMPANY_ID", &issue.company_id.to_string()),
        ("ISSUE_ID", &issue.id.to_string()),
        (
            "ISSUE_IDENTIFIER",
            issue.identifier.as_deref().unwrap_or_default(),
        ),
        ("ISSUE_TITLE", &issue.title),
    ]);
    let job = ShellJob {
        command: from_repository(command, &made.repository),
        cwd: made.folder.clone(),
        env,
        timeout: until.saturating_duration_since(Instant::now()),
        stop: stop.clone(),
    };
    let done = run_filed_job(store, &claim, &named("prepare", command), job).await?;
    if stop.is_cancelled() {
        return Err(RunFolderError::Cancelled);
    }
    if done["status"] != "succeeded" {
        return Err(RunFolderError::Refused(format!(
            "The command that prepares the worktree of this task failed: {}. What it wrote is \
             with the operations of the workspace.",
            exit_of(&done)
        )));
    }
    if first {
        store.mark_worktree_prepared(tree.id).await?;
    }
    Ok(())
}

/// What the project set up to run before the services of a worktree start,
/// as part of the command that starts them. What it wrote, and whether it
/// went well. `workspace` is as the store gives it for services.
pub async fn before_services(
    workspace: &Value,
    actor: &JobActor,
    company_id: Uuid,
    stop: &CancellationToken,
) -> (String, Result<(), String>) {
    let of = |key: &str| workspace[key].as_str().unwrap_or_default();
    let command = of("runtimeProvisionCommand");
    if command.trim().is_empty() {
        return (String::new(), Ok(()));
    }
    let (folder, repository) = (of("cwd"), of("repositoryRoot"));
    let env = environment(&[
        ("WORKSPACE_CWD", folder),
        ("WORKSPACE_PATH", folder),
        ("WORKSPACE_WORKTREE_PATH", folder),
        ("WORKSPACE_BRANCH", of("defaultRef")),
        ("WORKSPACE_BASE_CWD", of("projectFolder")),
        ("WORKSPACE_REPO_ROOT", repository),
        ("WORKSPACE_SOURCE", "project_primary"),
        ("WORKSPACE_REPO_REF", of("repoRef")),
        ("WORKSPACE_REPO_URL", &shown_address(of("repoUrl"))),
        ("WORKSPACE_CREATED", "false"),
        ("PROJECT_ID", of("projectId")),
        ("PROJECT_WORKSPACE_ID", of("projectWorkspaceId")),
        (
            "AGENT_ID",
            &actor.agent_id.map(|id| id.to_string()).unwrap_or_default(),
        ),
        ("AGENT_NAME", &actor.name),
        ("COMPANY_ID", &company_id.to_string()),
        ("ISSUE_ID", of("sourceIssueId")),
        ("ISSUE_IDENTIFIER", of("sourceIssueIdentifier")),
        ("ISSUE_TITLE", of("sourceIssueTitle")),
    ]);
    let job = ShellJob {
        command: from_repository(command, Path::new(repository)),
        cwd: folder.into(),
        env,
        timeout: BEFORE_SERVICES_TIMEOUT,
        stop: stop.clone(),
    };
    let done = match run_shell_job(job).await {
        Ok(done) => done,
        Err(err) => {
            let why = format!("The command that runs before services could not be started: {err}");
            return (String::new(), Err(why));
        }
    };
    let why = match done.exit_code {
        Some(0) => return (done.stdout.text, Ok(())),
        _ if done.timed_out => "it took too long".to_owned(),
        Some(code) => format!("it ended with the exit code {code}"),
        None => "it was stopped".to_owned(),
    };
    let why = format!(
        "The command that runs before services failed: {why}\n{}",
        done.stderr.text
    );
    (done.stdout.text, Err(why))
}

/// End what still runs in the folder of a worktree that is gone, before it is
/// made again: it would go on in the folder that is not there any more.
/// Whether something did.
pub async fn stop_in_lost_folder(
    store: &Store,
    issue: &Issue,
    workspace_id: Uuid,
    folder: &str,
) -> Result<bool, RunFolderError> {
    let site = ServiceSite::Task {
        company_id: issue.company_id,
        workspace_id,
    };
    let new = NewTaskWorkspaceJob {
        company_id: issue.company_id,
        workspace_id,
        run_id: None,
        issue_id: Some(issue.id),
        phase: "workspace_teardown",
        command: "workspace command stop".to_owned(),
        cwd: folder.to_owned(),
        metadata: json!({ "action": "stop", "reason": "folder_gone" }),
        closing: false,
        control: None,
    };
    // Also what runs there and is no service is waited for.
    let claim = taken(store, &new, &CancellationToken::new()).await?;
    let known = store.services_of(site).await?;
    let any = known.iter().any(|service| service.live);
    let done = stop_all(store, site).await;
    let end = match &done {
        Ok(()) => WorkspaceJobEnd {
            succeeded: true,
            exit_code: Some(0),
            system: "The folder was gone. No service runs there any more.\n".to_owned(),
            ..WorkspaceJobEnd::default()
        },
        Err(why) => WorkspaceJobEnd {
            stderr: why.clone(),
            metadata: json!({ "failureReason": "runtime_control_error" }),
            ..WorkspaceJobEnd::default()
        },
    };
    file_end(store, &claim, &end).await?;
    done.map(|()| any).map_err(RunFolderError::Refused)
}

/// Why a command that is set up does not run.
pub fn held_back(found: &WorkspaceToClose) -> Option<&'static str> {
    let all = [&found.own_cleanup, &found.cleanup, &found.teardown];
    if found.is_shared() || all.into_iter().all(Option::is_none) {
        None
    } else if !found.agreed {
        Some(
            "The commands that tear the workspace down do not run: nobody who may name commands \
             agreed to the branch it was made from.",
        )
    } else if found.cleanup.is_some() && !found.cleanup_confirmed {
        Some(
            "The cleanup command of the project's workspace came with a package, or from before \
             it had an effect, and does not run. Somebody who may configure agents has to save \
             it once more.",
        )
    } else {
        None
    }
}

/// The commands that tear a workspace down and did not run yet, in their
/// order.
pub fn teardown_commands(found: &WorkspaceToClose) -> Vec<&str> {
    if !found.agreed || found.torn_down || found.is_shared() {
        return Vec::new();
    }
    let cleanup = found.cleanup.as_deref().filter(|_| found.cleanup_confirmed);
    let own = found.own_cleanup.as_deref().into_iter();
    own.chain(cleanup)
        .chain(found.teardown.as_deref())
        .collect()
}

/// Run them. One that fails does not keep the workspace from being closed,
/// as in TS; what is returned says so.
pub async fn tear_down(
    store: &Store,
    id: Uuid,
    found: &WorkspaceToClose,
    stop: &CancellationToken,
) -> Vec<String> {
    let mut said = Vec::new();
    let (Some(folder), Some(repository)) = (&found.folder, &found.repository) else {
        return said;
    };
    let text = |text: &Option<String>| text.clone().unwrap_or_default();
    let of = |id: Option<Uuid>| id.map(|id| id.to_string()).unwrap_or_default();
    let env = environment(&[
        ("WORKSPACE_CWD", folder),
        ("WORKSPACE_PATH", folder),
        ("WORKSPACE_WORKTREE_PATH", folder),
        ("WORKSPACE_BRANCH", &text(&found.branch)),
        ("WORKSPACE_BASE_CWD", &text(&found.project_folder)),
        ("WORKSPACE_REPO_ROOT", repository),
        ("WORKSPACE_REPO_REF", &text(&found.base)),
        (
            "WORKSPACE_REPO_URL",
            &found
                .repo_url
                .as_deref()
                .map(shown_address)
                .unwrap_or_default(),
        ),
        ("PROJECT_ID", &of(found.project_id)),
        ("PROJECT_WORKSPACE_ID", &of(found.project_workspace_id)),
        ("COMPANY_ID", &found.company_id.to_string()),
        ("ISSUE_ID", &of(found.source)),
        ("ISSUE_IDENTIFIER", &text(&found.task)),
    ]);
    for command in teardown_commands(found) {
        let new = NewTaskWorkspaceJob {
            company_id: found.company_id,
            workspace_id: id,
            run_id: None,
            issue_id: found.source,
            phase: "workspace_teardown",
            command: command.to_owned(),
            cwd: folder.clone(),
            metadata: json!({ "branchName": found.branch }),
            closing: true,
            control: None,
        };
        let job = ShellJob {
            command: from_repository(command, Path::new(repository)),
            cwd: folder.into(),
            env: env.clone(),
            timeout: TEARDOWN_TIMEOUT,
            stop: stop.clone(),
        };
        let done = async {
            let claim = taken(store, &new, stop).await?;
            let command = named("tear down", command);
            Ok::<_, RunFolderError>(run_filed_job(store, &claim, &command, job).await?)
        };
        let why = match done.await {
            Ok(done) if done["status"] == "succeeded" => continue,
            Ok(done) => exit_of(&done),
            Err(err) => {
                tracing::error!(%id, %err, "a workspace is not torn down");
                "it could not be started".to_owned()
            }
        };
        said.push(format!(
            "A command that tears down the workspace failed: {why}. What it wrote is with the \
             operations of the workspace."
        ));
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_script_is_taken_from_the_folder_of_the_project() {
        let home = std::env::temp_dir().join(format!("it's {}", Uuid::new_v4()));
        std::fs::create_dir_all(home.join("scripts")).unwrap();
        std::fs::write(home.join("scripts/up.sh"), "").unwrap();
        let there = quoted(home.join("scripts/up.sh").to_str().unwrap());
        for (command, expected) in [
            ("./scripts/up.sh", there.clone()),
            (
                " bash  ./scripts/up.sh --fast 'a b'",
                format!("bash {there} --fast 'a b'"),
            ),
            ("sh \"./scripts/up.sh\" x", format!("sh {there} x")),
            // Not there, not alone, or something else.
            ("./scripts/down.sh", "./scripts/down.sh".to_owned()),
            ("bash './scripts/up.sh", "bash './scripts/up.sh".to_owned()),
            ("./scripts/up.sh;ls", "./scripts/up.sh;ls".to_owned()),
            (
                "bashful ./scripts/up.sh",
                "bashful ./scripts/up.sh".to_owned(),
            ),
            ("npm ci", "npm ci".to_owned()),
            ("bash", "bash".to_owned()),
        ] {
            assert_eq!(from_repository(command, &home), expected, "{command}");
        }
        std::fs::remove_dir_all(home).unwrap();
    }
}
