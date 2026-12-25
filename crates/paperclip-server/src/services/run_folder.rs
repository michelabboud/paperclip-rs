//! Which folder a run works in (W2-40 E2a; TS
//! `resolveAnchorWorkspaceForRun` in `services/heartbeat/workspaces.ts`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use paperclip_adapters::WORKSPACE_ENV;
use paperclip_db::project_workspaces::TaskFolder;
use paperclip_db::workspace_choice::{Entered, Selection, SourceMode};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, HeartbeatRun, Issue};
use serde_json::{Value, json};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::routes_project_workspaces::shown_address;
use crate::services::project_checkout::{Checkouts, RunHost};
use crate::services::run_services::{ServicesOfRun, ready_comment, services_of_run};
use crate::services::task_worktree::{
    FolderKind, ProjectCheckout, TaskTree, folder_kind, worktree_of, worktree_of_other,
};
use crate::services::workspace_choice::{GONE, NOT_APART, choice_for_run};
use crate::services::workspace_repositories::Fetching;
use crate::services::worktree_commands::{LOOK_AGAIN, Prepare, prepare};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunFolder {
    pub cwd: PathBuf,
    /// The workspace of a project it belongs to.
    pub workspace_id: Option<Uuid>,
    /// `project_primary`, `task_session` or `agent_home`.
    pub source: &'static str,
    /// Another one than is set for the agent, or than it had before there
    /// were others. A session of its settings did not begin there.
    pub moved: bool,
    pub repo_url: Option<String>,
    pub repo_ref: Option<String>,
    /// Of the worktree this is, when it is one.
    pub branch: Option<String>,
    pub worktree_id: Option<Uuid>,
    /// It is the one the task has for itself.
    pub own: bool,
    /// The services that run there for it.
    pub services: Vec<Value>,
    /// For whoever reads of the run.
    pub warnings: Vec<String>,
}

/// Which session of its program an agent goes on with. It belongs to the
/// folder it began in.
pub(super) const SESSION_SETTINGS: [&str; 4] = [
    "sessionId",
    "newSessionId",
    "continueSession",
    "forkSession",
];

/// Below the folder of this server.
const RUN_FOLDERS: &str = "run-folders";
/// With what others of the same repository take before it. Well below what
/// a run may take before it starts.
const PREPARATION_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// How long a run that has begun waits for another one.
const ENTER_TIMEOUT: Duration = Duration::from_secs(60);
/// With the command that prepares it. A run that has not begun after an hour
/// is taken for lost.
const READY_TIMEOUT: Duration = Duration::from_secs(50 * 60);
pub(super) const TOO_LONG: &str = "The worktree of this task was not ready in time. Try again.";

impl RunFolder {
    /// What the run is told of it, in [`WORKSPACE_ENV`]; nothing for what
    /// does not apply.
    pub fn variables(&self) -> [(&'static str, Option<String>); WORKSPACE_ENV.len()] {
        let cwd = self.cwd.to_string_lossy().into_owned();
        let strategy = match (&self.branch, self.workspace_id) {
            (Some(_), _) => Some("git_worktree"),
            (None, Some(_)) => Some("project_primary"),
            (None, None) => None,
        };
        let url = self.repo_url.as_deref();
        let services = &self.services;
        let first = services.iter().find_map(|service| service["url"].as_str());
        let mut at = WORKSPACE_ENV.into_iter();
        [
            Some(cwd.clone()),
            Some(self.source.to_owned()),
            self.workspace_id.map(|id| id.to_string()),
            strategy.map(str::to_owned),
            url.map(shown_address),
            self.repo_ref.clone(),
            self.branch.clone(),
            self.branch.is_some().then_some(cwd),
            (!services.is_empty()).then(|| json!(services).to_string()),
            first.map(str::to_owned),
        ]
        .map(|value| (at.next().unwrap_or_default(), value))
    }

    /// Fit the settings of the agent to this folder. Whether a session was
    /// left out of them.
    pub fn settle_in(&self, config: &mut Value) -> bool {
        let Some(config) = config.as_object_mut() else {
            return false;
        };
        // Adapters go by the folder set for the agent before any other.
        if let Some(cwd) = config.get_mut("cwd") {
            *cwd = json!(self.cwd.to_string_lossy());
        }
        let before = config.len();
        if self.moved {
            config.retain(|key, _| !SESSION_SETTINGS.contains(&key.as_str()));
        }
        config.len() < before
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RunFolderError {
    /// Told without its path, as whoever reads of the run may not know it.
    #[error(
        "The folder of this task's project is not there. Put right the workspaces of the project, \
         then try again."
    )]
    Missing,
    #[error(
        "The workspace this task or its project names has no folder on this host, and no \
         repository of github.com to make one from. Set one, or choose another workspace for the \
         task."
    )]
    NoFolder,
    /// In words for whoever reads of the run.
    #[error("{0}")]
    Refused(String),
    /// The run was cancelled, or the server stops.
    #[error("Cancelled while its folder was prepared")]
    Cancelled,
    #[error("The folder for this run could not be made: {0}")]
    Own(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] StoreError),
}

