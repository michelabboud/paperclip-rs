//! What a change of one task means for others: which tasks it frees, and
//! whether it was the last part of the task above it.

use sha2::{Digest, Sha256};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::tree_control::{TaskNews, news_of_task};
use super::{Store, StoreResult, fmt_time, now, parse_uuid, text};
use paperclip_domain::{Issue, IssueStatus};
use time::OffsetDateTime;

/// A task of an agent that nothing blocks any more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreedTask {
    pub id: Uuid,
    pub agent: Uuid,
    /// What it had to wait for, all of it done.
    pub blockers: Vec<Uuid>,
    /// When the last of them was done.
    since: String,
}

impl FreedTask {
    /// The same for as long as the same tasks are done, so that two that
    /// end at once wake its agent once. Another one after it was blocked
    /// again, for which `blocked_at` says when.
    pub fn key(&self, blocked_at: Option<&str>) -> String {
        let since = [self.since.as_str(), blocked_at.unwrap_or_default()];
        let digest = digest(&self.blockers, since);
        format!("issue_blockers_resolved:{}:{digest}", self.id)
    }
}

fn digest(tasks: &[Uuid], since: [&str; 2]) -> String {
    let mut digest = Sha256::new();
    for task in tasks {
        digest.update(task.as_bytes());
    }
    for at in since {
        digest.update(at.as_bytes());
    }
    let digest = digest.finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The parts of a task, all of them closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClosedParts {
    /// Who works on the task they are parts of.
    pub agent: Uuid,
    pub parts: Vec<Uuid>,
    /// When the last of them was closed.
    since: String,
}

impl ClosedParts {
    /// The same until one of them is opened again, for `task` above them.
    pub fn key(&self, task: Uuid) -> String {
        let digest = digest(&self.parts, [self.since.as_str(), ""]);
        format!("issue_children_completed:{task}:{digest}")
    }
}

/// Tasks of agents that wait for others, all of which are done. A cancelled
/// one leaves them waiting: somebody has to say what happens instead.
const FREED: &str = "SELECT i.id AS id, i.assignee_agent_id AS agent FROM issues i \
     WHERE i.company_id = ? AND i.assignee_agent_id IS NOT NULL \
       AND i.conversation_agent_id IS NULL AND i.status NOT IN ('backlog', 'done', 'cancelled') \
       AND EXISTS (SELECT 1 FROM issue_relations r WHERE r.company_id = i.company_id \
         AND r.type = 'blocks' AND r.related_issue_id = i.id) \
       AND NOT EXISTS (SELECT 1 FROM issue_relations r \
         JOIN issues b ON b.id = r.issue_id AND b.company_id = r.company_id \
         WHERE r.company_id = i.company_id AND r.type = 'blocks' \
           AND r.related_issue_id = i.id AND b.status <> 'done')";

pub(super) async fn waits_on(
    conn: &mut AnyConnection,
    company: Uuid,
    task: Uuid,
) -> StoreResult<bool> {
    let open: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM issue_relations r \
         JOIN issues b ON b.id = r.issue_id AND b.company_id = r.company_id \
         WHERE r.company_id = ? AND r.type = 'blocks' AND r.related_issue_id = ? \
           AND b.status <> 'done'",
    )
    .bind(company.to_string())
    .bind(task.to_string())
    .fetch_one(conn)
    .await?;
    Ok(open > 0)
}

/// Show that a run has begun on a task, which was `before` until it was
/// checked out. An answer takes a task out of review. It does not take up one
/// that somebody has set aside, and what is said there leaves it in review.
pub(super) async fn begin_on(
    conn: &mut AnyConnection,
    before: &Issue,
    news: TaskNews,
    stamp: &str,
) -> StoreResult<()> {
    let begins = match before.status {
        IssueStatus::Todo => true,
        IssueStatus::Backlog | IssueStatus::Blocked => news != TaskNews::Answer,
        IssueStatus::InReview => news == TaskNews::Answer,
        _ => false,
    };
    // A talk goes on for as long as somebody talks.
    let is_talk = before.conversation_agent_id.is_some();
    if !begins || is_talk || waits_on(conn, before.company_id, before.id).await? {
        return Ok(());
    }
    sqlx::query(
        "UPDATE issues SET status = 'in_progress', updated_at = ? WHERE id = ? AND status = ?",
    )
    .bind(stamp)
    .bind(before.id.to_string())
    .bind(before.status.as_str())
    .execute(conn)
    .await?;
    Ok(())
}

impl Store {
    /// Whether a task waits for another that is not done.
    pub async fn waits_for_tasks(&self, company: Uuid, task: Uuid) -> StoreResult<bool> {
        let mut conn = self.pool().acquire().await?;
        waits_on(&mut conn, company, task).await
    }

