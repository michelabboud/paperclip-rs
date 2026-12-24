//! Closing the working copy of a task (W2-40 E3; TS
//! `archiveWorkspaceUnderLifecycleLock`).
//!
//! One that is being closed is saved as not cleaned up until its files are
//! gone, so that a server that stops in the middle leaves the truth behind.

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::{Store, StoreError, StoreResult, fmt_time, now, opt_json, opt_text, text};

const GENERATION: &str = "lifecycleGeneration";
const NOT_FINISHED: &str = "Closing it was not finished. Close it again.";

/// What there is to close.
#[derive(Debug, Clone)]
pub struct WorkspaceToClose {
    pub company_id: Uuid,
    pub mode: String,
    pub provider: String,
    pub status: String,
    pub folder: Option<String>,
    pub branch: Option<String>,
    pub base: Option<String>,
    /// The folder that says what its repository is.
    pub repository: Option<String>,
    /// The branch was made with it.
    pub own_branch: bool,
    /// The task it was made for, as people name it.
    pub task: Option<String>,
    /// Those it is tied to, and the one it was made for.
    pub tasks: Vec<ClosingTask>,
    /// One of them is worked on right now.
    pub running: bool,
}

#[derive(Debug, Clone)]
pub struct ClosingTask {
    pub id: Uuid,
    pub identifier: Option<String>,
    pub title: String,
    pub status: String,
}

impl ClosingTask {
    pub fn is_over(&self) -> bool {
        matches!(self.status.as_str(), "done" | "cancelled")
    }
}

impl WorkspaceToClose {
    pub fn is_shared(&self) -> bool {
        self.mode == "shared_workspace"
    }

    pub fn is_closed(&self) -> bool {
        self.status == "archived"
    }

    /// What has to end first.
    pub fn blockers(&self) -> Vec<String> {
        let mut why = Vec::new();
        let open = self.tasks.iter().filter(|task| !task.is_over()).count();
        if !self.is_shared() {
            match open {
                0 => {}
                1 => why.push("This workspace is still linked to an open issue.".to_owned()),
                _ => why.push(format!(
                    "This workspace is still linked to {open} open issues."
                )),
            }
            if self.running {
                why.push("A run is still working in this workspace.".to_owned());
            }
        }
        why
    }
}

async fn read_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<WorkspaceToClose> {
    let row = sqlx::query(
        "SELECT w.company_id, w.mode, w.provider_type, w.status, w.provider_ref, w.branch_name, \
           w.base_ref, w.source_issue_id, w.metadata_json, p.cwd AS project_cwd \
         FROM execution_workspaces w LEFT JOIN project_workspaces p \
           ON p.id = w.project_workspace_id AND p.company_id = w.company_id WHERE w.id = ?",
    )
    .bind(id.to_string())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| StoreError::NotFound(format!("execution workspace {id}")))?;
    let company = text(&row, "company_id")?;
    let source = opt_text(&row, "source_issue_id")?;
    let rows = sqlx::query(
        "SELECT i.id, i.identifier, i.title, i.status, EXISTS (SELECT 1 FROM heartbeat_runs r \
           WHERE r.company_id = i.company_id AND r.issue_id = i.id AND r.status = 'running') \
           AS running \
         FROM issues i WHERE i.company_id = ? AND (i.execution_workspace_id = ? OR i.id = ?) \
         ORDER BY i.created_at, i.id",
    )
    .bind(&company)
    .bind(id.to_string())
    .bind(source.clone())
    .fetch_all(&mut *conn)
    .await?;
    let metadata = opt_json(&row, "metadata_json")?.unwrap_or_default();
    let mut found = WorkspaceToClose {
        company_id: super::parse_uuid("company_id", &company)?,
        mode: text(&row, "mode")?,
        provider: text(&row, "provider_type")?,
        status: text(&row, "status")?,
        folder: opt_text(&row, "provider_ref")?,
        branch: opt_text(&row, "branch_name")?,
        base: opt_text(&row, "base_ref")?,
        repository: metadata["repositoryRoot"]
            .as_str()
            .map(str::to_owned)
            .or(opt_text(&row, "project_cwd")?),
        own_branch: metadata["createdByRuntime"] == true,
        task: None,
        tasks: Vec::new(),
        running: false,
    };
    for row in &rows {
        let task = ClosingTask {
            id: super::parse_uuid("id", &text(row, "id")?)?,
            identifier: opt_text(row, "identifier")?,
            title: text(row, "title")?,
            status: text(row, "status")?,
        };
        if source.as_deref() == Some(&task.id.to_string()) {
            found.task.clone_from(&task.identifier);
        }
        found.running |= row.try_get::<i64, _>("running")? != 0;
        found.tasks.push(task);
    }
    Ok(found)
}

