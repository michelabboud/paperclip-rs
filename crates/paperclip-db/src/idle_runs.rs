//! Holds back more runs on a task when the last ones changed nothing (P123; TS
//! `services/issue-rewake-throttle.ts`).
//!
//! A program can ask for a run every few seconds, and agents can write to each
//! other without end. Each run costs money also when nothing comes of it. What
//! brings news, or comes from a person who wrote, is never held back.

use paperclip_domain::now;
use serde_json::{Value, json};
use sqlx::AnyConnection;
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

use super::outside_agents::starts_on;
use super::standing_tasks::PERSONS_ACTS;
use super::tree_control::active_pause;
use super::{
    StoreError, StoreResult, WakeupInput, fmt_time, new_id, opt_text, parse_time, parse_uuid,
    run_retries, text,
};

/// So many runs in a row may change nothing.
const FREE_RUNS: u32 = 2;
/// The pause after those. It doubles with each further one.
const FIRST_PAUSE: Duration = Duration::minutes(2);
const LONGEST_PAUSE: Duration = Duration::minutes(30);
/// Runs that ended longer ago do not count.
const LOOKS_BACK: Duration = Duration::hours(6);
/// So many of the last runs are looked at.
const MOST_RUNS: i64 = 8;
/// What a wake that was held back is filed as.
pub const HELD_BACK: &str = "issue_rewake_throttled";
/// What moves a task and is done by agents only.
const AGENTS_ACTS: &str = "('issue.completed', 'issue.thread_interaction_created', \
     'issue.work_product_created', 'issue.work_product_updated', 'issue.work_product_deleted')";
/// Set by the server when somebody had something said later. An agent that
/// reminds itself wants to hear it then.
pub const SAID_LATER: &str = "saidLater";
/// Reasons that say how it is with a task, and not that something happened.
const NO_NEWS: [&str; 4] = [
    "issue_assigned",
    "issue_continuation_needed",
    "issue_assignment_recovery",
    "issue_graph_liveness_backstop",
];

/// How a wake counts here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    News,
    NoNews,
    /// Somebody, often a program, just wants a run.
    Asked,
    /// Another agent wrote. What agents did since is no news then.
    AgentWrote,
}

fn kind_of(payload: &Value, actor_type: Option<&str>) -> Kind {
    if payload["forceFreshSession"] == json!(true) || payload[SAID_LATER] == json!(true) {
        return Kind::News;
    }
    let reason = payload.get("wakeReason").or_else(|| payload.get("reason"));
    match reason.and_then(Value::as_str) {
        Some("issue_commented" | "issue_reopened_via_comment") if actor_type == Some("agent") => {
            Kind::AgentWrote
        }
        Some(reason) if NO_NEWS.contains(&reason) => Kind::NoNews,
        Some(_) => Kind::News,
        // Answers and decisions say more.
        None => {
            let says_nothing = payload.as_object().is_some_and(|payload| {
                payload.keys().all(|key| {
                    ["issueId", "manualUserWake", run_retries::BY_HAND].contains(&key.as_str())
                })
            });
            match says_nothing && payload.get("issueId").is_some() {
                true => Kind::Asked,
                false => Kind::News,
            }
        }
    }
}

/// The pause after so many runs in a row that changed nothing.
fn pause_after(idle: u32) -> Option<Duration> {
    let more = idle.checked_sub(FREE_RUNS)?;
    // More would not fit, and is longer than the longest anyway.
    let pause = FIRST_PAUSE * 2_i32.pow(more.min(16));
    Some(pause.min(LONGEST_PAUSE))
}

/// Why a wake does not start a run now, if so. A pause is filed.
pub(super) async fn hold_back_on(
    conn: &mut AnyConnection,
    wake: &WakeupInput<'_>,
) -> StoreResult<Option<StoreError>> {
    let kind = kind_of(wake.payload, wake.actor_type);
    let Some(task) = wake.issue_id.filter(|_| kind != Kind::News) else {
        return Ok(None);
    };
    let at = now();
    let there = match kind {
        Kind::Asked => run_there_on(conn, wake, task).await?,
        _ => None,
    };
    let pause = match there {
        Some(_) => None,
        None => pause_on(conn, wake, task, kind, at).await?,
    };
    if there.is_none() && pause.is_none() {
        return Ok(None);
    }
    // What is paused is kept for later, one that was asked for once already is
    // answered with its run, and nobody starts some agents.
    if is_asked_again_on(conn, wake).await?
        || !starts_on(conn, wake.company_id, wake.agent_id).await?
        || active_pause(conn, wake.company_id, task).await?.is_some()
    {
        return Ok(None);
    }
    let Some((until, idle)) = pause else {
        return Ok(there.map(|run| StoreError::HasRun { run }));
    };
    let stamp = fmt_time(at);
    let mut payload = wake.payload.clone();
    payload["heartbeatSkip"] = json!({
        "reason": HELD_BACK,
        "requestedReason": wake.payload.get("wakeReason"),
        "noProgressStreak": idle,
        "nextAllowedAt": fmt_time(until),
    });
    sqlx::query(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, trigger_detail, \
           reason, payload, status, requested_by_actor_type, requested_by_actor_id, \
           idempotency_key, requested_at, finished_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, 'skipped', ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(wake.company_id.to_string())
    .bind(wake.agent_id.to_string())
    .bind(wake.source.to_owned())
    .bind(wake.trigger_detail.map(str::to_owned))
    .bind(HELD_BACK)
    .bind(payload.to_string())
    .bind(wake.actor_type.map(str::to_owned))
    .bind(wake.actor_id.map(str::to_owned))
    .bind(wake.idempotency_key.map(str::to_owned))
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp.clone())
    .bind(stamp)
    .execute(&mut *conn)
    .await?;
    Ok(Some(StoreError::HeldBack { until }))
}