    /// Whether a run is at work on a task, also one that let go of it and is
    /// about to end. `except` is the one that asks.
    pub async fn is_worked_on(
        &self,
        company: Uuid,
        task: Uuid,
        except: Option<Uuid>,
    ) -> StoreResult<bool> {
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues i JOIN heartbeat_runs r ON r.company_id = i.company_id \
               AND r.id IN (i.checkout_run_id, i.execution_run_id, \
                            i.tree_released_execution_run_id) \
             WHERE i.company_id = ? AND i.id = ? AND r.status = 'running' AND r.id <> ?",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .bind(except.map(|run| run.to_string()).unwrap_or_default())
        .fetch_one(self.pool())
        .await?;
        Ok(count > 0)
    }

    /// The tasks that waited for this one and now for no other.
    pub async fn tasks_freed_by(&self, company: Uuid, done: Uuid) -> StoreResult<Vec<FreedTask>> {
        let sql = format!(
            "{FREED} AND EXISTS (SELECT 1 FROM issue_relations r \
               WHERE r.company_id = i.company_id AND r.type = 'blocks' \
                 AND r.related_issue_id = i.id AND r.issue_id = ?) ORDER BY i.id"
        );
        self.freed(company, sql, done).await
    }

    /// This task, if it has waited for others and all of them are done.
    pub async fn freed_task(&self, company: Uuid, task: Uuid) -> StoreResult<Option<FreedTask>> {
        let sql = format!("{FREED} AND i.id = ?");
        Ok(self.freed(company, sql, task).await?.pop())
    }

    async fn freed(&self, company: Uuid, sql: String, id: Uuid) -> StoreResult<Vec<FreedTask>> {
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(id.to_string())
            .fetch_all(self.pool())
            .await?;
        let mut freed = Vec::with_capacity(rows.len());
        for row in &rows {
            let task = text(row, "id")?;
            let done = sqlx::query(
                "SELECT b.id AS id, COALESCE(b.completed_at, '') AS at FROM issue_relations r \
                 JOIN issues b ON b.id = r.issue_id AND b.company_id = r.company_id \
                 WHERE r.company_id = ? AND r.type = 'blocks' AND r.related_issue_id = ? \
                 ORDER BY b.id",
            )
            .bind(company.to_string())
            .bind(&task)
            .fetch_all(self.pool())
            .await?;
            let (mut blockers, mut since) = (Vec::new(), String::new());
            for row in &done {
                blockers.push(parse_uuid("id", &text(row, "id")?)?);
                since = since.max(text(row, "at")?);
            }
            blockers.dedup();
            freed.push(FreedTask {
                id: parse_uuid("id", &task)?,
                agent: parse_uuid("assignee_agent_id", &text(row, "agent")?)?,
                blockers,
                since,
            });
        }
        Ok(freed)
    }

