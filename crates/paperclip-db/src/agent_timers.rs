//! Agents that wake up by themselves, each at its own interval (W4-21; TS
//! `services/heartbeat/scheduling.ts` and `timer-policy.ts`). Plan:
//! `docs/plans/parity/w4-21-agent-timers.md`.

use std::collections::{BTreeMap, HashSet};

use paperclip_domain::{HeartbeatRun, SUB_CENTS_PER_CENT, budget_exceeded};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use super::used_up::WAITS;
use super::{
    Store, StoreError, StoreResult, WakeAdmission, WakeupInput, fmt_time, int, json_text, now,
    parse_uuid, text,
};

/// Why such a run woke, as its context says it.
pub const TIMER_WAKE: &str = "heartbeat_timer";

/// An interval beyond this never comes round. It keeps the dates in range.
const LONGEST_SECS: f64 = 100.0 * 365.0 * 24.0 * 3600.0;

/// How an agent wakes up by itself, from `heartbeat` in its settings.
#[derive(Debug, Clone, PartialEq)]
pub struct TimerPolicy {
    pub interval: Duration,
    /// Only while it has a task to do or in progress.
    only_with_work: bool,
    /// The most runs that may start in a day, by UTC.
    most_runs: Option<i64>,
    /// The most that a day may cost, by UTC.
    most_cents: Option<i64>,
}

/// An agent whose timer runs.
#[derive(Debug, Clone)]
pub struct AgentTimer {
    pub company: Uuid,
    pub agent: Uuid,
    pub policy: TimerPolicy,
    /// Its last heartbeat, else when it was made.
    since: String,
}

impl AgentTimer {
    /// Whether its interval is over. It is looked at again when it wakes.
    pub fn is_due(&self, at: OffsetDateTime) -> bool {
        self.since <= fmt_time(at - self.policy.interval)
    }
}

/// The first of these settings that is there, under any of its names.
fn set<'a>(heartbeat: &'a Value, names: &[&str]) -> Option<&'a Value> {
    names
        .iter()
        .map(|name| &heartbeat[*name])
        .find(|value| !value.is_null())
}

/// A limit. What is no number counts as none allowed, as in TS.
fn limit(heartbeat: &Value, names: &[&str]) -> Option<i64> {
    let value = set(heartbeat, names).filter(|value| *value != "")?;
    let value = value.as_f64().unwrap_or(0.0).floor();
    (value >= 0.0).then_some(value as i64)
}

/// `None` when an agent does not wake up by itself: a native runner does
/// nothing without a task.
pub fn timer_policy(adapter: &str, settings: &Value) -> Option<TimerPolicy> {
    let heartbeat = &settings["heartbeat"];
    let interval = heartbeat["intervalSec"].as_f64().unwrap_or(0.0);
    if adapter == "paperclip_runner" || heartbeat["enabled"] != true || interval <= 0.0 {
        return None;
    }
    let only_with_work = [
        "skipTimerWhenNoActionableWork",
        "requireActionableTimerWork",
        "issueOnlyTimer",
    ];
    let runs = [
        "maxDailyRuns",
        "dailyRunLimit",
        "dailyRunCap",
        "maxRunsPerDay",
    ];
    let cents = [
        "maxDailyCostCents",
        "dailyCostCentsLimit",
        "dailySpendCentsLimit",
        "dailyBudgetCents",
    ];
    let policy = TimerPolicy {
        interval: Duration::seconds_f64(interval.min(LONGEST_SECS)),
        only_with_work: set(heartbeat, &only_with_work) == Some(&Value::Bool(true)),
        most_runs: limit(heartbeat, &runs),
        most_cents: limit(heartbeat, &cents),
    };
    let is_off = policy.most_runs == Some(0) || policy.most_cents == Some(0);
    (!is_off).then_some(policy)
}

/// Whose limit is reached.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spent {
    Agent,
    /// Of the company.
    Company {
        limit_cents: i64,
        /// Since the limit counts.
        spent_sub_cents: i64,
    },
}