async fn is_asked_again_on(conn: &mut AnyConnection, wake: &WakeupInput<'_>) -> StoreResult<bool> {
    let Some(key) = wake.idempotency_key else {
        return Ok(false);
    };
    let before: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM agent_wakeup_requests \
         WHERE company_id = ? AND idempotency_key = ? AND run_id IS NOT NULL LIMIT 1",
    )
    .bind(wake.company_id.to_string())
    .bind(key.to_owned())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(before.is_some())
}

/// Whether an entry `a` of the log says that something happened to its task. The
/// server files that it repaired one, which is nothing new.
fn is_act() -> String {
    format!(
        "((a.action IN {PERSONS_ACTS} OR a.action IN {AGENTS_ACTS}) \
          AND NOT (a.actor_type = 'system' AND a.action = 'issue.recovery_action_resolved'))"
    )
}

/// Until when the agent of a task has to pause there, and after how many runs
/// that changed nothing.
async fn pause_on(
    conn: &mut AnyConnection,
    wake: &WakeupInput<'_>,
    task: Uuid,
    kind: Kind,
    at: OffsetDateTime,
) -> StoreResult<Option<(OffsetDateTime, u32)>> {
    // It may just have asked the other one for this.
    if kind == Kind::AgentWrote && working_on(conn, wake, task).await?.is_some() {
        return Ok(None);
    }
    let is_act = is_act();
    // A new part of the task is filed on that part. SQLite takes the tables of a
    // CROSS JOIN in this order, and would read the whole log else.
    let runs = format!(
        "SELECT r.status, r.finished_at, (EXISTS (SELECT 1 FROM activity_log a \
             WHERE a.company_id = r.company_id AND a.entity_type = 'issue' \
               AND a.entity_id = r.issue_id AND a.run_id = r.id AND {is_act}) \
           OR EXISTS (SELECT 1 FROM issues c CROSS JOIN activity_log a \
             WHERE a.entity_id = c.id AND a.entity_type = 'issue' \
               AND a.company_id = c.company_id AND c.parent_id = r.issue_id AND c.company_id = r.company_id \
               AND a.run_id = r.id \
               AND a.action IN ('issue.created', 'issue.child_created'))) AS moved \
         FROM heartbeat_runs r \
         JOIN issues i ON i.id = r.issue_id AND i.assignee_agent_id = r.agent_id \
         WHERE r.company_id = ? AND r.agent_id = ? AND r.issue_id = ? AND r.finished_at >= ? \
         ORDER BY r.finished_at DESC, r.id DESC LIMIT {MOST_RUNS}"
    );
    let runs = sqlx::query(sqlx::AssertSqlSafe(runs))
        .bind(wake.company_id.to_string())
        .bind(wake.agent_id.to_string())
        .bind(task.to_string())
        .bind(fmt_time(at - LOOKS_BACK))
        .fetch_all(&mut *conn)
        .await?;
    let mut idle = 0;
    for run in &runs {
        // What follows on one that failed is there to repair it.
        if text(run, "status")? != "succeeded" || super::int(run, "moved")? != 0 {
            break;
        }
        idle += 1;
    }
    let (Some(last), Some(pause)) = (runs.first(), pause_after(idle)) else {
        return Ok(None);
    };
    let Some(ended) = opt_text(last, "finished_at")? else {
        return Ok(None);
    };
    let until = parse_time("finished_at", &ended)? + pause;
    if at >= until {
        return Ok(None);
    }
    let has_news = has_news_on(conn, wake, task, kind, (&ended, None)).await?;
    Ok((!has_news).then_some((until, idle)))
}

