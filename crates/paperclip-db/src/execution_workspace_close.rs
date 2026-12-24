//! Closing the working copy of a task (W2-40 E3; TS
//! `archiveWorkspaceUnderLifecycleLock`).
//!
//! One that is being closed is saved as not cleaned up until its files are
//! gone, so that a server that stops in the middle leaves the truth behind.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::task_worktrees::{OWN, PREPARED, is_agreed};
use super::workspace_choice::WORKED_IN;
use super::workspace_operations::{Of, runs_on};
use super::{Store, StoreError, StoreResult, fmt_time, now, opt_json, opt_text, text};

const GENERATION: &str = "lifecycleGeneration";
/// In the metadata: how far closing it came.
const CLOSING: &str = "closing";
const ARCHIVED: &str = "archived";
const FAILED: &str = "cleanup_failed";
const NOT_FINISHED: &str = "Closing it was not finished. Close it again.";
/// In what is known of a closing: nobody asked for it.
const BY_ITSELF: &str = "byItself";
/// Why a worktree is not closed by itself after all.
pub const STILL_USED: &str = "Somebody works in this workspace again";

/// Who closes a workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedBy {
    People,
    /// Its task is over for so long.
    Finished(Duration),
    /// That was begun before and did not get to its end.
    Unfinished,
}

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
    /// The branches with what was not committed, the latest last.
    pub rescued: Vec<String>,
    /// The commit that has all that was in it.
    pub saved: Option<String>,
    /// The commands that tear it down ran.
    pub torn_down: bool,
    /// Removing its files began.
    pub removing: bool,
    /// Said for this workspace alone, by somebody who may name commands.
    pub own_cleanup: Option<String>,
    /// Said for the workspace of the project; for what is made from it.
    pub cleanup: Option<String>,
    /// Somebody here said it.
    pub cleanup_confirmed: bool,
    /// Somebody who may name commands agreed to what it was made from.
    pub agreed: bool,
    /// Said for worktrees.
    pub teardown: Option<String>,
    pub repo_url: Option<String>,
    pub project_id: Option<Uuid>,
    pub project_workspace_id: Option<Uuid>,
    pub project_folder: Option<String>,
    /// The task it was made for, as people name it.
    pub task: Option<String>,
    pub source: Option<Uuid>,
    /// Those it is tied to, and the one it was made for.
    pub tasks: Vec<ClosingTask>,
    /// One of them is worked on right now.
    pub running: bool,
}

