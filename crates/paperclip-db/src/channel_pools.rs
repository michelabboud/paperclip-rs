//! Pools (P67; TS `services/headless-managed-pool.ts`): a channel whose ready
//! tasks the server hands to an agent, so many at a time.

use serde_json::{Value, json};
use sqlx::AnyConnection;
use uuid::Uuid;

use super::board_events::EventActor;
use super::issue_privacy::share_with_assignee_on;
use super::standing_tasks::PERSONS_ACTS;
use super::task_claims::{QueueRules, tell_on, why_not};
use super::{
    IssueCreator, Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time, json_text,
    now, opt_text, parse_uuid, text,
};
use paperclip_domain::IssueStatus;

/// What the setting is called in `queueConfig`.
pub const POOL: &str = "managedPool";
/// The part of the server that hands tasks out.
const DISPATCHER: &str = "managed-pool-dispatcher";

/// How many tasks of a channel its agent has. Binds the company, the
/// channel and the agent.
const AT_WORK: &str = "SELECT COUNT(*) FROM issues w WHERE w.company_id = ? AND w.channel_id = ? \
     AND w.assignee_agent_id = ? AND w.status IN ('todo', 'in_progress') AND w.hidden_at IS NULL";

/// Who is to get the tasks of a channel from now on.
#[derive(Debug, Clone)]
pub struct NewPool {
    pub agent: Uuid,
    /// So many at a time.
    pub most: u32,
    /// With what whoever wants it came, as JSON.
    pub came_with: String,
}

/// A channel whose tasks are handed out, to an agent that can work.
#[derive(Debug, Clone)]
pub struct ChannelPool {
    pub company: Uuid,
    pub channel: Uuid,
    pub path: String,
    pub agent: Uuid,
    pub role: String,
    pub came_with: String,
    pub rules: QueueRules,
    most: i64,
    pub queue: String,
}

/// What became of a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HandedOut {
    Given,
    /// Not this one.
    Not,
    /// The agent has enough, or the channel is another by now.
    Enough,
}

/// Who a task is from, for how long agents hand it on.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MadeBy {
    pub agent: Option<Uuid>,
    /// The run it was made in, if no person did something about it since.
    pub run: Option<Uuid>,
}

impl Store {
    /// The channels whose tasks are handed out, of one company or of all.
    /// Those are not here whose agent cannot work now.
    pub async fn channel_pools(&self, company: Option<Uuid>) -> StoreResult<Vec<ChannelPool>> {
        let company = company.map(|id| id.to_string()).unwrap_or_default();
        let rows = sqlx::query(
            "SELECT c.id, c.company_id, c.path, c.queue_config, c.pool_came_with, a.id AS agent, \
               a.role \
             FROM channels c JOIN companies o ON o.id = c.company_id AND o.status = 'active' \
             JOIN agents a ON a.company_id = c.company_id \
               AND a.id = JSON_EXTRACT(c.queue_config, '$.managedPool.agentId') \
             WHERE c.pool_came_with IS NOT NULL AND c.archived_at IS NULL \
               AND (? = '' OR c.company_id = ?) AND a.lifecycle_state = 'ready' \
               AND a.status NOT IN ('paused', 'terminated', 'pending_approval') \
             ORDER BY c.company_id, c.path",
        )
        .bind(company.clone())
        .bind(company)
        .fetch_all(self.pool())
        .await?;
        rows.iter()
            .map(|row| {
                let queue = json_text(row, "queue_config")?;
                Ok(ChannelPool {
                    company: parse_uuid("company_id", &text(row, "company_id")?)?,
                    channel: parse_uuid("id", &text(row, "id")?)?,
                    path: text(row, "path")?,
                    agent: parse_uuid("agent", &text(row, "agent")?)?,
                    role: text(row, "role")?,
                    came_with: text(row, "pool_came_with")?,
                    rules: QueueRules::of(&queue),
                    most: most(&queue),
                    queue: text(row, "queue_config")?,
                })
            })
            .collect()
    }

    /// Whether the agent of a pool can have one more.
    pub async fn has_room(&self, pool: &ChannelPool) -> StoreResult<bool> {
        let mut conn = self.pool().acquire().await?;
        Ok(at_work_on(&mut conn, pool).await? < pool.most)
    }

