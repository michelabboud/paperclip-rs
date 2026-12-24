//! The worktree a task is worked on in (W2-40 E2d; TS
//! `services/heartbeat/workspace-preparation.ts`).
//!
//! It is saved before it is made, so that one a crash left behind is known
//! again, and nobody takes one that is not of their task.

use serde_json::{Value, json};
use sqlx::any::AnyRow;
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::resource_visibility::WORKSPACE_TASKS;
use super::{Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_text, text};

/// Of a task of this project, in this workspace of it.
#[derive(Debug, Clone, Copy)]
pub struct WorktreeOwner {
    pub company_id: Uuid,
    pub issue_id: Uuid,
    pub project_id: Uuid,
    pub project_workspace_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWorktree {
    pub id: Uuid,
    pub folder: String,
    /// The one work was last seen on.
    pub branch: String,
    /// It was made, and can hold work.
    pub opened: bool,
    /// The command that prepares it went well since it was made.
    pub prepared: bool,
    /// What was asked for when it was made, if nobody who may name commands
    /// agreed to that.
    pub not_agreed: Option<String>,
    /// It was closed, and is opened again by the claim.
    pub closed: bool,
    /// It was closed, and opening it again was not finished.
    pub reopening: bool,
    /// The branches with what was not committed when it was closed.
    pub rescued: Vec<String>,
    /// Said for this one alone, over what its project and task say.
    pub own: WorktreeCommands,
}

/// The commands that were set up for a worktree when a run last got it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorktreeCommands {
    pub provision: Option<String>,
    /// Before its services start.
    pub runtime_provision: Option<String>,
    pub teardown: Option<String>,
}

/// What is known of a worktree before it is made.
#[derive(Debug, Clone)]
pub struct NewWorktree {
    pub repository: String,
    pub folder: String,
    pub branch: String,
    /// Something is in that place already. When nobody here knows of it, it
    /// is somebody else's.
    pub taken: bool,
    pub base: Option<String>,
    pub repo_url: Option<String>,
    /// The one that was closed, to be opened again.
    pub reopened: Option<Uuid>,
    /// The branch is there in git.
    pub branch_there: bool,
    /// What is asked for, when nobody who may name commands agreed to it.
    pub not_agreed: Option<String>,
}

/// What is known of it afterwards.
#[derive(Debug, Clone)]
pub struct MadeWorktree {
    /// `HEAD` when on none.
    pub branch: String,
    pub base: String,
    pub base_hash: String,
    pub branch_created: bool,
    /// Closing it and starting its services need them.
    pub commands: WorktreeCommands,
    pub prepared: bool,
    /// What was asked for without the right to name commands.
    pub not_agreed: Option<String>,
}

/// For one that no run looked at in this way.
const NOT_KNOWN: &str = "not known";

const COLUMNS: &str = "w.id, w.company_id, w.project_id, w.provider_ref, w.branch_name, \
     w.opened_at, w.source_issue_id, w.status, w.metadata_json";
/// Its files can be there, also when it is being closed.
const THERE: &str = "w.strategy_type = 'git_worktree' AND w.status <> 'archived'";
const OPEN: &str =
    "w.strategy_type = 'git_worktree' AND w.status <> 'archived' AND w.closed_at IS NULL";

/// In the metadata: where the repository is, and the branch work went on on
/// when that is another one than the worktree was made with.
const REPOSITORY: &str = "repositoryRoot";
const LAST_BRANCH: &str = "lastBranch";
pub(super) const PREPARED: &str = "prepared";
const NOT_AGREED: &str = "notAgreed";
/// How it was closed, until it is there again.
const REOPENING: &str = "reopening";
/// What people said for this one alone.
pub(super) const OWN: &str = "ownConfig";
/// The command that puts its branch right. Without that it means nothing.
const CORRECTING: &str = "correctingBranch";
/// Why a run does not get a worktree yet.
pub const BEING_CORRECTED: &str = "The branch of this worktree is being put right";
/// The branches that closing it made before it was opened again.
const RESCUED: &str = "rescued";
/// Its folder is not there, or not whole yet.
pub(super) const MAKING: &str = "making";