/// The run of the agent that is at work on a task, since when, and whether it
/// gave the task back and only has to end.
async fn working_on(
    conn: &mut AnyConnection,
    wake: &WakeupInput<'_>,
    task: Uuid,
) -> StoreResult<Option<(String, String, bool)>> {
    let run: Option<(String, String, i64)> = sqlx::query_as(
        "SELECT r.id, COALESCE(r.started_at, r.created_at), \
           CASE WHEN i.tree_released_execution_run_id = r.id THEN 1 ELSE 0 END \
         FROM heartbeat_runs r JOIN issues i ON i.id = r.issue_id \
         WHERE r.company_id = ? AND r.agent_id = ? AND r.issue_id = ? AND r.status = 'running' \
         ORDER BY r.created_at DESC, r.id DESC LIMIT 1",
    )
    .bind(wake.company_id.to_string())
    .bind(wake.agent_id.to_string())
    .bind(task.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    Ok(run.map(|(run, since, is_over)| (run, since, is_over != 0)))
}

/// The run that somebody just wants, if it is there already: one that waits, or
/// one at work since when nothing new came. Else a program that asks again and
/// again would have a whole row of them.
async fn run_there_on(
    conn: &mut AnyConnection,
    wake: &WakeupInput<'_>,
    task: Uuid,
) -> StoreResult<Option<Uuid>> {
    // One that was woken for something does not count, as it is for whom that
    // was from.
    let waits: Option<String> = sqlx::query_scalar(
        "SELECT id FROM heartbeat_runs WHERE company_id = ? AND agent_id = ? AND issue_id = ? \
           AND status = 'queued' AND retry_of_run_id IS NULL \
           AND json_extract(context_snapshot, '$.issueId') IS NOT NULL \
           AND json_extract(context_snapshot, '$.wakeReason') IS NULL \
           AND json_extract(context_snapshot, '$.reason') IS NULL \
           AND json_extract(context_snapshot, '$.mutation') IS NULL LIMIT 1",
    )
    .bind(wake.company_id.to_string())
    .bind(wake.agent_id.to_string())
    .bind(task.to_string())
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(run) = waits {
        return parse_uuid("id", &run).map(Some);
    }
    let Some((run, since, false)) = working_on(conn, wake, task).await? else {
        return Ok(None);
    };
    if has_news_on(conn, wake, task, Kind::Asked, (&since, Some(&run))).await? {
        return Ok(None);
    }
    parse_uuid("id", &run).map(Some)
}

/// Whether something new was filed on a task since then, other than by that run.
async fn has_news_on(
    conn: &mut AnyConnection,
    wake: &WakeupInput<'_>,
    task: Uuid,
    kind: Kind,
    (since, but_by): (&str, Option<&str>),
) -> StoreResult<bool> {
    let of_agents = match kind {
        Kind::AgentWrote => "AND a.actor_type <> 'agent'",
        _ => "",
    };
    let is_act = is_act();
    let news = format!(
        "SELECT 1 FROM activity_log a WHERE a.company_id = ? AND a.entity_type = 'issue' \
           AND a.entity_id = ? AND a.created_at > ? AND COALESCE(a.run_id, '') <> ? {of_agents} \
           AND {is_act} \
           AND COALESCE(json_extract(a.details, '$.origin'), '') <> 'fast_response' LIMIT 1"
    );
    let news: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(news))
        .bind(wake.company_id.to_string())
        .bind(task.to_string())
        .bind(since.to_owned())
        .bind(but_by.unwrap_or("none").to_owned())
        .fetch_optional(&mut *conn)
        .await?;
    Ok(news.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pause_doubles_up_to_half_an_hour() {
        let minutes = |idle| pause_after(idle).map(Duration::whole_minutes);
        assert_eq!((minutes(0), minutes(1)), (None, None));
        let all = [2, 3, 4, 5, 6, 7, 1_000].map(minutes);
        assert_eq!(all, [2, 4, 8, 16, 30, 30, 30].map(Some));
    }

    #[test]
    fn only_what_brings_no_news_can_be_held_back() {
        let of = |payload: Value| kind_of(&payload, Some("board"));
        for payload in [
            json!({ "issueId": "x" }),
            json!({ "issueId": "x", "manualUserWake": true }),
        ] {
            assert_eq!(of(payload.clone()), Kind::Asked, "{payload}");
        }
        for payload in [
            json!({ "wakeReason": "issue_assigned" }),
            json!({ "wakeReason": "issue_continuation_needed" }),
        ] {
            assert_eq!(of(payload.clone()), Kind::NoNews, "{payload}");
        }
        for payload in [
            json!({ "wakeReason": "issue_commented" }),
            json!({ "wakeReason": "issue_blockers_resolved" }),
            json!({ "wakeReason": "issue_assigned", "forceFreshSession": true }),
            json!({ "issueId": "x", "interactionId": "y", "mutation": "interaction" }),
            json!({ "decisionId": "x" }),
        ] {
            assert_eq!(of(payload.clone()), Kind::News, "{payload}");
        }
        let wrote = json!({ "wakeReason": "issue_commented" });
        assert_eq!(kind_of(&wrote, Some("agent")), Kind::AgentWrote);
        let reopened = json!({ "wakeReason": "issue_reopened_via_comment" });
        assert_eq!(kind_of(&reopened, Some("agent")), Kind::AgentWrote);
        let later = json!({ "wakeReason": "issue_commented", SAID_LATER: true });
        assert_eq!(kind_of(&later, Some("agent")), Kind::News);
    }
}
