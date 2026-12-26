//! Which other tasks a task has to wait for, and stopping the run of a task
//! that is taken from it.

use std::collections::BTreeSet;

use paperclip_domain::now;
use uuid::Uuid;

pub use super::tree_control::TaskStop;
use super::{Store, StoreError, StoreResult, fmt_time, new_id, parse_uuid, text, tree_control};

pub(super) fn refuse_itself(task: Uuid, blockers: &[Uuid]) -> StoreResult<()> {
    if blockers.contains(&task) {
        return Err(StoreError::Conflict(
            "an issue cannot block itself".to_owned(),
        ));
    }
    Ok(())
}

/// Refuse a list by which a task would wait for itself in the end.
pub(super) async fn refuse_circle_on(
    conn: &mut sqlx::AnyConnection,
    company: Uuid,
    task: Uuid,
    blockers: &[Uuid],
) -> StoreResult<()> {
    refuse_itself(task, blockers)?;
    let mut seen = BTreeSet::new();
    let mut open = blockers.to_vec();
    while let Some(current) = open.pop() {
        if current == task {
            return Err(StoreError::Conflict(
                "blocked-by relations would create a cycle".to_owned(),
            ));
        }
        if seen.insert(current) {
            open.extend(blockers_on(conn, company, current).await?);
        }
    }
    Ok(())
}

async fn blockers_on(
    conn: &mut sqlx::AnyConnection,
    company: Uuid,
    task: Uuid,
) -> StoreResult<Vec<Uuid>> {
    let rows = sqlx::query(
        "SELECT issue_id FROM issue_relations WHERE company_id = ? AND related_issue_id = ? \
         AND type = 'blocks' ORDER BY created_at, id",
    )
    .bind(company.to_string())
    .bind(task.to_string())
    .fetch_all(conn)
    .await?;
    rows.iter()
        .map(|row| parse_uuid("issue_id", &text(row, "issue_id")?))
        .collect()
}

pub(super) async fn add_blocker_on(
    conn: &mut sqlx::AnyConnection,
    company: Uuid,
    (blocker, task): (Uuid, Uuid),
    (agent, person): (Option<Uuid>, Option<&str>),
    stamp: &str,
) -> StoreResult<()> {
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
         created_by_agent_id, created_by_user_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'blocks', ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(blocker.to_string())
    .bind(task.to_string())
    .bind(agent.map(|id| id.to_string()))
    .bind(person)
    .bind(stamp)
    .bind(stamp)
    .execute(conn)
    .await?;
    Ok(())
}

impl Store {
    /// The tasks a task waits for, done or not.
    pub async fn blockers_of(&self, company: Uuid, task: Uuid) -> StoreResult<Vec<Uuid>> {
        let mut conn = self.pool().acquire().await?;
        blockers_on(&mut conn, company, task).await
    }

    /// Whether any of these tasks is not done yet.
    pub async fn is_any_open(&self, company: Uuid, tasks: &[Uuid]) -> StoreResult<bool> {
        for task in tasks {
            let status: Option<String> =
                sqlx::query_scalar("SELECT status FROM issues WHERE company_id = ? AND id = ?")
                    .bind(company.to_string())
                    .bind(task.to_string())
                    .fetch_optional(self.pool())
                    .await?;
            if status.is_some_and(|status| status != "done") {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether somebody is still to do one of these.
    pub async fn is_any_to_do(&self, company: Uuid, tasks: &[Uuid]) -> StoreResult<bool> {
        for task in tasks {
            let left: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM issues WHERE company_id = ? AND id = ? \
                 AND status NOT IN ('done', 'cancelled')",
            )
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_one(self.pool())
            .await?;
            if left > 0 {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether a task can wait for these, before anything is saved.
    pub async fn check_blockers(
        &self,
        company: Uuid,
        task: Uuid,
        added: &[Uuid],
    ) -> StoreResult<()> {
        let mut conn = self.pool().acquire().await?;
        refuse_circle_on(&mut conn, company, task, added).await
    }

    /// Have a task wait for some more tasks of its company and no longer for
    /// some others. What is there or gone already stays so.
    pub async fn change_blockers(
        &self,
        company: Uuid,
        task: Uuid,
        (added, removed): (&[Uuid], &[Uuid]),
        by: (Option<Uuid>, Option<&str>),
    ) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(company).await?;
        Self::change_blockers_on(&mut tx, (company, task), (added, removed), by).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(super) async fn change_blockers_on(
        conn: &mut sqlx::AnyConnection,
        (company, task): (Uuid, Uuid),
        (added, removed): (&[Uuid], &[Uuid]),
        by: (Option<Uuid>, Option<&str>),
    ) -> StoreResult<()> {
        for one in added.iter().chain([&task]) {
            let label = "blocked-by issue";
            Self::validate_same_company_ref_tx(conn, "issues", label, Some(*one), company).await?;
        }
        refuse_circle_on(conn, company, task, added).await?;
        let stamp = fmt_time(now());
        for gone in removed {
            sqlx::query(
                "DELETE FROM issue_relations WHERE company_id = ? AND issue_id = ? \
                 AND related_issue_id = ? AND type = 'blocks'",
            )
            .bind(company.to_string())
            .bind(gone.to_string())
            .bind(task.to_string())
            .execute(&mut *conn)
            .await?;
        }
        let there = blockers_on(conn, company, task).await?;
        for new in added.iter().filter(|id| !there.contains(id)) {
            add_blocker_on(conn, company, (*new, task), by, &stamp).await?;
        }
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
            .bind(&stamp)
            .bind(task.to_string())
            .bind(company.to_string())
            .execute(conn)
            .await?;
        Ok(())
    }

    /// Stop the run that works on a task, but not `except`. The caller tells
    /// its program.
    pub async fn stop_run_of_task(
        &self,
        company: Uuid,
        task: Uuid,
        agent: Option<Uuid>,
        except: Option<Uuid>,
        why: TaskStop,
    ) -> StoreResult<Option<Uuid>> {
        let mut tx = self.begin_tree_write(company).await?;
        let issue = Self::get_issue_on(&mut *tx, task).await?;
        if issue.company_id != company {
            return Err(StoreError::NotFound(format!("issue {task}")));
        }
        let who = (agent, except);
        let stamp = fmt_time(now());
        let stopped =
            tree_control::interrupt_running_issue(&mut tx, &issue, who, why, &stamp).await?;
        tx.commit().await?;
        Ok(stopped)
    }
}
