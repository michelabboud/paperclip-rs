//! Runs that the server has tried again by itself (P50; TS
//! `heartbeat/retries.ts`): when what they ask was too busy or their account
//! used up, when they had no turns left, and when the server ended under them.
//!
//! The next run is saved together with the end of the last one. It waits as
//! `scheduled_retry` until its time and is looked at again then.

use paperclip_domain::{HeartbeatRun, HeartbeatRunStatus, IssueStatus, now};
use serde_json::{Value, json};
use sqlx::{AnyConnection, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::task_wakes::waits_on;
use super::tree_control::{TaskNews, news_of_task};
use super::used_up::{USED_UP, WAITS};
use super::{
    RunSettlement, Store, StoreResult, fmt_time, json_text, new_id, opt_text, parse_time,
    parse_uuid, text,
};

/// What a run is told that waits for what others hold of a budget.
pub(super) const RESERVED: &str = "budget_reserved";
/// What it is told when a budget is used up.
pub const USED_BUDGET: &str = "budget_exceeded";

/// Whether a run `r` got as far as its program. The server cannot see that of
/// those that others work on, which began when they took the task.
pub(super) const HAS_BEGUN: &str = "(r.started_at IS NOT NULL AND (r.invocation_source = 'checkout' \
    OR EXISTS (SELECT 1 FROM heartbeat_run_events e WHERE e.run_id = r.id \
      AND e.event_type IN ('spawn', 'dispatched'))))";

/// Why the run after it waits.
pub(super) const WAITS_FOR_MONEY: &str = "budget_wait";
/// How long it waits, in minutes, each time that there is none yet.
const MONEY_WAITS: [i64; 4] = [1, 2, 5, 10];

/// Why a run ended that can be tried again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// Whom it asked had too much to do, under this name.
    Busy(&'static str),
    /// Its account is used up, until then if they said so.
    UsedUp(Option<OffsetDateTime>),
    /// It never began, as its account is used up until then.
    Held(OffsetDateTime),
    /// It never began, as others hold what is left of a budget.
    ForMoney,
    /// A budget was used up, and somebody raised it since. It may have been
    /// stopped before it began.
    Raised { has_begun: bool },
    /// It took as many turns as one run may.
    OutOfTurns,
    /// The server ended, under this name.
    Restarted(&'static str),
}

impl Ended {
    pub fn code(self) -> &'static str {
        match self {
            Self::Busy(code) | Self::Restarted(code) => code,
            Self::UsedUp(_) => USED_UP,
            Self::Held(_) => WAITS,
            Self::ForMoney => RESERVED,
            Self::Raised { .. } => USED_BUDGET,
            Self::OutOfTurns => "max_turns_exhausted",
        }
    }

    fn lane(self) -> Lane {
        match self {
            Self::Busy(_) | Self::UsedUp(_) => Lane::Failure,
            Self::Held(_) => Lane::Wait,
            Self::ForMoney => Lane::Money,
            Self::Raised { has_begun: true } => Lane::Raised,
            Self::Raised { has_begun: false } => Lane::RaisedFirst,
            Self::OutOfTurns => Lane::Turns,
            Self::Restarted(_) => Lane::Restart,
        }
    }
}

/// Each has a number of times of its own, which the runs that follow each
/// other share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lane {
    Failure,
    Wait,
    Money,
    Raised,
    RaisedFirst,
    Turns,
    Restart,
}

/// For runs that ended before they did anything.
const NEVER_BEGAN: [Lane; 3] = [Lane::Wait, Lane::Money, Lane::RaisedFirst];

impl Lane {
    /// The run that ended for it never did anything.
    fn never_began(self) -> bool {
        NEVER_BEGAN.contains(&self)
    }

    fn name(self) -> &'static str {
        match self {
            Self::Failure => "transient_failure",
            Self::Wait => "ai_connection_pool_wait",
            Self::Money => WAITS_FOR_MONEY,
            Self::Raised => "budget_resume",
            Self::RaisedFirst => "budget_resume_first",
            Self::Turns => "max_turns_continuation",
            Self::Restart => "server_restart",
        }
    }

    fn wake_reason(self) -> &'static str {
        match self {
            Self::Failure => "transient_failure_retry",
            Self::Wait => "provider_limit_retry",
            Self::Money => "budget_wait_retry",
            Self::Raised | Self::RaisedFirst => "budget_resume_retry",
            Self::Turns => "max_turns_continuation_retry",
            Self::Restart => "server_restart_retry",
        }
    }
}

