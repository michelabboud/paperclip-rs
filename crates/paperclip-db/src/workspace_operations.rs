//! What the server did in a workspace (P12 S2; TS
//! `services/workspace-operations.ts`): one row per command, from its start
//! to its end.

use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use uuid::Uuid;

use super::{
    Store, StoreError, StoreResult, fmt_time, new_id, now, opt_json, opt_text, p10_sha256_hex, text,
};

/// How often the server that runs a command says that it still does.
pub const OPERATION_BEAT: Duration = Duration::from_secs(10);
/// Without a word for so long, the server that ran it is gone.
const ABANDONED_AFTER: Duration = Duration::from_secs(60);
/// Characters of the output that are kept with the row itself.
const EXCERPT_CHARS: usize = 4096;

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

/// Whether a command runs in the workspace, and is not left behind.
pub(super) async fn runs_on(conn: &mut AnyConnection, workspace_id: Uuid) -> StoreResult<bool> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, updated_at FROM workspace_operations \
         WHERE project_workspace_id = ? AND status = 'running'",
    )
    .bind(workspace_id.to_string())
    .fetch_all(&mut *conn)
    .await?;
    let since = fmt_time(now() - ABANDONED_AFTER);
    let live = live();
    Ok(rows
        .iter()
        .any(|(id, seen)| *seen >= since || Uuid::parse_str(id).is_ok_and(|id| live.contains(&id))))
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
        if runs_on(&mut tx, job.workspace_id).await? {
            return Ok(None);
        }
        let stamp = fmt_time(now());
        // A server that stopped in the middle left its command as running.
        sqlx::query(
            "UPDATE workspace_operations SET status = 'failed', finished_at = ?, updated_at = ?, \
             stderr_excerpt = 'The server stopped before this command ended.' \
             WHERE project_workspace_id = ? AND status = 'running'",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(job.workspace_id.to_string())
        .execute(&mut *tx)
        .await?;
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
