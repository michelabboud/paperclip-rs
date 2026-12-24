//! Changing and closing the working copy of a task (W2-40 E3; TS
//! `routes/execution-workspaces.ts:199-211, 1195-1438`).

use std::collections::BTreeSet;
use std::path::{Path as FilePath, PathBuf};
use std::sync::{Mutex, PoisonError};

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{get, patch};
use paperclip_adapters::git_close::{
    ClosePlan, Saved, WorktreeState, hold_work, let_go, look_at, remove_worktree, save_work,
};
use paperclip_adapters::git_worktree::{GitError, branch_name};
use paperclip_db::StoreError;
use paperclip_db::execution_workspace_close::{
    ClosedBy, ClosingNote, STILL_USED, WorkspaceToClose,
};
use paperclip_db::workspace_services::ServiceSite;
use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_execution_workspaces::{config_of, require_trust, shown};
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::note_change;
use crate::routes_routines::{Patched, patched};
use crate::services::agent_config::{masked, unmasked};
use crate::services::workspace_policy::{check_size, filled, text};
use crate::services::workspace_services;
use crate::services::worktree_commands::{held_back, tear_down, teardown_commands};

const ARCHIVED: &str = "archived";
const OPEN: [&str; 3] = ["active", "idle", "in_review"];
const LONGEST_NAME: usize = 500;
const CONFIG_TEXTS: [&str; 4] = [
    "provisionCommand",
    "runtimeProvisionCommand",
    "teardownCommand",
    "cleanupCommand",
];
const WORKTREE: &str = "git_worktree";
const FOLDER: &str = "local_fs";
/// Why a workspace was closed that nobody asked to close (TS).
const ISSUE_TERMINAL: &str = "issue_terminal";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/execution-workspaces/{id}/close-readiness",
            get(readiness),
        )
        .route("/api/execution-workspaces/{id}", patch(change))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChangeBody {
    name: Option<String>,
    status: Option<String>,
    /// `null` takes all of them back.
    #[serde(default, deserialize_with = "patched")]
    config: Patched<Value>,
    #[serde(flatten)]
    others: Map<String, Value>,
}

/// People who may assign work, and the CEO when its work is trusted. Another
/// agent could only close what no open task is in.
pub(crate) async fn may_change(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    if let Actor::Agent { agent_id, .. } = *actor {
        require_trust(state, actor, company_id).await?;
        if state.store.get_agent(agent_id).await?.role == AgentRole::Ceo {
            return Ok(());
        }
        return Err(ApiError::forbidden(
            "Runtime service control is outside this actor's authorization boundary",
        ));
    }
    assert_company_permission(state, actor, company_id, "tasks:assign").await
}

/// How it is now, as far as git can say. `None` without a worktree.
async fn state_of(found: &WorkspaceToClose) -> Result<Option<WorktreeState>, String> {
    if found.provider != WORKTREE {
        return Ok(None);
    }
    let (Some(folder), Some(repository)) = (&found.folder, &found.repository) else {
        return Err("It is not known where this workspace is.".to_owned());
    };
    let (folder, repository) = (FilePath::new(folder), FilePath::new(repository));
    let state = look_at(repository, folder, found.base.as_deref()).await;
    if found.removing && state.is_err() {
        // Git may know no more what is left of it.
        return Ok(None);
    }
    state.map_err(|err| format!("Git could not say what this workspace holds: {err}"))
}

fn counted(count: usize, one: &str, many: &str) -> Option<String> {
    match count {
        0 => None,
        1 => Some(format!("The workspace has 1 {one}.")),
        _ => Some(format!("The workspace has {count} {many}.")),
    }
}

/// What goes with the folder although git holds none of it.
fn ignored(git: &WorktreeState) -> Option<String> {
    let first = git.ignored_names.join("\", \"");
    let more = git.ignored > git.ignored_names.len();
    (git.ignored > 0).then(|| {
        format!(
            "Files that git is told to ignore are not saved. They go with the folder: \"{first}\"{}.",
            if more { " and more" } else { "" }
        )
    })
}

