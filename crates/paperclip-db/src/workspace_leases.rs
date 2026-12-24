//! For whose work agents control the services of a working copy (W2-40 E4b;
//! TS `services/workspace-runtime-leases.ts`). People are not bound by it.

use std::time::Duration;

use sqlx::AnyConnection;
use uuid::Uuid;

use super::workspace_operations::WorkspaceControl;
use super::{StoreError, StoreResult, fmt_time, new_id, now};

/// After so long without an action another task may take over, also while the
/// work of the one before goes on.
const LEASE: Duration = Duration::from_secs(30 * 60);
const HELD: &str = "The work on another task controls the services of this workspace at the \
     moment. Do not try again at once: wait until that task is done, or half an hour after its \
     last action.";

/// Whether the task or run that holds it is over. An agent alone is never.
async fn is_over(conn: &mut AnyConnection, company_id: Uuid, owner: &str) -> StoreResult<bool> {
    let (sql, id) = if let Some(id) = owner.strip_prefix("issue:") {
        let open = "SELECT COUNT(*) FROM issues WHERE id = ? AND company_id = ? \
             AND hidden_at IS NULL \
             AND status IN ('backlog', 'todo', 'in_progress', 'in_review', 'blocked')";
        (open, id)
    } else if let Some(id) = owner.strip_prefix("run:") {
        let open = "SELECT COUNT(*) FROM heartbeat_runs WHERE id = ? AND company_id = ? \
             AND status NOT IN ('succeeded', 'interrupted', 'failed', 'cancelled', 'timed_out')";
        (open, id)
    } else {
        return Ok(false);
    };
    let open: i64 = sqlx::query_scalar(sql)
        .bind(id.to_owned())
        .bind(company_id.to_string())
        .fetch_one(&mut *conn)
        .await?;
    Ok(open == 0)
}

/// Take the control, keep it, or take it over from one that is over.
pub(super) async fn claim_on(
    conn: &mut AnyConnection,
    company_id: Uuid,
    workspace_id: Uuid,
    control: &WorkspaceControl,
) -> StoreResult<()> {
    // The work the agent does it for, also when it is on another task than
    // the one the workspace is of.
    let of_run: Option<String> = sqlx::query_scalar(
        "SELECT issue_id FROM heartbeat_runs WHERE id = ? AND company_id = ? \
         AND issue_id IS NOT NULL",
    )
    .bind(control.run_id.map(|id| id.to_string()))
    .bind(company_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let issue_id = of_run.or(control.issue_id.map(|id| id.to_string()));
    // The task lasts longer than one run of it.
    let owner = match (&issue_id, control.run_id) {
        (Some(id), _) => format!("issue:{id}"),
        (None, Some(id)) => format!("run:{id}"),
        (None, None) => format!("agent:{}", control.agent_id),
    };
    let held: Option<(String, String)> = sqlx::query_as(
        "SELECT owner_key, expires_at FROM execution_workspace_runtime_leases \
         WHERE execution_workspace_id = ?",
    )
    .bind(workspace_id.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let stamp = fmt_time(now());
    if let Some((holder, expires)) = held
        && holder != owner
        && expires > stamp
        && !is_over(conn, company_id, &holder).await?
    {
        return Err(StoreError::Conflict(HELD.to_owned()));
    }
    sqlx::query(
        "INSERT INTO execution_workspace_runtime_leases (id, company_id, execution_workspace_id, \
         owner_key, owner_issue_id, owner_run_id, owner_agent_id, last_action, claimed_at, \
         renewed_at, expires_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
         ON CONFLICT (execution_workspace_id) DO UPDATE SET \
           claimed_at = CASE WHEN execution_workspace_runtime_leases.owner_key = \
             excluded.owner_key THEN execution_workspace_runtime_leases.claimed_at \
             ELSE excluded.claimed_at END, \
           owner_key = excluded.owner_key, owner_issue_id = excluded.owner_issue_id, \
           owner_run_id = excluded.owner_run_id, owner_agent_id = excluded.owner_agent_id, \
           last_action = excluded.last_action, renewed_at = excluded.renewed_at, \
           expires_at = excluded.expires_at, updated_at = excluded.updated_at",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(workspace_id.to_string())
    .bind(&owner)
    .bind(issue_id)
    .bind(control.run_id.map(|id| id.to_string()))
    .bind(control.agent_id.to_string())
    .bind(control.action.clone())
    .bind(&stamp)
    .bind(&stamp)
    .bind(fmt_time(now() + LEASE))
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    Ok(())
}

/// Nobody controls it any more, as it is closed.
pub(super) async fn release_on(conn: &mut AnyConnection, workspace_id: Uuid) -> StoreResult<()> {
    sqlx::query("DELETE FROM execution_workspace_runtime_leases WHERE execution_workspace_id = ?")
        .bind(workspace_id.to_string())
        .execute(&mut *conn)
        .await?;
    Ok(())
}