/// How far a closing came. What is not said stays as it was.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClosingNote<'a> {
    /// The new branches with what was not committed, or on none any more.
    pub rescued: [Option<&'a str>; 2],
    /// The commit that has all that was in it.
    pub saved: Option<&'a str>,
    /// The commands that tear it down are about to run.
    pub tearing_down: bool,
    /// They ran.
    pub torn_down: bool,
    /// Its files go from now on.
    pub removing: bool,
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
    /// Without the commands that tear it down.
    pub fn without_commands(self) -> Self {
        Self {
            own_cleanup: None,
            cleanup: None,
            teardown: None,
            ..self
        }
    }

    pub fn is_shared(&self) -> bool {
        self.mode == "shared_workspace"
    }

    pub fn is_closed(&self) -> bool {
        self.status == ARCHIVED
    }

    /// Closing it did not get to its end.
    pub fn is_half_closed(&self) -> bool {
        self.status == FAILED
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
    let sql = format!(
        "SELECT w.company_id, w.mode, w.provider_type, w.status, w.provider_ref, w.branch_name, \
           w.base_ref, w.source_issue_id, w.metadata_json, w.repo_url, w.project_id, \
           w.project_workspace_id, p.cwd AS project_cwd, p.cleanup_command, \
           COALESCE(p.cleanup_command_confirmed, 0) AS cleanup_command_confirmed, \
           j.execution_workspace_policy AS policy, \
           COALESCE(i.workspace_refs_unconfirmed, 1) AS refs_unconfirmed, \
           {WORKED_IN} AS worked_in \
         FROM execution_workspaces w LEFT JOIN project_workspaces p \
           ON p.id = w.project_workspace_id AND p.company_id = w.company_id \
         LEFT JOIN projects j ON j.id = w.project_id AND j.company_id = w.company_id \
         LEFT JOIN issues i ON i.id = w.source_issue_id AND i.company_id = w.company_id \
         WHERE w.id = ?"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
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
    let rescued = metadata[CLOSING]["rescued"]
        .as_array()
        .into_iter()
        .flatten();
    let rescued = rescued.filter_map(Value::as_str);
    let filled = |text: Option<&str>| {
        let text = text.map(str::trim).filter(|text| !text.is_empty());
        text.map(str::to_owned)
    };
    let uuid = |name: &'static str| -> StoreResult<Option<Uuid>> {
        let id = opt_text(&row, name)?;
        id.map(|id| super::parse_uuid(name, &id)).transpose()
    };
    // What a run was given counts; without that, what the project says now.
    let policy = opt_json(&row, "policy")?.unwrap_or_default();
    let agreed = is_agreed(&metadata, row.try_get("refs_unconfirmed")?);
    let of_project = (policy["enabled"] == true)
        .then_some(&policy["workspaceStrategy"])
        .filter(|strategy| matches!(strategy["type"].as_str(), None | Some("git_worktree")));
    let teardown = filled(metadata["config"]["teardownCommand"].as_str())
        .or_else(|| filled(of_project?["teardownCommand"].as_str()));
    let repository = metadata["repositoryRoot"].as_str().map(str::to_owned);
    // One the server fetched itself is known by its worktrees alone.
    let project_folder = opt_text(&row, "project_cwd")?.or(repository.clone());
    let mut found = WorkspaceToClose {
        company_id: super::parse_uuid("company_id", &company)?,
        mode: text(&row, "mode")?,
        provider: text(&row, "provider_type")?,
        status: text(&row, "status")?,
        folder: opt_text(&row, "provider_ref")?,
        branch: opt_text(&row, "branch_name")?,
        base: opt_text(&row, "base_ref")?,
        repository: repository.or(project_folder.clone()),
        own_branch: metadata["createdByRuntime"] == true,
        rescued: rescued.map(str::to_owned).collect(),
        saved: metadata[CLOSING]["saved"].as_str().map(str::to_owned),
        torn_down: metadata[CLOSING]["tornDown"] == true,
        removing: metadata[CLOSING]["removing"] == true,
        own_cleanup: filled(metadata[OWN]["cleanupCommand"].as_str()),
        cleanup: filled(opt_text(&row, "cleanup_command")?.as_deref()),
        cleanup_confirmed: row.try_get::<i64, _>("cleanup_command_confirmed")? != 0,
        agreed,
        teardown,
        repo_url: opt_text(&row, "repo_url")?,
        project_id: uuid("project_id")?,
        project_workspace_id: uuid("project_workspace_id")?,
        project_folder,
        task: None,
        source: uuid("source_issue_id")?,
        tasks: Vec::new(),
        // Also one of a task that was taken out of it meanwhile.
        running: row.try_get::<i64, _>("worked_in")? != 0,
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

/// See [`Store::worktrees_of_finished_tasks`].
async fn finished_on(
    conn: &mut AnyConnection,
    cooldown: Duration,
    only: Option<Uuid>,
) -> StoreResult<Vec<Uuid>> {
    let since = fmt_time(now() - cooldown);
    let sql = format!(
        "WITH RECURSIVE candidates (id, company_id, source) AS ( \
           SELECT w.id, w.company_id, w.source_issue_id FROM execution_workspaces w \
           JOIN issues i ON i.id = w.source_issue_id AND i.company_id = w.company_id \
           WHERE i.status IN ('done', 'cancelled') AND w.provider_type = 'git_worktree' \
             AND w.mode <> 'shared_workspace' AND w.opened_at IS NOT NULL \
             AND w.closed_at IS NULL AND w.status IN ('active', 'idle', 'in_review') \
             AND (? IS NULL OR w.id = ?)), \
         tree (workspace, company_id, id) AS ( \
           SELECT id, company_id, source FROM candidates \
           UNION SELECT c.id, c.company_id, i.id FROM candidates c \
             JOIN issues i ON i.execution_workspace_id = c.id AND i.company_id = c.company_id \
           UNION SELECT t.workspace, t.company_id, i.id FROM tree t \
             JOIN issues i ON i.parent_id = t.id AND i.company_id = t.company_id) \
         SELECT c.id FROM candidates c JOIN execution_workspaces w ON w.id = c.id \
         WHERE COALESCE(w.last_used_at, w.opened_at) <= ? AND NOT {WORKED_IN} \
         AND NOT EXISTS (SELECT 1 FROM tree t JOIN issues i ON i.id = t.id \
           WHERE t.workspace = c.id AND (i.status NOT IN ('done', 'cancelled') \
             OR COALESCE(CASE i.status WHEN 'done' THEN i.completed_at \
               ELSE i.cancelled_at END, i.updated_at) > ?)) \
         AND NOT EXISTS (SELECT 1 FROM tree t JOIN heartbeat_runs r ON r.issue_id = t.id \
           WHERE t.workspace = c.id AND r.company_id = c.company_id AND r.status NOT IN \
             ('succeeded', 'interrupted', 'failed', 'cancelled', 'timed_out')) \
         ORDER BY w.updated_at, w.id"
    );
    let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(only.map(|id| id.to_string()))
        .bind(only.map(|id| id.to_string()))
        .bind(&since)
        .bind(&since)
        .fetch_all(&mut *conn)
        .await?;
    rows.iter().map(|id| super::parse_uuid("id", id)).collect()
}

async fn metadata_on(conn: &mut AnyConnection, id: Uuid) -> StoreResult<Value> {
    let row = sqlx::query("SELECT metadata_json FROM execution_workspaces WHERE id = ?")
        .bind(id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    let mut metadata = opt_json(&row, "metadata_json")?.filter(Value::is_object);
    let metadata = metadata.get_or_insert_with(|| json!({}));
    if !metadata[CLOSING].is_object() {
        metadata[CLOSING] = json!({});
    }
    Ok(metadata.take())
}

impl Store {
    /// The worktrees whose task, and all below it, are over for `cooldown`
    /// at least, and where nobody works any more. All of them, or `only` one.
    pub async fn worktrees_of_finished_tasks(
        &self,
        cooldown: Duration,
        only: Option<Uuid>,
    ) -> StoreResult<Vec<Uuid>> {
        let mut conn = self.pool().acquire().await?;
        finished_on(&mut conn, cooldown, only).await
    }

    /// Those that began to close by themselves and did not get to the end. The
    /// next run of their task cannot begin before that.
    pub async fn unfinished_closings(&self) -> StoreResult<Vec<Uuid>> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM execution_workspaces WHERE status = 'cleanup_failed' \
             AND json_valid(metadata_json) \
             AND json_extract(metadata_json, '$.closing.byItself') = 1 ORDER BY updated_at, id",
        )
        .fetch_all(self.pool())
        .await?;
        rows.iter().map(|id| super::parse_uuid("id", id)).collect()
    }

    /// Put one of those back into use, when none of its files went yet.
    /// Whether that was so.
    pub async fn undo_workspace_close(&self, id: Uuid) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let found = read_on(&mut tx, id).await?;
        let mut metadata = metadata_on(&mut tx, id).await?;
        let itself = metadata[CLOSING][BY_ITSELF] == true;
        if found.status != FAILED || !itself || found.removing {
            return Ok(false);
        }
        // Whoever is still at it gives up.
        let generation = metadata[GENERATION].as_i64().unwrap_or(0) + 1;
        metadata[GENERATION] = json!(generation);
        metadata[CLOSING][BY_ITSELF] = json!(false);
        let before = metadata[CLOSING]["from"].as_str().unwrap_or("active");
        sqlx::query(
            "UPDATE execution_workspaces SET status = ?, closed_at = NULL, \
             cleanup_reason = NULL, metadata_json = ?, updated_at = ? WHERE id = ?",
        )
        .bind(before.to_owned())
        .bind(metadata.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(true)
    }

    pub async fn workspace_to_close(&self, id: Uuid) -> StoreResult<WorkspaceToClose> {
        let mut conn = self.pool().acquire().await?;
        read_on(&mut conn, id).await
    }

    /// Take the workspace out of use, unless something began in it since it
    /// was looked at. What is returned is the state it is closed from, and
    /// which closing this is. One that closes by itself has to be over still.
    pub async fn begin_workspace_close(
        &self,
        id: Uuid,
        by: ClosedBy,
    ) -> StoreResult<(WorkspaceToClose, i64)> {
        let mut tx = self.begin_write().await?;
        let found = read_on(&mut tx, id).await?;
        if found.is_closed() {
            return Err(StoreError::Conflict(
                "This workspace is closed already.".to_owned(),
            ));
        }
        if let ClosedBy::Finished(cooldown) = by
            && finished_on(&mut tx, cooldown, Some(id)).await?.is_empty()
        {
            return Err(StoreError::Conflict(STILL_USED.to_owned()));
        }
        let mut metadata = metadata_on(&mut tx, id).await?;
        let itself = metadata[CLOSING][BY_ITSELF] == true;
        // It can be in use again since somebody looked.
        if by == ClosedBy::Unfinished && !(found.status == FAILED && found.removing && itself) {
            return Err(StoreError::Conflict(STILL_USED.to_owned()));
        }
        // Half gone, it goes to the end: that is what its task waits for.
        let goes_on = by == ClosedBy::Unfinished && !found.running;
        if let Some(why) = found.blockers().into_iter().next().filter(|_| !goes_on) {
            return Err(StoreError::Conflict(why));
        }
        if runs_on(&mut tx, Of::Task, id).await? {
            return Err(StoreError::Conflict(
                "A command still runs in this workspace. Try again when it ended.".to_owned(),
            ));
        }
        // The folder is known by its path, and can be that of a newer one.
        let others: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM execution_workspaces WHERE provider_ref = ? AND id <> ? \
             AND provider_type = 'git_worktree' AND status <> 'archived'",
        )
        .bind(found.folder.clone())
        .bind(id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if others > 0 && found.provider == "git_worktree" {
            return Err(StoreError::Conflict(
                "The folder of this workspace belongs to another one by now.".to_owned(),
            ));
        }
        let generation = metadata[GENERATION].as_i64().unwrap_or(0) + 1;
        metadata[GENERATION] = json!(generation);
        if found.status != FAILED {
            metadata[CLOSING]["from"] = json!(found.status);
        }
        // Also when people try to bring that to its end and cannot.
        let goes_on = itself && found.status == FAILED && found.removing;
        metadata[CLOSING][BY_ITSELF] = json!(by != ClosedBy::People || goes_on);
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
        tx.commit().await?;
        Ok((found, generation))
    }

    /// Save how far a closing came. `false` when another one began.
    pub async fn note_workspace_closing(
        &self,
        id: Uuid,
        generation: i64,
        note: ClosingNote<'_>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let mut metadata = metadata_on(&mut tx, id).await?;
        if metadata[GENERATION] != json!(generation) {
            return Ok(false);
        }
        if note.tearing_down {
            // Should it stay, a run has to prepare it anew.
            metadata[PREPARED] = json!(false);
        }
        let closing = &mut metadata[CLOSING];
        for (key, said) in [("tornDown", note.torn_down), ("removing", note.removing)] {
            if said {
                closing[key] = json!(true);
            }
        }
        if let Some(saved) = note.saved {
            closing["saved"] = json!(saved);
        }
        for rescued in note.rescued.into_iter().flatten() {
            let known = closing["rescued"].take();
            let mut known = known.as_array().cloned().unwrap_or_default();
            known.push(json!(rescued));
            closing["rescued"] = json!(known);
        }
        let noted = sqlx::query(
            "UPDATE execution_workspaces SET metadata_json = ?, updated_at = ? \
             WHERE id = ? AND status = 'cleanup_failed'",
        )
        .bind(metadata.to_string())
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(noted.rows_affected() > 0)
    }

    /// Say how a closing ended, unless another one began since. `reason` is
    /// for people to read; `gone` is whether its files are. One that failed
    /// before anything was removed is in use again.
    pub async fn end_workspace_close(
        &self,
        id: Uuid,
        generation: i64,
        gone: bool,
        reason: Option<&str>,
    ) -> StoreResult<bool> {
        let mut tx = self.begin_write().await?;
        let found = read_on(&mut tx, id).await?;
        let mut metadata = metadata_on(&mut tx, id).await?;
        if metadata[GENERATION] != json!(generation) || found.status != FAILED {
            return Ok(false);
        }
        let before = metadata[CLOSING]["from"].as_str().unwrap_or("active");
        let before = before.to_owned();
        let stays_open = !gone && !found.removing;
        if stays_open {
            metadata[CLOSING]["tornDown"] = json!(false);
        }
        let status = match (gone, stays_open) {
            (true, _) => ARCHIVED,
            (false, true) => &before,
            (false, false) => FAILED,
        };
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE execution_workspaces SET status = ?, cleanup_reason = ?, \
             closed_at = CASE WHEN ? = 1 THEN NULL ELSE closed_at END, metadata_json = ?, \
             updated_at = ? \
             WHERE id = ?",
        )
        .bind(status)
        .bind(reason)
        .bind(i64::from(stays_open))
        .bind(metadata.to_string())
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        if gone {
            super::workspace_leases::release_on(&mut tx, id).await?;
        }
        if gone && found.is_shared() {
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
        Ok(true)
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
                "This workspace is closed. It opens again when its task is worked on again."
                    .to_owned(),
            ));
        }
        Ok(())
    }
}
