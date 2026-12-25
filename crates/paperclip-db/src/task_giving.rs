//! What agents do to tasks that are not theirs, and for how long they go on
//! among themselves.

use paperclip_domain::AgentStatus;
use uuid::Uuid;

use super::{Store, StoreResult, identity_stampable, opt_text};

/// Who a task belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPeople {
    /// Whose task it is: the person its runs speak for.
    pub responsible: Option<String>,
    pub creator: Option<String>,
}

/// What a run did to other tasks than the one it is for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reach {
    /// Changes of and comments on tasks it did not make itself.
    pub changes: i64,
    pub created: i64,
}

impl Store {
    pub async fn task_people(&self, company: Uuid, task: Uuid) -> StoreResult<TaskPeople> {
        let row = sqlx::query(
            "SELECT responsible_user_id, created_by_user_id FROM issues \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(TaskPeople::default());
        };
        let person = |id: Option<String>| id.filter(|id| identity_stampable(id));
        Ok(TaskPeople {
            responsible: person(opt_text(&row, "responsible_user_id")?),
            creator: person(opt_text(&row, "created_by_user_id")?),
        })
    }

    /// An agent of this company that can be given work, as `Err` why not.
    pub async fn can_be_given_work(
        &self,
        company: Uuid,
        agent: Uuid,
    ) -> StoreResult<Result<(), &'static str>> {
        let status: Option<String> =
            sqlx::query_scalar("SELECT status FROM agents WHERE company_id = ? AND id = ?")
                .bind(company.to_string())
                .bind(agent.to_string())
                .fetch_optional(self.pool())
                .await?;
        let is =
            |status: &Option<String>, other: AgentStatus| status.as_deref() == Some(other.as_str());
        Ok(match status {
            None => Err("assigneeAgentId not found"),
            status if is(&status, AgentStatus::PendingApproval) => {
                Err("Cannot assign work to pending approval agents")
            }
            status if is(&status, AgentStatus::Terminated) => {
                Err("Cannot assign work to terminated agents")
            }
            Some(_) => Ok(()),
        })
    }

    /// As the feed has it, where each of these is filed.
    /// Which tasks are its own is not taken from there, as agents can file
    /// entries themselves.
    pub async fn reach_of_run(&self, company: Uuid, run: Uuid) -> StoreResult<Reach> {
        const FILED: &str = "FROM activity_log a WHERE a.company_id = ? AND a.run_id = ? \
             AND a.entity_type = 'issue' AND a.action IN";
        const MADE: &str = "('issue.created', 'issue.child_created')";
        let changes = format!(
            "SELECT COUNT(*) {FILED} ('issue.updated', 'issue.comment_added', \
               'issue.blockers_updated') \
             AND a.entity_id <> COALESCE((SELECT r.issue_id FROM heartbeat_runs r \
               WHERE r.id = a.run_id), '') \
             AND NOT EXISTS (SELECT 1 FROM issues made JOIN heartbeat_runs r ON r.id = a.run_id \
               WHERE made.id = a.entity_id AND made.created_by_agent_id = r.agent_id \
               AND made.created_at >= COALESCE(r.started_at, r.created_at))"
        );
        let mut counts = [0i64; 2];
        let created = format!("SELECT COUNT(*) {FILED} {MADE}");
        for (count, sql) in counts.iter_mut().zip([changes, created]) {
            *count = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(company.to_string())
                .bind(run.to_string())
                .fetch_one(self.pool())
                .await?;
        }
        let [changes, created] = counts;
        Ok(Reach { changes, created })
    }

    /// How many runs a task had since a person last did something about it.
    pub async fn runs_without_a_person(&self, company: Uuid, task: Uuid) -> StoreResult<i64> {
        let runs = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs r WHERE r.company_id = ? AND r.issue_id = ? \
             AND r.created_at > COALESCE((SELECT MAX(a.created_at) FROM activity_log a \
               WHERE a.company_id = r.company_id AND a.entity_type = 'issue' \
                 AND a.entity_id = r.issue_id AND a.actor_type = 'user'), '')",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(runs)
    }
}