const MOST_FAILURES: i64 = 2;
const MOST_RESTARTS: i64 = 6;
const RESTARTS_WITHIN: Duration = Duration::HOUR;
/// However long that takes, as a run can be what ends the server.
const MOST_RESTARTS_IN_ALL: i64 = 20;
/// The wait before the first, which each one after it doubles.
const FIRST_WAIT: Duration = Duration::seconds(30);
/// As long as it waits at most after a restart.
const LONGEST_WAIT: Duration = Duration::seconds(60);
/// How often an agent goes on after its last turn, unless its settings say so,
/// and what they can say at most.
const TURNS_AGAIN: i64 = 2;
const MOST_TURNS_AGAIN: i64 = 10;
const TURNS_WAIT_MS: i64 = 1_000;
const MOST_TURNS_WAIT_MS: i64 = 5 * 60 * 1_000;
/// An account that is free again later than this is for people to look at.
const LONGEST_USED_UP: Duration = Duration::days(8);
const MOST_AT_ONCE: i64 = 50;

/// What was tried before, along the runs that follow each other.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Counts {
    failures: i64,
    turns: i64,
    restarts: i64,
    restarts_since: Option<OffsetDateTime>,
    all_restarts: i64,
    for_money: i64,
}

impl Counts {
    fn read(value: &Value) -> Self {
        let count = |name: &str| value[name].as_i64().unwrap_or(0).max(0);
        let since = value["restartsSince"].as_str();
        Self {
            failures: count("failures"),
            turns: count("turns"),
            restarts: count("restarts"),
            restarts_since: since.and_then(|at| parse_time("restartsSince", at).ok()),
            all_restarts: count("allRestarts"),
            for_money: count("forMoney"),
        }
    }

    fn shown(&self) -> Value {
        json!({
            "failures": self.failures,
            "turns": self.turns,
            "restarts": self.restarts,
            "restartsSince": self.restarts_since.map(fmt_time),
            "allRestarts": self.all_restarts,
            "forMoney": self.for_money,
        })
    }
}

/// The next time, if there is one: which it is, how many there are and when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Next {
    attempt: i64,
    most: i64,
    at: OffsetDateTime,
}

/// `chance` is from 0 to 1 and spreads those that failed together.
fn wait(attempt: i64, chance: f64) -> Duration {
    let doubled = 1_i32 << (attempt - 1).clamp(0, 10);
    FIRST_WAIT * doubled * (0.8 + 0.4 * chance)
}

fn next(
    ended: Ended,
    settings: &Value,
    counts: &mut Counts,
    now: OffsetDateTime,
    chance: f64,
) -> Option<Next> {
    let (attempt, most, at) = match ended {
        Ended::Busy(_) | Ended::UsedUp(_) => {
            counts.failures += 1;
            let soonest = now + wait(counts.failures, chance);
            let at = match ended {
                // Else somebody has to look at the account.
                Ended::UsedUp(free) => {
                    let free = free.filter(|free| *free <= now + LONGEST_USED_UP)?;
                    free.max(soonest)
                }
                _ => soonest,
            };
            (counts.failures, MOST_FAILURES, at)
        }
        // Nothing was tried, so that nothing is counted.
        Ended::Held(until) => (1, 1, until.max(now)),
        Ended::ForMoney => {
            let last = MONEY_WAITS.len() - 1;
            let which = usize::try_from(counts.for_money).map_or(last, |which| which.min(last));
            counts.for_money += 1;
            (1, 1, now + Duration::minutes(MONEY_WAITS[which]))
        }
        Ended::Raised { .. } => (1, 1, now),
        Ended::OutOfTurns => {
            let asked = &settings["heartbeat"]["maxTurnContinuation"];
            if asked["enabled"] == json!(false) {
                return None;
            }
            let number = |name: &str, usual: i64, most: i64| {
                let asked = asked[name].as_f64().map(|asked| asked.floor() as i64);
                asked.unwrap_or(usual).clamp(0, most)
            };
            counts.turns += 1;
            let most = number("maxAttempts", TURNS_AGAIN, MOST_TURNS_AGAIN);
            let wait = number("delayMs", TURNS_WAIT_MS, MOST_TURNS_WAIT_MS);
            (counts.turns, most, now + Duration::milliseconds(wait))
        }
        Ended::Restarted(_) => {
            counts.all_restarts += 1;
            if counts.all_restarts > MOST_RESTARTS_IN_ALL {
                return None;
            }
            let since = counts
                .restarts_since
                .filter(|at| now - *at < RESTARTS_WITHIN);
            if since.is_none() {
                counts.restarts = 0;
                counts.restarts_since = Some(now);
            }
            counts.restarts += 1;
            // It is not the fault of the run, but it can be what ends it.
            let wait = match counts.restarts {
                1 => Duration::ZERO,
                again => wait(again - 1, chance).min(LONGEST_WAIT),
            };
            (counts.restarts, MOST_RESTARTS, now + wait)
        }
    };
    (attempt <= most).then_some(Next { attempt, most, at })
}