/// The limit that an agent has reached: one of its company, else its own. Only
/// those of the company count for what no agent does.
pub(super) async fn spent_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Option<Uuid>,
    at: OffsetDateTime,
) -> StoreResult<Option<Spent>> {
    let day = at
        .to_offset(UtcOffset::UTC)
        .replace_time(time::Time::MIDNIGHT);
    let month = fmt_time(day - Duration::days(i64::from(day.day()) - 1));
    let agent = agent.map(|id| id.to_string());
    let policies = sqlx::query(
        "SELECT scope_type, window_kind, amount_cents, \
           CAST(CASE WHEN is_active = 1 AND hard_stop_enabled = 1 THEN 1 ELSE 0 END AS BIGINT) \
             AS stops \
         FROM budget_policies WHERE company_id = ? AND metric = 'billed_cents' \
           AND ((scope_type = 'agent' AND scope_id = ?) \
             OR (scope_type = 'company' AND scope_id = company_id)) \
         ORDER BY updated_at DESC, id DESC",
    )
    .bind(company.to_string())
    .bind(agent.clone().unwrap_or_default())
    .fetch_all(&mut *conn)
    .await?;
    // Two kinds of limit are for a month, and the one set last counts.
    let mut seen = HashSet::new();
    let mut limits = Vec::new();
    for policy in &policies {
        let is_own = text(policy, "scope_type")? == "agent";
        let is_monthly = match text(policy, "window_kind")?.as_str() {
            "month" | "calendar_month_utc" => true,
            "lifetime" => false,
            other => {
                tracing::debug!(%company, kind = other, "a limit of an unknown kind is not kept");
                continue;
            }
        };
        if seen.insert((is_own, is_monthly)) && int(policy, "stops")? > 0 {
            limits.push((is_own, is_monthly, int(policy, "amount_cents")?));
        }
    }
    let whole: i64 = sqlx::query_scalar(
        "SELECT CAST(budget_monthly_cents AS BIGINT) FROM companies WHERE id = ?",
    )
    .bind(company.to_string())
    .fetch_one(&mut *conn)
    .await?;
    // An agent has a limit of its own without a policy only from before those.
    if let Some(agent) = agent.clone().filter(|_| !seen.contains(&(true, true))) {
        let own: i64 = sqlx::query_scalar(
            "SELECT CAST(budget_monthly_cents AS BIGINT) FROM agents \
             WHERE id = ? AND company_id = ?",
        )
        .bind(agent)
        .bind(company.to_string())
        .fetch_one(&mut *conn)
        .await?;
        limits.push((true, true, own));
    }
    limits.push((false, true, whole));
    // Those of the company first.
    limits.sort_unstable();
    for (is_own, is_monthly, cents) in limits.into_iter().filter(|limit| limit.2 > 0) {
        let sql = "SELECT CAST(COALESCE(SUM(amount_sub_cents), 0) AS BIGINT) FROM cost_events \
             WHERE company_id = ? AND occurred_at >= ?";
        let own = format!("{sql} AND agent_id = ?");
        let sql = if is_own { own } else { sql.to_owned() };
        let mut query = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_string())
            .bind(if is_monthly {
                month.clone()
            } else {
                String::new()
            });
        if is_own {
            query = query.bind(agent.clone().unwrap_or_default());
        }
        let spent: i64 = query.fetch_one(&mut *conn).await?;
        if budget_exceeded(cents, spent) {
            let whose = if is_own {
                Spent::Agent
            } else {
                Spent::Company {
                    limit_cents: cents,
                    spent_sub_cents: spent,
                }
            };
            return Ok(Some(whose));
        }
    }
    Ok(None)
}