/// What stands in the way, what will be done, and what to know before.
fn assess(id: Uuid, found: &WorkspaceToClose, git: Result<Option<WorktreeState>, String>) -> Value {
    let mut blockers = found.blockers();
    let mut warnings = Vec::new();
    let git = git.unwrap_or_else(|why| {
        blockers.push(why);
        None
    });
    let mut actions = vec![json!({
        "kind": "archive_record",
        "label": "Archive workspace record",
        "description": "Keep the execution workspace history and issue linkage, but remove it \
                        from active workspace lists.",
        "command": null,
    })];
    if found.is_shared() {
        warnings.push(
            "This shared workspace session points at project workspace infrastructure. Archiving \
             it only removes the session record."
                .to_owned(),
        );
    }
    let is_worktree = found.provider == WORKTREE;
    if is_worktree {
        warnings.extend(held_back(found).map(str::to_owned));
        for command in teardown_commands(found) {
            actions.push(json!({
                "kind": "teardown_command",
                "label": "Run teardown command",
                "description": "What the project set up runs in the workspace before its folder goes.",
                "command": masked(&json!(command)),
            }));
        }
    }
    if found.removing {
        warnings.push(
            "Removing this workspace was begun and not finished. Closing it goes on with that."
                .to_owned(),
        );
    }
    if let Some(git) = &git {
        if git.locked {
            let why = "Somebody locked the worktree of this workspace with git. Unlock it first.";
            blockers.push(why.to_owned());
        }
        if let Some(first) = git.nested.first() {
            blockers.push(format!(
                "The workspace holds a repository of its own in \"{first}\", or files in the \
                 place of one, which cannot be saved. Move them away."
            ));
        }
        warnings.extend(counted(
            git.changed,
            "modified tracked file",
            "modified tracked files",
        ));
        warnings.extend(counted(git.unknown, "untracked file", "untracked files"));
        if found.removing && git.unknown > 0 {
            let some = "Those that git was told to ignore before the removal began are not saved.";
            warnings.push(some.to_owned());
        }
        let base = found.base.as_deref().unwrap_or("the base ref");
        match git.ahead {
            None | Some(0) => {}
            Some(1) => warnings.push(format!(
                "This workspace is 1 commit ahead of {base} and is not merged."
            )),
            Some(ahead) => warnings.push(format!(
                "This workspace is {ahead} commits ahead of {base} and is not merged."
            )),
        }
        if git.changed + git.unknown > 0 || git.branch.is_none() {
            actions.push(json!({
                "kind": "git_rescue_commit",
                "label": "Save what is not committed",
                "description": "Paperclip saves it as a commit on a branch of its own first.",
                "command": null,
            }));
        }
        warnings.extend(ignored(git));
        actions.push(json!({
            "kind": "git_worktree_remove",
            "label": "Remove git worktree",
            "description": "Paperclip will remove the folder of this workspace.",
            "command": null,
        }));
    } else if is_worktree && blockers.is_empty() && !found.removing {
        warnings.push("The folder of this workspace is not there any more.".to_owned());
    }
    if is_worktree && found.own_branch && found.branch.is_some() {
        actions.push(json!({
            "kind": "git_branch_delete",
            "label": "Delete runtime-created branch",
            "description": "Paperclip deletes the branch it made if all of it is merged.",
            "command": null,
        }));
    }
    let state = match (blockers.is_empty(), warnings.is_empty()) {
        (false, _) => "blocked",
        (true, false) => "ready_with_warnings",
        (true, true) => "ready",
    };
    let details = is_worktree.then(|| {
        let git = git.unwrap_or_default();
        let known = !git.head.is_empty();
        json!({
            "repoRoot": known.then_some(&git.repository),
            "workspacePath": found.folder,
            "branchName": git.branch.as_ref().or(found.branch.as_ref()),
            "baseRef": found.base,
            "hasDirtyTrackedFiles": git.changed > 0,
            "hasUntrackedFiles": git.unknown > 0,
            "dirtyEntryCount": git.changed,
            "untrackedEntryCount": git.unknown,
            "aheadCount": git.ahead,
            "behindCount": git.behind,
            "isMergedIntoBase": git.ahead.map(|ahead| ahead == 0),
            "createdByRuntime": found.own_branch,
        })
    });
    let tasks = found.tasks.iter().map(|task| {
        json!({
            "id": task.id,
            "identifier": task.identifier,
            "title": task.title,
            "status": task.status,
            "isTerminal": task.is_over(),
        })
    });
    json!({
        "workspaceId": id,
        "deliveryState": "unknown",
        "state": state,
        "blockingReasons": blockers,
        "warnings": warnings,
        "linkedIssues": tasks.collect::<Vec<_>>(),
        "plannedActions": actions,
        "isDestructiveCloseAllowed": state != "blocked",
        "isSharedWorkspace": found.is_shared(),
        "isProjectPrimaryWorkspace": false,
        "git": details,
        "runtimeServices": [],
    })
}

