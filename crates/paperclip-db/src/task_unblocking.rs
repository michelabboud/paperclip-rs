//! Who has to do what so that a blocked task can go on (P110, plan
//! `docs/plans/parity/p110-who-unblocks.md`; TS `issues.unblock_descriptor`).

use serde_json::Value;
use sqlx::AnyConnection;
use uuid::Uuid;

use paperclip_domain::{IssueStatus, now};

use super::task_claims::{Expected, refuse_other_on};
use super::{IssueCreator, Store, StoreError, StoreResult, fmt_time, json_text, text};

/// A blocked task that waits for somebody by name or for the board.
#[derive(Debug, Clone)]
pub struct WaitsForSomebody {
    pub task: String,
    /// `owner` and `action`.
    pub unblock: Value,
    pub since: String,
}

/// Save it, or that nobody is named, while the task is blocked. False when it
/// is not.
pub(crate) async fn save_unblock_on(
    conn: &mut AnyConnection,
    (company, task): (Uuid, Uuid),
    unblock: Option<&Value>,
) -> StoreResult<bool> {
    let done = sqlx::query(
        "UPDATE issues SET unblock_descriptor = ?, updated_at = ?, \
           status_version = status_version + 1 \
         WHERE id = ? AND company_id = ? AND status = 'blocked'",
    )
    .bind(unblock.map(Value::to_string))
    .bind(fmt_time(now()))
    .bind(task.to_string())
    .bind(company.to_string())
    .execute(conn)
    .await?;
    Ok(done.rows_affected() > 0)
}

impl Store {
    /// Say who has to unblock a blocked task. With `expected` it becomes
    /// blocked by this, if it still is so.
    pub async fn set_unblock(
        &self,
        (company, task): (Uuid, Uuid),
        expected: Option<&Expected>,
        unblock: Option<&Value>,
        by: &IssueCreator,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        if let Some(expected) = expected {
            refuse_other_on(&mut tx, task, expected, false).await?;
            let stamp = fmt_time(now());
            Self::write_issue_status(&mut *tx, task, IssueStatus::Blocked, None, &stamp).await?;
        }
        if unblock.is_some() {
            Self::doubt_if_untrusted_on(&mut tx, task, by).await?;
        }
        let done = save_unblock_on(&mut tx, (company, task), unblock).await?;
        if !done && unblock.is_some() {
            return Err(StoreError::Conflict(
                "The task is not blocked any more".to_owned(),
            ));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Whether a task waits for an answer to a card, or for an approval.
    pub async fn waits_for_an_answer(&self, company: Uuid, task: Uuid) -> StoreResult<bool> {
        let waits: i64 = sqlx::query_scalar(
            "SELECT CASE WHEN EXISTS (SELECT 1 FROM issue_thread_interactions q \
                 WHERE q.company_id = ? AND q.issue_id = ? AND q.status = 'pending' \
                   AND q.kind NOT IN ('suggest_routine', 'propose_responsibility_bar', \
                     'propose_automation', 'propose_dashboard_changes')) \
               OR EXISTS (SELECT 1 FROM issue_approvals l JOIN approvals a ON a.id = l.approval_id \
                 WHERE l.company_id = ? AND l.issue_id = ? AND a.status = 'pending') \
             THEN 1 ELSE 0 END",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(waits != 0)
    }

    /// The blocked tasks that say who has to unblock them. Who may read them is
    /// asked elsewhere.
    pub async fn tasks_waiting_for_somebody(
        &self,
        company: Uuid,
    ) -> StoreResult<Vec<WaitsForSomebody>> {
        let rows = sqlx::query(
            "SELECT id, unblock_descriptor, blocked_transition_at FROM issues \
             WHERE company_id = ? AND status = 'blocked' AND unblock_descriptor IS NOT NULL \
               AND blocked_transition_at IS NOT NULL",
        )
        .bind(company.to_string())
        .fetch_all(self.pool())
        .await?;
        let read = |row| {
            Ok(WaitsForSomebody {
                task: text(row, "id")?,
                unblock: json_text(row, "unblock_descriptor")?,
                since: text(row, "blocked_transition_at")?,
            })
        };
        rows.iter().map(read).collect()
    }
}
