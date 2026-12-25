//! Which other tasks a task has to wait for, and stopping the run of a task
//! that is taken from it.

use std::collections::BTreeSet;

use paperclip_domain::now;
use uuid::Uuid;

pub use super::tree_control::TaskStop;
use super::{Store, StoreError, StoreResult, fmt_time, new_id, parse_uuid, text, tree_control};

/// Refuse a list by which a task would wait for itself in the end.
pub(super) async fn refuse_circle_on(
    conn: &mut sqlx::AnyConnection,
    company: Uuid,
    task: Uuid,
    blockers: &[Uuid],
) -> StoreResult<()> {
    if blockers.contains(&task) {
        return Err(StoreError::Conflict(
            "an issue cannot block itself".to_owned(),
        ));
    }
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

    /// Have a task wait for these and no others, each of them of the same
    /// company. Those it waited for already stay as they are.
    pub async fn set_blockers(
        &self,
        company: Uuid,
        task: Uuid,
        blockers: &[Uuid],
        by: (Option<Uuid>, Option<&str>),
    ) -> StoreResult<()> {
        let mut tx = self.begin_tree_write(company).await?;
        for one in blockers.iter().chain([&task]) {
            Self::validate_same_company_ref_tx(
                &mut tx,
                "issues",
                "blocked-by issue",
                Some(*one),
                company,
            )
            .await?;
        }
        refuse_circle_on(&mut tx, company, task, blockers).await?;
        let stamp = fmt_time(now());
        let before = blockers_on(&mut tx, company, task).await?;
        for gone in before.iter().filter(|id| !blockers.contains(id)) {
            sqlx::query(
                "DELETE FROM issue_relations WHERE company_id = ? AND issue_id = ? \
                 AND related_issue_id = ? AND type = 'blocks'",
            )
            .bind(company.to_string())
            .bind(gone.to_string())
            .bind(task.to_string())
            .execute(&mut *tx)
            .await?;
        }
        for new in blockers.iter().filter(|id| !before.contains(id)) {
            add_blocker_on(&mut tx, company, (*new, task), by, &stamp).await?;
        }
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ? AND company_id = ?")
            .bind(&stamp)
            .bind(task.to_string())
            .bind(company.to_string())
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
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