impl Store {
    pub async fn workspace_to_close(&self, id: Uuid) -> StoreResult<WorkspaceToClose> {
        let mut conn = self.pool().acquire().await?;
        read_on(&mut conn, id).await
    }

    /// Take the workspace out of use, unless something began in it since it
    /// was looked at. What is returned is the state it is closed from, and
    /// which closing this is.
    pub async fn begin_workspace_close(&self, id: Uuid) -> StoreResult<(WorkspaceToClose, i64)> {
        let mut tx = self.begin_write().await?;
        let found = read_on(&mut tx, id).await?;
        if found.is_closed() {
            return Err(StoreError::Conflict(
                "This workspace is closed already.".to_owned(),
            ));
        }
        if let Some(why) = found.blockers().into_iter().next() {
            return Err(StoreError::Conflict(why));
        }
        let row = sqlx::query("SELECT metadata_json FROM execution_workspaces WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
        let mut metadata = metadata.unwrap_or(json!({}));
        let generation = metadata[GENERATION].as_i64().unwrap_or(0) + 1;
        metadata[GENERATION] = json!(generation);
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE execution_workspaces SET status = 'cleanup_failed', closed_at = ?, \
             cleanup_reason = ?, metadata_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(&stamp)
        .bind(NOT_FINISHED)
        .bind(metadata.to_string())
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if found.is_shared() {
            sqlx::query(
                "UPDATE issues SET execution_workspace_id = NULL, updated_at = ? \
                 WHERE company_id = ? AND execution_workspace_id = ?",
            )
            .bind(&stamp)
            .bind(found.company_id.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok((found, generation))
    }

    /// Say how a closing ended, unless another one began since. `reason` is
    /// for people to read; `gone` is whether its files are.
    pub async fn end_workspace_close(
        &self,
        id: Uuid,
        generation: i64,
        gone: bool,
        reason: Option<&str>,
    ) -> StoreResult<bool> {
        let ended = sqlx::query(
            "UPDATE execution_workspaces SET status = ?, cleanup_reason = ?, updated_at = ? \
             WHERE id = ? AND status = 'cleanup_failed' \
               AND json_extract(metadata_json, '$.lifecycleGeneration') = ?",
        )
        .bind(if gone { "archived" } else { "cleanup_failed" })
        .bind(reason)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .bind(generation)
        .execute(self.pool())
        .await?;
        Ok(ended.rows_affected() > 0)
    }

    /// A new name, or another state of one that is in use.
    pub async fn change_execution_workspace(
        &self,
        id: Uuid,
        name: Option<&str>,
        status: Option<&str>,
    ) -> StoreResult<()> {
        let changed = sqlx::query(
            "UPDATE execution_workspaces SET name = COALESCE(?, name), \
             status = COALESCE(?, status), updated_at = ? \
             WHERE id = ? AND (CAST(? AS TEXT) IS NULL OR closed_at IS NULL)",
        )
        .bind(name)
        .bind(status)
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .bind(status)
        .execute(self.pool())
        .await?;
        if changed.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This workspace is closed, and cannot be opened again yet.".to_owned(),
            ));
        }
        Ok(())
    }
}
