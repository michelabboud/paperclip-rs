//! What agents do to tasks that are not theirs, and for how long they go on
//! among themselves.

use paperclip_domain::{AgentStatus, now};
use sqlx::AnyConnection;
use time::Duration;
use uuid::Uuid;

use super::standing_tasks::PERSONS_ACTS;
use super::{Store, StoreResult, fmt_time, identity_stampable, opt_text};

/// What the feed calls it when a task was made: alone, below another, or as a
/// post. All of them count where it matters how many an agent makes.
pub const TASK_MADE: [&str; 3] = [
    "issue.created",
    "issue.child_created",
    "channel.post_created",
];

/// The same as a list in SQL.
pub fn task_made_sql() -> String {
    format!("('{}')", TASK_MADE.join("', '"))
}

/// Who a task belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskPeople {
    /// Whose task it is: the person its runs speak for.
    pub responsible: Option<String>,
    pub creator: Option<String>,
}

/// What an agent did to other tasks than the one it works on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reach {
    /// Changes of and comments on tasks that it did not make itself.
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

    /// Whether runs of this task, or of a new one below it that `run` makes,
    /// would speak for nobody. Else they speak for whomever they find: the
    /// person of the run, of the task or of the one above, or somebody the
    /// company has.
    pub async fn is_nobodys(
        &self,
        company: Uuid,
        task: Option<Uuid>,
        run: Option<Uuid>,
    ) -> StoreResult<bool> {
        let id = |id: Option<Uuid>| id.map(|id| id.to_string()).unwrap_or_default();
        let company = company.to_string();
        let found: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT responsible_user_id FROM heartbeat_runs WHERE company_id = ? AND id = ? \
             UNION SELECT responsible_user_id FROM issues WHERE company_id = ? AND id = ? \
             UNION SELECT created_by_user_id FROM issues WHERE company_id = ? AND id = ? \
             UNION SELECT above.responsible_user_id FROM issues i \
               JOIN issues above ON above.id = i.parent_id WHERE i.company_id = ? AND i.id = ? \
             UNION SELECT default_responsible_user_id FROM companies WHERE id = ? \
             UNION SELECT principal_id FROM company_memberships WHERE company_id = ? \
               AND principal_type = 'user' AND status = 'active'",
        )
        .bind(&company)
        .bind(id(run))
        .bind(&company)
        .bind(id(task))
        .bind(&company)
        .bind(id(task))
        .bind(&company)
        .bind(id(task))
        .bind(&company)
        .bind(&company)
        .fetch_all(self.pool())
        .await?;
        Ok(!found.iter().flatten().any(|id| identity_stampable(id)))
    }

    /// What an agent did to others in this run. Without one, as with a key of
    /// its own, what it did so in the last hour.
    pub async fn reach_of(
        &self,
        company: Uuid,
        agent: Uuid,
        run: Option<Uuid>,
    ) -> StoreResult<Reach> {
        let mut conn = self.pool().acquire().await?;
        Self::reach_on(&mut conn, company, agent, run).await
    }

    /// The same, as it is in this write. A chat is never a task that an agent
    /// made for itself: somebody reads what is said there.
    pub(super) async fn reach_on(
        conn: &mut AnyConnection,
        company: Uuid,
        agent: Uuid,
        run: Option<Uuid>,
    ) -> StoreResult<Reach> {
        // As the feed has it, where each of these is filed. Which tasks are its
        // own is not taken from there, as agents can file entries themselves.
        const OTHERS: &str = "SELECT COUNT(*) FROM activity_log a \
             LEFT JOIN issues i ON i.id = a.entity_id \
             WHERE a.company_id = ? AND a.entity_type = 'issue' \
             AND a.action IN ('issue.updated', 'issue.comment_added', 'issue.blockers_updated', \
               'issue.kv_labels_updated', 'issue.handed_off', 'issue.completed') \
             AND JSON_EXTRACT(a.details, '$.onClaim') IS NULL";
        const MADE: &str = "SELECT COUNT(*) FROM activity_log a WHERE a.company_id = ? \
             AND a.entity_type = 'issue' AND a.action IN";
        let (whose, not_own) = match run {
            Some(_) => (
                "a.run_id = ?",
                "NOT EXISTS (SELECT 1 FROM heartbeat_runs r WHERE r.id = a.run_id \
                 AND (r.issue_id = a.entity_id OR (i.created_by_agent_id = r.agent_id \
                   AND i.conversation_agent_id IS NULL \
                   AND i.created_at >= COALESCE(r.started_at, r.created_at))))",
            ),
            None => (
                "a.run_id IS NULL AND a.agent_id = ? AND a.created_at > ?",
                "COALESCE(i.assignee_agent_id, '') <> a.agent_id \
                 AND COALESCE(i.created_by_agent_id, '') <> a.agent_id",
            ),
        };
        let who = run.unwrap_or(agent).to_string();
        let since = fmt_time(now() - Duration::hours(1));
        let mut counts = [0i64; 2];
        let sqls = [
            format!("{OTHERS} AND {whose} AND {not_own}"),
            format!("{MADE} {} AND {whose}", task_made_sql()),
        ];
        for (count, sql) in counts.iter_mut().zip(sqls) {
            let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
                .bind(company.to_string())
                .bind(&who);
            if run.is_none() {
                query = query.bind(&since);
            }
            *count = query.fetch_one(&mut *conn).await?;
        }
        let [changes, created] = counts;
        Ok(Reach { changes, created })
    }

    /// Whether an agent made that task, and since this run of it began. A chat
    /// is no task.
    pub async fn is_made_by(
        &self,
        task: Uuid,
        agent: Uuid,
        run: Option<Uuid>,
    ) -> StoreResult<bool> {
        let made: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues i LEFT JOIN heartbeat_runs r \
               ON r.id = ? AND r.agent_id = i.created_by_agent_id \
             WHERE i.id = ? AND i.created_by_agent_id = ? AND i.conversation_agent_id IS NULL \
               AND i.created_at >= COALESCE(r.started_at, r.created_at, '')",
        )
        .bind(run.map(|run| run.to_string()))
        .bind(task.to_string())
        .bind(agent.to_string())
        .fetch_one(self.pool())
        .await?;
        Ok(made > 0)
    }

    /// How many tasks agents made for others in the last hour that belong to
    /// this person, or to nobody.
    pub async fn made_for_others(&self, company: Uuid, person: Option<&str>) -> StoreResult<i64> {
        let made = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE company_id = ? AND created_at > ? \
             AND created_by_agent_id IS NOT NULL AND assignee_agent_id IS NOT NULL \
             AND assignee_agent_id <> created_by_agent_id \
             AND COALESCE(responsible_user_id, '') = ?",
        )
        .bind(company.to_string())
        .bind(fmt_time(now() - Duration::hours(1)))
        .bind(person.unwrap_or_default())
        .fetch_one(self.pool())
        .await?;
        Ok(made)
    }

    /// How many times agents handed work on up to this run, each time as a new
    /// task: from the last one that a person made or did something about.
    /// Counts no further than `most`.
    pub async fn handed_on(&self, company: Uuid, run: Uuid, most: i64) -> StoreResult<i64> {
        let mut run = run.to_string();
        let made = task_made_sql();
        for count in 0..most {
            // The entry of the server is the first one there is about a task.
            let above: Option<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT a.run_id FROM heartbeat_runs r JOIN activity_log a \
                   ON a.company_id = r.company_id AND a.entity_type = 'issue' \
                   AND a.entity_id = r.issue_id \
                 WHERE r.id = ? AND r.company_id = ? \
                   AND a.action IN {made} \
                   AND NOT EXISTS (SELECT 1 FROM activity_log p \
                     WHERE p.company_id = a.company_id AND p.entity_type = 'issue' \
                       AND p.entity_id = a.entity_id AND p.actor_type = 'user' \
                       AND p.action IN {PERSONS_ACTS}) \
                 ORDER BY a.created_at, a.id LIMIT 1"
            )))
            .bind(&run)
            .bind(company.to_string())
            .fetch_optional(self.pool())
            .await?;
            match above.flatten() {
                Some(above) => run = above,
                None => return Ok(count),
            }
        }
        Ok(most)
    }

    /// How many runs a task had since a person last did something about it.
    pub async fn runs_without_a_person(&self, company: Uuid, task: Uuid) -> StoreResult<i64> {
        let runs = format!(
            "SELECT COUNT(*) FROM heartbeat_runs r WHERE r.company_id = ? AND r.issue_id = ? \
             AND r.created_at > COALESCE((SELECT MAX(a.created_at) FROM activity_log a \
               WHERE a.company_id = r.company_id AND a.entity_type = 'issue' \
                 AND a.entity_id = r.issue_id AND a.actor_type = 'user' \
                 AND a.action IN {PERSONS_ACTS}), '')"
        );
        let runs = sqlx::query_scalar(sqlx::AssertSqlSafe(runs))
            .bind(company.to_string())
            .bind(task.to_string())
            .fetch_one(self.pool())
            .await?;
        Ok(runs)
    }
}