/// Why the next run cannot begin, in a word and in words.
type Stopped = (&'static str, &'static str);

/// Whether a run was to go on with what another one had begun, before it had to
/// wait for its account.
fn goes_on(context: &Value) -> bool {
    // Somebody spoke to it since, which is answered whatever became of the task.
    let said = context["wakeCommentIds"].as_array();
    if said.is_some_and(|said| !said.is_empty()) {
        return false;
    }
    let all = [Lane::Failure, Lane::Turns, Lane::Restart, Lane::Raised];
    let why = context["wakeReason"].as_str();
    all.iter().any(|lane| why == Some(lane.wake_reason()))
}

/// Whether an agent can go on with a task after this run.
async fn stopped_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: Uuid,
    lane: &str,
) -> StoreResult<Option<Stopped>> {
    let row = sqlx::query(
        "SELECT r.agent_id, r.issue_id, r.scope_kind, r.created_at, r.context_snapshot, \
         a.status AS agent_status, \
         c.status AS company_status, i.status AS task_status, i.assignee_agent_id \
         FROM heartbeat_runs r JOIN agents a ON a.id = r.agent_id \
         JOIN companies c ON c.id = r.company_id \
         LEFT JOIN issues i ON i.id = r.issue_id AND i.company_id = r.company_id \
         WHERE r.company_id = ? AND r.id = ?",
    )
    .bind(company.to_string())
    .bind(run.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let agent = text(&row, "agent_id")?;
    let is_away = ["paused", "terminated", "pending_approval"];
    if is_away.contains(&text(&row, "agent_status")?.as_str())
        || text(&row, "company_status")? != "active"
    {
        return Ok(Some(("agent_not_invokable", "The agent cannot run now")));
    }
    let Some(task) = opt_text(&row, "issue_id")? else {
        return Ok(match text(&row, "scope_kind")?.as_str() {
            "issue" => Some(("issue_not_found", "The task is gone")),
            _ => None,
        });
    };
    let given: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM case_handoffs WHERE source_run_id = ? AND issue_id = ? \
           AND destination_kind = 'agent' AND state <> 'cancelled'",
    )
    .bind(run.to_string())
    .bind(task.clone())
    .fetch_one(&mut *conn)
    .await?;
    if given > 0 || opt_text(&row, "assignee_agent_id")?.as_deref() != Some(agent.as_str()) {
        return Ok(Some(("issue_reassigned", "Somebody else has the task now")));
    }
    let status = opt_text(&row, "task_status")?.unwrap_or_default();
    let is = |one: IssueStatus| status == one.as_str();
    if is(IssueStatus::Done) || is(IssueStatus::Cancelled) {
        return Ok(Some(("issue_terminal_status", "The task is closed")));
    }
    // A run that never began is still the first one of whatever woke it, and
    // people can speak to an agent about any open task.
    let is_first = NEVER_BEGAN.iter().any(|one| lane == one.name());
    let is_due = !is_first
        || goes_on(&json_text(&row, "context_snapshot").unwrap_or_default())
        || matches!(news_of_task(&mut *conn, run).await?, TaskNews::Given);
    if is_due && is(IssueStatus::Backlog) {
        return Ok(Some(("issue_set_aside", "The task was set aside")));
    }
    if is_due && waits_on(&mut *conn, company, parse_uuid("issue_id", &task)?).await? {
        let why = "The task waits for others";
        return Ok(Some(("issue_dependencies_blocked", why)));
    }
    if lane == Lane::Turns.name() && !is(IssueStatus::InProgress) {
        let why = "The task is not being worked on any more";
        return Ok(Some(("issue_not_in_progress", why)));
    }
    // One that was taken back before it began does nothing.
    let sql = format!(
        "SELECT r.id FROM heartbeat_runs r WHERE r.company_id = ? AND r.agent_id = ? \
           AND r.issue_id = ? AND r.id <> ? AND (r.status IN ('queued', 'running') \
             OR (r.created_at > ? AND NOT (r.status = 'cancelled' AND NOT {HAS_BEGUN}))) LIMIT 1"
    );
    let taken: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(company.to_string())
        .bind(agent)
        .bind(task)
        .bind(run.to_string())
        .bind(text(&row, "created_at")?)
        .fetch_optional(conn)
        .await?;
    let why = "Another run takes care of the task";
    Ok(taken.map(|_| ("superseded_by_run", why)))
}

