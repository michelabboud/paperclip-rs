//! Changing and closing the working copy of a task (W2-40 E3; TS
//! `routes/execution-workspaces.ts:199-211, 1195-1438`).

use std::path::{Path as FilePath, PathBuf};

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::{get, patch};
use paperclip_adapters::git_close::{ClosePlan, WorktreeState, close_worktree, look_at};
use paperclip_adapters::git_worktree::branch_name;
use paperclip_db::execution_workspace_close::WorkspaceToClose;
use paperclip_domain::AgentRole;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::routes_execution_workspaces::{require_trust, shown};
use crate::routes_mcp5::readable_workspace;
use crate::routes_privacy::note_change;

const ARCHIVED: &str = "archived";
const OPEN: [&str; 3] = ["active", "idle", "in_review"];
const LONGEST_NAME: usize = 500;
const WORKTREE: &str = "git_worktree";
const FOLDER: &str = "local_fs";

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
    #[serde(flatten)]
    others: Map<String, Value>,
}

/// People who may assign work, and the CEO when its work is trusted. Another
/// agent could only close what no open task is in.
async fn may_change(state: &AppState, actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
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
    state.map_err(|err| format!("Git could not say what this workspace holds: {err}"))
}

fn counted(count: usize, one: &str, many: &str) -> Option<String> {
    match count {
        0 => None,
        1 => Some(format!("The workspace has 1 {one}.")),
        _ => Some(format!("The workspace has {count} {many}.")),
    }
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
    if let Some(git) = &git {
        if let Some(first) = git.nested.first() {
            blockers.push(format!(
                "The workspace holds a repository of its own in \"{first}\", which cannot be \
                 saved. Move it away."
            ));
        }
        warnings.extend(counted(
            git.changed,
            "modified tracked file",
            "modified tracked files",
        ));
        warnings.extend(counted(git.unknown, "untracked file", "untracked files"));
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
        warnings.push(
            "Files that git is told to ignore are not saved. They go with the folder.".to_owned(),
        );
        actions.push(json!({
            "kind": "git_worktree_remove",
            "label": "Remove git worktree",
            "description": "Paperclip will remove the folder of this workspace.",
            "command": null,
        }));
    } else if is_worktree && blockers.is_empty() {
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
    told["runtimeServices"] = shown(workspace)["runtimeServices"].take();
    Ok(Json(told))
}

/// A branch for what nobody committed, as the original names it.
fn rescue_branch(task: Option<&str>, id: Uuid) -> String {
    let at = time::macros::format_description!(
        "[year][month][day]-[hour][minute][second]-[subsecond digits:3]"
    );
    let at = time::OffsetDateTime::now_utc().format(&at);
    let at = at.unwrap_or_else(|_| Uuid::now_v7().to_string());
    let task = task.map_or_else(|| id.to_string(), branch_name);
    format!("paperclip/rescue/{task}/{at}")
}

/// Take the files away and say how that went.
async fn clean_up(
    state: &AppState,
    id: Uuid,
    found: &WorkspaceToClose,
    generation: i64,
) -> Result<Vec<String>, String> {
    let mut said = Vec::new();
    if found.provider == WORKTREE
        && let (Some(folder), Some(repository)) = (&found.folder, &found.repository)
    {
        let plan = ClosePlan {
            project: PathBuf::from(repository),
            folder: PathBuf::from(folder),
            branch: found.branch.clone().filter(|_| found.own_branch),
            base: found.base.clone(),
            rescue: rescue_branch(found.task.as_deref(), id),
        };
        let closed = close_worktree(&plan).await.map_err(|err| err.to_string())?;
        if let Some(branch) = closed.rescued {
            said.push(format!(
                "What was not committed is saved on the branch \"{branch}\"."
            ));
        }
        said.extend(closed.warnings);
    }
    let reason = (!said.is_empty()).then(|| said.join(" | "));
    let ended = state
        .store
        .end_workspace_close(id, generation, true, reason.as_deref())
        .await;
    match ended {
        Ok(true) => Ok(said),
        Ok(false) => Err("Another closing of this workspace began meanwhile".to_owned()),
        Err(err) => {
            tracing::error!(%id, ?err, "a workspace is closed and not saved as such");
            Err("Its files are gone, but that could not be saved. Close it again".to_owned())
        }
    }
}

async fn close(state: &AppState, id: Uuid) -> Result<Vec<String>, ApiError> {
    let found = state.store.workspace_to_close(id).await?;
    if ![WORKTREE, FOLDER].contains(&found.provider.as_str()) {
        return Err(ApiError::validation(format!(
            "Closing a workspace of the kind \"{}\" is not supported yet",
            found.provider
        )));
    }
    let readiness = assess(id, &found, state_of(&found).await);
    if let Some(why) = readiness["blockingReasons"][0].as_str() {
        return Err(ApiError::conflict(why));
    }
    let (found, generation) = state.store.begin_workspace_close(id).await?;
    // It goes on when whoever asked for it does not wait.
    let task = {
        let state = state.clone();
        tokio::spawn(async move {
            let done = clean_up(&state, id, &found, generation).await;
            if let Err(why) = &done {
                tracing::warn!(%id, why, "a workspace was not cleaned up");
                let store = &state.store;
                let saved = store.end_workspace_close(id, generation, false, Some(why));
                if let Err(err) = saved.await {
                    tracing::error!(%id, ?err, "why a workspace was not cleaned up is not saved");
                }
            }
            done
        })
    };
    let done = task
        .await
        .map_err(|err| ApiError::internal(format!("closing a workspace: {err}")))?;
    done.map_err(|why| ApiError::conflict(format!("The workspace could not be closed: {why}")))
}

async fn change(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let raw = id;
    let (id, company_id, _) = readable_workspace(&state, &actor, &raw).await?;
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
    let store = &state.store;
    if name.is_some() || (status.is_some() && !closes) {
        let status = status.filter(|_| !closes);
        store.change_execution_workspace(id, name, status).await?;
    }
    let mut failed = None;
    if closes && !store.workspace_to_close(id).await?.is_closed() {
        match close(&state, id).await {
            Ok(said) if said.is_empty() => {}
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