fn refused(why: &str) -> RunFolderError {
    RunFolderError::Refused(why.to_owned())
}

/// When a worktree or repository has to be there.
pub(super) fn limit(until: Instant) -> Instant {
    until.min(Instant::now() + PREPARATION_TIMEOUT)
}

/// The folder set for an agent, if there is one.
pub(crate) fn configured(config: &Value) -> Option<PathBuf> {
    let cwd = config["cwd"].as_str().map(str::trim);
    cwd.filter(|cwd| !cwd.is_empty()).map(PathBuf::from)
}

/// For the server's user alone.
pub(super) async fn make_private(all: &Path, folder: &Path) -> std::io::Result<()> {
    let mut builder = tokio::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(folder).await?;
    // One that was there before may be open to others.
    #[cfg(unix)]
    {
        let private: std::fs::Permissions = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        tokio::fs::set_permissions(all, private).await?;
    }
    Ok(())
}

/// Whether the task is worked on in the folder of its project.
async fn kind_for(
    store: &Store,
    agent: &Agent,
    issue: &Issue,
    folders: &[TaskFolder],
    has_folder: bool,
) -> Result<FolderKind, RunFolderError> {
    let settings = store.get_instance_settings().await?;
    let task = store.task_workspace(issue.id).await?;
    // That of another project when one of its workspaces is chosen.
    let project = folders.first().map(|folder| folder.project_id);
    let policy = match project.or(issue.project_id) {
        Some(id) => store.get_project_execution_policy(id).await?,
        None => None,
    };
    let config = &agent.adapter_config;
    let experimental = &settings["experimental"];
    folder_kind(experimental, policy.as_ref(), &task, config, has_folder)
        .map_err(RunFolderError::Refused)
}

/// Have the run be the one that works in this worktree. Whether it waited for
/// another one.
async fn enter(
    store: &Store,
    run: &HeartbeatRun,
    id: Uuid,
    until: Instant,
    cancelled: &CancellationToken,
) -> Result<bool, RunFolderError> {
    let mut waited = false;
    let until = until.min(Instant::now() + ENTER_TIMEOUT);
    loop {
        match store.enter_worktree(run.company_id, id, run.id).await? {
            Entered::Yes => return Ok(waited),
            Entered::Closed => return Err(refused(GONE)),
            // It stays queued while another one works there. What comes here
            // began in the same moment.
            Entered::NotYet if Instant::now() >= until => {
                return Err(refused(
                    "Another task works in the workspace of this one. Try again.",
                ));
            }
            Entered::NotYet => waited = true,
        }
        tokio::select! {
            () = cancelled.cancelled() => return Err(RunFolderError::Cancelled),
            () = tokio::time::sleep(LOOK_AGAIN) => {}
        }
    }
}

/// A run in a worktree that is there.
struct InTree<'a> {
    run: &'a HeartbeatRun,
    agent: &'a Agent,
    issue: &'a Issue,
    of_project: &'a TaskFolder,
    /// See [`ServicesOfRun::runtime`].
    runtime: Option<Option<&'a Value>>,
    home: Option<&'a Path>,
    until: Instant,
}

impl InTree<'_> {
    /// Prepare it and start its services. `folder` is that of the project.
    async fn settle(
        &self,
        store: &Store,
        tree: TaskTree,
        mut folder: RunFolder,
        cancelled: &CancellationToken,
    ) -> Result<RunFolder, RunFolderError> {
        let Self {
            run, agent, issue, ..
        } = *self;
        if let Some(command) = &tree.commands.provision {
            let place = Prepare {
                run,
                agent,
                issue,
                of_project: self.of_project,
                tree: &tree,
                until: self.until,
            };
            prepare(store, &place, command, &folder.cwd, cancelled).await?;
        }
        let place = ServicesOfRun {
            run,
            agent,
            issue,
            workspace_id: tree.id,
            runtime: self.runtime,
            home: self.home,
            until: self.until,
        };
        let services = services_of_run(store, &place, cancelled).await?;
        let made = tree.made;
        folder.cwd = made.folder;
        folder.repo_ref = Some(made.base);
        folder.warnings = made.warnings;
        // The branch can tell of the task it was made for, which not all who
        // read this one see.
        let own = self.runtime.is_some();
        if let Some(said) = ready_comment(&made.branch, &services).filter(|_| own) {
            let (task, by, run) = (issue.id, Some(agent.id), Some(run.id));
            let company = issue.company_id;
            let told = store.create_comment(company, task, by, None, run, &said, None, None);
            if let Err(err) = told.await {
                tracing::error!(?err, "a task is not told of its services");
                let why = "The task could not be told of its services.";
                folder.warnings.push(why.to_owned());
            }
        }
        folder.branch = Some(made.branch);
        folder.worktree_id = Some(tree.id);
        folder.services = services;
        Ok(folder)
    }
}

