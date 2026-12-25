//! What budgets allow (P92; TS `services/budgets.ts`, `budget-exposure.ts` and
//! `budget-reservations.ts`). Plan: `docs/plans/parity/p92-budgets-that-hold.md`.

use paperclip_domain::{ApprovalType, HeartbeatRun, HeartbeatRunStatus, SUB_CENTS_PER_CENT, now};
use serde_json::{Value, json};
use sqlx::AnyConnection;
use sqlx::any::AnyRow;
use time::{Duration, OffsetDateTime, UtcOffset};
use uuid::Uuid;

use super::outside_agents::starts_on;
use super::run_retries::{Ended, HAS_BEGUN, USED_BUDGET, WAITS_FOR_MONEY, follow_on, note_on};
use super::tree_control::interrupt_run;
use super::{
    RunSettlement, Store, StoreError, StoreResult, cost_exact_cents, cost_spend_cents, fmt_time,
    int, new_id, opt_text, text,
};

/// The kinds of time that a budget is for.
pub const MONTHLY: &str = "calendar_month_utc";
pub const LIFETIME: &str = "lifetime";
/// After all that is ever booked.
const NEVER: &str = "9999-01-01T00:00:00.000Z";
/// From when there is a warning, in hundredths of a budget.
pub const USUAL_WARNING: i64 = 80;
/// Who decides when nobody does.
const ITSELF: &str = "budget_service";
/// After that long nobody books any more what a run that is over cost.
const LEFT_BEHIND: Duration = Duration::minutes(15);
/// The most runs that a raise lets go on.
const MOST_AGAIN: i64 = 200;
/// The states of a run that is over.
const OVER: &str = "('succeeded', 'failed', 'timed_out', 'cancelled', 'interrupted')";

const COLUMNS: &str = "id, company_id, scope_type, scope_id, window_kind, amount_cents, \
    warn_percent, hard_stop_enabled, unpriced_usage_policy, notify_enabled, is_active, \
    reservation_sub_cents, created_at, updated_at";

/// What a budget is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Company,
    Agent,
    Project,
}

impl Scope {
    pub fn named(name: &str) -> Option<Self> {
        match name {
            "company" => Some(Self::Company),
            "agent" => Some(Self::Agent),
            "project" => Some(Self::Project),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Company => "company",
            Self::Agent => "agent",
            Self::Project => "project",
        }
    }

    /// The column that names it where money is booked and held.
    fn column(self) -> &'static str {
        match self {
            Self::Company => "company_id",
            Self::Agent => "agent_id",
            Self::Project => "project_id",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Self::Company => "Company",
            Self::Agent => "Agent",
            Self::Project => "Project",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Budget {
    pub id: String,
    pub scope: Scope,
    pub scope_id: String,
    pub window: String,
    pub cents: i64,
    warn_percent: i64,
    stops: bool,
    warns: bool,
    is_active: bool,
    allows_unpriced: bool,
    /// Held for each run, in the smallest unit of money.
    held_for_each: i64,
    created_at: String,
    updated_at: String,
}

/// What was used of a budget.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Used {
    pub spent: i64,
    /// What runs that are not booked yet said they cost so far.
    pub live: i64,
    /// For them and for calls, on top of that.
    pub held: i64,
    /// Costs that nobody could price.
    pub unpriced: i64,
    from: String,
    to: String,
}

/// Why something may not begin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Block {
    pub scope: Scope,
    pub scope_id: String,
    pub reason: String,
}

/// Whether a run may begin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Admission {
    Yes,
    Over(Block),
    /// Only what others hold is in the way.
    Later,
}

/// What somebody says about a budget. What is not said stays as it is.
#[derive(Debug, Clone, Default)]
pub struct BudgetChange {
    pub cents: Option<i64>,
    pub held_for_each: Option<i64>,
    pub warn_percent: Option<i64>,
    pub stops: Option<bool>,
    pub warns: Option<bool>,
    pub is_active: Option<bool>,
    pub allows_unpriced: Option<bool>,
}

/// What somebody does about a budget that was used up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    KeepPaused,
    Raise(i64),
}

impl Used {
    /// Gone for good, whether or not it is booked.
    fn gone(&self) -> i64 {
        self.spent.saturating_add(self.live)
    }
}

impl Budget {
    fn from_row(row: &AnyRow) -> StoreResult<Self> {
        let scope = text(row, "scope_type")?;
        let scope = Scope::named(&scope).ok_or_else(|| {
            StoreError::InvalidData("scope_type".to_owned(), format!("unknown kind {scope}"))
        })?;
        let is = |key: &str| Ok::<_, StoreError>(int(row, key)? != 0);
        Ok(Self {
            id: text(row, "id")?,
            scope,
            scope_id: text(row, "scope_id")?,
            window: text(row, "window_kind")?,
            cents: int(row, "amount_cents")?,
            warn_percent: int(row, "warn_percent")?,
            stops: is("hard_stop_enabled")?,
            warns: is("notify_enabled")?,
            is_active: is("is_active")?,
            allows_unpriced: text(row, "unpriced_usage_policy")? == "allow",
            held_for_each: int(row, "reservation_sub_cents")?,
            created_at: text(row, "created_at")?,
            updated_at: text(row, "updated_at")?,
        })
    }

    fn counts(&self) -> bool {
        self.is_active && self.cents > 0
    }

    fn limit(&self) -> i64 {
        self.cents.saturating_mul(SUB_CENTS_PER_CENT)
    }

    fn is_unpriced(&self, used: &Used) -> bool {
        !self.allows_unpriced && used.unpriced > 0
    }

    /// Whether nothing more may begin.
    pub fn is_over(&self, used: &Used) -> bool {
        self.counts() && self.stops && (used.gone() >= self.limit() || self.is_unpriced(used))
    }

    /// Whether so much was used that somebody should know.
    fn is_near(&self, used: &Used) -> bool {
        let from = (i128::from(self.cents) * i128::from(self.warn_percent) + 99) / 100;
        self.counts() && i128::from(used.gone()) >= from * i128::from(SUB_CENTS_PER_CENT)
    }

    fn block(&self, used: &Used) -> Block {
        let title = self.scope.title();
        let reason = if self.is_unpriced(used) {
            format!("{title} cannot start work because recorded usage has no reliable price.")
        } else if self.scope == Scope::Project {
            "Project cannot start work because its budget hard-stop is still exceeded.".to_owned()
        } else {
            format!("{title} is paused because its budget hard-stop was reached.")
        };
        Block {
            scope: self.scope,
            scope_id: self.scope_id.clone(),
            reason,
        }
    }

