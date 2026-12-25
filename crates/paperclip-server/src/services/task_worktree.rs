//! Which kind of folder a run gets, and the worktree of a task (W2-40 E2d;
//! TS `services/execution-workspace-policy.ts` and
//! `services/heartbeat/workspace-preparation.ts`).

use std::path::{Path, PathBuf};

use paperclip_adapters::git_login::Login;
use paperclip_adapters::git_worktree::{
    GitError, Worktree, WorktreePlan, branch_name, has_branch, make_worktree, place_of,
};
use paperclip_db::project_workspaces::TaskFolder;
use paperclip_db::task_workspace::TaskWorkspace;
use paperclip_db::task_worktrees::{
    BEING_CORRECTED, MadeWorktree, NewWorktree, TaskWorktree, WorktreeCommands, WorktreeOwner,
};
use paperclip_db::workspace_services::ServiceSite;
use paperclip_db::{Store, StoreError};
use paperclip_domain::{Agent, Issue};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::services::run_folder::RunFolderError;
use crate::services::workspace_choice::GONE;
use crate::services::workspace_policy::{COMMANDS, filled};
use crate::services::workspace_services::check_usable;
use crate::services::worktree_commands::stop_in_lost_folder;

/// How often to look whether the branch of a worktree is put right.
const LOOK_AGAIN: std::time::Duration = std::time::Duration::from_secs(1);
const USUAL_BRANCH: &str = "{{issue.identifier}}-{{slug}}";
const SHARED: &str = "shared_workspace";
const ISOLATED: &str = "isolated_workspace";
const NOT_AGREED: &str = "Nobody who may name commands agreed to the branch this task works on, and \
     its project has commands that would run there. Somebody who may configure agents has to save \
     the workspace settings of the task, or the ref of the project's workspace, once more. If \
     that was changed since the work began, close the workspace of the task instead, \
     and delete its branch or give it another name.";

/// What is set up about a worktree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WantedWorktree {
    base: Option<String>,
    template: Option<String>,
    parent: Option<PathBuf>,
    commands: WorktreeCommands,
    /// The task names a branch, and nobody who may name commands agreed.
    unconfirmed: bool,
    /// The settings of the project say what it starts from or how it is
    /// named.
    of_policy: bool,
    /// The services for its runs.
    pub runtime: Option<Value>,
}

/// The repository of the project, which the worktree is made from.
#[derive(Debug, Clone, Copy)]
pub struct ProjectCheckout<'a> {
    pub folder: &'a Path,
    /// For one that not everybody may read.
    pub login: Option<&'a Login>,
}

/// The worktree of a task, there for its run.
#[derive(Debug)]
pub struct TaskTree {
    pub id: Uuid,
    pub made: Worktree,
    /// What runs in it.
    pub commands: WorktreeCommands,
    /// Nothing prepared it yet.
    pub first: bool,
}