/// What somebody chose for the task, or else the folder of its project first,
/// then the one of the agent, then one of its own on this host.
pub async fn folder_of_run(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: Option<&Issue>,
    host: Option<&RunHost>,
    cancelled: &CancellationToken,
) -> Result<RunFolder, RunFolderError> {
    let until = Instant::now() + READY_TIMEOUT;
    let none = RunHost::default();
    let host = host.unwrap_or(&none);
    let mut folder = find_folder(store, agent, run, issue, host, until, cancelled).await?;
    // Others need not wait for one it does not work in.
    store.settle_in_worktree(run.id, folder.worktree_id).await?;
    if let Some(issue) = issue {
        let fetching = Fetching {
            store,
            agent,
            run,
            issue,
            until,
            cancelled,
            host,
        };
        folder.warnings.extend(fetching.fetch_all(&folder).await?);
    }
    Ok(folder)
}

async fn find_folder(
    store: &Store,
    agent: &Agent,
    run: &HeartbeatRun,
    issue: Option<&Issue>,
    host: &RunHost,
    until: Instant,
    cancelled: &CancellationToken,
) -> Result<RunFolder, RunFolderError> {
    let home = host.home();
    let set = configured(&agent.adapter_config).map(std::path::absolute);
    let set = set.transpose()?;
    let choice = match issue {
        Some(issue) => choice_for_run(store, agent, run, issue).await?,
        None => None,
    };
    if let (Some(issue), Some(Selection::Existing { workspace_id: id })) = (issue, &choice) {
        if enter(store, run, *id, until, cancelled).await?
            && choice_for_run(store, agent, run, issue).await? != choice
        {
            return Err(refused(GONE));
        }
        let found = worktree_of_other(store, run.company_id, *id);
        let found = tokio::select! {
            found = tokio::time::timeout_at(limit(until), found) => found,
            () = cancelled.cancelled() => return Err(RunFolderError::Cancelled),
        };
        let (of_project, tree) = found.map_err(|_| refused(TOO_LONG))??;
        let place = InTree {
            run,
            agent,
            issue,
            of_project: &of_project,
            runtime: None,
            home,
            until,
        };
        let folder = RunFolder {
            cwd: std::path::absolute(of_project.cwd.as_deref().unwrap_or_default())?,
            workspace_id: Some(of_project.workspace_id),
            source: "project_primary",
            repo_url: of_project.repo_url.clone(),
            ..RunFolder::default()
        };
        let mut folder = place.settle(store, tree, folder, cancelled).await?;
        folder.moved = set.as_ref() != Some(&folder.cwd);
        return Ok(folder);
    }
    let own = matches!(choice, Some(Selection::TaskDirectory {}));
    if let Some(issue) = issue.filter(|_| !own) {
        let mut folders = store.folders_of_task(run.company_id, issue.id).await?;
        let usable = |of: &TaskFolder| of.cwd.is_some() || host.address_of(of).is_some();
        folders.retain(|of| of.named || usable(of));
        let has_folder = folders.iter().any(usable);
        let kind = kind_for(store, agent, issue, &folders, has_folder).await?;
        if let Some(Selection::ConfiguredSource {
            project_workspace_id: chosen,
            mode,
        }) = choice
        {
            let apart = matches!(kind, FolderKind::Worktree(_));
            if mode == SourceMode::ManagedIsolated && !apart {
                return Err(RunFolderError::Refused(NOT_APART.to_owned()));
            }
            // No other one in its place.
            folders.retain(|folder| folder.workspace_id == chosen);
            if folders.is_empty() {
                return Err(RunFolderError::NoFolder);
            }
        } else if kind == FolderKind::OfAgent {
            folders.clear();
        }
        let checkouts = Checkouts {
            store,
            host,
            agent,
            run,
            issue,
            until,
            cancelled,
        };
        for of_project in &folders {
            let workspace_id = &of_project.workspace_id;
            let (cwd, login, warning) = match (&of_project.cwd, host.address_of(of_project)) {
                (Some(cwd), _) => (PathBuf::from(cwd), None, None),
                (None, Some(address)) => {
                    let apart = matches!(kind, FolderKind::Worktree(_));
                    let made = checkouts.have(of_project, &address, apart).await?;
                    (made.folder, made.login, made.warning)
                }
                // The others are left out above.
                (None, None) => return Err(RunFolderError::NoFolder),
            };
            let found = tokio::fs::metadata(&cwd).await;
            if found.is_ok_and(|found| found.is_dir()) {
                let cwd = std::path::absolute(cwd)?;
                let mut folder = RunFolder {
                    cwd,
                    workspace_id: Some(*workspace_id),
                    source: "project_primary",
                    repo_url: of_project.repo_url.clone(),
                    repo_ref: of_project.repo_ref.clone(),
                    warnings: warning.into_iter().collect(),
                    ..RunFolder::default()
                };
                if let FolderKind::Worktree(wanted) = &kind {
                    let cwd = folder.cwd.clone();
                    let from = ProjectCheckout {
                        folder: &cwd,
                        login: login.as_ref(),
                    };
                    let tree = loop {
                        let made = worktree_of(store, agent, issue, of_project, from, wanted);
                        // What is left half made is known, and made again later.
                        let made = tokio::select! {
                            made = tokio::time::timeout_at(limit(until), made) => made,
                            () = cancelled.cancelled() => return Err(RunFolderError::Cancelled),
                        };
                        let tree = made.map_err(|_| refused(TOO_LONG))??;
                        // Another task can have changed it meanwhile.
                        if !enter(store, run, tree.id, until, cancelled).await? {
                            break tree;
                        }
                    };
                    let place = InTree {
                        run,
                        agent,
                        issue,
                        of_project,
                        runtime: Some(wanted.runtime.as_ref()),
                        home,
                        until,
                    };
                    folder = place.settle(store, tree, folder, cancelled).await?;
                }
                folder.moved = set.as_ref() != Some(&folder.cwd);
                return Ok(folder);
            }
            tracing::warn!(run_id = %run.id, %workspace_id, "the folder of a workspace is not there");
        }
        if !folders.is_empty() {
            return Err(RunFolderError::Missing);
        }
    }
    let source = if issue.is_some() {
        "task_session"
    } else {
        "agent_home"
    };
    let mut of_task = false;
    let (cwd, moved) = match (set.filter(|_| !own), home) {
        (Some(cwd), _) => (cwd, false),
        (None, Some(home)) => {
            let all = std::path::absolute(home.join(RUN_FOLDERS))?;
            of_task = issue.is_some();
            let own = match issue {
                Some(issue) => std::path::absolute(own_folder(home, issue.id))?,
                None => all.join("agents").join(agent.id.to_string()),
            };
            make_private(&all, &own).await?;
            (own, true)
        }
        (None, None) if own => {
            return Err(RunFolderError::Refused(
                "There is no place for folders of tasks".to_owned(),
            ));
        }
        (None, None) => (std::path::absolute(".")?, false),
    };
    Ok(RunFolder {
        cwd,
        workspace_id: None,
        source,
        moved,
        own: of_task,
        ..RunFolder::default()
    })
}

