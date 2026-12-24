//! What the server did in a workspace (P12 S2; TS
//! `services/workspace-operations.ts`): one row per command, from its start
//! to its end.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::workspace_services::ServiceSite;
use super::{
    Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_text, p10_sha256_hex, text,
};

/// How often the server that runs a command says that it still does.
pub const OPERATION_BEAT: Duration = Duration::from_secs(10);
/// Without a word for so long, the server that ran it is gone.
const ABANDONED_AFTER: Duration = Duration::from_secs(60);
/// Characters of the output that are kept with the row itself.
const EXCERPT_CHARS: usize = 4096;

/// All but the log, which can be long.
const SHOWN: &str = "id, company_id, execution_workspace_id, heartbeat_run_id, issue_id, phase, \
     command, cwd, status, exit_code, log_bytes, log_sha256, stdout_excerpt, stderr_excerpt, \
     metadata, started_at, finished_at, created_at, updated_at";
/// One is added by each run, so a long task has many.
const LISTED: i64 = 200;
const ABANDONED: &str = "The server stopped before this command ended.";

/// A command that is about to run in the folder of a project.
#[derive(Debug, Clone)]
pub struct NewWorkspaceJob {
    pub company_id: Uuid,
    pub project_id: Uuid,
    pub workspace_id: Uuid,
    /// `workspace_provision` or `workspace_teardown`.
    pub phase: &'static str,
    pub command: String,
    pub cwd: String,
    pub metadata: Value,
}

/// A command that is about to run in the working copy of a task.
#[derive(Debug, Clone)]
pub struct NewTaskWorkspaceJob {
    pub company_id: Uuid,
    pub workspace_id: Uuid,
    /// The run it is for, if there is one.
    pub run_id: Option<Uuid>,
    pub issue_id: Option<Uuid>,
    pub phase: &'static str,
    pub command: String,
    pub cwd: String,
    pub metadata: Value,
    /// It is part of closing the workspace.
    pub closing: bool,
    /// An agent starts or stops services with it.
    pub control: Option<WorkspaceControl>,
}

/// Which agent controls services, and for what work.
#[derive(Debug, Clone)]
pub struct WorkspaceControl {
    pub action: String,
    pub agent_id: Uuid,
    pub run_id: Option<Uuid>,
    pub issue_id: Option<Uuid>,
}

/// A command that is about to run in either kind of workspace.
#[derive(Debug, Clone)]
pub struct SiteJob {
    pub phase: &'static str,
    pub command: String,
    pub cwd: String,
    pub metadata: Value,
    /// Only for the working copy of a task.
    pub control: Option<WorkspaceControl>,
}

/// How a command ended.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceJobEnd {
    pub succeeded: bool,
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub system: String,
    /// Added to what is known of the command.
    pub metadata: Value,
}

/// The commands this process runs. One of them is never taken for left
/// behind, however late it says that it still runs.
static LIVE: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());

fn live() -> MutexGuard<'static, BTreeSet<Uuid>> {
    LIVE.lock().unwrap_or_else(|err| err.into_inner())
}

/// A command filed as running, for as long as this process sees to it.
#[derive(Debug)]
pub struct WorkspaceJobClaim(Uuid);

impl Default for WorkspaceJobClaim {
    fn default() -> Self {
        let id = new_id();
        live().insert(id);
        Self(id)
    }
}

impl WorkspaceJobClaim {
    pub fn id(&self) -> Uuid {
        self.0
    }
}

impl Drop for WorkspaceJobClaim {
    fn drop(&mut self) {
        live().remove(&self.0);
    }
}

/// Which of the two kinds of workspaces a command runs in.
#[derive(Debug, Clone, Copy)]
pub(super) enum Of {
    Project,
    Task,
}

impl Of {
    fn column(self) -> &'static str {
        match self {
            Self::Project => "project_workspace_id",
            Self::Task => "execution_workspace_id",
        }
    }
}