/// Whether the budgets still allow a run, and there is something to do.
async fn is_allowed_on(
    conn: &mut AnyConnection,
    timer: &AgentTimer,
    at: OffsetDateTime,
) -> StoreResult<bool> {
    // At the limit of the company a run is still queued. When it starts, its
    // agent is paused and somebody is asked.
    if spent_on(conn, timer.company, Some(timer.agent), at).await? == Some(Spent::Agent) {
        return Ok(false);
    }
    let (company, agent) = (timer.company.to_string(), timer.agent.to_string());
    let day = at
        .to_offset(UtcOffset::UTC)
        .replace_time(time::Time::MIDNIGHT);
    let (from, to) = (fmt_time(day), fmt_time(day + Duration::DAY));
    if timer.policy.only_with_work {
        let work: Option<String> = sqlx::query_scalar(
            "SELECT id FROM issues WHERE company_id = ? AND assignee_agent_id = ? \
             AND assignee_user_id IS NULL AND hidden_at IS NULL \
             AND conversation_agent_id IS NULL AND status IN ('todo', 'in_progress') LIMIT 1",
        )
        .bind(company.clone())
        .bind(agent.clone())
        .fetch_optional(&mut *conn)
        .await?;
        if work.is_none() {
            return Ok(false);
        }
    }
    if let Some(most) = timer.policy.most_runs {
        let runs: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? \
             AND started_at >= ? AND started_at < ? \
             AND status NOT IN ('queued', 'scheduled_retry') \
             AND COALESCE(error_code, '') <> ?",
        )
        .bind(company.clone())
        .bind(agent.clone())
        .bind(from.clone())
        .bind(to.clone())
        // Those never began.
        .bind(WAITS)
        .fetch_one(&mut *conn)
        .await?;
        if runs >= most {
            return Ok(false);
        }
    }
    if let Some(most) = timer.policy.most_cents {
        let spent: i64 = sqlx::query_scalar(
            "SELECT CAST(COALESCE(SUM(amount_sub_cents), 0) AS BIGINT) FROM cost_events \
             WHERE company_id = ? AND agent_id = ? AND occurred_at >= ? AND occurred_at < ?",
        )
        .bind(company)
        .bind(agent)
        .bind(from)
        .bind(to)
        .fetch_one(&mut *conn)
        .await?;
        if spent >= most.saturating_mul(SUB_CENTS_PER_CENT) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Store {
    /// The limit that an agent has reached, if any.
    pub async fn agent_spent(&self, company: Uuid, agent: Uuid) -> StoreResult<Option<Spent>> {
        let mut conn = self.pool().acquire().await?;
        spent_on(&mut conn, company, Some(agent), now()).await
    }

    /// The agents that wake up by themselves and take work, whether or not it
    /// is time.
    pub async fn agent_timers(&self) -> StoreResult<Vec<AgentTimer>> {
        self.timers_in(None).await
    }

    /// The agents of a company that wake up by themselves.
    pub async fn waking_agents(&self, company: Uuid) -> StoreResult<HashSet<Uuid>> {
        let timers = self.timers_in(Some(company)).await?;
        Ok(timers.iter().map(|timer| timer.agent).collect())
    }

    /// How often this agent wakes up by itself, if it does.
    pub async fn wakes_each(&self, company: Uuid, agent: Uuid) -> StoreResult<Option<Duration>> {
        let timers = self.timers_in(Some(company)).await?;
        let own = timers.iter().find(|timer| timer.agent == agent);
        Ok(own.map(|timer| timer.policy.interval))
    }

    async fn timers_in(&self, only: Option<Uuid>) -> StoreResult<Vec<AgentTimer>> {
        // Most agents have no timer, so the others are not looked at.
        let rows = sqlx::query(
            "SELECT a.id, a.company_id, a.adapter_type, a.runtime_config, \
               COALESCE(a.last_heartbeat_at, a.created_at) AS since FROM agents a \
             JOIN companies c ON c.id = a.company_id \
             WHERE c.status = 'active' AND a.lifecycle_state = 'ready' \
             AND a.runtime_config LIKE '%intervalSec%' AND a.company_id = COALESCE(?, a.company_id) \
             ORDER BY a.company_id, a.created_at, a.id",
        )
        .bind(only.map(|id| id.to_string()))
        .fetch_all(self.pool())
        .await?;
        let mut by_company: BTreeMap<Uuid, Vec<AgentTimer>> = BTreeMap::new();
        for row in &rows {
            // Settings that cannot be read are not to stop the timers of others.
            let settings = json_text(row, "runtime_config").unwrap_or_default();
            let Some(policy) = timer_policy(&text(row, "adapter_type")?, &settings) else {
                continue;
            };
            let company = parse_uuid("company_id", &text(row, "company_id")?)?;
            by_company.entry(company).or_default().push(AgentTimer {
                company,
                agent: parse_uuid("id", &text(row, "id")?)?,
                policy,
                since: text(row, "since")?,
            });
        }
        let mut found = Vec::new();
        for (company, timers) in by_company {
            let working = match self.working_agents(company).await {
                Ok(working) => working,
                // The agents of other companies are not to wait for these.
                Err(err) if only.is_none() => {
                    tracing::error!(%company, %err, "could not look who takes work");
                    continue;
                }
                Err(err) => return Err(err),
            };
            let working = timers
                .into_iter()
                .filter(|timer| working.contains(&timer.agent));
            found.extend(working);
        }
        Ok(found)
    }

    /// Wake an agent when its time has come. The time counts from its last
    /// heartbeat, which is the last wake by the timer or the end of any run,
    /// else from when it was made. `None` when it is not time, the day allows
    /// no more, there is nothing to do, or a run by the timer is not over.
    pub async fn wake_by_timer(
        &self,
        timer: &AgentTimer,
        at: OffsetDateTime,
    ) -> StoreResult<Option<HeartbeatRun>> {
        let (company, agent) = (timer.company, timer.agent);
        // One that may not wake is looked at each time, so others do not wait
        // for that.
        let mut conn = self.pool().acquire().await?;
        let may = is_allowed_on(&mut conn, timer, at).await?;
        drop(conn);
        if !may {
            return Ok(None);
        }
        let mut tx = self.begin_tree_write(company).await?;
        if !is_allowed_on(&mut tx, timer, at).await? {
            return Ok(None);
        }
        let claimed = sqlx::query(
            "UPDATE agents SET last_heartbeat_at = ?, updated_at = ? \
             WHERE id = ? AND company_id = ? AND COALESCE(last_heartbeat_at, created_at) <= ? \
               AND lifecycle_state = 'ready' \
               AND status NOT IN ('paused', 'terminated', 'pending_approval') \
               AND EXISTS (SELECT 1 FROM companies c WHERE c.id = agents.company_id \
                 AND c.status = 'active')",
        )
        .bind(fmt_time(at))
        .bind(fmt_time(at))
        .bind(agent.to_string())
        .bind(company.to_string())
        .bind(fmt_time(at - timer.policy.interval))
        .execute(&mut *tx)
        .await?;
        if claimed.rows_affected() == 0 {
            return Ok(None);
        }
        let there: Option<String> = sqlx::query_scalar(
            "SELECT id FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? \
             AND invocation_source = 'timer' AND issue_id IS NULL \
             AND status IN ('queued', 'running', 'scheduled_retry') LIMIT 1",
        )
        .bind(company.to_string())
        .bind(agent.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let mut run = None;
        if there.is_none() {
            let payload = json!({
                "wakeReason": TIMER_WAKE, "source": "scheduler", "reason": "interval_elapsed",
                "now": fmt_time(at),
            });
            let wake = WakeupInput {
                company_id: company,
                agent_id: agent,
                issue_id: None,
                source: "timer",
                trigger_detail: Some("system"),
                payload: &payload,
                idempotency_key: None,
                actor_type: Some("system"),
                actor_id: Some("heartbeat_scheduler"),
            };
            run = match self
                .enqueue_wakeup_inner(&mut tx, &wake, WakeAdmission::Normal)
                .await
            {
                Ok(run) => Some(run),
                // Too much waits for it already. It is asked again after the
                // next interval, not at each look.
                Err(StoreError::Conflict(_)) => None,
                Err(err) => return Err(err),
            };
        }
        tx.commit().await?;
        Ok(run)
    }
}

/// A run that began is over, which is a heartbeat of its agent.
pub(super) async fn beat_on(conn: &mut AnyConnection, run: Uuid) -> StoreResult<()> {
    let at = fmt_time(now());
    sqlx::query(
        "UPDATE agents SET last_heartbeat_at = ? WHERE id IN ( \
           SELECT r.agent_id FROM heartbeat_runs r WHERE r.id = ? AND r.started_at IS NOT NULL)",
    )
    .bind(at)
    .bind(run.to_string())
    .execute(&mut *conn)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_clear_policy_wakes_an_agent() {
        let policy =
            |heartbeat: Value| timer_policy("claude_local", &json!({ "heartbeat": heartbeat }));
        let found = policy(json!({
            "enabled": true, "intervalSec": 600, "issueOnlyTimer": true,
            "dailyRunCap": 3.9, "maxDailyCostCents": "",
        }));
        let expected = TimerPolicy {
            interval: Duration::minutes(10),
            only_with_work: true,
            most_runs: Some(3),
            most_cents: None,
        };
        assert_eq!(found, Some(expected));
        for off in [
            json!(null),
            json!({ "enabled": true }),
            json!({ "enabled": false, "intervalSec": 600 }),
            json!({ "enabled": "true", "intervalSec": 600 }),
            json!({ "enabled": true, "intervalSec": 0 }),
            json!({ "enabled": true, "intervalSec": "600" }),
            json!({ "enabled": true, "intervalSec": 600, "maxDailyRuns": 0 }),
            json!({ "enabled": true, "intervalSec": 600, "dailyBudgetCents": "much" }),
        ] {
            assert_eq!(policy(off.clone()), None, "{off}");
        }
        let on = json!({ "heartbeat": { "enabled": true, "intervalSec": 600 } });
        assert_eq!(timer_policy("paperclip_runner", &on), None);
        // The longest interval there may be does not break the dates.
        let never = json!({ "enabled": true, "intervalSec": 1e300 });
        let never = policy(never).unwrap().interval;
        assert!(now().checked_sub(never).is_some());
    }
}
