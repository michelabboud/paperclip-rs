//! When the agent of a task looks again at something outside that the task
//! waits for, such as a build elsewhere (P41).

use std::time::Duration;

use paperclip_domain::{Issue, IssueStatus, new_id, now};
use serde_json::json;
use sqlx::Row;
use sqlx::any::AnyRow;
use time::OffsetDateTime;
use uuid::Uuid;

use super::{
    IssueCreator, NewIssue, Store, StoreResult, fmt_time, int, opt_text, opt_uuid, parse_time,
    parse_uuid, text,
};

/// Where a task comes from that is made when a monitor comes to its limit.
const RECOVERY: &str = "stranded_issue_recovery";
/// As many are looked at in one go.
const MOST_AT_ONCE: i64 = 50;
/// How long one that could not wake its agent waits, twice as long each time.
const FIRST_DELAY: Duration = Duration::from_secs(30);
const LONGEST_DELAY: Duration = Duration::from_secs(60 * 60);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewMonitor {
    pub notes: Option<String>,
    /// `assignee` or `board`.
    pub scheduled_by: String,
    /// The run that scheduled it, if an agent did in one.
    pub set_by_run: Option<Uuid>,
    pub kind: Option<String>,
    pub service_name: Option<String>,
    /// That something was said to find it there by. Not what, as that can be
    /// an address with a secret in it.
    pub has_external_ref: bool,
    pub timeout_at: Option<String>,
    pub max_attempts: Option<i64>,
    /// What happens once a limit is reached.
    pub recovery_policy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskMonitor {
    pub company: Uuid,
    pub task: Uuid,
    pub is_scheduled: bool,
    /// `scheduled`, `triggered` or `cleared`.
    pub status: String,
    pub next_check_at: Option<String>,
    pub what: NewMonitor,
    pub attempt_count: i64,
    pub last_triggered_at: Option<String>,
    pub cleared_at: Option<String>,
    pub clear_reason: Option<String>,
    deferred_count: i64,
}

impl TaskMonitor {
    /// Why it does not go on at `at`, if one of its limits is reached.
    pub fn limit_reached(&self, at: OffsetDateTime) -> StoreResult<Option<&'static str>> {
        if let Some(timeout) = &self.what.timeout_at
            && parse_time("timeout_at", timeout)? <= at
        {
            return Ok(Some("timeout_exceeded"));
        }
        let most = self.what.max_attempts;
        let is_done = most.is_some_and(|most| self.attempt_count >= most);
        Ok(is_done.then_some("max_attempts_exhausted"))
    }
}

/// How one that is scheduled ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorEnd<'a> {
    /// Its agent looks now.
    Triggered,
    Cleared(&'a str),
}

const COLUMNS: &str = "m.issue_id, m.company_id, m.status, m.next_check_at, m.deferred_count, \
     m.notes, m.scheduled_by, m.set_by_run_id, m.kind, m.service_name, m.has_external_ref, m.timeout_at, \
     m.max_attempts, m.recovery_policy, m.attempt_count, m.last_triggered_at, m.cleared_at, \
     m.clear_reason";

fn monitor(row: &AnyRow) -> StoreResult<TaskMonitor> {
    let status = text(row, "status")?;
    Ok(TaskMonitor {
        company: parse_uuid("company_id", &text(row, "company_id")?)?,
        task: parse_uuid("issue_id", &text(row, "issue_id")?)?,
        is_scheduled: status == "scheduled",
        status,
        next_check_at: opt_text(row, "next_check_at")?,
        what: NewMonitor {
            notes: opt_text(row, "notes")?,
            scheduled_by: text(row, "scheduled_by")?,
            set_by_run: opt_uuid(row, "set_by_run_id")?,
            kind: opt_text(row, "kind")?,
            service_name: opt_text(row, "service_name")?,
            has_external_ref: int(row, "has_external_ref")? != 0,
            timeout_at: opt_text(row, "timeout_at")?,
            max_attempts: row.try_get("max_attempts")?,
            recovery_policy: opt_text(row, "recovery_policy")?,
        },
        attempt_count: int(row, "attempt_count")?,
        last_triggered_at: opt_text(row, "last_triggered_at")?,
        cleared_at: opt_text(row, "cleared_at")?,
        clear_reason: opt_text(row, "clear_reason")?,
        deferred_count: int(row, "deferred_count")?,
    })
}

impl Store {
    pub async fn task_monitor(&self, task: Uuid) -> StoreResult<Option<TaskMonitor>> {
        let sql = format!("SELECT {COLUMNS} FROM task_monitors m WHERE m.issue_id = ?");
        let row = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(task.to_string())
            .fetch_optional(self.pool())
            .await?;
        row.as_ref().map(monitor).transpose()
    }