    fn shown(&self, used: &Used, name: &str, paused: Option<&str>) -> Value {
        let cents = if self.is_active { self.cents } else { 0 };
        let spent = cost_spend_cents(used.gone());
        let is_over = self.is_over(used);
        let percent = match cents {
            1.. => (spent / cents as f64 * 10_000.0).round() / 100.0,
            _ => 0.0,
        };
        let status = if is_over || (self.counts() && used.gone() >= self.limit()) {
            "hard_stop"
        } else if self.is_near(used) {
            "warning"
        } else {
            "ok"
        };
        let paused = paused.or((is_over && self.scope != Scope::Agent).then_some("budget"));
        json!({
            "id": self.id,
            "policyId": self.id,
            "scopeType": self.scope.name(),
            "scopeId": self.scope_id,
            "scopeName": name,
            "metric": "billed_cents",
            "windowKind": self.window,
            "amount": cents,
            "amountCents": self.cents,
            "observedAmount": spent,
            "observedAmountExact": cost_exact_cents(used.gone()),
            "liveAmountExact": cost_exact_cents(used.live),
            "heldAmountExact": cost_exact_cents(used.held),
            "reservationCents": cost_exact_cents(self.held_for_each),
            "unpricedEventCount": used.unpriced,
            "unpricedUsageBlocked": self.is_unpriced(used),
            "unpricedUsagePolicy": if self.allows_unpriced { "allow" } else { "block" },
            "remainingAmount": if cents > 0 { (cents as f64 - spent).max(0.0) } else { 0.0 },
            "utilizationPercent": percent,
            "warnPercent": self.warn_percent,
            "hardStopEnabled": self.stops,
            "notifyEnabled": self.warns,
            "isActive": self.is_active,
            "status": status,
            "paused": paused.is_some(),
            "pauseReason": paused,
            "windowStart": if used.from.is_empty() { "1970-01-01T00:00:00.000Z" } else { &used.from },
            "windowEnd": used.to,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

/// From when to when the money counts.
fn window(kind: &str, at: OffsetDateTime) -> (String, String) {
    if kind == LIFETIME {
        return (String::new(), NEVER.to_owned());
    }
    let day = at
        .to_offset(UtcOffset::UTC)
        .replace_time(time::Time::MIDNIGHT);
    let first = day - Duration::days(i64::from(day.day()) - 1);
    // The next month begins within these days.
    let next = first + Duration::days(31);
    let next = next - Duration::days(i64::from(next.day()) - 1);
    (fmt_time(first), fmt_time(next))
}

/// A limit that was only written down at an agent or a company becomes a budget
/// under the id of that.
async fn found_on(conn: &mut AnyConnection, company: &str) -> StoreResult<()> {
    for (scope, table, whose) in [
        (Scope::Company, "companies", "id"),
        (Scope::Agent, "agents", "company_id"),
    ] {
        let scope = scope.name();
        let sql = format!(
            "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, \
               amount_cents, warn_percent, unpriced_usage_policy, created_at, updated_at) \
             SELECT t.id, ?, '{scope}', t.id, '{MONTHLY}', t.budget_monthly_cents, \
               {USUAL_WARNING}, 'block', t.updated_at, t.updated_at \
             FROM {table} t WHERE t.{whose} = ? AND t.budget_monthly_cents > 0 \
               AND NOT EXISTS (SELECT 1 FROM budget_policies p WHERE p.company_id = ? \
                 AND p.scope_type = '{scope}' AND p.scope_id = t.id \
                 AND p.metric = 'billed_cents' AND p.window_kind = '{MONTHLY}') \
             ON CONFLICT DO NOTHING"
        );
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(company.to_owned())
            .bind(company.to_owned())
            .bind(company.to_owned())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// The budgets of a company, those of all of it first.
async fn all_on(conn: &mut AnyConnection, company: &str) -> StoreResult<Vec<Budget>> {
    found_on(conn, company).await?;
    let sql = format!(
        "SELECT {COLUMNS} FROM budget_policies WHERE company_id = ? AND metric = 'billed_cents' \
           AND window_kind IN ('{MONTHLY}', '{LIFETIME}') \
           AND scope_type IN ('company', 'agent', 'project') \
         ORDER BY CASE scope_type WHEN 'company' THEN 0 WHEN 'agent' THEN 1 ELSE 2 END, \
           created_at, id"
    );
    let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_owned())
        .fetch_all(conn)
        .await?;
    rows.iter().map(Budget::from_row).collect()
}

async fn used_on(
    conn: &mut AnyConnection,
    company: &str,
    budget: &Budget,
    at: OffsetDateTime,
) -> StoreResult<Used> {
    let (from, to) = window(&budget.window, at);
    let column = budget.scope.column();
    // Not what has a part of its price, or said that it used nothing, or of
    // which it is known why nobody can price it.
    let sql = format!(
        "SELECT CAST(COALESCE(SUM(amount_sub_cents), 0) AS BIGINT) AS spent, \
           CAST(COALESCE(SUM(CASE WHEN cost_status = 'unpriced' AND amount_sub_cents = 0 \
             AND pricing_json IS NULL \
             AND COALESCE(billing_type, '') <> 'subscription_included' \
             AND NOT (COALESCE(billing_type, '') IN ('metered_api', 'api', 'subscription') \
               AND input_tokens = 0 AND cached_input_tokens = 0 AND output_tokens = 0) \
             THEN 1 ELSE 0 END), 0) AS BIGINT) AS unpriced \
         FROM cost_events WHERE company_id = ? AND {column} = ? \
           AND occurred_at >= ? AND occurred_at < ?"
    );
    let row = sqlx::query(sqlx::AssertSqlSafe(sql))
        .bind(company.to_owned())
        .bind(budget.scope_id.clone())
        .bind(from.clone())
        .bind(to.clone())
        .fetch_one(&mut *conn)
        .await?;
    // What is held goes over into the next month. It ends with its run, also
    // when nobody said so, but not what that cost: its program can still work
    // when it is stopped.
    let sql = format!(
        "SELECT CAST(COALESCE(SUM(b.observed_sub_cents), 0) AS BIGINT), \
           CAST(COALESCE(SUM(CASE WHEN b.amount_sub_cents > b.observed_sub_cents \
             THEN b.amount_sub_cents - b.observed_sub_cents ELSE 0 END), 0) AS BIGINT) \
         FROM budget_reservations b \
         LEFT JOIN heartbeat_runs r ON r.id = b.run_id \
         WHERE b.company_id = ? AND b.{column} = ? AND b.state = 'held' \
           AND (b.run_id IS NULL OR r.status = 'running' OR r.cost_accounting_pending = 1 \
             OR b.observed_sub_cents > 0)"
    );
    let (live, held): (i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(company.to_owned())
        .bind(budget.scope_id.clone())
        .fetch_one(conn)
        .await?;
    Ok(Used {
        spent: int(&row, "spent")?,
        live,
        held,
        unpriced: int(&row, "unpriced")?,
        from,
        to,
    })
}

/// The budgets that count for this, with what was used of each.
async fn of_work_on(
    conn: &mut AnyConnection,
    company: &str,
    (agent, project): (Option<&str>, Option<&str>),
    at: OffsetDateTime,
) -> StoreResult<Vec<(Budget, Used)>> {
    let mut found = Vec::new();
    for budget in all_on(conn, company).await? {
        let is_its = match budget.scope {
            Scope::Company => true,
            Scope::Agent => agent == Some(budget.scope_id.as_str()),
            Scope::Project => project == Some(budget.scope_id.as_str()),
        };
        if is_its && budget.counts() && budget.stops {
            let used = used_on(conn, company, &budget, at).await?;
            found.push((budget, used));
        }
    }
    Ok(found)
}

/// Why this agent, or nobody of the company, may begin with something that costs
/// money.
pub(super) async fn block_on(
    conn: &mut AnyConnection,
    company: Uuid,
    agent: Option<Uuid>,
    at: OffsetDateTime,
) -> StoreResult<Option<Block>> {
    block_of_work_on(conn, company, (agent, None), at).await
}

/// The same for what is part of a project.
pub(super) async fn block_of_work_on(
    conn: &mut AnyConnection,
    company: Uuid,
    (agent, project): (Option<Uuid>, Option<Uuid>),
    at: OffsetDateTime,
) -> StoreResult<Option<Block>> {
    let [agent, project] = [agent, project].map(|id| id.map(|id| id.to_string()));
    let whose = (agent.as_deref(), project.as_deref());
    let budgets = of_work_on(conn, &company.to_string(), whose, at).await?;
    let over = budgets.iter().find(|(budget, used)| budget.is_over(used));
    Ok(over.map(|(budget, used)| budget.block(used)))
}

/// End what is held for a run: it is booked, or used nothing. The first one
/// that waits for money of the company looks again then.
pub(super) async fn let_go_on(
    conn: &mut AnyConnection,
    run: &str,
    state: &'static str,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    let done = sqlx::query(
        "UPDATE budget_reservations SET state = ?, settled_at = ? \
         WHERE run_id = ? AND state = 'held' AND amount_sub_cents > 0",
    )
    .bind(state)
    .bind(stamp.clone())
    .bind(run.to_owned())
    .execute(&mut *conn)
    .await?;
    if done.rows_affected() == 0 {
        // Nobody waits for nothing.
        sqlx::query(
            "UPDATE budget_reservations SET state = ?, settled_at = ? \
             WHERE run_id = ? AND state = 'held'",
        )
        .bind(state)
        .bind(stamp)
        .bind(run.to_owned())
        .execute(conn)
        .await?;
        return Ok(());
    }
    sqlx::query(
        "UPDATE heartbeat_runs SET scheduled_retry_at = ? WHERE scheduled_retry_at > ? \
           AND id = (SELECT w.id FROM heartbeat_runs w JOIN heartbeat_runs r \
             ON r.company_id = w.company_id WHERE r.id = ? AND w.status = 'scheduled_retry' \
               AND w.scheduled_retry_reason = ? ORDER BY w.created_at, w.id LIMIT 1)",
    )
    .bind(stamp.clone())
    .bind(stamp)
    .bind(run.to_owned())
    .bind(WAITS_FOR_MONEY)
    .execute(conn)
    .await?;
    Ok(())
}

/// Close what is open about a budget, and the questions that were asked.
async fn close_on(
    conn: &mut AnyConnection,
    budget: &Budget,
    kind: &str,
    by: &str,
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    sqlx::query(
        "UPDATE approvals SET status = 'approved', decision_note = 'Resolved via budget update', \
           decided_by_user_id = ?, decided_at = ?, updated_at = ? \
         WHERE status IN ('pending', 'revision_requested') AND id IN (SELECT approval_id FROM budget_incidents \
           WHERE policy_id = ? AND threshold_type = ? AND status = 'open')",
    )
    .bind(by.to_owned())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(budget.id.clone())
    .bind(kind.to_owned())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE budget_incidents SET status = 'resolved', resolved_at = ?, updated_at = ? \
         WHERE policy_id = ? AND threshold_type = ? AND status = 'open'",
    )
    .bind(stamp.clone())
    .bind(stamp)
    .bind(budget.id.clone())
    .bind(kind.to_owned())
    .execute(conn)
    .await?;
    Ok(())
}

/// Which runs a budget is for: those of its project as long as they were let
/// begin for that, else by where their task is now.
fn runs_of(scope: Scope) -> &'static str {
    match scope {
        Scope::Company => "r.company_id = ?",
        Scope::Agent => "r.agent_id = ?",
        Scope::Project => "COALESCE(b.project_id, i.project_id) = ?",
    }
}

const RUNS: &str = "FROM heartbeat_runs r \
    LEFT JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
    LEFT JOIN budget_reservations b ON b.run_id = r.id AND b.company_id = r.company_id";

/// Stop all that still works or waits for a budget that is used up.
async fn stop_on(
    conn: &mut AnyConnection,
    company: Uuid,
    budget: &Budget,
    used: &Used,
) -> StoreResult<Vec<Uuid>> {
    let sql = format!(
        "SELECT r.id {RUNS} WHERE r.company_id = ? AND {} \
           AND r.status IN ('queued', 'running', 'scheduled_retry') ORDER BY r.created_at, r.id",
        runs_of(budget.scope)
    );
    let open: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(budget.scope_id.clone())
        .fetch_all(&mut *conn)
        .await?;
    let mut stopped = Vec::new();
    for run in open {
        let run = super::parse_uuid("id", &run)?;
        let (code, stamp) = (Some(USED_BUDGET), fmt_time(now()));
        if interrupt_run(conn, company, run, None, USED_BUDGET, code, &stamp).await? {
            let why = json!({ "budgetId": budget.id, "scopeType": budget.scope.name() });
            let word = budget.block(used).reason;
            note_on(conn, company, run, ("warn", &word, why)).await?;
            stopped.push(run);
        }
    }
    Ok(stopped)
}

/// Remember that a run which a budget stopped was done all the same, as its
/// program ended in that moment, so that nobody does its work again.
pub(super) async fn was_done_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: Uuid,
) -> StoreResult<()> {
    sqlx::query(
        "UPDATE heartbeat_runs SET exit_code = 0 WHERE company_id = ? AND id = ? \
           AND status = 'cancelled' AND error_code = ? AND exit_code IS NULL",
    )
    .bind(company.to_string())
    .bind(run.to_string())
    .bind(USED_BUDGET)
    .execute(conn)
    .await?;
    Ok(())
}

/// From when on a budget that is used up has stopped runs.
async fn stopped_since(
    conn: &mut AnyConnection,
    company: &str,
    budget: &Budget,
    at: OffsetDateTime,
) -> StoreResult<Option<String>> {
    if !budget.is_over(&used_on(conn, company, budget, at).await?) {
        return Ok(None);
    }
    let since: Option<String> = sqlx::query_scalar(
        "SELECT MAX(created_at) FROM budget_incidents \
         WHERE policy_id = ? AND threshold_type = 'hard' AND status IN ('open', 'dismissed')",
    )
    .bind(budget.id.clone())
    .fetch_one(&mut *conn)
    .await?;
    let Some(since) = since else {
        return Ok(None);
    };
    // Another one that was used up at the same time can have been the first to
    // stop them.
    let first: Option<String> = sqlx::query_scalar(
        "SELECT MIN(created_at) FROM budget_incidents WHERE company_id = ? \
           AND threshold_type = 'hard' AND created_at <= ? \
           AND (resolved_at IS NULL OR resolved_at >= ?)",
    )
    .bind(company.to_owned())
    .bind(since.clone())
    .bind(since.clone())
    .fetch_one(conn)
    .await?;
    Ok(first.or(Some(since)))
}

impl Store {
    /// Have the tasks go on whose runs a budget stopped, once each, now that
    /// somebody raised it. Not those that another budget still stops, that were
    /// done all the same, or that are for programs which the server never starts.
    async fn go_on_after(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        (budget, since): (&Budget, &str),
        by: &str,
    ) -> StoreResult<()> {
        let sql = format!(
            "SELECT r.id, r.agent_id, COALESCE(b.project_id, i.project_id), \
               CAST(CASE WHEN {HAS_BEGUN} THEN 1 ELSE 0 END AS BIGINT) {RUNS} \
             WHERE r.company_id = ? AND {} AND r.status = 'cancelled' AND r.error_code = ? \
               AND r.finished_at >= ? AND i.id IS NOT NULL \
               AND r.invocation_source <> 'checkout' \
               AND (r.exit_code IS NULL OR r.exit_code <> 0) \
             ORDER BY r.created_at DESC, r.id DESC LIMIT {MOST_AGAIN}",
            runs_of(budget.scope)
        );
        let stopped: Vec<(String, String, Option<String>, i64)> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(company.to_string())
                .bind(budget.scope_id.clone())
                .bind(USED_BUDGET)
                .bind(since.to_owned())
                .fetch_all(&mut *conn)
                .await?;
        let mut again = Vec::new();
        for (run, agent, project, begun) in stopped {
            let run = super::parse_uuid("id", &run)?;
            if !starts_on(conn, company, super::parse_uuid("agent_id", &agent)?).await? {
                let word = "Not tried again: only its own clock starts the agent";
                note_on(conn, company, run, ("info", word, json!({}))).await?;
                continue;
            }
            let of = (Some(agent.as_str()), project.as_deref());
            let budgets = of_work_on(conn, &company.to_string(), of, now()).await?;
            if budgets.iter().any(|(budget, used)| budget.is_over(used)) {
                continue;
            }
            let ended = Ended::Raised {
                has_begun: begun > 0,
            };
            again.extend(follow_on(conn, company, run, ended).await?);
        }
        if again.is_empty() {
            return Ok(());
        }
        let who = if by == ITSELF { "system" } else { "user" };
        let action = "budget.cancelled_work_resume_requested";
        let details = json!({
            "scopeType": budget.scope.name(), "scopeId": budget.scope_id,
            "runCount": again.len(),
        });
        let entity = ("budget_policy", budget.id.as_str());
        self.log_activity_on(
            conn, company, who, by, action, entity.0, entity.1, None, None, &details,
        )
        .await
    }

    /// Say that a budget is near its end or used up, once for each time that it
    /// is for. Not again when somebody said that it shall stay so.
    async fn tell_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        (budget, used): (&Budget, &Used),
        kind: &'static str,
    ) -> StoreResult<()> {
        let from = match used.from.as_str() {
            "" => "1970-01-01T00:00:00.000Z",
            from => from,
        };
        let known: Option<String> = sqlx::query_scalar(
            "SELECT id FROM budget_incidents WHERE policy_id = ? AND window_start = ? \
               AND threshold_type = ? AND (status = 'open' \
                 OR (status = 'dismissed' AND amount_limit = ?)) LIMIT 1",
        )
        .bind(budget.id.clone())
        .bind(from.to_owned())
        .bind(kind)
        .bind(budget.cents)
        .fetch_optional(&mut *conn)
        .await?;
        if known.is_some() {
            return Ok(());
        }
        let observed = cost_spend_cents(used.gone());
        let approval = if kind == "hard" {
            let id = new_id();
            let asked = json!({
                "scopeType": budget.scope.name(),
                "scopeId": budget.scope_id,
                "metric": "billed_cents",
                "windowKind": budget.window,
                "thresholdType": kind,
                "budgetAmount": budget.cents,
                "observedAmount": observed,
                "observedAmountExact": cost_exact_cents(used.gone()),
                "warnPercent": budget.warn_percent,
                "windowStart": from,
                "windowEnd": used.to,
                "policyId": budget.id,
                "guidance": "Resolve pending or unpriced accounting, raise the budget, or keep \
                             the scope paused.",
            });
            let what = ApprovalType::BudgetOverrideRequired;
            Self::create_approval_on(&mut *conn, id, company, &what, None, None, &asked).await?;
            Some(id.to_string())
        } else {
            None
        };
        let (id, stamp) = (new_id().to_string(), fmt_time(now()));
        sqlx::query(
            "INSERT INTO budget_incidents (id, company_id, policy_id, scope_type, scope_id, \
               metric, window_kind, window_start, window_end, threshold_type, amount_limit, \
               amount_observed_sub_cents, approval_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'billed_cents', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.clone())
        .bind(company.to_string())
        .bind(budget.id.clone())
        .bind(budget.scope.name())
        .bind(budget.scope_id.clone())
        .bind(budget.window.clone())
        .bind(from.to_owned())
        .bind(used.to.clone())
        .bind(kind)
        .bind(budget.cents)
        .bind(used.gone())
        .bind(approval.clone())
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *conn)
        .await?;
        let action = match kind {
            "hard" => "budget.hard_threshold_crossed",
            _ => "budget.soft_threshold_crossed",
        };
        let details = json!({
            "scopeType": budget.scope.name(),
            "scopeId": budget.scope_id,
            "amountObserved": observed,
            "amountLimit": budget.cents,
            "approvalId": approval,
        });
        let entity = ("budget_incident", id.as_str());
        self.log_activity_on(
            conn, company, "system", ITSELF, action, entity.0, entity.1, None, None, &details,
        )
        .await
    }

    /// Bring what is said about the budgets of a company, and which of its
    /// agents are paused for them, to what was used.
    async fn judge_on(
        &self,
        conn: &mut AnyConnection,
        company: Uuid,
        at: OffsetDateTime,
        by: &str,
    ) -> StoreResult<Vec<Uuid>> {
        let id = company.to_string();
        let (mut over, mut ends) = (Vec::new(), Vec::new());
        // Nobody has to say what one that is gone may spend.
        let ended: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM agents WHERE company_id = ? AND status = 'terminated'",
        )
        .bind(id.clone())
        .fetch_all(&mut *conn)
        .await?;
        for budget in all_on(conn, &id).await? {
            let is_ended = budget.scope == Scope::Agent && ended.contains(&budget.scope_id);
            if is_ended || !budget.counts() {
                close_on(conn, &budget, "hard", by).await?;
                close_on(conn, &budget, "soft", by).await?;
                continue;
            }
            let used = used_on(conn, &id, &budget, at).await?;
            if budget.is_over(&used) {
                self.tell_on(conn, company, (&budget, &used), "hard")
                    .await?;
                if budget.scope == Scope::Agent {
                    over.push(budget.scope_id.clone());
                }
                close_on(conn, &budget, "soft", by).await?;
                ends.push((budget, used));
                continue;
            }
            close_on(conn, &budget, "hard", by).await?;
            if budget.warns && budget.is_near(&used) {
                self.tell_on(conn, company, (&budget, &used), "soft")
                    .await?;
            } else {
                close_on(conn, &budget, "soft", by).await?;
            }
        }
        // After all is told, as that says from when on runs were stopped.
        let mut stopped = Vec::new();
        for (budget, used) in &ends {
            stopped.extend(stop_on(conn, company, budget, used).await?);
        }
        let paused: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM agents WHERE company_id = ? AND status = 'paused' \
               AND pause_reason = 'budget'",
        )
        .bind(id.clone())
        .fetch_all(&mut *conn)
        .await?;
        let stamp = fmt_time(now());
        for agent in paused.iter().filter(|agent| !over.contains(*agent)) {
            sqlx::query(
                "UPDATE agents SET status = 'idle', pause_reason = NULL, paused_at = NULL, \
                   updated_at = ? \
                 WHERE id = ? AND company_id = ? AND status = 'paused' AND pause_reason = 'budget'",
            )
            .bind(stamp.clone())
            .bind(agent.clone())
            .bind(id.clone())
            .execute(&mut *conn)
            .await?;
        }
        for agent in &over {
            sqlx::query(
                "UPDATE agents SET status = 'paused', pause_reason = 'budget', paused_at = ?, \
                   updated_at = ? WHERE id = ? AND company_id = ? \
                   AND status NOT IN ('paused', 'pending_approval', 'terminated')",
            )
            .bind(stamp.clone())
            .bind(stamp.clone())
            .bind(agent.clone())
            .bind(id.clone())
            .execute(&mut *conn)
            .await?;
        }
        Ok(stopped)
    }

    /// The same, for a company in which something was booked. Returns the runs
    /// that it stopped, whose programs may still work.
    pub async fn judge_budgets(&self, company: Uuid, at: OffsetDateTime) -> StoreResult<Vec<Uuid>> {
        let mut tx = self.begin_tree_write(company).await?;
        let stopped = self.judge_on(&mut tx, company, at, ITSELF).await?;
        tx.commit().await?;
        Ok(stopped)
    }

    /// Keep what a run said it cost so far. False when that is known already.
    pub async fn note_cost_so_far(&self, run: Uuid, sub_cents: i64) -> StoreResult<bool> {
        let done = sqlx::query(
            "UPDATE budget_reservations SET observed_sub_cents = ? \
             WHERE run_id = ? AND state = 'held' AND observed_sub_cents < ?",
        )
        .bind(sub_cents)
        .bind(run.to_string())
        .bind(sub_cents)
        .execute(self.pool())
        .await?;
        Ok(done.rows_affected() > 0)
    }

    pub async fn company_of_run(&self, run: Uuid) -> StoreResult<Option<Uuid>> {
        let found: Option<String> =
            sqlx::query_scalar("SELECT company_id FROM heartbeat_runs WHERE id = ?")
                .bind(run.to_string())
                .fetch_optional(self.pool())
                .await?;
        found.map(|id| super::parse_uuid("id", &id)).transpose()
    }

    /// The companies that have a budget, or an agent that waits for one.
    pub async fn companies_with_budgets(&self) -> StoreResult<Vec<Uuid>> {
        let ids: Vec<String> = sqlx::query_scalar(
            "SELECT c.id FROM companies c WHERE c.status <> 'archived' AND ( \
               c.budget_monthly_cents > 0 \
               OR EXISTS (SELECT 1 FROM budget_policies p WHERE p.company_id = c.id \
                 AND p.is_active = 1 AND p.amount_cents > 0) \
               OR EXISTS (SELECT 1 FROM budget_incidents i WHERE i.company_id = c.id \
                 AND i.status = 'open') \
               OR EXISTS (SELECT 1 FROM agents a WHERE a.company_id = c.id \
                 AND (a.budget_monthly_cents > 0 \
                   OR (a.status = 'paused' AND a.pause_reason = 'budget')))) \
             ORDER BY c.id",
        )
        .fetch_all(self.pool())
        .await?;
        ids.iter().map(|id| super::parse_uuid("id", id)).collect()
    }

    /// Free what is still held for runs that are over and used nothing.
    pub async fn let_go_of_leftovers(&self) -> StoreResult<u64> {
        let sql = format!(
            "UPDATE budget_reservations SET state = 'released', settled_at = ? \
             WHERE state = 'held' AND observed_sub_cents = 0 AND run_id IN (SELECT id FROM heartbeat_runs \
               WHERE cost_accounting_pending = 0 AND status IN {OVER})"
        );
        let done = sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(fmt_time(now()))
            .execute(self.pool())
            .await?;
        Ok(done.rows_affected())
    }

    /// The runs that are over for long, said what they cost, and were never
    /// booked, as when the server broke off. With that cost, in sub-cents, and
    /// where they worked, as it is said for the books.
    pub async fn costs_left_behind(
        &self,
        at: OffsetDateTime,
    ) -> StoreResult<Vec<(Uuid, i64, Value)>> {
        let sql = format!(
            "SELECT r.id, b.observed_sub_cents, r.issue_id, b.project_id \
             FROM budget_reservations b JOIN heartbeat_runs r ON r.id = b.run_id \
             WHERE b.state = 'held' AND b.observed_sub_cents > 0 AND r.status IN {OVER} \
               AND r.cost_accounting_pending = 0 AND r.finished_at < ? ORDER BY r.id LIMIT 100"
        );
        let found: Vec<(String, i64, Option<String>, Option<String>)> =
            sqlx::query_as(sqlx::AssertSqlSafe(sql))
                .bind(fmt_time(at - LEFT_BEHIND))
                .fetch_all(self.pool())
                .await?;
        let read = |(run, sum, issue, project): (String, i64, Option<String>, Option<String>)| {
            let place = json!({ "issueId": issue, "projectId": project });
            Ok((super::parse_uuid("id", &run)?, sum, place))
        };
        found.into_iter().map(read).collect()
    }

    /// End a run that was about to begin although a budget has paused its agent,
    /// so that it goes on when that is raised. `None` if it is paused no more, or
    /// for another reason.
    pub async fn stop_for_paused_budget(
        &self,
        run: &HeartbeatRun,
    ) -> StoreResult<Option<HeartbeatRun>> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let paused: Option<String> = sqlx::query_scalar(
            "SELECT id FROM agents WHERE id = ? AND company_id = ? \
               AND status = 'paused' AND pause_reason = 'budget'",
        )
        .bind(run.agent_id.to_string())
        .bind(run.company_id.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        if paused.is_none() {
            return Ok(None);
        }
        let end = RunSettlement {
            error: Some(USED_BUDGET),
            code: Some(USED_BUDGET),
            ..Default::default()
        };
        let (company, status) = (run.company_id, HeartbeatRunStatus::Cancelled);
        let settled = Self::settle_run_on(&mut tx, run.id, company, status, &end, true).await?;
        let word = "Not begun: a budget of the agent is used up";
        note_on(&mut tx, company, run.id, ("warn", word, json!({}))).await?;
        tx.commit().await?;
        Ok(Some(settled))
    }

    /// Why an agent may not begin with anything, as far as its budgets go.
    pub async fn budget_block(&self, company: Uuid, agent: Uuid) -> StoreResult<Option<Block>> {
        let mut tx = self.begin_write().await?;
        let block = block_on(&mut tx, company, Some(agent), now()).await?;
        tx.commit().await?;
        Ok(block)
    }

    /// Whether a run may begin. If so, money is held for it until it is booked.
    pub async fn admit_run(
        &self,
        run: &HeartbeatRun,
        at: OffsetDateTime,
    ) -> StoreResult<Admission> {
        let mut tx = self.begin_tree_write(run.company_id).await?;
        let (company, agent) = (run.company_id.to_string(), run.agent_id.to_string());
        let project: Option<Option<String>> = match run.issue_id {
            Some(issue) => {
                let sql = "SELECT project_id FROM issues WHERE id = ? AND company_id = ?";
                sqlx::query_scalar(sql)
                    .bind(issue.to_string())
                    .bind(company.clone())
                    .fetch_optional(&mut *tx)
                    .await?
            }
            None => None,
        };
        let project = project.flatten();
        // It can have begun before, and holds nothing twice.
        let_go_on(&mut tx, &run.id.to_string(), "released").await?;
        let whose = (Some(agent.as_str()), project.as_deref());
        let budgets = of_work_on(&mut tx, &company, whose, at).await?;
        let over = budgets.iter().find(|(budget, used)| budget.is_over(used));
        if let Some((budget, used)) = over {
            let block = budget.block(used);
            // That stops this run, too.
            self.judge_on(&mut tx, run.company_id, at, ITSELF).await?;
            tx.commit().await?;
            return Ok(Admission::Over(block));
        }
        let mut amount = budgets
            .iter()
            .map(|(budget, _)| budget.held_for_each)
            .max()
            .unwrap_or(0);
        for (budget, used) in &budgets {
            let left = budget.limit() - used.gone() - used.held;
            if used.held > 0 && (left <= 0 || amount > left) {
                return Ok(Admission::Later);
            }
            // Nobody else is there to wait for.
            amount = amount.min(left);
        }
        sqlx::query(
            "INSERT INTO budget_reservations (id, company_id, run_id, agent_id, project_id, \
               amount_sub_cents, state, provider_started_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'held', ?, ?) \
             ON CONFLICT (company_id, run_id) DO UPDATE SET state = 'held', settled_at = NULL, \
               amount_sub_cents = excluded.amount_sub_cents, project_id = excluded.project_id",
        )
        .bind(new_id().to_string())
        .bind(company)
        .bind(run.id.to_string())
        .bind(agent)
        .bind(project)
        .bind(amount)
        .bind(fmt_time(at))
        .bind(fmt_time(at))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(Admission::Yes)
    }

    /// End a run before it did anything, and have it begin again when others may
    /// have given back what they hold.
    pub async fn wait_for_money(&self, run: Uuid) -> StoreResult<HeartbeatRun> {
        let end = RunSettlement {
            error: Some("Available budget is reserved by unfinished runs. This run begins later."),
            ended: Some(Ended::ForMoney),
            ..RunSettlement::default()
        };
        self.settle_run_with(run, HeartbeatRunStatus::Cancelled, &end)
            .await
    }

    /// The name of what a budget is for, and why it is paused.
    async fn scope_on(
        conn: &mut AnyConnection,
        company: &str,
        scope: Scope,
        id: &str,
    ) -> StoreResult<Option<(String, Option<String>)>> {
        let sql = match scope {
            Scope::Company => {
                "SELECT name, CASE WHEN status = 'paused' THEN COALESCE(pause_reason, 'manual') \
                 END AS paused FROM companies WHERE id = ? AND id = ?"
            }
            Scope::Agent => {
                "SELECT name, CASE WHEN status = 'paused' THEN COALESCE(pause_reason, 'manual') \
                 END AS paused FROM agents WHERE company_id = ? AND id = ?"
            }
            Scope::Project => {
                "SELECT name, CAST(NULL AS TEXT) AS paused FROM projects \
                 WHERE company_id = ? AND id = ?"
            }
        };
        let row = sqlx::query(sql)
            .bind(company.to_owned())
            .bind(id.to_owned())
            .fetch_optional(conn)
            .await?;
        row.map(|row| Ok((text(&row, "name")?, opt_text(&row, "paused")?)))
            .transpose()
    }

    /// What was used of a budget, and how many runs that are over are still to be
    /// booked for it.
    async fn shown_on(
        conn: &mut AnyConnection,
        company: &str,
        budget: &Budget,
        at: OffsetDateTime,
    ) -> StoreResult<Value> {
        let used = used_on(conn, company, budget, at).await?;
        let scope = Self::scope_on(conn, company, budget.scope, &budget.scope_id).await?;
        let gone = || (format!("Deleted {}", budget.scope.name()), None);
        let (name, paused) = scope.unwrap_or_else(gone);
        let whose = match budget.scope {
            Scope::Company => "company_id = ?",
            Scope::Agent => "agent_id = ?",
            Scope::Project => {
                "CASE WHEN json_valid(usage_json) \
                 THEN json_extract(usage_json, '$.ledgerScope.projectId') END = ?"
            }
        };
        let sql = format!(
            "SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ? \
               AND cost_accounting_pending = 1 AND status IN {OVER} AND {whose}"
        );
        let pending: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(company.to_owned())
            .bind(budget.scope_id.clone())
            .fetch_one(conn)
            .await?;
        let mut shown = budget.shown(&used, &name, paused.as_deref());
        shown["companyId"] = json!(company);
        shown["pendingRunCount"] = json!(pending);
        Ok(shown)
    }

    /// Set a budget, and let go on what it allows now.
    pub async fn set_budget(
        &self,
        company: Uuid,
        (scope, scope_id, kind): (Scope, Uuid, &str),
        change: &BudgetChange,
        by: Option<&str>,
    ) -> StoreResult<Value> {
        let mut tx = self.begin_tree_write(company).await?;
        let (at, whole, one) = (now(), company.to_string(), scope_id.to_string());
        let of = Self::scope_on(&mut tx, &whole, scope, &one).await?;
        if of.is_none() {
            return Err(StoreError::NotFound(format!("budget {}", scope.name())));
        }
        let is_it = |budget: &Budget| {
            budget.scope == scope && budget.scope_id == one && budget.window == kind
        };
        let before = all_on(&mut tx, &whole).await?.into_iter().find(is_it);
        let Some(cents) = change.cents.or(before.as_ref().map(|budget| budget.cents)) else {
            let why = "Amount is required for a new budget policy";
            return Err(StoreError::InvalidData("amount".to_owned(), why.to_owned()));
        };
        let was = before.as_ref();
        let since = match was {
            Some(was) => stopped_since(&mut tx, &whole, was, at).await?,
            None => None,
        };
        // Whoever sets a limit where there was none means it. To change
        // something else of one that is off does not turn it on.
        let was_active = was.is_none_or(|budget| budget.cents == 0 || budget.is_active);
        let is_active = cents > 0 && change.is_active.unwrap_or(was_active);
        let id = was.map_or_else(|| new_id().to_string(), |budget| budget.id.clone());
        let stops = change
            .stops
            .unwrap_or(was.is_none_or(|budget| budget.cents == 0 || budget.stops));
        let unpriced = change
            .allows_unpriced
            .unwrap_or(was.is_some_and(|budget| budget.allows_unpriced));
        let stamp = fmt_time(at);
        sqlx::query(
            "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, window_kind, \
               amount_cents, warn_percent, hard_stop_enabled, unpriced_usage_policy, \
               notify_enabled, is_active, reservation_sub_cents, created_by_user_id, \
               updated_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (company_id, scope_type, scope_id, metric, window_kind) DO UPDATE SET \
               amount_cents = excluded.amount_cents, warn_percent = excluded.warn_percent, \
               hard_stop_enabled = excluded.hard_stop_enabled, \
               unpriced_usage_policy = excluded.unpriced_usage_policy, \
               notify_enabled = excluded.notify_enabled, is_active = excluded.is_active, \
               reservation_sub_cents = excluded.reservation_sub_cents, \
               updated_by_user_id = excluded.updated_by_user_id, updated_at = excluded.updated_at",
        )
        .bind(id.clone())
        .bind(whole.clone())
        .bind(scope.name())
        .bind(one.clone())
        .bind(kind.to_owned())
        .bind(cents)
        .bind(
            change
                .warn_percent
                .or(was.map(|budget| budget.warn_percent))
                .unwrap_or(USUAL_WARNING),
        )
        .bind(i64::from(stops))
        .bind(if unpriced { "allow" } else { "block" })
        .bind(i64::from(
            change
                .warns
                .unwrap_or(was.is_none_or(|budget| budget.warns)),
        ))
        .bind(i64::from(is_active))
        .bind(
            change
                .held_for_each
                .or(was.map(|budget| budget.held_for_each))
                .unwrap_or(0),
        )
        .bind(by.map(str::to_owned))
        .bind(by.map(str::to_owned))
        .bind(stamp.clone())
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
        if kind == MONTHLY {
            Self::write_down_on(&mut tx, (scope, &one), if is_active { cents } else { 0 }).await?;
        }
        self.judge_on(&mut tx, company, at, by.unwrap_or(ITSELF))
            .await?;
        self.log_activity_on(
            &mut tx,
            company,
            if by.is_some() { "user" } else { "system" },
            by.unwrap_or(ITSELF),
            "budget.policy_upserted",
            "budget_policy",
            &id,
            None,
            None,
            &json!({
                "scopeType": scope.name(), "scopeId": one, "amount": cents, "windowKind": kind,
            }),
        )
        .await?;
        let budgets = all_on(&mut tx, &whole).await?;
        let Some(budget) = budgets.iter().find(|budget| budget.id == id) else {
            return Err(StoreError::NotFound("budget policy".to_owned()));
        };
        if let Some(since) = since {
            let by = by.unwrap_or(ITSELF);
            self.go_on_after(&mut tx, company, (budget, &since), by)
                .await?;
        }
        let shown = Self::shown_on(&mut tx, &whole, budget, at).await?;
        tx.commit().await?;
        Ok(shown)
    }

    /// The company and its agents say their monthly budget, too.
    async fn write_down_on(
        conn: &mut AnyConnection,
        (scope, id): (Scope, &str),
        cents: i64,
    ) -> StoreResult<()> {
        let sql = match scope {
            Scope::Company => {
                "UPDATE companies SET budget_monthly_cents = ?, updated_at = ? WHERE id = ?"
            }
            Scope::Agent => {
                "UPDATE agents SET budget_monthly_cents = ?, updated_at = ? WHERE id = ?"
            }
            Scope::Project => return Ok(()),
        };
        sqlx::query(sql)
            .bind(cents)
            .bind(fmt_time(now()))
            .bind(id.to_owned())
            .execute(conn)
            .await?;
        Ok(())
    }

    /// All budgets of a company, and what is open about them.
    pub async fn budget_overview(&self, company: Uuid) -> StoreResult<Value> {
        let (at, id) = (now(), company.to_string());
        let mut tx = self.begin_write().await?;
        let mut budgets = Vec::new();
        for budget in all_on(&mut tx, &id).await? {
            budgets.push(Self::shown_on(&mut tx, &id, &budget, at).await?);
        }
        let mut open = Self::open_incidents_on(&mut tx, company).await?;
        for incident in &mut open {
            Self::name_on(&mut tx, &id, incident).await?;
        }
        tx.commit().await?;
        let paused = |scope: &str| {
            let of = budgets.iter().filter(|one| one["scopeType"] == scope);
            let of = of.filter(|one| one["paused"] == true);
            let ids: std::collections::BTreeSet<_> =
                of.filter_map(|one| one["scopeId"].as_str()).collect();
            ids.len()
        };
        let asked = open.iter().filter(|one| one["approvalStatus"] == "pending");
        Ok(json!({
            "companyId": id,
            "pausedAgentCount": paused("agent"),
            "pausedProjectCount": paused("project"),
            "pendingApprovalCount": asked.count(),
            "policies": budgets,
            "activeIncidents": open,
        }))
    }

    /// Say of what an incident is.
    async fn name_on(
        conn: &mut AnyConnection,
        company: &str,
        incident: &mut Value,
    ) -> StoreResult<()> {
        let kind = incident["scopeType"].as_str().unwrap_or_default();
        let id = incident["scopeId"].as_str().unwrap_or_default();
        let found = match Scope::named(kind) {
            Some(scope) => Self::scope_on(conn, company, scope, id).await?,
            None => None,
        };
        let name = found.map_or_else(|| format!("Deleted {kind}"), |(name, _)| name);
        incident["scopeName"] = json!(name);
        Ok(())
    }

    /// Keep an agent paused until somebody says otherwise, also when a budget
    /// had paused it before.
    pub async fn hold_by_hand(&self, agent: Uuid) -> StoreResult<()> {
        let stamp = fmt_time(now());
        sqlx::query(
            "UPDATE agents SET status = 'paused', pause_reason = 'manual', \
               paused_at = COALESCE(paused_at, ?), updated_at = ? \
             WHERE id = ? AND status NOT IN ('terminated', 'pending_approval')",
        )
        .bind(stamp.clone())
        .bind(stamp)
        .bind(agent.to_string())
        .execute(self.pool())
        .await?;
        Ok(())
    }

    /// What is open about a budget for which somebody was asked by this approval.
    pub async fn incident_asked_by(
        &self,
        company: Uuid,
        approval: Uuid,
    ) -> StoreResult<Option<Uuid>> {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT id FROM budget_incidents \
             WHERE approval_id = ? AND company_id = ? AND status = 'open' LIMIT 1",
        )
        .bind(approval.to_string())
        .bind(company.to_string())
        .fetch_optional(self.pool())
        .await?;
        found.map(|id| super::parse_uuid("id", &id)).transpose()
    }

    /// Which kind of thing an incident is about, and its id.
    pub async fn incident_scope(
        &self,
        company: Uuid,
        incident: Uuid,
    ) -> StoreResult<Option<(String, String)>> {
        let found: Option<(String, String)> = sqlx::query_as(
            "SELECT scope_type, scope_id FROM budget_incidents WHERE id = ? AND company_id = ?",
        )
        .bind(incident.to_string())
        .bind(company.to_string())
        .fetch_optional(self.pool())
        .await?;
        Ok(found)
    }

    /// Answer that a budget was used up.
    pub async fn answer_incident(
        &self,
        company: Uuid,
        incident: Uuid,
        answer: Answer,
        (by, note): (&str, Option<&str>),
    ) -> StoreResult<Value> {
        let mut tx = self.begin_tree_write(company).await?;
        let (at, id) = (now(), company.to_string());
        let row = sqlx::query(
            "SELECT policy_id, status, approval_id FROM budget_incidents \
             WHERE id = ? AND company_id = ?",
        )
        .bind(incident.to_string())
        .bind(id.clone())
        .fetch_optional(&mut *tx)
        .await?;
        let not_found = || StoreError::NotFound(format!("budget incident {incident}"));
        let row = row.ok_or_else(not_found)?;
        if text(&row, "status")? != "open" {
            let why = format!("budget incident {incident} is not open");
            return Err(StoreError::Conflict(why));
        }
        let policy = text(&row, "policy_id")?;
        let budgets = all_on(&mut tx, &id).await?;
        let budget = budgets.iter().find(|budget| budget.id == policy);
        let since = match budget {
            Some(budget) => stopped_since(&mut tx, &id, budget, at).await?,
            None => None,
        };
        let stamp = fmt_time(at);
        let (status, decided) = match answer {
            Answer::KeepPaused => ("dismissed", "rejected"),
            Answer::Raise(cents) => {
                let budget = budget.ok_or_else(not_found)?;
                let used = used_on(&mut tx, &id, budget, at).await?;
                let refused =
                    |why: &str| StoreError::InvalidData("amount".to_owned(), why.to_owned());
                if budget.is_unpriced(&used) {
                    return Err(refused(
                        "Resolve unpriced usage or explicitly allow it in the budget policy \
                         before resuming",
                    ));
                }
                if used.gone() >= cents.saturating_mul(SUB_CENTS_PER_CENT) {
                    return Err(refused("New budget must exceed current observed spend"));
                }
                sqlx::query(
                    "UPDATE budget_policies SET amount_cents = ?, is_active = 1, \
                       updated_by_user_id = ?, updated_at = ? WHERE id = ?",
                )
                .bind(cents)
                .bind(by.to_owned())
                .bind(stamp.clone())
                .bind(policy)
                .execute(&mut *tx)
                .await?;
                if budget.window == MONTHLY {
                    let of = (budget.scope, budget.scope_id.as_str());
                    Self::write_down_on(&mut tx, of, cents).await?;
                }
                ("resolved", "approved")
            }
        };
        sqlx::query(
            "UPDATE budget_incidents SET status = ?, resolved_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(stamp.clone())
        .bind(stamp.clone())
        .bind(incident.to_string())
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE approvals SET status = ?, decision_note = ?, decided_by_user_id = ?, \
               decided_at = ?, updated_at = ? WHERE id = ? AND company_id = ? \
               AND status IN ('pending', 'revision_requested')",
        )
        .bind(decided)
        .bind(note.map(str::to_owned))
        .bind(by.to_owned())
        .bind(stamp.clone())
        .bind(stamp)
        .bind(opt_text(&row, "approval_id")?)
        .bind(id.clone())
        .execute(&mut *tx)
        .await?;
        self.judge_on(&mut tx, company, at, by).await?;
        if let (Some(budget), Some(since), Answer::Raise(_)) = (budget, since, answer) {
            self.go_on_after(&mut tx, company, (budget, &since), by)
                .await?;
        }
        let mut shown = Self::incident_on(&mut tx, company, incident).await?;
        Self::name_on(&mut tx, &id, &mut shown).await?;
        let (action, amount) = match answer {
            Answer::KeepPaused => ("keep_paused", None),
            Answer::Raise(cents) => ("raise_budget_and_resume", Some(cents)),
        };
        self.log_activity_on(
            &mut tx,
            company,
            "user",
            by,
            "budget.incident_resolved",
            "budget_incident",
            &incident.to_string(),
            None,
            None,
            &json!({
                "action": action, "amount": amount,
                "scopeType": shown["scopeType"], "scopeId": shown["scopeId"],
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(shown)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    fn budget(cents: i64) -> Budget {
        Budget {
            id: "b".to_owned(),
            scope: Scope::Agent,
            scope_id: "a".to_owned(),
            window: MONTHLY.to_owned(),
            cents,
            warn_percent: 80,
            stops: true,
            warns: true,
            is_active: true,
            allows_unpriced: false,
            held_for_each: 0,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    #[test]
    fn a_month_is_from_its_first_day_to_that_of_the_next() {
        for (at, from, to) in [
            (datetime!(2026-01-31 23:59 UTC), "2026-01-01", "2026-02-01"),
            (datetime!(2026-12-01 00:00 UTC), "2026-12-01", "2027-01-01"),
            (datetime!(2028-02-29 12:00 UTC), "2028-02-01", "2028-03-01"),
            // It is still the month before in UTC.
            (datetime!(2026-04-01 01:00 +2), "2026-03-01", "2026-04-01"),
        ] {
            let (start, end) = window(MONTHLY, at);
            assert!(start.starts_with(from) && end.starts_with(to), "{at}");
        }
        assert_eq!(window(LIFETIME, now()).0, "");
    }

    #[test]
    fn what_a_budget_says_of_what_was_used() {
        let used = |cents: i64, unpriced: i64| Used {
            spent: cents * SUB_CENTS_PER_CENT,
            unpriced,
            ..Used::default()
        };
        let mut own = budget(10);
        assert!(!own.is_near(&used(7, 0)) && own.is_near(&used(8, 0)));
        assert!(!own.is_over(&used(9, 0)) && own.is_over(&used(10, 0)));
        assert!(own.is_over(&used(0, 1)));
        own.allows_unpriced = true;
        assert!(!own.is_over(&used(0, 1)));
        own.stops = false;
        assert!(!own.is_over(&used(11, 0)) && own.is_near(&used(11, 0)));
        let shown = own.shown(&used(11, 0), "Ada", None);
        assert_eq!(shown["status"], "hard_stop");
        assert_eq!(shown["utilizationPercent"], 110.0);
        assert_eq!(shown["remainingAmount"], 0.0);
        assert_eq!(shown["paused"], false);
        // None at all.
        let none = budget(0);
        assert!(!none.is_over(&used(11, 9)) && !none.is_near(&used(11, 0)));
    }

    /// As it was before the change, with what people had set.
    #[test]
    fn two_names_for_a_month_become_one() {
        sqlx::test_block_on(async {
            let store = Store::connect_memory().await.unwrap();
            let company = store.create_company("Company", "BUD").await.unwrap().id;
            let before = "DROP INDEX budget_reservations_held_run_idx; \
                ALTER TABLE budget_policies DROP COLUMN reservation_sub_cents; \
                UPDATE companies SET budget_monthly_cents = 50;";
            sqlx::raw_sql(before).execute(store.pool()).await.unwrap();
            for (id, scope, of, kind, cents, at) in [
                ("1", "company", None, "month", 100_i64, "2026-12-02"),
                ("2", "company", None, MONTHLY, 70, "2026-12-03"),
                ("3", "agent", Some("a"), "month", 9, "2026-12-03"),
                ("4", "agent", Some("a"), LIFETIME, 8, "2026-12-03"),
                ("5", "agent", Some("b"), "month", 9, "2026-12-03"),
                ("6", "agent", Some("b"), MONTHLY, 8, "2026-12-03"),
            ] {
                sqlx::query(
                    "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, \
                       window_kind, amount_cents, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                )
                .bind(id)
                .bind(company.to_string())
                .bind(scope)
                .bind(of.map_or_else(|| company.to_string(), str::to_owned))
                .bind(kind)
                .bind(cents)
                .bind(at)
                .bind(at)
                .execute(store.pool())
                .await
                .unwrap();
            }
            let change = include_str!("../migrations/0179_budgets_that_hold.sql");
            sqlx::raw_sql(change).execute(store.pool()).await.unwrap();
            let after: Vec<(String, i64, i64)> = sqlx::query_as(
                "SELECT window_kind, amount_cents, CAST(is_active AS BIGINT) \
                 FROM budget_policies ORDER BY id",
            )
            .fetch_all(store.pool())
            .await
            .unwrap();
            let after: Vec<_> = after
                .iter()
                .map(|(kind, cents, on)| (kind.as_str(), *cents, *on))
                .collect();
            let gone = "replaced";
            // The lower one of the company and its budget holds.
            assert_eq!(
                after,
                [
                    (gone, 100, 0),
                    (MONTHLY, 50, 1),
                    (MONTHLY, 9, 1),
                    (LIFETIME, 8, 1),
                    (gone, 9, 0),
                    (MONTHLY, 8, 1),
                ]
            );
        });
    }

    #[test]
    fn a_company_keeps_the_limit_that_stopped_it() {
        // The limit at the company, a budget of it with its window and whether it
        // is on and stops, and what holds after that.
        let cases = [
            (
                50_i64,
                Some((MONTHLY, 0_i64, 1_i64, 1_i64)),
                (50, 1, "allow"),
            ),
            (50, Some((MONTHLY, 30, 0, 1)), (50, 1, "allow")),
            (50, Some((MONTHLY, 30, 1, 0)), (50, 1, "allow")),
            (100, Some((MONTHLY, 30, 1, 1)), (30, 1, "allow")),
            (100, Some(("month", 50, 1, 1)), (100, 1, "allow")),
            (60, None, (60, 1, "allow")),
            // Somebody took it away. The next one is a new one.
            (0, Some(("month", 50, 1, 1)), (0, 0, "block")),
        ];
        sqlx::test_block_on(async {
            let store = Store::connect_memory().await.unwrap();
            let before = "DROP INDEX budget_reservations_held_run_idx; \
                ALTER TABLE budget_policies DROP COLUMN reservation_sub_cents;";
            sqlx::raw_sql(before).execute(store.pool()).await.unwrap();
            let mut companies = Vec::new();
            for (at, (limit, budget, _)) in cases.iter().enumerate() {
                let prefix = format!("BU{at}");
                let company = store.create_company("Company", &prefix).await.unwrap();
                let id = company.id.to_string();
                sqlx::query("UPDATE companies SET budget_monthly_cents = ? WHERE id = ?")
                    .bind(*limit)
                    .bind(id.clone())
                    .execute(store.pool())
                    .await
                    .unwrap();
                if let Some((window, cents, is_active, stops)) = budget {
                    sqlx::query(
                        "INSERT INTO budget_policies (id, company_id, scope_type, scope_id, \
                           window_kind, amount_cents, is_active, hard_stop_enabled, created_at, \
                           updated_at) VALUES (?, ?, 'company', ?, ?, ?, ?, ?, '2026', '2026')",
                    )
                    .bind(format!("budget-{at}"))
                    .bind(id.clone())
                    .bind(id.clone())
                    .bind(*window)
                    .bind(*cents)
                    .bind(*is_active)
                    .bind(*stops)
                    .execute(store.pool())
                    .await
                    .unwrap();
                }
                companies.push(id);
            }
            let change = include_str!("../migrations/0179_budgets_that_hold.sql");
            sqlx::raw_sql(change).execute(store.pool()).await.unwrap();
            for (id, (limit, budget, holds)) in companies.iter().zip(cases) {
                let (cents, is_active, stops, unpriced, at_company): (i64, i64, i64, String, i64) =
                    sqlx::query_as(
                        "SELECT p.amount_cents, CAST(p.is_active AS BIGINT), \
                           CAST(p.hard_stop_enabled AS BIGINT), p.unpriced_usage_policy, \
                           c.budget_monthly_cents \
                         FROM budget_policies p JOIN companies c ON c.id = p.scope_id \
                         WHERE p.company_id = ?",
                    )
                    .bind(id.clone())
                    .fetch_one(store.pool())
                    .await
                    .unwrap();
                let of = format!("{limit} {budget:?}");
                assert_eq!((cents, is_active, unpriced.as_str()), holds, "{of}");
                assert_eq!((stops, at_company), (1, cents), "{of}");
            }
        });
    }
}