impl WantedWorktree {
    /// Whether somebody who may name commands agreed to what work starts
    /// from, there or for the project.
    fn is_agreed(&self, of_project: &TaskFolder) -> bool {
        let of_workspace = self.base.is_none() && of_project.repo_ref.is_some();
        !self.unconfirmed
            && (!of_workspace || of_project.refs_confirmed)
            && (!self.of_policy || of_project.policy_confirmed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FolderKind {
    /// The folder of the project, which its tasks share.
    Shared,
    /// Not that of the project, but what is set for the agent.
    OfAgent,
    Worktree(WantedWorktree),
}

/// What the original does with a setting and this server does not yet. The
/// run is refused: it would not do what somebody asked for.
fn later(what: impl std::fmt::Display) -> String {
    format!("{what} is not supported yet. Change it for the task or its project, then try again.")
}

/// What the installation, the project, the task and the agent say, in that
/// order of who may. `has_folder` is whether the project has one here.
pub fn folder_kind(
    experimental: &Value,
    policy: Option<&Value>,
    task: &TaskWorkspace,
    agent_config: &Value,
    has_folder: bool,
) -> Result<FolderKind, String> {
    if experimental["enableIsolatedWorkspaces"] != true {
        return Ok(FolderKind::Shared);
    }
    let policy = policy.filter(|policy| policy.as_object().is_some_and(|parts| !parts.is_empty()));
    // A project that has a policy which is off wants the shared folder.
    let project = match policy {
        Some(policy) if policy["enabled"] == true => policy.clone(),
        None if experimental["enableIsolatedWorkspacesByDefault"] == true && has_folder => {
            json!({ "defaultMode": ISOLATED })
        }
        _ => Value::Null,
    };
    let own = task.settings.clone().unwrap_or_default();
    let named = |mode: Option<&str>| {
        let mode = mode.map(str::trim);
        let mode = mode.filter(|mode| !mode.is_empty() && *mode != "inherit");
        mode.map(str::to_owned)
    };
    let mode = named(own["mode"].as_str())
        .or_else(|| named(task.preference.as_deref()))
        .or_else(|| named(project["defaultMode"].as_str()));
    let mode = mode.as_deref().unwrap_or(SHARED);
    if matches!(mode, "agent_default" | "adapter_default") {
        return Ok(FolderKind::OfAgent);
    }
    if filled(&project["storageProviderPluginId"]).is_some() {
        return Err(later("Storage of workspaces by a plugin"));
    }
    let services = |of: &Value| {
        let runtime = Some(&of["workspaceRuntime"]);
        let runtime = runtime.filter(|runtime| {
            let parts = runtime.as_object();
            parts.is_some_and(|parts| !parts.is_empty())
        });
        runtime.cloned()
    };
    let runtime = services(&own).or_else(|| services(&project));
    let shared = || {
        if runtime.is_some() {
            return Err(later("Services for the runs of a task in a shared folder"));
        }
        Ok(FolderKind::Shared)
    };
    match mode {
        ISOLATED => {}
        // A branch of the operator is the one the project folder is on.
        SHARED | "operator_branch" => {
            let order = filled(&own["sharedWorkspaceConcurrency"]);
            let order = order.or_else(|| filled(&project["sharedWorkspaceConcurrency"]));
            if order == Some("serialize") {
                return Err(later("Running one after the other in a shared workspace"));
            }
            return shared();
        }
        other => return Err(later(format!("The workspace mode \"{other}\""))),
    }
    let part = |of: &Value| of["workspaceStrategy"].as_object().cloned();
    let kind = |parts: &serde_json::Map<String, Value>| {
        parts.get("type").and_then(filled).map(str::to_owned)
    };
    let strategy = match (part(&project), part(&own)) {
        (Some(mut all), Some(own)) if kind(&own).is_none() || kind(&own) == kind(&all) => {
            all.extend(own.into_iter().filter(|(_, value)| !value.is_null()));
            all
        }
        (_, Some(own)) => own,
        (Some(all), None) => all,
        (None, None) => {
            let of_agent = part(agent_config).unwrap_or_default();
            if of_agent.get("worktreeParentDir").and_then(filled).is_some() {
                return Err(later("A folder for worktrees in the settings of an agent"));
            }
            let named = |name: &&str| of_agent.get(*name).and_then(filled).is_some();
            if let Some(name) = COMMANDS.iter().find(|name| named(name)) {
                return Err(later(format!("The {name} in the settings of an agent")));
            }
            of_agent
        }
    };
    match kind(&strategy).as_deref() {
        None | Some("git_worktree") => {}
        Some("project_primary") => return shared(),
        Some(other) => return Err(later(format!("The workspace strategy \"{other}\""))),
    }
    let strategy = Value::Object(strategy);
    let text = |key: &str| filled(&strategy[key]).map(str::to_owned);
    let commands = WorktreeCommands {
        provision: text("provisionCommand"),
        runtime_provision: text("runtimeProvisionCommand"),
        teardown: text("teardownCommand"),
    };
    if !has_folder {
        return Err(
            "This task is to be worked on in a worktree of its own, and has no project with a \
             folder to make it from. Give it one, then try again."
                .to_owned(),
        );
    }
    Ok(FolderKind::Worktree(WantedWorktree {
        base: text("baseRef"),
        template: text("branchTemplate"),
        parent: text("worktreeParentDir").map(PathBuf::from),
        commands,
        unconfirmed: task.refs_unconfirmed,
        of_policy: ["baseRef", "branchTemplate"]
            .iter()
            .any(|key| filled(&project["workspaceStrategy"][*key]).is_some()),
        runtime,
    }))
}

/// TS `sanitizeSlugPart`.
fn slug(text: &str) -> String {
    let mut slug = String::new();
    for c in text.trim().to_lowercase().chars() {
        let kept = c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '-');
        let c = if kept { c } else { '-' };
        if !(c == '-' && slug.ends_with('-')) {
            slug.push(c);
        }
    }
    slug.trim_matches(['-', '_']).to_owned()
}

/// The template with what it names; what is not known is nothing.
fn render(template: &str, value: impl Fn(&str) -> Option<String>) -> String {
    let mut left = template;
    let mut done = String::new();
    while let Some((before, rest)) = left.split_once("{{") {
        let Some((name, after)) = rest.split_once("}}") else {
            break;
        };
        done.push_str(before);
        done.push_str(&value(name.trim()).unwrap_or_default());
        left = after;
    }
    done + left
}

fn branch_for(
    wanted: &WantedWorktree,
    issue: &Issue,
    agent: &Agent,
    project_id: Uuid,
    base: Option<&str>,
) -> String {
    let template = wanted.template.as_deref().unwrap_or(USUAL_BRANCH);
    let name = render(template, |name| match name {
        "issue.id" => Some(issue.id.to_string()),
        "issue.identifier" => issue.identifier.clone(),
        "issue.title" => Some(issue.title.clone()),
        "agent.id" => Some(agent.id.to_string()),
        "agent.name" => Some(agent.name.clone()),
        "project.id" => Some(project_id.to_string()),
        "workspace.repoRef" => base.map(str::to_owned),
        "slug" => [issue.title.as_str()]
            .into_iter()
            .chain(issue.identifier.as_deref())
            .chain(["issue"])
            .map(slug)
            .find(|slug| !slug.is_empty()),
        _ => None,
    });
    branch_name(&name)
}

/// What git says, without the folders of the host.
struct Folders(Vec<String>);

impl Folders {
    fn new<'a>(all: impl IntoIterator<Item = &'a Path>) -> Self {
        let all = all
            .into_iter()
            .map(|folder| folder.to_string_lossy().into_owned());
        let mut all: Vec<String> = all.filter(|folder| folder.len() > 1).collect();
        all.sort_by_key(|folder| std::cmp::Reverse(folder.len()));
        Self(all)
    }

    fn hide(&self, said: &str) -> String {
        let hide = |said: String, folder: &String| said.replace(folder, "<project folder>");
        self.0.iter().fold(said.to_owned(), hide)
    }

    fn refuse(&self, err: &GitError) -> RunFolderError {
        if let GitError::BranchInUse { folder, .. } | GitError::FolderInUse { folder, .. } = err {
            tracing::warn!(folder = %folder.display(), %err, "no worktree for a run");
        }
        RunFolderError::Refused(self.hide(&err.to_string()))
    }
}

/// What a run is told that goes on in one that was closed.
fn reopened(closed: &TaskWorktree, new_branch: bool) -> String {
    let mut said = "The workspace of this task was closed and is open again. ".to_owned();
    said.push_str(if new_branch {
        "Its branch was gone and was made anew from the base."
    } else {
        "It was made again from its branch."
    });
    if !closed.rescued.is_empty() {
        let all = closed.rescued.join("\", \"");
        said.push_str(&format!(
            " What was not committed when it was closed is on \"{all}\"."
        ));
    }
    said
}

/// Why there is no worktree this time.
#[derive(Debug, thiserror::Error)]
enum Missed {
    /// Somebody puts its branch right.
    #[error("{BEING_CORRECTED}")]
    Corrected,
    /// Not on the branch of the one that was closed. The settings name
    /// another branch by now.
    #[error("{0}")]
    OldBranch(String),
    #[error(transparent)]
    Failed(#[from] RunFolderError),
}

impl From<StoreError> for Missed {
    fn from(err: StoreError) -> Self {
        Self::Failed(err.into())
    }
}

impl From<std::io::Error> for Missed {
    fn from(err: std::io::Error) -> Self {
        Self::Failed(err.into())
    }
}

/// The worktree of the task: the one it had, or a new one, which is saved
/// before it is made.
pub async fn worktree_of(
    store: &Store,
    agent: &Agent,
    issue: &Issue,
    of_project: &TaskFolder,
    from: ProjectCheckout<'_>,
    wanted: &WantedWorktree,
) -> Result<TaskTree, RunFolderError> {
    let mut again = true;
    loop {
        let found = one_worktree_of(store, agent, issue, of_project, from, wanted, again).await;
        match found {
            Ok(tree) => return Ok(tree),
            Err(Missed::Corrected) => tokio::time::sleep(LOOK_AGAIN).await,
            Err(Missed::OldBranch(_)) if again => again = false,
            Err(Missed::OldBranch(why)) => return Err(RunFolderError::Refused(why)),
            Err(Missed::Failed(err)) => return Err(err),
        }
    }
}

/// `again` is whether one that was closed is opened again.
async fn one_worktree_of(
    store: &Store,
    agent: &Agent,
    issue: &Issue,
    of_project: &TaskFolder,
    from: ProjectCheckout<'_>,
    wanted: &WantedWorktree,
    again: bool,
) -> Result<TaskTree, Missed> {
    let owner = WorktreeOwner {
        company_id: issue.company_id,
        issue_id: issue.id,
        project_id: of_project.project_id,
        project_workspace_id: of_project.workspace_id,
    };
    let cwd = from.folder;
    let base = wanted.base.clone().or(of_project.repo_ref.clone());
    let mut plan = WorktreePlan {
        folder: cwd.to_owned(),
        branch: branch_for(wanted, issue, agent, of_project.project_id, base.as_deref()),
        base,
        parent: wanted.parent.clone(),
        place: None,
        same_work: false,
        login: from.login.cloned(),
    };
    let real = tokio::fs::canonicalize(cwd).await?;
    let folders = Folders::new([cwd, &real]);
    let had = store.worktree_of_task(&owner).await?;
    let had = had.filter(|had| again || !had.closed);
    let renamed = had
        .as_ref()
        .is_some_and(|had| had.closed && had.branch != plan.branch);
    let old_branch = |why: String| {
        if renamed {
            Missed::OldBranch(why)
        } else {
            RunFolderError::Refused(why).into()
        }
    };
    if let Some(had) = &had {
        // Also when the title or the settings changed since.
        plan.branch.clone_from(&had.branch);
        if !had.closed {
            plan.place = Some(PathBuf::from(&had.folder));
        }
    }
    let agreed = wanted.is_agreed(of_project);
    let asked = format!("{:?} {:?}", plan.base, wanted.template);
    let own = had.as_ref().map(|had| had.own.clone()).unwrap_or_default();
    let commands = own.or(&wanted.commands);
    let runs = commands != WorktreeCommands::default() || wanted.runtime.is_some();
    if runs && !agreed {
        return Err(RunFolderError::Refused(NOT_AGREED.to_owned()).into());
    }
    let place = place_of(&plan).await.map_err(|err| folders.refuse(&err))?;
    let closed = had.as_ref().filter(|had| had.closed);
    let known = had.as_ref().filter(|had| !had.closed);
    let known = known.map(|had| Path::new(&had.folder));
    if known.is_some_and(|known| known != place.folder) {
        return Err(RunFolderError::Refused(
            "The worktree of this task is not where it was made".to_owned(),
        )
        .into());
    }
    let folders = Folders::new([cwd, &real, &place.folder, &place.repository]);
    let named = |folder: &Path| {
        let name = folder.to_str().map(str::to_owned);
        let odd = "The folder of the project has an odd name";
        name.ok_or_else(|| RunFolderError::Refused(odd.to_owned()))
    };
    // Looked at before it is saved: one that is saved and not made yet is
    // taken for the task's own later.
    let new = NewWorktree {
        taken: tokio::fs::symlink_metadata(&place.folder).await.is_ok(),
        repository: named(&place.repository)?,
        folder: named(&place.folder)?,
        branch: plan.branch.clone(),
        base: plan.base.clone(),
        repo_url: of_project.repo_url.clone(),
        reopened: closed.map(|closed| closed.id),
        branch_there: has_branch(&place.repository, &plan.branch)
            .await
            .map_err(|err| folders.refuse(&err))?,
        not_agreed: (!agreed).then(|| asked.clone()),
    };
    let claimed = store.claim_worktree(&owner, &new).await;
    let (claimed, fresh) = claimed.map_err(|err| match err {
        StoreError::Conflict(why) if why == BEING_CORRECTED => Missed::Corrected,
        StoreError::Conflict(why) => {
            tracing::warn!(folder = %place.folder.display(), why, "no worktree for a run");
            old_branch(why)
        }
        err => err.into(),
    })?;
    let id = claimed.id;
    // It stays with the worktree and its branch, whatever is said later: they
    // were made from what was asked for then.
    let mut not_agreed = claimed.not_agreed.clone();
    not_agreed.take_if(|before| agreed && *before == asked);
    // One that was closed, and that a run did not get to open.
    let begun = had.as_ref().is_some_and(|had| had.reopening);
    if runs && not_agreed.is_some() {
        if fresh || (begun && !new.taken) {
            store.forget_worktree(id).await?;
        }
        return Err(old_branch(NOT_AGREED.to_owned()));
    }
    let ended = !fresh && !new.taken && stop_in_lost_folder(store, issue, id, &new.folder).await?;
    plan.same_work = !fresh;
    let made = make_worktree(&plan).await.and_then(|made| {
        if fresh && !made.created {
            // It was there, and nobody here knows of it.
            let (branch, folder) = (made.branch, made.folder);
            return Err(GitError::FolderInUse { branch, folder });
        }
        Ok(made)
    });
    let mut made = match made {
        Ok(made) => made,
        Err(err) => {
            // One git was stopped in is known again the next time.
            // One that was closed is closed again.
            if (fresh || begun)
                && !matches!(err, GitError::Timeout | GitError::Stopped)
                && let Err(err) = store.forget_worktree(id).await
            {
                tracing::error!(%id, ?err, "a worktree that was not made is still known");
            }
            return Err(match (&err, folders.refuse(&err)) {
                (GitError::BranchInUse { .. }, RunFolderError::Refused(why)) => old_branch(why),
                (_, err) => err.into(),
            });
        }
    };
    if made.branch_created {
        // Nothing of an earlier one is in it.
        not_agreed = (!agreed).then_some(asked);
    }
    let first = made.created || !claimed.prepared;
    let details = MadeWorktree {
        branch: made.branch.clone(),
        base: made.base.clone(),
        base_hash: made.base_hash.clone(),
        branch_created: made.branch_created,
        commands: commands.clone(),
        prepared: !first,
        not_agreed,
    };
    store.open_worktree(id, &details).await?;
    if ended {
        let ended = "Services still ran in the folder of this worktree that was gone. They were \
             stopped, and can be started again.";
        made.warnings.push(ended.to_owned());
    }
    let closed = had.as_ref().filter(|had| had.closed || had.reopening);
    if let Some(closed) = closed {
        made.warnings.push(reopened(closed, made.branch_created));
    } else if had.is_some() && made.created {
        let lost = if made.branch_created {
            "The worktree of this task was gone, and so was its branch. Both were made anew from \
             the base, so the earlier commits of this task are not in it."
        } else {
            "The worktree of this task was gone and was made again from its branch. What was not \
             committed, or not on that branch, is lost."
        };
        made.warnings.push(lost.to_owned());
    }
    for warning in &mut made.warnings {
        *warning = folders.hide(warning);
    }
    Ok(TaskTree {
        id,
        made,
        commands,
        first,
    })
}

/// The worktree another task was given, for one that shares it, and the
/// workspace it was made from. It is not made again here: that is for the
/// task whose work it is.
pub async fn worktree_of_other(
    store: &Store,
    company_id: Uuid,
    id: Uuid,
) -> Result<(TaskFolder, TaskTree), RunFolderError> {
    let refused = |why: &str| RunFolderError::Refused(why.to_owned());
    let site = ServiceSite::Task {
        company_id,
        workspace_id: id,
    };
    let found = store.service_workspace(site).await?;
    let found = found.ok_or_else(|| refused(GONE))?;
    let text = |key: &str| filled(&found[key]).map(str::to_owned);
    let uuid = |key: &str| text(key).and_then(|id| Uuid::parse_str(&id).ok());
    let commands = WorktreeCommands {
        provision: text("provisionCommand"),
        ..WorktreeCommands::default()
    };
    // Without a command it does not matter who agreed to its branch.
    let lost = found["taskGone"] == true || found["making"] == true;
    if lost || commands.provision.is_some() {
        check_usable(&found).map_err(refused)?;
    }
    let (Some(cwd), Some(folder), Some(project_id), Some(workspace_id)) = (
        text("projectFolder"),
        text("cwd"),
        uuid("projectId"),
        uuid("projectWorkspaceId"),
    ) else {
        return Err(refused(GONE));
    };
    let there = tokio::fs::metadata(&folder).await;
    if !there.is_ok_and(|there| there.is_dir()) {
        return Err(refused(
            "The folder of the workspace this task shares is gone. The next run of the task it \
             was made for makes it again. Try again after that.",
        ));
    }
    let of_project = TaskFolder {
        workspace_id,
        project_id,
        cwd: Some(cwd.clone()),
        repo_url: text("repoUrl"),
        repository_id: None,
        repo_ref: text("repoRef"),
        refs_confirmed: false,
        policy_confirmed: false,
        named: true,
    };
    let cwd = std::path::absolute(cwd)?;
    let real = tokio::fs::canonicalize(&cwd).await?;
    let plan = WorktreePlan {
        folder: cwd.clone(),
        branch: text("defaultRef").unwrap_or_default(),
        base: of_project.repo_ref.clone(),
        parent: None,
        place: Some(PathBuf::from(&folder)),
        same_work: true,
        login: None,
    };
    let folders = Folders::new([&*cwd, &real, Path::new(&folder)]);
    let made = make_worktree(&plan).await;
    let mut made = made.map_err(|err| folders.refuse(&err))?;
    // They name the branch of another task, which is told of it itself.
    made.warnings.clear();
    let first = !store.is_worktree_prepared(id).await?;
    Ok((
        of_project,
        TaskTree {
            id,
            made,
            commands,
            first,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind(policy: Value, task: Value) -> Result<FolderKind, String> {
        let on = json!({ "enableIsolatedWorkspaces": true });
        let task = TaskWorkspace {
            settings: Some(task),
            ..TaskWorkspace::default()
        };
        folder_kind(&on, Some(&policy), &task, &Value::Null, true)
    }

    #[test]
    fn the_installation_the_project_and_the_task_say_where() {
        let isolated = json!({ "enabled": true, "defaultMode": "isolated_workspace" });
        let usual = FolderKind::Worktree(WantedWorktree::default());
        let none = TaskWorkspace::default();
        let by_default =
            json!({ "enableIsolatedWorkspaces": true, "enableIsolatedWorkspacesByDefault": true });
        for (experimental, policy, has_folder, expected) in [
            (json!({}), Some(&isolated), true, FolderKind::Shared),
            (
                json!({ "enableIsolatedWorkspacesByDefault": true }),
                None,
                true,
                FolderKind::Shared,
            ),
            (by_default.clone(), None, true, usual.clone()),
            (by_default.clone(), None, false, FolderKind::Shared),
            (
                by_default,
                Some(&json!({ "enabled": false })),
                true,
                FolderKind::Shared,
            ),
        ] {
            let found = folder_kind(&experimental, policy, &none, &Value::Null, has_folder);
            assert_eq!(found, Ok(expected), "{experimental}");
        }
        for (task, expected) in [
            (json!({}), usual.clone()),
            (json!({ "mode": "inherit" }), usual),
            (json!({ "mode": "shared_workspace" }), FolderKind::Shared),
            (json!({ "mode": "operator_branch" }), FolderKind::Shared),
            (json!({ "mode": "agent_default" }), FolderKind::OfAgent),
            (
                json!({ "workspaceStrategy": { "type": "project_primary" } }),
                FolderKind::Shared,
            ),
        ] {
            assert_eq!(kind(isolated.clone(), task.clone()), Ok(expected), "{task}");
        }
    }

    #[test]
    fn the_task_says_the_details_over_its_project() {
        let project = json!({ "enabled": true, "defaultMode": "isolated_workspace",
            "workspaceStrategy": { "type": "git_worktree", "baseRef": "a", "branchTemplate": "b" } });
        let task = json!({ "workspaceStrategy": { "baseRef": "c", "branchTemplate": null } });
        let expected = WantedWorktree {
            base: Some("c".to_owned()),
            template: Some("b".to_owned()),
            of_policy: true,
            ..WantedWorktree::default()
        };
        assert_eq!(kind(project, task), Ok(FolderKind::Worktree(expected)));
    }

    #[test]
    fn a_command_runs_only_where_somebody_agreed() {
        let on = json!({ "enableIsolatedWorkspaces": true });
        let policy = json!({ "enabled": true, "defaultMode": "isolated_workspace",
            "workspaceStrategy": { "provisionCommand": " make " } });
        let mut task = TaskWorkspace::default();
        let found = folder_kind(&on, Some(&policy), &task, &Value::Null, true);
        let Ok(FolderKind::Worktree(wanted)) = found else {
            panic!("{found:?}");
        };
        assert_eq!(wanted.commands.provision.as_deref(), Some("make"));
        let mut of_project = TaskFolder {
            workspace_id: Uuid::nil(),
            project_id: Uuid::nil(),
            cwd: None,
            repo_url: None,
            repository_id: None,
            repo_ref: None,
            refs_confirmed: false,
            policy_confirmed: false,
            named: false,
        };
        assert!(wanted.is_agreed(&of_project));
        of_project.repo_ref = Some("theirs".to_owned());
        assert!(!wanted.is_agreed(&of_project));
        of_project.refs_confirmed = true;
        assert!(wanted.is_agreed(&of_project));
        let named = json!({ "enabled": true, "defaultMode": "isolated_workspace",
            "workspaceStrategy": { "baseRef": "theirs" } });
        let found = folder_kind(&on, Some(&named), &task, &Value::Null, true);
        let Ok(FolderKind::Worktree(of_policy)) = found else {
            panic!("{found:?}");
        };
        assert!(!of_policy.is_agreed(&of_project));
        of_project.policy_confirmed = true;
        assert!(of_policy.is_agreed(&of_project));
        task.refs_unconfirmed = true;
        let found = folder_kind(&on, Some(&policy), &task, &Value::Null, true);
        let Ok(FolderKind::Worktree(wanted)) = found else {
            panic!("{found:?}");
        };
        assert!(!wanted.is_agreed(&of_project));
        // Without a command it does not matter.
        let policy = json!({ "enabled": true, "defaultMode": "isolated_workspace" });
        assert!(folder_kind(&on, Some(&policy), &task, &Value::Null, true).is_ok());
        // Not from the settings of an agent, which others may change.
        let agent = json!({ "workspaceStrategy": { "teardownCommand": "x" } });
        let said = folder_kind(&on, Some(&policy), &task, &agent, true).unwrap_err();
        assert!(said.contains("teardownCommand"), "{said}");
    }

    #[test]
    fn what_is_not_here_yet_is_refused_by_its_name() {
        let isolated = |more: Value| {
            let mut policy = json!({ "enabled": true, "defaultMode": "isolated_workspace" });
            let parts = more.as_object().cloned().unwrap_or_default();
            policy.as_object_mut().unwrap().extend(parts);
            policy
        };
        for (policy, why) in [
            (
                isolated(json!({ "workspaceStrategy": { "type": "cloud_sandbox" } })),
                "cloud_sandbox",
            ),
            (
                json!({ "enabled": true, "workspaceRuntime": { "services": [] } }),
                "in a shared folder",
            ),
            (
                isolated(json!({ "storageProviderPluginId": "x" })),
                "a plugin",
            ),
            (
                json!({ "enabled": true, "sharedWorkspaceConcurrency": "serialize" }),
                "one after the other",
            ),
        ] {
            let said = kind(policy.clone(), json!({})).unwrap_err();
            assert!(
                said.contains(why) && said.contains("not supported"),
                "{said}"
            );
        }
        let said = kind(json!({}), json!({ "mode": "reuse_existing" })).unwrap_err();
        assert!(said.contains("reuse_existing"), "{said}");
    }

    #[test]
    fn a_template_names_the_task() {
        let value = |name: &str| (name == "slug").then(|| slug(" Fix the  Login!_"));
        assert_eq!(render("a/{{ slug }}-{{odd}}x", value), "a/fix-the-login-x");
        assert_eq!(render("{{slug", value), "{{slug");
    }
}