async fn readiness(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (id, _, workspace) = readable_workspace(&state, &actor, &id).await?;
    let found = state.store.workspace_to_close(id).await?;
    let git = state_of(&found).await;
    let mut told = assess(id, &found, git);
    // Also those that are no longer set up, which are not shown.
    let site = ServiceSite::Task {
        company_id: found.company_id,
        workspace_id: id,
    };
    let services = state.store.services_of(site).await?;
    let live: Vec<_> = services.iter().filter(|service| service.live).collect();
    if let Some(actions) = told["plannedActions"].as_array_mut()
        && let Some(first) = live.first()
    {
        let (label, what) = match live.len() {
            1 => ("Stop attached runtime service", first.name.clone()),
            count => (
                "Stop attached runtime services",
                format!("{count} runtime services"),
            ),
        };
        actions.push(json!({
            "kind": "stop_runtime_services",
            "label": label,
            "description": format!("{what} will be stopped before cleanup."),
            "command": null,
        }));
    }
    told["runtimeServices"] = shown(workspace)["runtimeServices"].take();
    Ok(Json(told))
}

/// A branch for what nobody committed, as the original names it.
pub(crate) fn rescue_branch(task: Option<&str>, id: Uuid) -> String {
    let at = time::macros::format_description!(
        "[year][month][day]-[hour][minute][second]-[subsecond digits:3]"
    );
    let at = time::OffsetDateTime::now_utc().format(&at);
    let at = at.unwrap_or_else(|_| Uuid::now_v7().to_string());
    let task = task.map_or_else(|| id.to_string(), branch_name);
    format!("paperclip/rescue/{task}/{at}")
}

/// One closing at a time of each workspace.
struct Closing(Uuid);

static CLOSINGS: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());

impl Closing {
    fn of(id: Uuid) -> Option<Self> {
        let mut all = CLOSINGS.lock().unwrap_or_else(PoisonError::into_inner);
        // Not `then_some`: one that is made and dropped here would wait for
        // this very lock.
        all.insert(id).then(|| Self(id))
    }
}

impl Drop for Closing {
    fn drop(&mut self) {
        let mut all = CLOSINGS.lock().unwrap_or_else(PoisonError::into_inner);
        all.remove(&self.0);
    }
}

fn not_noted(id: Uuid) -> impl Fn(StoreError) -> String {
    move |err| {
        tracing::error!(%id, ?err, "how closing a workspace went is not saved");
        "How it went could not be saved".to_owned()
    }
}