    /// What an agent, a task, the one above it and its project say of whom work
    /// may go to: each its `authorizationPolicy`, if it has one.
    pub async fn assignment_policies(
        &self,
        company: Uuid,
        agent: Uuid,
        task: Option<Uuid>,
    ) -> StoreResult<Vec<Value>> {
        let task = task.map(|id| id.to_string()).unwrap_or_default();
        let company = company.to_string();
        let all: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT permissions FROM agents WHERE company_id = ? AND id = ? \
             UNION ALL SELECT execution_policy FROM issues WHERE company_id = ? AND id = ? \
             UNION ALL SELECT above.execution_policy FROM issues i \
               JOIN issues above ON above.id = i.parent_id WHERE i.company_id = ? AND i.id = ? \
             UNION ALL SELECT p.execution_workspace_policy FROM issues i \
               JOIN projects p ON p.id = i.project_id WHERE i.company_id = ? AND i.id = ?",
        )
        .bind(company.clone())
        .bind(agent.to_string())
        .bind(company.clone())
        .bind(task.clone())
        .bind(company.clone())
        .bind(task.clone())
        .bind(company)
        .bind(task)
        .fetch_all(self.pool())
        .await?;
        let policy = |text: String| {
            let all: Value = serde_json::from_str(&text).ok()?;
            let policy = all.get("authorizationPolicy")?;
            (!policy.is_null()).then(|| policy.clone())
        };
        Ok(all.into_iter().flatten().filter_map(policy).collect())
    }

    /// Who made a task, as far as agents did.
    pub async fn task_made_by(&self, company: Uuid, task: Uuid) -> StoreResult<MadeBy> {
        let made = super::task_giving::task_made_sql();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT i.created_by_agent_id, (SELECT a.run_id FROM activity_log a \
               WHERE a.company_id = i.company_id AND a.entity_type = 'issue' \
                 AND a.entity_id = i.id AND a.action IN {made} \
                 AND NOT EXISTS (SELECT 1 FROM activity_log p \
                   WHERE p.company_id = a.company_id AND p.entity_type = 'issue' \
                     AND p.entity_id = a.entity_id AND p.actor_type = 'user' \
                     AND p.action IN {PERSONS_ACTS}) \
               ORDER BY a.created_at, a.id LIMIT 1) AS run_id \
             FROM issues i WHERE i.company_id = ? AND i.id = ?"
        )))
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(self.pool())
        .await?;
        let Some(row) = row else {
            return Ok(MadeBy::default());
        };
        let id = |name: &'static str| -> StoreResult<Option<Uuid>> {
            let id = opt_text(&row, name)?;
            id.map(|id| parse_uuid(name, &id)).transpose()
        };
        Ok(MadeBy {
            agent: id("created_by_agent_id")?,
            run: id("run_id")?,
        })
    }

    /// How many times a task was handed out since a person last did something
    /// about it.
    pub async fn times_handed_out(&self, company: Uuid, task: Uuid) -> StoreResult<i64> {
        let times = format!(
            "SELECT COUNT(*) FROM activity_log h WHERE h.company_id = ? \
             AND h.entity_type = 'issue' AND h.entity_id = ? AND h.action = 'issue.assigned' \
             AND h.actor_type = 'system' AND h.actor_id = ? \
             AND h.created_at > COALESCE((SELECT MAX(a.created_at) FROM activity_log a \
               WHERE a.company_id = h.company_id AND a.entity_type = 'issue' \
                 AND a.entity_id = h.entity_id AND a.actor_type = 'user' \
                 AND a.action IN {PERSONS_ACTS}), '')"
        );
        let times = sqlx::query_scalar(sqlx::AssertSqlSafe(times))
            .bind(company.to_string())
            .bind(task.to_string())
            .bind(DISPATCHER)
            .fetch_one(self.pool())
            .await?;
        Ok(times)
    }

    /// The tasks of a channel that changed since then.
    pub async fn tasks_changed_in(&self, pool: &ChannelPool, at: &str) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM issues WHERE company_id = ? AND channel_id = ? AND updated_at >= ?",
        )
        .bind(pool.company.to_string())
        .bind(pool.channel.to_string())
        .bind(at.to_owned())
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| parse_uuid("id", id)).collect()
    }

    /// Give a task to the agent of a pool and start it, or neither. Whether it
    /// may have it is asked before; whether it is still free, and that its run
    /// speaks for this person, here.
    pub async fn hand_out(
        &self,
        pool: &ChannelPool,
        task: Uuid,
        person: Option<&str>,
    ) -> StoreResult<HandedOut> {
        let mut tx = self.begin_tree_write(pool.company).await?;
        let is_so: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM channels WHERE id = ? AND archived_at IS NULL \
             AND queue_config = ? AND pool_came_with = ?",
        )
        .bind(pool.channel.to_string())
        .bind(pool.queue.clone())
        .bind(pool.came_with.clone())
        .fetch_one(&mut *tx)
        .await?;
        if is_so == 0 || at_work_on(&mut tx, pool).await? >= pool.most {
            return Ok(HandedOut::Enough);
        }
        // Nobody asks, so that it has to be nobody's.
        let why: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM issues i WHERE i.company_id = ? AND i.id = ? AND i.channel_id = ?",
            why_not(&[IssueStatus::Todo])
        )))
        .bind(String::new())
        .bind(String::new())
        .bind(pool.company.to_string())
        .bind(task.to_string())
        .bind(pool.channel.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if why.as_deref() != Some("") {
            return Ok(HandedOut::Not);
        }
        // It can have been made private meanwhile, and what it is given it keeps.
        if !Self::agent_may_work_for_on(&mut tx, pool.company, pool.agent, person, task).await? {
            return Ok(HandedOut::Not);
        }
        // Who left the company is not spoken for, also by an agent that takes
        // the task up by itself.
        let is_here = Self::identity_valid_candidate(&mut tx, pool.company, person).await?;
        if is_here.as_deref() != person {
            return Ok(HandedOut::Not);
        }
        sqlx::query("UPDATE issues SET assignee_agent_id = ?, updated_at = ? WHERE id = ?")
            .bind(pool.agent.to_string())
            .bind(fmt_time(now()))
            .bind(task.to_string())
            .execute(&mut *tx)
            .await?;
        share_with_assignee_on(&mut tx, task, &IssueCreator::default()).await?;
        let payload = json!({ "assigneeAgentId": pool.agent, "managedPool": true });
        let (on, by) = ((pool.company, task), EventActor::system(DISPATCHER));
        tell_on(&mut tx, on, &by, "task.assigned", payload).await?;
        self.log_activity_on(
            &mut tx,
            pool.company,
            "system",
            DISPATCHER,
            "issue.assigned",
            "issue",
            &task.to_string(),
            None,
            None,
            &json!({ "assigneeAgentId": pool.agent, "managedPool": true }),
        )
        .await?;
        let why = json!({
            "wakeReason": "issue_assigned",
            "source": "channel.managed_pool",
            "mutation": "update",
            "managedPool": true,
            "issueId": task,
        });
        let wake = WakeupInput {
            company_id: pool.company,
            agent_id: pool.agent,
            issue_id: Some(task),
            source: "assignment",
            trigger_detail: Some("system"),
            payload: &why,
            idempotency_key: None,
            // It speaks for the person of the task, not for who set the pool up,
            // as they did not write what it is told.
            actor_type: Some("system"),
            actor_id: Some(DISPATCHER),
        };
        let started = self
            .enqueue_wakeup_inner(&mut tx, &wake, WakeAdmission::Normal)
            .await;
        match started {
            // It would speak for somebody else, who did not ask for this.
            Ok(run) if run.responsible_user_id.as_deref() != person => {
                return Ok(HandedOut::Not);
            }
            // An agent that nobody starts finds the task by itself.
            Ok(_) | Err(StoreError::NotStartedByOthers) => {}
            Err(StoreError::IssuePaused(_)) => return Ok(HandedOut::Not),
            // Too much waits for it already.
            Err(StoreError::Conflict(_)) => return Ok(HandedOut::Enough),
            Err(err) => return Err(err),
        }
        tx.commit().await?;
        Ok(HandedOut::Given)
    }
}

fn most(queue: &Value) -> i64 {
    queue[POOL]["maxConcurrency"].as_i64().unwrap_or(1)
}

async fn at_work_on(conn: &mut AnyConnection, pool: &ChannelPool) -> StoreResult<i64> {
    Ok(sqlx::query_scalar(AT_WORK)
        .bind(pool.company.to_string())
        .bind(pool.channel.to_string())
        .bind(pool.agent.to_string())
        .fetch_one(conn)
        .await?)
}