/// Whether a command runs in the workspace, and is not left behind.
pub(super) async fn runs_on(
    conn: &mut AnyConnection,
    of: Of,
    workspace_id: Uuid,
) -> StoreResult<bool> {
    let sql = format!(
        "SELECT id, updated_at FROM workspace_operations WHERE {} = ? AND status = 'running'",
        of.column()
    );
    let rows: Vec<(String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(workspace_id.to_string())
        .fetch_all(&mut *conn)
        .await?;
    let since = fmt_time(now() - ABANDONED_AFTER);
    let live = live();
    Ok(rows
        .iter()
        .any(|(id, seen)| *seen >= since || Uuid::parse_str(id).is_ok_and(|id| live.contains(&id))))
}

/// Whether this command runs, and is not left behind.
pub(super) async fn still_runs_on(conn: &mut AnyConnection, id: &str) -> StoreResult<bool> {
    let seen: Option<String> = sqlx::query_scalar(
        "SELECT updated_at FROM workspace_operations WHERE id = ? AND status = 'running'",
    )
    .bind(id.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    let since = fmt_time(now() - ABANDONED_AFTER);
    let here = Uuid::parse_str(id).is_ok_and(|id| live().contains(&id));
    Ok(seen.is_some_and(|seen| here || seen >= since))
}

/// Whether the workspace is free for a command. A server that stopped in the
/// middle left its own as running; that is put right.
async fn free_on(conn: &mut AnyConnection, of: Of, workspace_id: Uuid) -> StoreResult<bool> {
    if runs_on(conn, of, workspace_id).await? {
        return Ok(false);
    }
    let sql = format!(
        "UPDATE workspace_operations SET status = 'failed', finished_at = ?, updated_at = ?, \
         stderr_excerpt = '{ABANDONED}' WHERE {} = ? AND status = 'running'",
        of.column()
    );
    let stamp = fmt_time(now());
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(&stamp)
        .bind(&stamp)
        .bind(workspace_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(true)
}

fn excerpt(value: &str) -> Option<String> {
    let skip = value.chars().count().saturating_sub(EXCERPT_CHARS);
    Some(value.chars().skip(skip).collect()).filter(|value: &String| !value.is_empty())
}

fn operation_value(row: &sqlx::any::AnyRow) -> StoreResult<Value> {
    let id = text(row, "id")?;
    let sha = opt_text(row, "log_sha256")?;
    Ok(json!({
        "companyId": text(row, "company_id")?,
        "executionWorkspaceId": opt_text(row, "execution_workspace_id")?,
        "heartbeatRunId": opt_text(row, "heartbeat_run_id")?,
        "issueId": opt_text(row, "issue_id")?,
        "phase": text(row, "phase")?,
        "command": opt_text(row, "command")?,
        "cwd": opt_text(row, "cwd")?,
        "status": text(row, "status")?,
        "exitCode": row.try_get::<Option<i64>, _>("exit_code")?,
        "logStore": sha.is_some().then_some("database"),
        "logRef": sha.is_some().then_some(&id),
        "logBytes": row.try_get::<Option<i64>, _>("log_bytes")?,
        "logSha256": sha,
        "logCompressed": false,
        "stdoutExcerpt": opt_text(row, "stdout_excerpt")?,
        "stderrExcerpt": opt_text(row, "stderr_excerpt")?,
        "metadata": opt_json(row, "metadata")?,
        "startedAt": text(row, "started_at")?,
        "finishedAt": opt_text(row, "finished_at")?,
        "createdAt": text(row, "created_at")?,
        "updatedAt": text(row, "updated_at")?,
        "id": id,
    }))
}

impl Store {
    /// Take the workspace for this command. `None` while another one runs
    /// there.
    pub async fn start_workspace_job(
        &self,
        job: &NewWorkspaceJob,
    ) -> StoreResult<Option<WorkspaceJobClaim>> {
        let mut tx = self.begin_write().await?;
        if !free_on(&mut tx, Of::Project, job.workspace_id).await? {
            return Ok(None);
        }
        let stamp = fmt_time(now());
        let claim = WorkspaceJobClaim::default();
        let id = claim.id();
        let made = sqlx::query(
            "INSERT INTO workspace_operations (id, company_id, project_workspace_id, phase, \
             command, cwd, status, metadata, started_at, created_at, updated_at) \
             SELECT ?, company_id, id, ?, ?, ?, 'running', ?, ?, ?, ? \
             FROM project_workspaces WHERE id = ? AND project_id = ? AND company_id = ?",
        )
        .bind(id.to_string())
        .bind(job.phase)
        .bind(job.command.clone())
        .bind(job.cwd.clone())
        .bind(job.metadata.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(job.workspace_id.to_string())
        .bind(job.project_id.to_string())
        .bind(job.company_id.to_string())
        .execute(&mut *tx)
        .await?;
        if made.rows_affected() == 0 {
            return Err(StoreError::NotFound(
                "Project workspace not found".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(Some(claim))
    }

    /// Take a workspace of either kind for this command. `None` while another
    /// one runs there.
    pub async fn start_site_job(
        &self,
        site: ServiceSite,
        job: &SiteJob,
    ) -> StoreResult<Option<WorkspaceJobClaim>> {
        let job = job.clone();
        match site {
            ServiceSite::Project(place, workspace_id) => {
                let job = NewWorkspaceJob {
                    company_id: place.company_id,
                    project_id: place.project_id,
                    workspace_id,
                    phase: job.phase,
                    command: job.command,
                    cwd: job.cwd,
                    metadata: job.metadata,
                };
                self.start_workspace_job(&job).await
            }
            ServiceSite::Task {
                company_id,
                workspace_id,
            } => {
                let job = NewTaskWorkspaceJob {
                    company_id,
                    workspace_id,
                    run_id: job.control.as_ref().and_then(|control| control.run_id),
                    issue_id: job.control.as_ref().and_then(|control| control.issue_id),
                    phase: job.phase,
                    command: job.command,
                    cwd: job.cwd,
                    metadata: job.metadata,
                    closing: false,
                    control: job.control,
                };
                self.start_task_workspace_job(&job).await
            }
        }
    }

    /// Take the working copy of a task for this command. `None` while
    /// another one runs there.
    pub async fn start_task_workspace_job(
        &self,
        job: &NewTaskWorkspaceJob,
    ) -> StoreResult<Option<WorkspaceJobClaim>> {
        let mut tx = self.begin_write().await?;
        if !free_on(&mut tx, Of::Task, job.workspace_id).await? {
            return Ok(None);
        }
        if let Some(control) = &job.control {
            let workspace = job.workspace_id;
            super::workspace_leases::claim_on(&mut tx, job.company_id, workspace, control).await?;
        }
        let stamp = fmt_time(now());
        let claim = WorkspaceJobClaim::default();
        let made = sqlx::query(
            "INSERT INTO workspace_operations (id, company_id, execution_workspace_id, \
             heartbeat_run_id, issue_id, phase, command, cwd, status, metadata, started_at, \
             created_at, updated_at) \
             SELECT ?, company_id, id, ?, ?, ?, ?, ?, 'running', ?, ?, ?, ? \
             FROM execution_workspaces WHERE id = ? AND company_id = ? \
               AND (? = 1 OR (closed_at IS NULL AND (? = 1 OR ( \
                 source_issue_id IS NOT NULL AND opened_at IS NOT NULL \
                 AND CASE WHEN json_valid(metadata_json) \
                   THEN COALESCE(json_extract(metadata_json, '$.making'), 0) ELSE 0 END = 0))))",
        )
        .bind(claim.id().to_string())
        .bind(job.run_id.map(|id| id.to_string()))
        .bind(job.issue_id.map(|id| id.to_string()))
        .bind(job.phase)
        .bind(job.command.clone())
        .bind(job.cwd.clone())
        .bind(job.metadata.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(&stamp)
        .bind(job.workspace_id.to_string())
        .bind(job.company_id.to_string())
        .bind(i64::from(job.closing))
        // Something is ended there, not begun.
        .bind(i64::from(job.phase == "workspace_teardown"))
        .execute(&mut *tx)
        .await?;
        if made.rows_affected() == 0 {
            return Err(StoreError::Conflict(
                "This workspace is closed, not made yet, or not there any more".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(Some(claim))
    }

    /// The open tasks this agent, or one that reports to it, has in the
    /// working copy of a task, with the project of that copy.
    pub async fn open_tasks_in_worktree(
        &self,
        company_id: Uuid,
        workspace_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<(Uuid, Option<Uuid>)>> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "WITH RECURSIVE team (id) AS ( \
               SELECT id FROM agents WHERE id = ? AND company_id = ? \
               UNION SELECT a.id FROM agents a JOIN team t ON a.reports_to = t.id \
                 WHERE a.company_id = ? AND a.status <> 'terminated') \
             SELECT i.id, w.project_id FROM issues i JOIN execution_workspaces w ON w.id = ? \
               AND (i.execution_workspace_id = w.id OR i.id = w.source_issue_id) \
             WHERE i.company_id = ? AND i.assignee_agent_id IN (SELECT id FROM team) \
               AND i.hidden_at IS NULL \
               AND i.status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked') \
             ORDER BY i.updated_at DESC, i.id",
        )
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(workspace_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(self.pool())
        .await?;
        let uuid = |name: &'static str, id: &str| super::parse_uuid(name, id);
        rows.iter()
            .map(|(id, project)| {
                let project = project.as_deref().map(|id| uuid("project_id", id));
                Ok((uuid("id", id)?, project.transpose()?))
            })
            .collect()
    }

    /// What was done in the working copy of a task, the latest first.
    pub async fn task_workspace_operations(&self, workspace_id: Uuid) -> StoreResult<Vec<Value>> {
        let sql = format!(
            "SELECT {SHOWN} FROM workspace_operations WHERE execution_workspace_id = ? \
             ORDER BY started_at DESC, created_at DESC, id DESC LIMIT {LISTED}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(workspace_id.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(operation_value).collect()
    }

    /// The working copy a command ran in, and what it wrote, once it ended.
    pub async fn workspace_operation_log(
        &self,
        id: Uuid,
    ) -> StoreResult<Option<(Uuid, Option<String>)>> {
        let row = sqlx::query(
            "SELECT execution_workspace_id, log_text FROM workspace_operations \
             WHERE id = ? AND execution_workspace_id IS NOT NULL",
        )
        .bind(id.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let workspace = text(&row, "execution_workspace_id")?;
        let workspace = super::parse_uuid("execution_workspace_id", &workspace)?;
        Ok(Some((workspace, opt_text(&row, "log_text")?)))
    }

    /// What was done for a run, in its order.
    pub async fn run_workspace_operations(&self, run_id: Uuid) -> StoreResult<Vec<Value>> {
        let sql = format!(
            "SELECT {SHOWN} FROM workspace_operations WHERE heartbeat_run_id = ? \
             ORDER BY started_at, created_at, id LIMIT {LISTED}"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(run_id.to_string())
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(operation_value).collect()
    }

    /// Say of commands whose server is gone that they ended.
    pub async fn settle_abandoned_operations(&self) -> StoreResult<()> {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM workspace_operations WHERE status = 'running' AND updated_at < ?",
        )
        .bind(fmt_time(now() - ABANDONED_AFTER))
        .fetch_all(self.pool())
        .await?;
        let stamp = fmt_time(now());
        for id in rows {
            if Uuid::parse_str(&id).is_ok_and(|id| live().contains(&id)) {
                continue;
            }
            sqlx::query(
                "UPDATE workspace_operations SET status = 'failed', finished_at = ?, \
                 updated_at = ?, stderr_excerpt = ? \
                 WHERE id = ? AND status = 'running' AND updated_at < ?",
            )
            .bind(&stamp)
            .bind(&stamp)
            .bind(ABANDONED)
            .bind(id)
            .bind(fmt_time(now() - ABANDONED_AFTER))
            .execute(self.pool())
            .await?;
        }
        Ok(())
    }

    /// The command still runs.
    pub async fn beat_workspace_job(&self, id: Uuid) -> StoreResult<()> {
        sqlx::query(
            "UPDATE workspace_operations SET updated_at = ? WHERE id = ? AND status = 'running'",
        )
        .bind(fmt_time(now()))
        .bind(id.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// File the end of a command, and return it as shown to people.
    pub async fn finish_workspace_job(
        &self,
        id: Uuid,
        end: &WorkspaceJobEnd,
    ) -> StoreResult<Value> {
        let stamp = fmt_time(now());
        let log: String = [
            ("system", &end.system),
            ("stdout", &end.stdout),
            ("stderr", &end.stderr),
        ]
        .iter()
        .filter(|(_, chunk)| !chunk.is_empty())
        .map(|(stream, chunk)| {
            format!(
                "{}\n",
                json!({ "ts": stamp, "stream": stream, "chunk": chunk })
            )
        })
        .collect();
        let mut tx = self.begin_write().await?;
        let known: Option<String> =
            sqlx::query_scalar("SELECT metadata FROM workspace_operations WHERE id = ?")
                .bind(id.to_string())
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(|| StoreError::NotFound("Workspace operation not found".to_owned()))?;
        let known = known.and_then(|known| serde_json::from_str::<Value>(&known).ok());
        let mut metadata = known
            .as_ref()
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        metadata.extend(end.metadata.as_object().cloned().unwrap_or_default());
        sqlx::query(
            "UPDATE workspace_operations SET status = ?, exit_code = ?, log_text = ?, \
             log_bytes = ?, log_sha256 = ?, stdout_excerpt = ?, stderr_excerpt = ?, metadata = ?, \
             finished_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(if end.succeeded { "succeeded" } else { "failed" })
        .bind(end.exit_code.map(i64::from))
        .bind(&log)
        .bind(i64::try_from(log.len()).unwrap_or(i64::MAX))
        .bind(p10_sha256_hex(&log))
        .bind(excerpt(&end.stdout))
        .bind(excerpt(&end.stderr))
        .bind(Value::Object(metadata).to_string())
        .bind(&stamp)
        .bind(&stamp)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        let row = sqlx::query("SELECT * FROM workspace_operations WHERE id = ?")
            .bind(id.to_string())
            .fetch_one(&mut *tx)
            .await?;
        let shown = operation_value(&row)?;
        tx.commit().await?;
        Ok(shown)
    }

    /// The open tasks this agent, or one that reports to it, has in the
    /// workspace. One that names no workspace is worked on in the primary one
    /// of its project.
    pub async fn open_workspace_tasks(
        &self,
        company_id: Uuid,
        workspace_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<Uuid>> {
        // UNION stops at agents that report to each other in a circle.
        let ids: Vec<String> = sqlx::query_scalar(
            "WITH RECURSIVE team (id) AS ( \
               SELECT id FROM agents WHERE id = ? AND company_id = ? \
               UNION SELECT a.id FROM agents a JOIN team t ON a.reports_to = t.id \
                 WHERE a.company_id = ? AND a.status <> 'terminated') \
             SELECT i.id FROM issues i JOIN project_workspaces w ON w.id = ? \
               AND (i.project_workspace_id = w.id OR (i.project_workspace_id IS NULL \
                 AND i.project_id = w.project_id AND w.is_primary <> 0)) \
             WHERE i.company_id = ? AND i.assignee_agent_id IN (SELECT id FROM team) \
               AND i.hidden_at IS NULL \
               AND i.status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked') \
             ORDER BY i.updated_at DESC, i.id",
        )
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(workspace_id.to_string())
        .bind(company_id.to_string())
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| super::parse_uuid("id", id)).collect()
    }
}