/// What a closing saves of where the work is.
fn noted(saved: &Saved) -> ClosingNote<'_> {
    ClosingNote {
        rescued: [saved.before.as_deref(), saved.rescued.as_deref()],
        saved: saved.commit.as_deref(),
        ..ClosingNote::default()
    }
}

/// Take the files away. What people should know of it is put in `said` as
/// soon as it is so, also when the rest fails. With `delivered`, it stays
/// unless all that is in it is that commit.
async fn take_files(
    state: &AppState,
    id: Uuid,
    found: &WorkspaceToClose,
    generation: i64,
    delivered: Option<&str>,
    said: &mut Vec<String>,
) -> Result<(), String> {
    if found.provider != WORKTREE || found.is_shared() {
        return Ok(());
    }
    let (Some(folder), Some(repository)) = (&found.folder, &found.repository) else {
        return Ok(());
    };
    let kept =
        |branch: &String| format!("What was not committed is saved on the branch \"{branch}\".");
    said.extend(found.rescued.iter().map(kept));
    let mut plan = ClosePlan {
        project: PathBuf::from(repository),
        folder: PathBuf::from(folder),
        branch: found.branch.clone().filter(|_| found.own_branch),
        base: found.base.clone(),
        rescue: rescue_branch(found.task.as_deref(), id),
        saved: found.saved.clone(),
        removing: found.removing,
    };
    let failed = |err: GitError| err.to_string();
    let note = async |note: ClosingNote<'_>| -> Result<(), String> {
        let noted = state.store.note_workspace_closing(id, generation, note);
        if noted.await.map_err(not_noted(id))? {
            return Ok(());
        }
        Err("Another closing of this workspace began meanwhile".to_owned())
    };
    let mut saved = save_work(&plan).await.map_err(failed)?;
    let tell = |saved: &Saved, said: &mut Vec<String>| {
        said.extend(saved.before.iter().chain(&saved.rescued).map(kept));
        said.extend(saved.warnings.iter().cloned());
    };
    tell(&saved, said);
    note(noted(&saved)).await?;
    // Somebody went on in it since it was looked at.
    if delivered
        .is_some_and(|head| saved.rescued.is_some() || saved.commit.as_deref() != Some(head))
    {
        return Err("Something changed in it meanwhile".to_owned());
    }
    let commands = teardown_commands(found);
    let held = format!("closing/{id}");
    let there = FilePath::new(folder).join(".git").exists();
    said.extend(held_back(found).map(str::to_owned));
    if !commands.is_empty() && !there {
        said.push("Its folder was gone, so the commands that tear it down did not run.".to_owned());
    } else if !commands.is_empty() {
        // Should the server stop meanwhile, they run again.
        note(ClosingNote {
            tearing_down: true,
            ..ClosingNote::default()
        })
        .await?;
        hold_work(&plan, &saved, &held).await.map_err(failed)?;
        said.extend(tear_down(&state.store, id, found, &state.shutdown).await);
        // A command can change or take away anything, commits as well.
        plan.saved.clone_from(&saved.commit);
        plan.rescue = rescue_branch(found.task.as_deref(), id);
        saved = save_work(&plan).await.map_err(failed)?;
        tell(&saved, said);
        // One the server stopped runs again.
        let stopped = state.shutdown.is_cancelled();
        note(ClosingNote {
            torn_down: !stopped,
            ..noted(&saved)
        })
        .await?;
        if stopped {
            return Err("The server stopped before it was torn down".to_owned());
        }
    }
    let begin = note(ClosingNote {
        removing: true,
        ..ClosingNote::default()
    });
    let removed = remove_worktree(&plan, &saved, begin)
        .await
        .map_err(failed)?;
    said.extend(removed.warnings);
    // Also what an earlier closing held that was stopped.
    if let Err(err) = let_go(&plan, &held).await {
        tracing::warn!(%id, %err, "what was saved is still held");
    }
    Ok(())
}