/// Whether somebody who may name commands agreed to what the worktree was
/// made from. Not known when its task is gone, or no run looked at that.
pub(super) fn is_agreed(metadata: &Value, unconfirmed: i64) -> bool {
    unconfirmed == 0 && metadata[PREPARED].is_boolean() && metadata[NOT_AGREED].is_null()
}

/// What was asked for and not agreed to.
fn mark_of(metadata: &Value) -> Option<String> {
    let known = metadata[NOT_AGREED].as_str();
    let unknown = || (!metadata[PREPARED].is_boolean()).then_some(NOT_KNOWN);
    known.or_else(unknown).map(str::to_owned)
}

fn strings(list: &Value) -> Vec<String> {
    let list = list.as_array().into_iter().flatten();
    list.filter_map(Value::as_str).map(str::to_owned).collect()
}

/// Where the work is of when it was closed, also when opening it again was
/// begun since.
fn rescued_of(metadata: &Value) -> Vec<String> {
    let mut all = strings(&metadata[REOPENING]["closing"]["rescued"]);
    all.extend(strings(&metadata["closing"]["rescued"]));
    all
}

fn worktree(row: &AnyRow) -> StoreResult<TaskWorktree> {
    let metadata = opt_json(row, "metadata_json")?.unwrap_or_default();
    let own = |key: &str| {
        let said = metadata[OWN][key].as_str().map(str::trim);
        said.filter(|said| !said.is_empty()).map(str::to_owned)
    };
    let last = metadata[LAST_BRANCH].as_str().map(str::to_owned);
    Ok(TaskWorktree {
        id: super::parse_uuid("id", &text(row, "id")?)?,
        folder: opt_text(row, "provider_ref")?.unwrap_or_default(),
        branch: last.or(opt_text(row, "branch_name")?).unwrap_or_default(),
        opened: opt_text(row, "opened_at")?.is_some(),
        prepared: metadata[PREPARED] == true,
        not_agreed: mark_of(&metadata),
        closed: text(row, "status")? == "archived",
        reopening: metadata[REOPENING].is_object(),
        rescued: rescued_of(&metadata),
        own: WorktreeCommands {
            provision: own("provisionCommand"),
            runtime_provision: own("runtimeProvisionCommand"),
            teardown: own("teardownCommand"),
        },
    })
}

/// Tie the task to the workspace, there and here.
async fn bind_on(
    conn: &mut AnyConnection,
    owner: &WorktreeOwner,
    id: Uuid,
    mut metadata: Value,
) -> StoreResult<()> {
    if !metadata[WORKSPACE_TASKS].is_object() {
        metadata[WORKSPACE_TASKS] = json!({});
    }
    metadata[WORKSPACE_TASKS][owner.issue_id.to_string()] = json!(true);
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE execution_workspaces SET metadata_json = ?, project_id = ?, \
         project_workspace_id = ?, updated_at = ? WHERE id = ?",
    )
    .bind(metadata.to_string())
    .bind(owner.project_id.to_string())
    .bind(owner.project_workspace_id.to_string())
    .bind(&stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    let bound = sqlx::query(
        "UPDATE issues SET execution_workspace_id = ?1, updated_at = ?2, \
           workspace_pending_selection = CASE WHEN COALESCE(execution_workspace_id, '') = ?1 \
             THEN workspace_pending_selection \
             ELSE json_set(workspace_pending_selection, '$.expectedBindingRevision', \
               workspace_binding_revision + 1) END, \
           workspace_binding_revision = workspace_binding_revision \
             + CASE WHEN COALESCE(execution_workspace_id, '') = ?1 THEN 0 ELSE 1 END \
         WHERE id = ?3 AND company_id = ?4 AND (project_id = ?5 OR ( \
           project_workspace_id = ?6 AND CASE WHEN json_valid(workspace_selection) \
             THEN json_extract(workspace_selection, '$.selection.projectWorkspaceId') END = ?6))",
    )
    .bind(id.to_string())
    .bind(&stamp)
    .bind(owner.issue_id.to_string())
    .bind(owner.company_id.to_string())
    .bind(owner.project_id.to_string())
    .bind(owner.project_workspace_id.to_string())
    .execute(&mut *conn)
    .await?;
    if bound.rows_affected() == 0 {
        return Err(StoreError::Conflict(
            "The task is not in this project any more".to_owned(),
        ));
    }
    Ok(())
}