/// A word of the server in the log of a run.
pub(super) async fn note_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: Uuid,
    (level, word, more): (&str, &str, Value),
) -> StoreResult<()> {
    let stamp = fmt_time(now());
    let row = sqlx::query(
        "UPDATE heartbeat_runs SET next_event_seq = next_event_seq + 1 \
         WHERE company_id = ? AND id = ? RETURNING next_event_seq, agent_id",
    )
    .bind(company.to_string())
    .bind(run.to_string())
    .fetch_one(&mut *conn)
    .await?;
    let next: i64 = row.try_get("next_event_seq")?;
    sqlx::query(
        "INSERT INTO heartbeat_run_events (id, company_id, run_id, agent_id, seq, event_type, \
         stream, level, message, payload, created_at) \
         VALUES (?, ?, ?, ?, ?, 'lifecycle', 'system', ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company.to_string())
    .bind(run.to_string())
    .bind(text(&row, "agent_id")?)
    .bind(next - 1)
    .bind(level.to_owned())
    .bind(word.to_owned())
    .bind(more.to_string())
    .bind(stamp)
    .execute(conn)
    .await?;
    Ok(())
}

/// Save the run that follows this one, which has just ended, if one does.
pub(super) async fn follow_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: Uuid,
    ended: Ended,
) -> StoreResult<Option<Uuid>> {
    let row = sqlx::query(
        "SELECT r.agent_id, r.issue_id, r.scope_kind, r.invocation_source, r.trigger_detail, \
         r.responsible_user_id, r.retry_of_run_id, r.context_snapshot, a.runtime_config, \
         w.payload, \
         w.requested_by_actor_type, w.requested_by_actor_id, \
         (SELECT COUNT(*) FROM heartbeat_runs n WHERE n.retry_of_run_id = r.id) AS followed \
         FROM heartbeat_runs r JOIN agents a ON a.id = r.agent_id \
         LEFT JOIN agent_wakeup_requests w ON w.id = r.wakeup_request_id \
           AND w.company_id = r.company_id \
         WHERE r.company_id = ? AND r.id = ?",
    )
    .bind(company.to_string())
    .bind(run.to_string())
    .fetch_one(&mut *conn)
    .await?;
    // The timer of the agent comes again by itself.
    if text(&row, "invocation_source")? == "timer" || row.try_get::<i64, _>("followed")? > 0 {
        return Ok(None);
    }
    let lane = ended.lane();
    // One that never began still has to do what it was woken for, comments that
    // came while it waited included.
    let from = match lane {
        lane if lane.never_began() => "context_snapshot",
        _ => "payload",
    };
    let mut why = json_text(&row, from).unwrap_or_default();
    if !why.is_object() {
        why = json!({});
    }
    // Only the server writes that, and only for runs that follow others.
    let mut counts = match opt_text(&row, "retry_of_run_id")? {
        Some(_) => Counts::read(&why["retryCounts"]),
        None => Counts::default(),
    };
    let settings = json_text(&row, "runtime_config").unwrap_or_default();
    let chance = f64::from(Uuid::new_v4().as_bytes()[0]) / 255.0;
    let at = now();
    let Some(next) = next(ended, &settings, &mut counts, at, chance) else {
        let word = match ended {
            Ended::UsedUp(_) => "Not tried again: look at the account that this agent uses",
            _ => "Not tried again: it was tried as often as it may be",
        };
        let more = json!({ "retryReason": lane.name(), "errorCode": ended.code() });
        note_on(conn, company, run, ("warn", word, more)).await?;
        return Ok(None);
    };
    if let Some((code, word)) = stopped_on(conn, company, run, lane.name()).await? {
        let word = format!("Not tried again: {word}");
        let more = json!({ "retryReason": lane.name(), "reason": code });
        note_on(conn, company, run, ("info", &word, more)).await?;
        return Ok(None);
    }
    if let Some(fields) = why.as_object_mut().filter(|_| !lane.never_began()) {
        // Those belong to the run that ended.
        for name in ["_paperclipWakeContext", "wakeCommentIds"] {
            fields.remove(name);
        }
    }
    let due = fmt_time(next.at);
    if let Some(fields) = why.as_object_mut() {
        // Those are looked up anew for each run.
        for name in [
            BY_HAND,
            "activeTreeHold",
            "executionPolicy",
            "paperclipSecrets",
            "treeHoldInteraction",
        ] {
            fields.remove(name);
        }
    }
    let is_told = ["wakeReason", "reason"]
        .iter()
        .any(|name| why[*name].is_string());
    if !lane.never_began() || !is_told {
        why["wakeReason"] = json!(lane.wake_reason());
    }
    why["retryOfRunId"] = json!(run);
    why["retryReason"] = json!(lane.name());
    why["scheduledRetryAt"] = json!(due);
    why["scheduledRetryAttempt"] = json!(next.attempt);
    why["retryCounts"] = counts.shown();
    let (request, new) = (new_id(), new_id());
    let (stamp, why) = (fmt_time(at), why.to_string());
    sqlx::query(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, trigger_detail, \
         reason, payload, status, requested_by_actor_type, requested_by_actor_id, run_id, \
         requested_at, created_at, updated_at) \
         VALUES (?, ?, ?, 'automation', 'system', ?, ?, 'queued', ?, ?, ?, ?, ?, ?)",
    )
    .bind(request.to_string())
    .bind(company.to_string())
    .bind(text(&row, "agent_id")?)
    .bind(lane.wake_reason())
    .bind(&why)
    .bind(opt_text(&row, "requested_by_actor_type")?)
    .bind(opt_text(&row, "requested_by_actor_id")?)
    .bind(new.to_string())
    .bind(&stamp)
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
         invocation_source, trigger_detail, status, wakeup_request_id, context_snapshot, \
         created_at, updated_at, responsible_user_id, retry_of_run_id, scheduled_retry_at, \
         scheduled_retry_attempt, scheduled_retry_reason) \
         VALUES (?, ?, ?, ?, ?, 'automation', 'system', 'scheduled_retry', ?, ?, ?, ?, ?, ?, ?, \
         ?, ?)",
    )
    .bind(new.to_string())
    .bind(company.to_string())
    .bind(text(&row, "agent_id")?)
    .bind(text(&row, "scope_kind")?)
    .bind(opt_text(&row, "issue_id")?)
    .bind(request.to_string())
    .bind(&why)
    .bind(&stamp)
    .bind(&stamp)
    .bind(opt_text(&row, "responsible_user_id")?)
    .bind(run.to_string())
    .bind(&due)
    .bind(next.attempt)
    .bind(lane.name())
    .execute(&mut *conn)
    .await?;
    let word = match lane {
        Lane::Wait => format!("Waits for its AI account until {due}"),
        Lane::Money => format!("Waits until {due} for what other runs hold of the budget"),
        Lane::Raised | Lane::RaisedFirst => {
            "The budget was raised, so that another run goes on".to_owned()
        }
        _ => format!("Tried again at {due} ({} of {})", next.attempt, next.most),
    };
    let more = json!({
        "retryRunId": new,
        "retryReason": lane.name(),
        "scheduledRetryAttempt": next.attempt,
        "scheduledRetryAt": due,
        "maxAttempts": next.most,
    });
    note_on(conn, company, run, ("warn", &word, more)).await?;
    Ok(Some(new))
}

