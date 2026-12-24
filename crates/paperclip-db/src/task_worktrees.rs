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
    pub branch: String,
    /// It was made, and can hold work.
    pub opened: bool,
}

/// What is known of a worktree before it is made.
#[derive(Debug, Clone)]
pub struct NewWorktree {
    pub folder: String,
    pub branch: String,
    pub base: Option<String>,
    pub repo_url: Option<String>,
}

/// What is known of it afterwards.
#[derive(Debug, Clone)]
pub struct MadeWorktree {
    pub base: String,
    pub base_hash: String,
    pub branch_created: bool,
}

const COLUMNS: &str = "w.id, w.company_id, w.project_id, w.provider_ref, w.branch_name, \
     w.opened_at, w.source_issue_id, w.metadata_json";
const OPEN: &str =
    "w.strategy_type = 'git_worktree' AND w.status <> 'archived' AND w.closed_at IS NULL";

fn worktree(row: &AnyRow) -> StoreResult<TaskWorktree> {
    Ok(TaskWorktree {
        id: super::parse_uuid("id", &text(row, "id")?)?,
        folder: opt_text(row, "provider_ref")?.unwrap_or_default(),
        branch: opt_text(row, "branch_name")?.unwrap_or_default(),
        opened: opt_text(row, "opened_at")?.is_some(),
    })
}

/// Tie the task to the workspace, there and here.
async fn bind_on(
    conn: &mut AnyConnection,
    owner: &WorktreeOwner,
    id: Uuid,
    metadata: Option<Value>,
) -> StoreResult<()> {
    let mut metadata = metadata.filter(Value::is_object).unwrap_or(json!({}));
    if !metadata[WORKSPACE_TASKS].is_object() {
        metadata[WORKSPACE_TASKS] = json!({});
    }
    metadata[WORKSPACE_TASKS][owner.issue_id.to_string()] = json!(true);
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE execution_workspaces SET metadata_json = ?, project_workspace_id = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(metadata.to_string())
    .bind(owner.project_workspace_id.to_string())
    .bind(&stamp)
    .bind(id.to_string())
    .execute(&mut *conn)
    .await?;
    let bound = sqlx::query(
        "UPDATE issues SET execution_workspace_id = ?, updated_at = ? \
         WHERE id = ? AND company_id = ? AND project_id = ?",
    )
    .bind(id.to_string())
    .bind(&stamp)
    .bind(owner.issue_id.to_string())
    .bind(owner.company_id.to_string())
    .bind(owner.project_id.to_string())
    .execute(&mut *conn)
    .await?;
    if bound.rows_affected() == 0 {
        return Err(StoreError::Conflict(
            "The task is not in this project any more".to_owned(),
        ));
    }
    Ok(())
}

impl Store {
    /// The one the task has, unless it is of another project or workspace.
    pub async fn worktree_of_task(
        &self,
        owner: &WorktreeOwner,
    ) -> StoreResult<Option<TaskWorktree>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM execution_workspaces w \
             JOIN issues i ON i.execution_workspace_id = w.id AND i.company_id = w.company_id \
             WHERE i.id = ? AND w.company_id = ? AND w.project_id = ? \
               AND w.project_workspace_id = ? AND {OPEN}"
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

    /// Take a folder for the task. One that is another task's is refused, of
    /// whichever company. Whether it was not known before.
    pub async fn claim_worktree(
        &self,
        owner: &WorktreeOwner,
        new: &NewWorktree,
    ) -> StoreResult<(TaskWorktree, bool)> {
        let mut tx = self.begin_write().await?;
        let task = owner.issue_id.to_string();
        let sql = format!(
            "SELECT {COLUMNS} FROM execution_workspaces w WHERE w.provider_ref = ? AND {OPEN} \
             ORDER BY w.created_at, w.id"
        );
        let known = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&new.folder)
            .fetch_all(&mut *tx)
            .await?;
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
            let same = text(row, "company_id")? == owner.company_id.to_string()
                && opt_text(row, "project_id")? == Some(owner.project_id.to_string());
            if !same || !holds(&task) {
                return Err(StoreError::Conflict(format!(
                    "The branch \"{}\" is the working copy of another task. Give this one a \
                     branch of its own.",
                    new.branch
                )));
            }
            mine.get_or_insert((worktree(row)?, metadata));
        }
        let fresh = mine.is_none();
        let (found, metadata) = match mine {
            Some(mine) => mine,
            None => {
                let found = TaskWorktree {
                    id: new_id(),
                    folder: new.folder.clone(),
                    branch: new.branch.clone(),
                    opened: false,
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
                (found, None)
            }
        };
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

    /// It is there, and a run begins in it. What it started from is said
    /// once.
    pub async fn open_worktree(&self, id: Uuid, made: &MadeWorktree) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        let row = sqlx::query(
            "SELECT opened_at, metadata_json FROM execution_workspaces \
             WHERE id = ? AND status <> 'archived' AND closed_at IS NULL",
        )
        .bind(id.to_string())
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| StoreError::NotFound(format!("execution workspace {id}")))?;
        let first = opt_text(&row, "opened_at")?.is_none();
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        if first {
            metadata["createdByRuntime"] = json!(made.branch_created);
            metadata["baseRefSha"] = json!(made.base_hash);
        }
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE execution_workspaces SET base_ref = CASE WHEN opened_at IS NULL THEN ? \
             ELSE base_ref END, opened_at = COALESCE(opened_at, ?), status = 'active', \
             last_used_at = ?, updated_at = ?, metadata_json = ? WHERE id = ?",
        )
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

    /// Forget one that could not be made.
    pub async fn forget_worktree(&self, id: Uuid) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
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