/// Open one again that was closed, in the place of `new`. `None` when it is
/// not a closed one of this task any more.
async fn reopen_on(
    conn: &mut AnyConnection,
    owner: &WorktreeOwner,
    id: Uuid,
    new: &NewWorktree,
) -> StoreResult<Option<(TaskWorktree, Value)>> {
    let sql = format!(
        "SELECT {COLUMNS}, w.closed_at, w.cleanup_reason, w.cwd FROM execution_workspaces w \
         WHERE w.id = ? AND w.company_id = ? AND w.source_issue_id = ? \
         AND w.status = 'archived' AND w.strategy_type = 'git_worktree'"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(id.to_string())
        .bind(owner.company_id.to_string())
        .bind(owner.issue_id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let found = TaskWorktree {
        folder: new.folder.clone(),
        prepared: false,
        ..worktree(&row)?
    };
    let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
    let mut metadata = metadata.unwrap_or(json!({}));
    // One that still ends a closing of before finds another number.
    let generation = metadata["lifecycleGeneration"].as_i64().unwrap_or(0) + 1;
    metadata["lifecycleGeneration"] = json!(generation);
    let rescued = rescued_of(&metadata);
    let mut closing = metadata["closing"].take();
    if !rescued.is_empty() {
        if !closing.is_object() {
            closing = json!({});
        }
        closing["rescued"] = json!(rescued);
    }
    metadata[REOPENING] = json!({
        "closedAt": opt_text(&row, "closed_at")?,
        "cleanupReason": opt_text(&row, "cleanup_reason")?,
        "cwd": opt_text(&row, "cwd")?,
        "providerRef": opt_text(&row, "provider_ref")?,
        "closing": closing,
    });
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE execution_workspaces SET status = 'active', closed_at = NULL, \
         cleanup_reason = NULL, cwd = ?, provider_ref = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&new.folder)
    .bind(&new.folder)
    .bind(&stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(Some((found, metadata)))
}

/// Put one back as it was closed that could not be made again. Whether it was
/// one.
async fn close_again_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<bool> {
    let row = sqlx::query("SELECT metadata_json FROM execution_workspaces WHERE id = ?")
        .bind(id.to_string())
        .fetch_optional(&mut *conn)
        .await?;
    let metadata = row.map(|row| opt_json(&row, "metadata_json")).transpose()?;
    let mut metadata = metadata.flatten().unwrap_or_default();
    let Some(mut before) = metadata
        .as_object_mut()
        .and_then(|all| all.remove(REOPENING))
    else {
        return Ok(false);
    };
    metadata["closing"] = before["closing"].take();
    if let Some(all) = metadata.as_object_mut() {
        all.remove(MAKING);
    }
    let said = |key: &str| before[key].as_str().map(str::to_owned);
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE execution_workspaces SET status = 'archived', closed_at = COALESCE(?, ?), \
         cleanup_reason = ?, cwd = COALESCE(?, cwd), \
         provider_ref = COALESCE(?, provider_ref), metadata_json = ?, updated_at = ? \
         WHERE id = ?",
    )
    .bind(said("closedAt"))
    .bind(&stamp)
    .bind(said("cleanupReason"))
    .bind(said("cwd"))
    .bind(said("providerRef"))
    .bind(metadata.to_string())
    .bind(&stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(true)
}

impl WorktreeCommands {
    /// These, and those of `others` for what they do not say.
    pub fn or(&self, others: &Self) -> Self {
        let either = |own: &Option<String>, other: &Option<String>| own.clone().or(other.clone());
        Self {
            provision: either(&self.provision, &others.provision),
            runtime_provision: either(&self.runtime_provision, &others.runtime_provision),
            teardown: either(&self.teardown, &others.teardown),
        }
    }
}

impl Store {
    /// Change the settings of one workspace that is in use. `next` changes
    /// its own ones and all that count, which are `config`; it is told the
    /// services set up for the workspace of its project.
    pub async fn change_worktree_settings(
        &self,
        id: Uuid,
        next: impl FnOnce(&mut Value, &mut Value, &Value),
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT w.metadata_json, p.metadata AS project_metadata FROM execution_workspaces w \
             LEFT JOIN project_workspaces p \
               ON p.id = w.project_workspace_id AND p.company_id = w.company_id \
             WHERE w.id = ? AND w.closed_at IS NULL AND w.status <> 'archived' \
               AND w.provider_type = 'git_worktree'",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let row = row.ok_or_else(|| {
            StoreError::Conflict(
                "Only a workspace that is a git worktree and in use has settings of its own"
                    .to_owned(),
            )
        })?;
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        let object = |value: Value| Some(value).filter(Value::is_object).unwrap_or(json!({}));
        let mut own = object(metadata[OWN].take());
        let mut config = object(metadata["config"].take());
        let of_project = opt_json(&row, "project_metadata")?.unwrap_or_default();
        let runtime = &of_project["runtimeConfig"]["workspaceRuntime"];
        next(&mut own, &mut config, runtime);
        metadata[OWN] = own;
        metadata["config"] = config;
        sqlx::query(
            "UPDATE execution_workspaces SET metadata_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(metadata.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// Keep runs and services out while its branch is put right. The command
    /// `command` that does it has the workspace already. `from` is the branch
    /// that was recorded when somebody looked.
    pub async fn begin_branch_correction(
        &self,
        id: Uuid,
        from: &str,
        command: Uuid,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let refuse = |why: &str| Err(StoreError::Conflict(why.to_owned()));
        let row = sqlx::query(
            "SELECT w.branch_name, w.metadata_json, \
               EXISTS (SELECT 1 FROM workspace_runtime_services s \
                 WHERE s.execution_workspace_id = w.id \
                   AND s.status IN ('provisioning', 'starting', 'running')) AS serves, \
               EXISTS (SELECT 1 FROM heartbeat_runs r JOIN issues i ON i.id = r.issue_id \
                 AND i.company_id = r.company_id \
                 WHERE r.company_id = w.company_id AND r.status = 'running' \
                   AND (i.id = w.source_issue_id OR i.execution_workspace_id = w.id)) AS runs \
             FROM execution_workspaces w WHERE w.id = ? AND w.closed_at IS NULL \
               AND w.status <> 'archived' AND w.provider_type = 'git_worktree'",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(row) = row else {
            return refuse("Only a workspace that is a git worktree and in use has a branch");
        };
        if opt_text(&row, "branch_name")?.as_deref() != Some(from) {
            return refuse("The workspace changed meanwhile. Try again.");
        }
        if row.try_get::<i64, _>("runs")? != 0 {
            return refuse("A run is still working in this workspace.");
        }
        if row.try_get::<i64, _>("serves")? != 0 {
            return refuse("Stop the services of this workspace first.");
        }
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        metadata[CORRECTING] = json!(command);
        sqlx::query("UPDATE execution_workspaces SET metadata_json = ? WHERE id = ?")
            .bind(metadata.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }

    /// The branch that has what was not committed, before that goes from the
    /// folder.
    pub async fn note_rescue_branch(&self, id: Uuid, rescued: &str) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query("SELECT metadata_json FROM execution_workspaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| StoreError::NotFound(format!("execution workspace {id}")))?;
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        let mut all = strings(&metadata[RESCUED]);
        all.push(rescued.to_owned());
        metadata[RESCUED] = json!(all);
        sqlx::query("UPDATE execution_workspaces SET metadata_json = ? WHERE id = ?")
            .bind(metadata.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx.commit().await?)
    }

    /// It is done, or was given up. `branch` is the one that is recorded and
    /// checked out now.
    pub async fn end_branch_correction(&self, id: Uuid, branch: Option<&str>) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT name, branch_name, metadata_json FROM execution_workspaces WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("execution workspace {id}")))?;
        let before = opt_text(&row, "branch_name")?;
        let mut name = text(&row, "name")?;
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        if let Some(all) = metadata.as_object_mut() {
            all.remove(CORRECTING);
            if branch.is_some() {
                all.remove(LAST_BRANCH);
            }
        }
        if let Some(branch) = branch.filter(|now| Some(*now) != before.as_deref()) {
            // Closing does not delete what was not made with it.
            metadata["createdByRuntime"] = json!(false);
            if Some(&name) == before.as_ref() {
                branch.clone_into(&mut name);
            }
        }
        sqlx::query(
            "UPDATE execution_workspaces SET name = ?, branch_name = ?, metadata_json = ?, \
             updated_at = ? WHERE id = ?",
        )
        .bind(name)
        .bind(branch.map(str::to_owned).or(before))
        .bind(metadata.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// The one the task has in this workspace of its project, also when it
    /// worked in another one since; else the last one that was closed.
    pub async fn worktree_of_task(
        &self,
        owner: &WorktreeOwner,
    ) -> StoreResult<Option<TaskWorktree>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM execution_workspaces w \
             JOIN issues i ON i.id = w.source_issue_id AND i.company_id = w.company_id \
             WHERE i.id = ? AND w.company_id = ? AND w.project_id = ? \
               AND w.project_workspace_id = ? AND w.opened_at IS NOT NULL \
               AND (({OPEN}) OR (w.strategy_type = 'git_worktree' AND w.status = 'archived')) \
             ORDER BY CASE WHEN w.status = 'archived' THEN 1 ELSE 0 END, CASE WHEN i.execution_workspace_id = w.id THEN 0 ELSE 1 END, \
               w.last_used_at DESC, w.id LIMIT 1"
        );
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(owner.issue_id.to_string())
            .bind(owner.company_id.to_string())
            .bind(owner.project_id.to_string())
            .bind(owner.project_workspace_id.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(worktree).transpose()
    }

    /// Take a folder and a branch for the task. What is another task's is
    /// refused, of whichever company. Whether it was not known before.
    pub async fn claim_worktree(
        &self,
        owner: &WorktreeOwner,
        new: &NewWorktree,
    ) -> StoreResult<(TaskWorktree, bool)> {
        let mut tx = self.begin_write().await?;
        let task = owner.issue_id.to_string();
        let sql = format!(
            "SELECT {COLUMNS}, w.closed_at FROM execution_workspaces w \
             WHERE w.provider_ref = ? AND {THERE} \
             ORDER BY w.created_at, w.id"
        );
        let known = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&new.folder)
            .fetch_all(&mut *tx)
            .await?;
        let taken = || {
            StoreError::Conflict(format!(
                "The branch \"{}\" is the working copy of another task. Give this one a \
                 branch of its own.",
                new.branch
            ))
        };
        let mut mine = None;
        for row in &known {
            let metadata = opt_json(row, "metadata_json")?;
            let source = opt_text(row, "source_issue_id")?;
            let holds = |id: &String| {
                let tasks = metadata.as_ref().map(|all| &all[WORKSPACE_TASKS]);
                let tasks = tasks.and_then(Value::as_object);
                let others = tasks.is_some_and(|tasks| tasks.keys().any(|held| held != id));
                source.as_ref() == Some(id) && !others
            };
            let same = text(row, "company_id")? == owner.company_id.to_string();
            if !same || !holds(&task) {
                return Err(taken());
            }
            if opt_text(row, "closed_at")?.is_some() {
                return Err(StoreError::Conflict(
                    "Closing the last worktree of this task was not finished. Close that \
                     workspace again, then try again."
                        .to_owned(),
                ));
            }
            let known = worktree(row)?;
            let correcting = metadata.as_ref().and_then(|all| all[CORRECTING].as_str());
            if let Some(command) = correcting
                && super::workspace_operations::still_runs_on(&mut tx, command).await?
            {
                return Err(StoreError::Conflict(BEING_CORRECTED.to_owned()));
            }
            mine.get_or_insert((known, metadata));
        }
        let fresh = mine.is_none();
        if fresh && new.taken {
            return Err(StoreError::Conflict(format!(
                "The folder for the worktree of \"{}\" is there and is no worktree of it",
                new.branch
            )));
        }
        if fresh {
            // In another folder, but with the commits of somebody else.
            let part = |key: &str| {
                format!(
                    "CASE WHEN json_valid(w.metadata_json) \
                     THEN json_extract(w.metadata_json, '$.{key}') END"
                )
            };
            let sql = format!(
                "SELECT COUNT(*) FROM execution_workspaces w WHERE {THERE} \
                 AND (w.source_issue_id IS NULL OR w.source_issue_id <> ?) \
                 AND (w.branch_name = ? OR {} = ?) AND (w.project_workspace_id = ? OR {} = ?)",
                part(LAST_BRANCH),
                part(REPOSITORY),
            );
            let others: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(&task)
                .bind(&new.branch)
                .bind(&new.branch)
                .bind(owner.project_workspace_id.to_string())
                .bind(&new.repository)
                .fetch_one(&mut *tx)
                .await?;
            if others > 0 {
                return Err(taken());
            }
        }
        // A branch can be there from one that is closed by now.
        let mut before = None;
        if fresh && new.branch_there {
            let part = |key: &str| {
                format!(
                    "CASE WHEN json_valid(w.metadata_json) \
                     THEN json_extract(w.metadata_json, '$.{key}') END"
                )
            };
            let sql = format!(
                "SELECT w.metadata_json FROM execution_workspaces w \
                 WHERE w.strategy_type = 'git_worktree' \
                 AND (w.branch_name = ? OR {} = ?) AND (w.project_workspace_id = ? OR {} = ?) \
                 ORDER BY w.created_at DESC, w.id DESC LIMIT 1",
                part(LAST_BRANCH),
                part(REPOSITORY),
            );
            before = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(&new.branch)
                .bind(&new.branch)
                .bind(owner.project_workspace_id.to_string())
                .bind(&new.repository)
                .fetch_optional(&mut *tx)
                .await?;
        }
        let before = match &before {
            Some(row) => mark_of(&opt_json(row, "metadata_json")?.unwrap_or_default()),
            None => new.not_agreed.clone(),
        };
        let reopened = match new.reopened.filter(|_| fresh) {
            Some(id) => reopen_on(&mut tx, owner, id, new).await?,
            None => None,
        };
        let (mut found, metadata) = match (mine, reopened) {
            (Some(mine), _) => mine,
            (None, Some((found, metadata))) => {
                let not_agreed = before;
                (
                    TaskWorktree {
                        not_agreed,
                        ..found
                    },
                    Some(metadata),
                )
            }
            (None, None) => {
                let found = TaskWorktree {
                    id: new_id(),
                    folder: new.folder.clone(),
                    branch: new.branch.clone(),
                    opened: false,
                    prepared: false,
                    not_agreed: before,
                    closed: false,
                    reopening: false,
                    rescued: Vec::new(),
                    own: WorktreeCommands::default(),
                };
                let stamp = fmt_time(now());
                sqlx::query(
                    "INSERT INTO execution_workspaces (id, company_id, project_id, \
                     project_workspace_id, source_issue_id, mode, strategy_type, name, status, \
                     cwd, repo_url, base_ref, branch_name, provider_type, provider_ref, \
                     created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'isolated_workspace', \
                     'git_worktree', ?, 'active', ?, ?, ?, ?, 'git_worktree', ?, ?, ?)",
                )
                .bind(found.id.to_string())
                .bind(owner.company_id.to_string())
                .bind(owner.project_id.to_string())
                .bind(owner.project_workspace_id.to_string())
                .bind(&task)
                .bind(&new.branch)
                .bind(&new.folder)
                .bind(new.repo_url.clone())
                .bind(new.base.clone())
                .bind(&new.branch)
                .bind(&new.folder)
                .bind(&stamp)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
                (found, Some(json!({ REPOSITORY: new.repository })))
            }
        };
        let mut metadata = metadata.filter(Value::is_object).unwrap_or(json!({}));
        metadata[PREPARED] = json!(found.prepared);
        if !new.taken && !new.branch_there {
            // Both are made anew, so nothing of before gets in.
            found.not_agreed.clone_from(&new.not_agreed);
        }
        metadata[NOT_AGREED] = json!(found.not_agreed);
        if !new.taken {
            metadata[MAKING] = json!(true);
        }
        bind_on(&mut tx, owner, found.id, metadata).await?;
        // One that was never made, and is not wanted under that name now.
        sqlx::query(
            "DELETE FROM execution_workspaces WHERE source_issue_id = ? AND company_id = ? \
             AND strategy_type = 'git_worktree' AND opened_at IS NULL AND id <> ?",
        )
        .bind(&task)
        .bind(owner.company_id.to_string())
        .bind(found.id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok((found, fresh))
    }

    /// It is there, and a run begins in it, with these commands. What it
    /// started from is said once.
    pub async fn open_worktree(&self, id: Uuid, made: &MadeWorktree) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT opened_at, branch_name, metadata_json FROM execution_workspaces \
             WHERE id = ? AND status <> 'archived' AND closed_at IS NULL",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("execution workspace {id}")))?;
        // What it starts from is said anew with a new branch.
        let first = opt_text(&row, "opened_at")?.is_none() || made.branch_created;
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        if let Some(all) = metadata.as_object_mut()
            && let Some(before) = all.remove(REOPENING)
        {
            let mut rescued = strings(&all.remove(RESCUED).unwrap_or_default());
            rescued.extend(strings(&before["closing"]["rescued"]));
            if !rescued.is_empty() {
                all.insert(RESCUED.to_owned(), json!(rescued));
            }
        }
        let recorded = opt_text(&row, "branch_name")?;
        if first {
            metadata["baseRefSha"] = json!(made.base_hash);
            // That is said of the one that is recorded, and closing deletes it.
            if recorded.as_ref() == Some(&made.branch) {
                metadata["createdByRuntime"] = json!(made.branch_created);
            }
        }
        if made.branch != "HEAD" {
            let other = Some(&made.branch).filter(|now| Some(*now) != recorded.as_ref());
            metadata[LAST_BRANCH] = json!(other);
        }
        metadata[PREPARED] = json!(made.prepared);
        metadata[NOT_AGREED] = json!(made.not_agreed);
        if let Some(metadata) = metadata.as_object_mut() {
            metadata.remove(MAKING);
        }
        if !metadata["config"].is_object() {
            metadata["config"] = json!({});
        }
        for (key, command) in [
            ("provisionCommand", &made.commands.provision),
            ("runtimeProvisionCommand", &made.commands.runtime_provision),
            ("teardownCommand", &made.commands.teardown),
        ] {
            // People may have said one for it since the run looked.
            let own = metadata[OWN][key].as_str().map(str::trim);
            let own = own.filter(|own| !own.is_empty()).map(str::to_owned);
            metadata["config"][key] = json!(own.as_ref().or(command.as_ref()));
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE execution_workspaces SET base_ref = CASE WHEN ? = 1 THEN ? \
             ELSE base_ref END, opened_at = COALESCE(opened_at, ?), status = 'active', \
             cleanup_reason = NULL, \
             last_used_at = ?, updated_at = ?, metadata_json = ? WHERE id = ?",
        )
        .bind(i64::from(first))
        .bind(&made.base)
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(metadata.to_string())
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        Ok(tx.commit().await?)
    }

    /// Whether the command that prepares it went well since it was made.
    pub async fn is_worktree_prepared(&self, id: Uuid) -> StoreResult<bool> {
        let prepared: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM execution_workspaces WHERE id = ? \
             AND json_extract(metadata_json, '$.prepared') = 1",
        )
        .bind(id.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(prepared > 0)
    }

    pub async fn mark_worktree_prepared(&self, id: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE execution_workspaces SET metadata_json = json_set(metadata_json, \
             '$.prepared', json('true')) WHERE id = ? AND closed_at IS NULL",
        )
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Forget one that could not be made.
    pub async fn forget_worktree(&self, id: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        if close_again_on(&mut tx, id).await? {
            return Ok(tx.commit().await?);
        }
        let gone =
            sqlx::query("DELETE FROM execution_workspaces WHERE id = ? AND opened_at IS NULL")
                .bind(id.to_string())
                .execute(&mut *tx)
                .await?;
        if gone.rows_affected() > 0 {
            sqlx::query(
                "UPDATE issues SET execution_workspace_id = NULL WHERE execution_workspace_id = ?",
            )
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        Ok(tx.commit().await?)
    }
}