    /// Have the agent of a task look at `at`, in the place of what was
    /// scheduled before. How often it looked already stays.
    pub async fn schedule_monitor(
        &self,
        company: Uuid,
        task: Uuid,
        at: &str,
        what: &NewMonitor,
    ) -> StoreResult<()> {
        let mut tx = self.begin_write().await?;
        sqlx::query(
            "INSERT INTO task_monitors (issue_id, company_id, status, next_check_at, notes, \
               scheduled_by, set_by_run_id, kind, service_name, has_external_ref, timeout_at, \
               max_attempts, recovery_policy) \
               VALUES (?, ?, 'scheduled', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (issue_id) DO UPDATE SET status = excluded.status, \
               next_check_at = excluded.next_check_at, retry_at = NULL, deferred_count = 0, \
               notes = excluded.notes, scheduled_by = excluded.scheduled_by, \
               set_by_run_id = excluded.set_by_run_id, \
               kind = excluded.kind, service_name = excluded.service_name, \
               has_external_ref = excluded.has_external_ref, timeout_at = excluded.timeout_at, \
               max_attempts = excluded.max_attempts, recovery_policy = excluded.recovery_policy, \
               cleared_at = NULL, clear_reason = NULL",
        )
        .bind(task.to_string())
        .bind(company.to_string())
        .bind(at)
        .bind(what.notes.as_deref())
        .bind(&what.scheduled_by)
        .bind(what.set_by_run.map(|run| run.to_string()))
        .bind(what.kind.as_deref())
        .bind(what.service_name.as_deref())
        .bind(i64::from(what.has_external_ref))
        .bind(what.timeout_at.as_deref())
        .bind(what.max_attempts)
        .bind(what.recovery_policy.as_deref())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// End one that is scheduled for `next`. Not if somebody changed it since.
    pub async fn end_monitor(
        &self,
        task: Uuid,
        next: &str,
        end: MonitorEnd<'_>,
    ) -> StoreResult<bool> {
        let stamp = fmt_time(now());
        let (status, more, cleared, reason) = match end {
            MonitorEnd::Triggered => ("triggered", 1i64, None, None),
            MonitorEnd::Cleared(reason) => ("cleared", 0, Some(&stamp), Some(reason)),
        };
        let mut tx = self.begin_write().await?;
        let done = sqlx::query(
            "UPDATE task_monitors SET status = ?, next_check_at = NULL, retry_at = NULL, \
               deferred_count = 0, attempt_count = attempt_count + ?, \
               last_triggered_at = COALESCE(?, last_triggered_at), cleared_at = ?, \
               clear_reason = ? \
             WHERE issue_id = ? AND status = 'scheduled' AND next_check_at = ?",
        )
        .bind(status)
        .bind(more)
        .bind((more > 0).then_some(&stamp))
        .bind(cleared)
        .bind(reason)
        .bind(task.to_string())
        .bind(next)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(done.rows_affected() > 0)
    }

    /// Look at one later that could not wake its agent.
    pub async fn defer_monitor(&self, monitor: &TaskMonitor) -> StoreResult<()> {
        let doubled = u32::try_from(monitor.deferred_count.clamp(0, 16)).unwrap_or(16);
        let delay = FIRST_DELAY.saturating_mul(1 << doubled).min(LONGEST_DELAY);
        sqlx::query(
            "UPDATE task_monitors SET retry_at = ?, deferred_count = deferred_count + 1 \
             WHERE issue_id = ? AND status = 'scheduled' AND next_check_at = ?",
        )
        .bind(fmt_time(now() + delay))
        .bind(monitor.task.to_string())
        .bind(monitor.next_check_at.as_deref())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// Whether a task was made because a monitor came to its limit.
    pub async fn is_for_a_monitor(&self, task: Uuid) -> StoreResult<bool> {
        let made: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE id = ? AND origin_kind = ?")
                .bind(task.to_string())
                .bind(RECOVERY)
                .fetch_one(self.pool())
                .await?;
        Ok(made > 0)
    }

    /// The task in which an agent finds out what became of what `above` waited
    /// for: the one that is open, else `new`, below that one. `set_by` is the
    /// run that wanted it, which then has made one task more.
    pub async fn recovery_task(
        &self,
        above: &Issue,
        new: &NewIssue,
        set_by: Option<Uuid>,
    ) -> StoreResult<Uuid> {
        let (company, task) = (above.company_id, above.id.to_string());
        let mut tx = self.begin_tree_write(company).await?;
        let open: Option<String> = sqlx::query_scalar(
            "SELECT id FROM issues WHERE company_id = ? AND origin_kind = ? AND origin_id = ? \
             AND hidden_at IS NULL AND status NOT IN ('done', 'cancelled') \
             ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(RECOVERY)
        .bind(&task)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(open) = open {
            return parse_uuid("id", &open);
        }
        let id = new_id();
        let by = IssueCreator {
            status: Some(IssueStatus::Todo),
            ..IssueCreator::default()
        };
        Self::create_issue_in_tx(&mut tx, company, id, new, &by, None).await?;
        // It reads no more than the one above.
        sqlx::query(
            "UPDATE issues SET origin_kind = ?, origin_id = ?, reads_open_only = \
               (SELECT above.reads_open_only FROM issues above WHERE above.id = ?) WHERE id = ?",
        )
        .bind(RECOVERY)
        .bind(&task)
        .bind(&task)
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
        let details = json!({ "title": new.title, "parentId": task, "source": "issue.monitor" });
        self.log_activity_on(
            &mut tx,
            company,
            "system",
            "heartbeat_scheduler",
            "issue.created",
            "issue",
            &id.to_string(),
            None,
            set_by,
            &details,
        )
        .await?;
        tx.commit().await?;
        Ok(id)
    }

    /// Those whose time has come, the oldest first.
    pub async fn due_monitors(&self, at: OffsetDateTime) -> StoreResult<Vec<TaskMonitor>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM task_monitors m JOIN companies c ON c.id = m.company_id \
             WHERE m.next_check_at <= ? AND c.status = 'active' \
               AND (m.retry_at IS NULL OR m.retry_at <= ?) \
             ORDER BY m.next_check_at, m.issue_id LIMIT ?"
        );
        let at = fmt_time(at);
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&at)
            .bind(&at)
            .bind(MOST_AT_ONCE)
            .fetch_all(self.pool())
            .await?;
        rows.iter().map(monitor).collect()
    }
}