/// In the context of a run for which somebody did not want to wait.
pub const BY_HAND: &str = "startedByHand";

/// Have a run that waits begin now, or give it up. None when it waits no more.
pub(super) async fn begin_on(
    conn: &mut AnyConnection,
    company: Uuid,
    run: Uuid,
    is_by_hand: bool,
) -> StoreResult<Option<Result<(), Stopped>>> {
    let row = sqlx::query(
        "SELECT scheduled_retry_reason, context_snapshot FROM heartbeat_runs \
         WHERE company_id = ? AND id = ? \
         AND status = 'scheduled_retry' AND scheduled_retry_at IS NOT NULL",
    )
    .bind(company.to_string())
    .bind(run.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let lane = opt_text(&row, "scheduled_retry_reason")?.unwrap_or_default();
    let stamp = fmt_time(now());
    let stopped = stopped_on(conn, company, run, &lane).await?;
    let Some((code, word)) = stopped else {
        let mut context = json_text(&row, "context_snapshot").unwrap_or_default();
        if let Some(fields) = context.as_object_mut().filter(|_| is_by_hand) {
            fields.insert(BY_HAND.to_owned(), json!(true));
        }
        let context = context.is_object().then(|| context.to_string());
        sqlx::query(
            "UPDATE heartbeat_runs SET status = ?, updated_at = ?, \
             context_snapshot = COALESCE(?, context_snapshot) WHERE id = ?",
        )
        .bind(HeartbeatRunStatus::Queued.as_str())
        .bind(stamp)
        .bind(context)
        .bind(run.to_string())
        .execute(conn)
        .await?;
        return Ok(Some(Ok(())));
    };
    sqlx::query(
        "UPDATE heartbeat_runs SET status = ?, error = ?, error_code = ?, finished_at = ?, \
         updated_at = ? WHERE id = ?",
    )
    .bind(HeartbeatRunStatus::Cancelled.as_str())
    .bind(word)
    .bind(code)
    .bind(&stamp)
    .bind(&stamp)
    .bind(run.to_string())
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE agent_wakeup_requests SET status = 'cancelled', error = ?, finished_at = ?, \
         updated_at = ? WHERE company_id = ? AND run_id = ?",
    )
    .bind(word)
    .bind(&stamp)
    .bind(&stamp)
    .bind(company.to_string())
    .bind(run.to_string())
    .execute(conn)
    .await?;
    Ok(Some(Err((code, word))))
}