/// Close it, and save how that went.
async fn clean_up(
    state: &AppState,
    id: Uuid,
    found: &WorkspaceToClose,
    generation: i64,
    delivered: Option<&str>,
    mut said: Vec<String>,
) -> Result<Vec<String>, String> {
    let site = ServiceSite::Task {
        company_id: found.company_id,
        workspace_id: id,
    };
    let done = match workspace_services::stop_all(&state.store, site).await {
        Ok(()) => take_files(state, id, found, generation, delivered, &mut said).await,
        Err(why) => Err(why),
    };
    if let Err(why) = &done {
        tracing::warn!(%id, why, "a workspace was not cleaned up");
        said.insert(0, why.clone());
    }
    let reason = (!said.is_empty()).then(|| said.join(" | "));
    let ended = state
        .store
        .end_workspace_close(id, generation, done.is_ok(), reason.as_deref())
        .await;
    let ended = ended.map_err(not_noted(id))?;
    match done {
        Ok(()) if ended => Ok(said),
        Ok(()) => Err("Another closing of this workspace began meanwhile".to_owned()),
        Err(_) => Err(reason.unwrap_or_default()),
    }
}

/// Whether nothing would be lost with it: all is committed, it is on its own
/// branch, and the base has all of that. Files git ignores are not asked
/// about.
fn is_delivered(git: &WorktreeState, found: &WorkspaceToClose) -> bool {
    git.changed + git.unknown == 0
        && git.ahead == Some(0)
        && git.branch.is_some()
        && git.branch == found.branch
        && git.nested.is_empty()
        && !git.locked
        && !git.head.is_empty()
}

/// Close the worktree of a task that is over, when its work is in the base.
/// The commands that tear it down do not run (TS `runCleanupCommands`).
/// Whether it was closed.
pub(crate) async fn close_finished(state: &AppState, id: Uuid) -> Result<bool, ApiError> {
    let by = ClosedBy::Finished(state.config.workspace_reaper_cooldown);
    Ok(close(state, id, by).await?.is_some())
}

/// Go on with a closing that nobody asked for and that was not finished: back
/// into use when all is there still, else to the end. When that fails, the
/// feed says so the `first` time.
pub(crate) async fn finish_closing(
    state: &AppState,
    id: Uuid,
    first: bool,
) -> Result<(), ApiError> {
    {
        let turn = Closing::of(id);
        let _turn = turn.ok_or_else(being_closed)?;
        if state.store.undo_workspace_close(id).await? {
            return Ok(());
        }
    }
    let done = close(state, id, ClosedBy::Unfinished).await;
    if done.is_err() && first {
        let now = state.store.workspace_to_close(id).await?;
        if now.is_half_closed() {
            note_by_itself(state, now.company_id, id, false).await;
        }
    }
    done.map(|_| ())
}

fn being_closed() -> ApiError {
    ApiError::conflict("This workspace is being closed already")
}

/// File in the feed what became of a workspace nobody asked to close. Its
/// readers are those of the workspace.
async fn note_by_itself(state: &AppState, company_id: Uuid, id: Uuid, closed: bool) {
    let action = if closed {
        "execution_workspace.issue_terminal_archived"
    } else {
        "execution_workspace.issue_terminal_cleanup_failed"
    };
    let (kind, id) = ("execution_workspace", id.to_string());
    let details = json!({ "cleanupReason": ISSUE_TERMINAL });
    let by = "workspace_terminality_reaper";
    let filed = state.store.log_activity(
        company_id, "system", by, action, kind, &id, None, None, &details,
    );
    if let Err(err) = filed.await {
        tracing::error!(?err, %id, action, "not filed in the activity feed");
    }
}

