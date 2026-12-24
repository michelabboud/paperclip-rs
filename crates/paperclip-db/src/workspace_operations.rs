//! What the server did in a workspace (P12 S2; TS
//! `services/workspace-operations.ts`): one row per command, from its start
//! to its end.

use std::time::Duration;

use serde_json::{Value, json};
use sqlx::Row;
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
    pub async fn start_workspace_job(&self, job: &NewWorkspaceJob) -> StoreResult<Option<Uuid>> {
        let mut tx = self.begin_write().await?;
        let at = now();
        let stamp = fmt_time(at);
        // A server that stopped in the middle left its command as running.
        sqlx::query(
            "UPDATE workspace_operations SET status = 'failed', finished_at = ?, updated_at = ?, \
             stderr_excerpt = 'The server stopped before this command ended.' \
             WHERE project_workspace_id = ? AND status = 'running' AND updated_at < ?",
        )
        .bind(&stamp)
        .bind(&stamp)
        .bind(job.workspace_id.to_string())
        .bind(fmt_time(at - ABANDONED_AFTER))
        .execute(&mut *tx)
        .await?;
        let running: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM workspace_operations \
             WHERE project_workspace_id = ? AND status = 'running'",
        )
        .bind(job.workspace_id.to_string())
        .fetch_one(&mut *tx)
        .await?;
        if running > 0 {
            return Ok(None);
        }
        let id = new_id();
        let made = sqlx::query(
            "INSERT INTO workspace_operations (id, company_id, project_workspace_id, phase, \
             command, cwd, status, metadata, started_at, created_at, updated_at) \
             SELECT ?, company_id, id, 'workspace_provision', ?, ?, 'running', ?, ?, ?, ? \
             FROM project_workspaces WHERE id = ? AND project_id = ? AND company_id = ?",
        )
        .bind(id.to_string())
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
        Ok(Some(id))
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

    /// The open tasks whose work happens in this workspace, each with
    /// whether it is on this agent or on one that reports to it.
    pub async fn open_workspace_tasks(
        &self,
        company_id: Uuid,
        workspace_id: Uuid,
        agent_id: Uuid,
    ) -> StoreResult<Vec<(Uuid, bool)>> {
        // UNION stops at agents that report to each other in a circle.
        let rows = sqlx::query(
            "WITH RECURSIVE team (id) AS ( \
               SELECT id FROM agents WHERE id = ? AND company_id = ? \
               UNION SELECT a.id FROM agents a JOIN team t ON a.reports_to = t.id \
                 WHERE a.company_id = ? AND a.status <> 'terminated') \
             SELECT i.id, CASE WHEN i.assignee_agent_id IN (SELECT id FROM team) \
               THEN 1 ELSE 0 END AS own \
             FROM issues i WHERE i.company_id = ? AND i.project_workspace_id = ? \
               AND i.hidden_at IS NULL \
               AND i.status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked')",
        )
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(company_id.to_string())
        .bind(workspace_id.to_string())
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let id = super::parse_uuid("id", &text(row, "id")?)?;
                Ok((id, row.try_get::<i64, _>("own")? != 0))
            })
            .collect()
    }
}