/// What became of a run that somebody does not want to wait for.
#[derive(Debug, Clone, PartialEq)]
pub struct BegunNow {
    /// In the words of the API.
    pub outcome: &'static str,
    pub message: String,
    /// The run as it is now, if there is one.
    pub run: Option<Value>,
}

impl Store {
    /// End a run that has not begun its work because the server ends, and have
    /// it tried again after that.
    pub async fn settle_run_at_shutdown(
        &self,
        run: Uuid,
        error: &str,
        ended: Ended,
    ) -> StoreResult<HeartbeatRun> {
        let company = self.get_run(run).await?.company_id;
        let mut tx = self.begin_tree_write(company).await?;
        let end = RunSettlement {
            error: Some(error),
            ended: Some(ended),
            ..RunSettlement::default()
        };
        let status = HeartbeatRunStatus::Cancelled;
        let settled = Self::settle_run_on(&mut tx, run, company, status, &end, false).await?;
        tx.commit().await?;
        Ok(settled)
    }

    /// Have the runs begin whose time has come, and say how many do.
    pub async fn begin_due_retries(&self, at: OffsetDateTime) -> StoreResult<usize> {
        let due: Vec<(String, String)> = sqlx::query_as(
            "SELECT id, company_id FROM heartbeat_runs WHERE status = 'scheduled_retry' \
             AND scheduled_retry_at <= ? ORDER BY scheduled_retry_at, id LIMIT ?",
        )
        .bind(fmt_time(at))
        .bind(MOST_AT_ONCE)
        .fetch_all(self.pool())
        .await?;
        let mut begun = 0;
        for (run, company) in due {
            match self.begin_due(&run, &company).await {
                Ok(true) => begun += 1,
                Ok(false) => {}
                // The others are not to wait for this one.
                Err(err) => tracing::error!(%err, run, "a run was not tried again"),
            }
        }
        Ok(begun)
    }