/// What people should know of it, or `None` when it stays as it is still
/// needed. That is only so of one nobody asked to close.
async fn close(state: &AppState, id: Uuid, by: ClosedBy) -> Result<Option<Vec<String>>, ApiError> {
    let turn = Closing::of(id).ok_or_else(being_closed)?;
    let found = state.store.workspace_to_close(id).await?;
    if ![WORKTREE, FOLDER].contains(&found.provider.as_str()) {
        return Err(ApiError::validation(format!(
            "Closing a workspace of the kind \"{}\" is not supported yet",
            found.provider
        )));
    }
    let git = state_of(&found).await;
    let mut said: Vec<String> = git.iter().flatten().filter_map(ignored).collect();
    let by_itself = by != ClosedBy::People;
    if by_itself {
        said.insert(0, ISSUE_TERMINAL.to_owned());
    }
    let mut delivered = None;
    if matches!(by, ClosedBy::Finished(_))
        && let Ok(git) = &git
    {
        match git.as_ref().filter(|git| is_delivered(git, &found)) {
            Some(git) => delivered = Some(git.head.clone()),
            None => return Ok(None),
        }
    }
    // Looked at before one that goes on began.
    if by != ClosedBy::Unfinished {
        let readiness = assess(id, &found, git);
        if let Some(why) = readiness["blockingReasons"][0].as_str() {
            return Err(ApiError::conflict(why));
        }
    }
    // It goes on when whoever asked for it does not wait, and the server
    // waits for it.
    let task = {
        let (state, jobs) = (state.clone(), state.workspace_jobs.clone());
        jobs.spawn(async move {
            let _turn = turn;
            let begun = state.store.begin_workspace_close(id, by).await;
            let (mut found, generation) = match begun {
                Err(StoreError::Conflict(why)) if why == STILL_USED => return Ok(None),
                begun => begun?,
            };
            if by_itself {
                found = found.without_commands();
            }
            let head = delivered.as_deref();
            let done = clean_up(&state, id, &found, generation, head, said).await;
            if by_itself {
                let mut tell = done.is_ok();
                // Each time it is tried again would fill the feed.
                if !tell && by != ClosedBy::Unfinished {
                    let now = state.store.workspace_to_close(id).await;
                    tell = now.is_ok_and(|now| now.is_half_closed());
                }
                if tell {
                    note_by_itself(&state, found.company_id, id, done.is_ok()).await;
                }
            }
            Ok::<_, StoreError>(Some(done))
        })
    };
    let done = task
        .await
        .map_err(|err| ApiError::internal(format!("closing a workspace: {err}")))??;
    let done = done.transpose();
    done.map_err(|why| ApiError::conflict(format!("The workspace could not be closed: {why}")))
}