/// The folder a task has for itself, whether it is made yet or not.
pub(crate) fn own_folder(home: &Path, issue_id: Uuid) -> PathBuf {
    let all = home.join(RUN_FOLDERS).join("tasks");
    all.join(issue_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_folder_is_read_without_the_spaces_around_it() {
        for (cwd, found) in [
            (json!(" /srv/x "), Some("/srv/x")),
            (json!("  "), None),
            (Value::Null, None),
        ] {
            let found = found.map(PathBuf::from);
            assert_eq!(configured(&json!({ "cwd": cwd })), found);
        }
    }

    #[test]
    fn a_session_stays_in_its_folder() {
        let set = json!({ "cwd": "x", "sessionId": "s", "forkSession": true, "model": "m" });
        for (moved, left) in [
            (
                false,
                json!({ "cwd": "/srv/x", "sessionId": "s", "forkSession": true, "model": "m" }),
            ),
            (true, json!({ "cwd": "/srv/x", "model": "m" })),
        ] {
            let folder = RunFolder {
                cwd: PathBuf::from("/srv/x"),
                workspace_id: None,
                source: "task_session",
                moved,
                ..RunFolder::default()
            };
            let mut config = set.clone();
            assert_eq!(folder.settle_in(&mut config), moved);
            assert_eq!(config, left);
        }
        // One without a folder of its own does not get one.
        let folder = RunFolder {
            cwd: PathBuf::from("/srv/x"),
            workspace_id: None,
            source: "agent_home",
            moved: true,
            ..RunFolder::default()
        };
        let mut config = json!({ "model": "m" });
        assert!(!folder.settle_in(&mut config));
        assert_eq!(config, json!({ "model": "m" }));
    }
}