    async fn begin_due(&self, run: &str, company: &str) -> StoreResult<bool> {
        let (run, company) = (parse_uuid("id", run)?, parse_uuid("company_id", company)?);
        let mut tx = self.begin_tree_write(company).await?;
        let begins = begin_on(&mut tx, company, run, false).await? == Some(Ok(()));
        tx.commit().await?;
        Ok(begins)
    }

    /// Have the run that waits for a task begin now (TS
    /// `retryScheduledRetryNow`).
    pub async fn begin_retry_now(&self, company: Uuid, task: Uuid) -> StoreResult<BegunNow> {
        let mut tx = self.begin_tree_write(company).await?;
        let run: Option<String> = sqlx::query_scalar(
            "SELECT id FROM heartbeat_runs WHERE company_id = ? AND issue_id = ? \
             AND retry_of_run_id IS NOT NULL \
             AND status IN ('scheduled_retry', 'queued', 'running') \
             ORDER BY CASE WHEN status = 'scheduled_retry' THEN 0 ELSE 1 END, created_at DESC, \
             id DESC LIMIT 1",
        )
        .bind(company.to_string())
        .bind(task.to_string())
        .fetch_optional(&mut *tx)
        .await?;
        let Some(run) = run else {
            return Ok(BegunNow {
                outcome: "no_scheduled_retry",
                message: "No live scheduled retry exists for this issue".to_owned(),
                run: None,
            });
        };
        let run = parse_uuid("id", &run)?;
        let (outcome, message) = match begin_on(&mut tx, company, run, true).await? {
            Some(Ok(())) => (
                "promoted",
                "Scheduled retry was promoted to the queued run pool",
            ),
            Some(Err((_, word))) => ("gate_suppressed", word),
            None => ("already_promoted", "Scheduled retry was already promoted"),
        };
        let row = sqlx::query(
            "SELECT r.id, r.status, r.agent_id, a.name, r.retry_of_run_id, \
             r.scheduled_retry_at, CAST(r.scheduled_retry_attempt AS BIGINT) AS attempt, \
             r.scheduled_retry_reason, r.error, r.error_code FROM heartbeat_runs r \
             JOIN agents a ON a.id = r.agent_id WHERE r.id = ?",
        )
        .bind(run.to_string())
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        let shown = json!({
            "runId": run,
            "status": text(&row, "status")?,
            "agentId": text(&row, "agent_id")?,
            "agentName": text(&row, "name")?,
            "retryOfRunId": opt_text(&row, "retry_of_run_id")?,
            "scheduledRetryAt": opt_text(&row, "scheduled_retry_at")?,
            "scheduledRetryAttempt": row.try_get::<i64, _>("attempt")?,
            "scheduledRetryReason": opt_text(&row, "scheduled_retry_reason")?,
            "error": opt_text(&row, "error")?,
            "errorCode": opt_text(&row, "error_code")?,
        });
        Ok(BegunNow {
            outcome,
            message: message.to_owned(),
            run: Some(shown),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    const NOW: OffsetDateTime = datetime!(2026-12-25 12:00 UTC);

    fn times(ended: Ended, settings: &Value) -> Vec<Duration> {
        let mut counts = Counts::default();
        let mut waits = Vec::new();
        while let Some(next) = next(ended, settings, &mut counts, NOW, 0.5) {
            assert_eq!(next.attempt as usize, waits.len() + 1);
            waits.push(next.at - NOW);
            counts = Counts::read(&counts.shown());
        }
        waits
    }

    #[test]
    fn each_way_to_end_is_tried_again_so_many_times() {
        let none = json!({});
        let seconds = |all: &[i64]| {
            all.iter()
                .map(|s| Duration::seconds(*s))
                .collect::<Vec<_>>()
        };
        assert_eq!(times(Ended::Busy("x"), &none), seconds(&[30, 60]));
        assert_eq!(times(Ended::OutOfTurns, &none), seconds(&[1, 1]));
        assert_eq!(
            times(Ended::Restarted("x"), &none),
            seconds(&[0, 30, 60, 60, 60, 60])
        );
        let more = json!({ "maxAttempts": 99, "delayMs": 0 });
        let more = json!({ "heartbeat": { "maxTurnContinuation": more } });
        assert_eq!(times(Ended::OutOfTurns, &more).len(), 10);
        let off = json!({ "heartbeat": { "maxTurnContinuation": { "enabled": false } } });
        assert!(times(Ended::OutOfTurns, &off).is_empty());
    }

    #[test]
    fn a_word_said_meanwhile_is_answered() {
        let mut context = json!({ "wakeReason": Lane::Failure.wake_reason() });
        assert!(goes_on(&context));
        context["wakeCommentIds"] = json!([]);
        assert!(goes_on(&context));
        context["wakeCommentIds"] = json!(["one"]);
        assert!(!goes_on(&context));
        assert!(!goes_on(&json!({ "wakeReason": "issue_assigned" })));
    }

    #[test]
    fn an_account_is_tried_when_it_is_free_again() {
        let free = NOW + Duration::hours(3);
        let none = json!({});
        assert_eq!(
            times(Ended::UsedUp(Some(free)), &none)[0],
            Duration::hours(3)
        );
        assert!(times(Ended::UsedUp(None), &none).is_empty());
        let far = NOW + Duration::days(30);
        assert!(times(Ended::UsedUp(Some(far)), &none).is_empty());
    }

    #[test]
    fn a_run_that_never_began_waits_without_being_counted() {
        let mut counts = Counts {
            failures: 2,
            ..Counts::default()
        };
        let before = counts;
        let none = json!({});
        let until = NOW + Duration::hours(3);
        let at = |until, counts: &mut Counts| {
            let next = next(Ended::Held(until), &none, counts, NOW, 0.5);
            next.expect("a next run").at
        };
        assert_eq!(at(until, &mut counts), until);
        assert_eq!(at(NOW - Duration::HOUR, &mut counts), NOW);
        assert_eq!(counts, before);
    }

    #[test]
    fn restarts_long_ago_do_not_count() {
        let mut counts = Counts {
            failures: 1,
            restarts: 6,
            restarts_since: Some(NOW - Duration::hours(2)),
            ..Counts::default()
        };
        let next = next(Ended::Restarted("x"), &json!({}), &mut counts, NOW, 0.5);
        assert_eq!(next.unwrap().attempt, 1);
        assert_eq!((counts.failures, counts.restarts), (1, 1));
    }

    #[test]
    fn a_run_that_ends_the_server_does_not_go_on_for_ever() {
        let (mut counts, mut at, mut times) = (Counts::default(), NOW, 0);
        while next(Ended::Restarted("x"), &json!({}), &mut counts, at, 0.5).is_some() {
            times += 1;
            at += Duration::minutes(15);
        }
        assert_eq!(times, MOST_RESTARTS_IN_ALL);
    }

    #[test]
    fn who_waits_for_money_looks_less_and_less_often() {
        let mut counts = Counts::default();
        let mut waits = Vec::new();
        for _ in 0..5 {
            let next = next(Ended::ForMoney, &json!({}), &mut counts, NOW, 0.5);
            waits.push((next.unwrap().at - NOW).whole_minutes());
            counts = Counts::read(&counts.shown());
        }
        assert_eq!(waits, [1, 2, 5, 10, 10]);
    }
}