/// The settings of one workspace, as somebody sent them. What is null is
/// taken back, and what its project says counts again: a command with the
/// next run, services at once.
async fn change_config(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    id: Uuid,
    workspace: &Value,
    sent: Option<Value>,
) -> Result<(), ApiError> {
    if sent.as_ref().is_some_and(|sent| *sent == json!({})) {
        return Ok(());
    }
    // They run as the server's own user.
    if matches!(actor, Actor::Agent { .. }) {
        return Err(ApiError::forbidden(
            "Agent keys cannot modify host-executed workspace commands",
        ));
    }
    assert_company_permission(state, actor, company_id, "agents:configure").await?;
    let mut saved = config_of(&workspace["metadata"]);
    if saved["workspaceRuntime"].is_null() {
        // People begin with what the workspace of the project has.
        let site = ServiceSite::Task {
            company_id,
            workspace_id: id,
        };
        let found = state.store.service_workspace(site).await?;
        saved["workspaceRuntime"] =
            found.unwrap_or_default()["runtimeConfig"]["workspaceRuntime"].take();
    }
    let sent = match sent {
        None => json!({
            "provisionCommand": null, "runtimeProvisionCommand": null, "teardownCommand": null,
            "cleanupCommand": null, "workspaceRuntime": null,
        }),
        Some(sent) => unmasked(&sent, &saved)?,
    };
    let invalid = |why: String| ApiError::validation(format!("invalid config: {why}"));
    let parts = sent.as_object();
    let parts = parts.ok_or_else(|| invalid("it is not an object".to_owned()))?;
    for (key, value) in parts {
        match key.as_str() {
            "workspaceRuntime" if value.is_null() || value.is_object() => {
                check_size(value).map_err(invalid)?;
            }
            "workspaceRuntime" => return Err(invalid(format!("{key} is not an object"))),
            key if CONFIG_TEXTS.contains(&key) => text(value, key).map_err(invalid)?,
            // Which services should run is said by starting and stopping them.
            _ => return Err(invalid(format!("{key} cannot be set here"))),
        }
    }
    let next = |own: &mut Value, config: &mut Value, of_project: &Value| {
        for key in CONFIG_TEXTS {
            if let Some(value) = parts.get(key) {
                let value = json!(filled(value));
                own[key] = value.clone();
                config[key] = value;
            }
        }
        let Some(runtime) = parts.get("workspaceRuntime") else {
            return;
        };
        let counts = |runtime: &Value| {
            let own = Some(runtime).filter(|own| own.is_object());
            own.unwrap_or(of_project).clone()
        };
        let mut before = config.clone();
        before["workspaceRuntime"] = counts(&config["workspaceRuntime"]);
        // Each service takes along whether it should run.
        let after = json!({ "workspaceRuntime": counts(runtime) });
        let after = workspace_services::carried(&before, after);
        for key in ["desiredState", "serviceStates"] {
            config[key] = after[key].clone();
        }
        config["workspaceRuntime"] = runtime.clone();
    };
    Ok(state.store.change_worktree_settings(id, next).await?)
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let raw = id;
    let (id, company_id, workspace) = readable_workspace(&state, &actor, &raw).await?;
    may_change(&state, &actor, company_id).await?;
    let mut details = crate::routes_core::changed_keys(&body);
    let body: ChangeBody =
        serde_json::from_value(body).map_err(|err| ApiError::validation(err.to_string()))?;
    if let Some(name) = body.others.keys().next() {
        // Where it is and what its branch is, the server alone says.
        return Err(ApiError::validation(format!(
            "{name} of a workspace cannot be changed"
        )));
    }
    let name = body.name.as_deref().map(str::trim);
    if name.is_some_and(|name| name.is_empty() || name.chars().count() > LONGEST_NAME) {
        return Err(ApiError::validation("name is empty or too long"));
    }
    let status = body.status.as_deref();
    let closes = status == Some(ARCHIVED);
    if status.is_some_and(|status| !closes && !OPEN.contains(&status)) {
        return Err(ApiError::validation(format!(
            "status must be one of {}, {ARCHIVED}",
            OPEN.join(", ")
        )));
    }
    if let Some(config) = body.config {
        if closes {
            return Err(ApiError::validation(
                "Change the config of a workspace before it is closed",
            ));
        }
        change_config(&state, &actor, company_id, id, &workspace, config).await?;
    }
    let store = &state.store;
    if name.is_some() || (status.is_some() && !closes) {
        let status = status.filter(|_| !closes);
        store.change_execution_workspace(id, name, status).await?;
    }
    let mut failed = None;
    if closes && !store.workspace_to_close(id).await?.is_closed() {
        match close(&state, id, ClosedBy::People).await {
            Ok(said) if said.as_ref().is_none_or(Vec::is_empty) => {}
            Ok(said) => details["cleanupWarnings"] = json!(said),
            Err(err) => failed = Some(err),
        }
    }
    if failed.is_none() || name.is_some() {
        let entity = ("execution_workspace", id);
        let action = "execution_workspace.updated";
        note_change(&state, &actor, company_id, action, entity, &details).await;
    }
    if let Some(err) = failed {
        return Err(err);
    }
    let (_, _, workspace) = readable_workspace(&state, &actor, &raw).await?;
    Ok(Json(shown(workspace)))
}