    /// The parts of a task that an agent works on, once none is open. What a
    /// watchdog looks at it in is none.
    pub async fn closed_parts(
        &self,
        company: Uuid,
        task: Uuid,
    ) -> StoreResult<Option<ClosedParts>> {
        let agent: Option<String> = sqlx::query_scalar(
            "SELECT assignee_agent_id FROM issues WHERE company_id = ? AND id = ? \
             AND assignee_agent_id IS NOT NULL AND conversation_agent_id IS NULL \
             AND status NOT IN ('backlog', 'done', 'cancelled')",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(agent) = agent else {
            return Ok(None);
        };
        let rows = sqlx::query(
            "SELECT id, status, COALESCE(completed_at, cancelled_at, '') AS at FROM issues \
             WHERE company_id = ? AND parent_id = ? \
             AND COALESCE(origin_kind, '') <> 'task_watchdog' ORDER BY issue_number, id",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_all(self.pool())
        .await?;
        let (mut parts, mut since) = (Vec::with_capacity(rows.len()), String::new());
        for row in &rows {
            if !["done", "cancelled"].contains(&text(row, "status")?.as_str()) {
                return Ok(None);
            }
            parts.push(parse_uuid("id", &text(row, "id")?)?);
            since = since.max(text(row, "at")?);
        }
        let agent = parse_uuid("assignee_agent_id", &agent)?;
        Ok((!parts.is_empty()).then_some(ClosedParts {
            agent,
            parts,
            since,
        }))
    }

    /// Whether a run of an agent for this task has not begun, and will see the
    /// task as it is by then. One that waits only because the task was given
    /// does not begin while that is set aside.
    pub async fn is_run_awaited(
        &self,
        company: Uuid,
        agent: Uuid,
        task: Uuid,
    ) -> StoreResult<bool> {
        let waiting: Vec<(String, String)> = sqlx::query_as(
            "SELECT r.id, i.status FROM heartbeat_runs r JOIN issues i ON i.id = r.issue_id \
             WHERE r.company_id = ? AND r.agent_id = ? AND r.issue_id = ? \
             AND r.status = 'queued' ORDER BY r.created_at, r.id",
        )
        .bind(company.to_string())
        .bind(agent.to_string())
        .bind(task.to_string())
        .fetch_all(self.pool())
        .await?;
        for (run, status) in waiting {
            if status != IssueStatus::Backlog.as_str() {
                return Ok(true);
            }
            let mut conn = self.pool().acquire().await?;
            if news_of_task(&mut conn, parse_uuid("id", &run)?).await? != TaskNews::Given {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// What others said on a task that no run of this agent was told, the oldest
    /// first with when: at most so many of the newest, and how many there are.
    /// What still waits for a run of its own is not among them, as who said it
    /// can still change it or take it back.
    pub async fn comments_not_told(
        &self,
        (company, task): (Uuid, Uuid),
        agent: Uuid,
        run: Uuid,
        most: i64,
    ) -> StoreResult<(Vec<(String, Uuid)>, i64)> {
        // Also what waited while others were told, for a run that then never
        // got to it.
        const NEW: &str = "FROM issue_comments c WHERE c.company_id = ? AND c.issue_id = ? \
             AND c.deleted_at IS NULL AND COALESCE(c.author_agent_id, '') <> ? \
             AND (c.created_at >= ? OR EXISTS (SELECT 1 FROM queued_comments q \
               JOIN agent_wakeup_requests w ON w.id = q.queue_id \
               JOIN heartbeat_runs r ON r.id = w.run_id \
               WHERE q.comment_id = c.id AND r.agent_id = ? AND r.id <> ? \
                 AND r.told_at IS NULL AND r.finished_at > ?)) \
             AND NOT EXISTS (SELECT 1 FROM queued_comments q \
               JOIN agent_wakeup_requests w ON w.id = q.queue_id \
               WHERE q.comment_id = c.id AND w.status IN ('queued', 'deferred_issue_execution'))";
        let (agent, run) = (agent.to_string(), run.to_string());
        let (company, task) = (company.to_string(), task.to_string());
        let told: Option<String> = sqlx::query_scalar(
            "SELECT MAX(told_at) FROM heartbeat_runs \
             WHERE company_id = ? AND issue_id = ? AND agent_id = ? AND id <> ?",
        )
        .bind(&company)
        .bind(&task)
        .bind(&agent)
        .bind(&run)
        .fetch_one(self.pool())
        .await?;
        let told = told.unwrap_or_default();
        let all: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) {NEW}")))
            .bind(&company)
            .bind(&task)
            .bind(&agent)
            .bind(&told)
            .bind(&agent)
            .bind(&run)
            .bind(&told)
            .fetch_one(self.pool())
            .await?;
        let sql = format!(
            "SELECT c.id, c.created_at {NEW} ORDER BY c.created_at DESC, c.id DESC LIMIT ?"
        );
        let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(&company)
            .bind(&task)
            .bind(&agent)
            .bind(&told)
            .bind(&agent)
            .bind(&run)
            .bind(&told)
            .bind(most)
            .fetch_all(self.pool())
            .await?;
        let mut found = Vec::with_capacity(rows.len());
        for row in rows.iter().rev() {
            found.push((
                text(row, "created_at")?,
                parse_uuid("id", &text(row, "id")?)?,
            ));
        }
        Ok((found, all))
    }

    /// The program of a run got the whole prompt, with what was said up to then.
    pub async fn note_told(&self, run: Uuid, at: OffsetDateTime) -> StoreResult<()> {
        sqlx::query("UPDATE heartbeat_runs SET told_at = ? WHERE id = ?")
            .bind(fmt_time(at))
            .bind(run.to_string())
            .execute(self.pool())
            .await?;
        Ok(())
    }

    /// Put a task that was closed or blocked back to work, unless somebody
    /// changed that in the meantime.
    pub async fn take_up_again(
        &self,
        company: Uuid,
        task: Uuid,
        from: IssueStatus,
    ) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE issues SET status = 'todo', completed_at = NULL, cancelled_at = NULL, \
             updated_at = ? WHERE company_id = ? AND id = ? AND status = ?",
        )
        .bind(fmt_time(now()))
        .bind(company.to_string())
        .bind(task.to_string())
        .bind(from.as_str())
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }
}
