//! Monitors: the agent of a task looks again later at something outside that
//! the task waits for (P41; TS `services/issue-monitors.ts` and the monitors
//! in `services/heartbeat/scheduling.ts`).

use std::time::Duration;

use paperclip_db::task_monitors::{MonitorEnd, NewMonitor, TaskMonitor};
use paperclip_db::{NewComment, NewIssue, StoreError, fmt_time};
use paperclip_domain::{AgentStatus, Issue, IssuePriority, IssueStatus, now};
use serde_json::{Map, Value, json};
use time::format_description::well_known::Rfc3339;
use time::{OffsetDateTime, UtcOffset};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::heartbeat;
use super::task_giving::{self, Given};
use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_issues::board_user_id;
use crate::routes_privacy::note_change;

pub(crate) const LONGEST_NOTES: usize = 500;
const LONGEST_NAME: usize = 120;
const LONGEST_REF: usize = 500;
const MOST_ATTEMPTS: i64 = 100;
/// What the server itself waits for in TS.
const RESERVED_NAME: &str = "AI provider quota";
const WAKE_OWNER: &str = "wake_owner";
const TELL_BOARD: &str = "escalate_to_board";
const NEW_TASK: &str = "create_recovery_issue";

/// What a request wants of the monitor of a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Wanted {
    Clear,
    Set { at: String, what: Box<NewMonitor> },
}

/// Read `monitor` of an `executionPolicy`. None when it is not there.
pub(crate) fn asked(policy: &Value, by: &Actor) -> Result<Option<Wanted>, ApiError> {
    let Some(said) = policy.get("monitor") else {
        return Ok(None);
    };
    if said.is_null() {
        return Ok(Some(Wanted::Clear));
    }
    let wrong = |what: &str| ApiError::validation(format!("executionPolicy.monitor{what}"));
    let said = said
        .as_object()
        .ok_or_else(|| wrong(" must be an object or null"))?;
    let words = |name: &str, most: usize| match said.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if text.trim().chars().count() <= most => {
            let text = text.trim();
            Ok((!text.is_empty()).then(|| text.to_owned()))
        }
        Some(_) => Err(wrong(&format!(
            ".{name} must be a text of at most {most} characters"
        ))),
    };
    let one_of = |name: &str, all: &[&str]| match said.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => match value.as_str().filter(|text| all.contains(text)) {
            Some(text) => Ok(Some(text.to_owned())),
            None => Err(wrong(&format!(".{name} must be one of {}", all.join(", ")))),
        },
    };
    let when = |name: &str| match said.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_str()
            .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok())
            // In our time it can be past the last year that there is.
            .and_then(|time| time.checked_to_offset(UtcOffset::UTC))
            .map(Some)
            .ok_or_else(|| {
                wrong(&format!(
                    ".{name} must be a time such as 2026-01-31T12:00:00Z"
                ))
            }),
    };
    let at = when("nextCheckAt")?.ok_or_else(|| wrong(".nextCheckAt is required"))?;
    if at <= now() {
        return Err(wrong(".nextCheckAt must be in the future"));
    }
    let timeout_at = when("timeoutAt")?;
    if timeout_at.is_some_and(|timeout| timeout <= at) {
        return Err(wrong(".timeoutAt must be later than nextCheckAt"));
    }
    let max_attempts = match said.get("maxAttempts") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let most = value.as_i64();
            let most = most.filter(|most| (1..=MOST_ATTEMPTS).contains(most));
            Some(most.ok_or_else(|| wrong(".maxAttempts must be a whole number up to 100"))?)
        }
    };
    let service_name = words("serviceName", LONGEST_NAME)?;
    if service_name.as_deref() == Some(RESERVED_NAME) {
        return Err(wrong(".serviceName is a name that only the server uses"));
    }
    let scheduled_by = match by {
        Actor::Agent { .. } => "assignee",
        _ => "board",
    };
    Ok(Some(Wanted::Set {
        at: fmt_time(at),
        what: Box::new(NewMonitor {
            notes: words("notes", LONGEST_NOTES)?,
            scheduled_by: scheduled_by.to_owned(),
            set_by_run: by.run_id(),
            kind: one_of("kind", &["external_service"])?,
            service_name,
            has_external_ref: words("externalRef", LONGEST_REF)?.is_some(),
            timeout_at: timeout_at.map(fmt_time),
            max_attempts,
            recovery_policy: one_of("recoveryPolicy", &[WAKE_OWNER, TELL_BOARD, NEW_TASK])?,
        }),
    }))
}

/// Refuse an `executionPolicy` of an agent that would change more than the
/// monitor. It may send the rest as it is, but nothing of it is saved.
pub(crate) fn refuse_more(saved: Option<&Value>, said: &Value) -> Result<(), ApiError> {
    let nothing = Map::new();
    let saved = saved.and_then(Value::as_object).unwrap_or(&nothing);
    let is_default = |name: &str, value: &Value| match name {
        "mode" => value == "normal",
        "commentRequired" => value == true,
        "stages" => value.as_array().is_some_and(Vec::is_empty),
        _ => value.is_null(),
    };
    let fields = said.as_object();
    let is_same = fields.is_some_and(|fields| {
        fields
            .iter()
            .filter(|(name, _)| *name != "monitor")
            .all(|(name, value)| match saved.get(name) {
                Some(saved) => saved == value,
                None => is_default(name, value),
            })
    });
    if is_same {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "executionPolicy can only be set by board users. Agents can set its monitor.",
    ))
}

/// Why a task has no monitor, if it can have none like this.
fn refused(status: IssueStatus, task: &Issue) -> Option<&'static str> {
    match status {
        IssueStatus::Done => Some("done"),
        IssueStatus::Cancelled => Some("cancelled"),
        _ if task.assignee_agent_id.is_none() || task.assignee_user_id.is_some() => {
            Some("invalid_assignee")
        }
        IssueStatus::InProgress | IssueStatus::InReview => None,
        _ => Some("invalid_status"),
    }
}

/// Whether nothing more comes of it than that the agent that wanted it looks.
fn wakes_itself(what: &NewMonitor) -> bool {
    let recovery = what.recovery_policy.as_deref().unwrap_or(WAKE_OWNER);
    recovery == WAKE_OWNER && what.scheduled_by == "assignee"
}

fn refuse_without_trust() -> ApiError {
    ApiError::forbidden("A run that is not trusted can only have itself look at its own task again")
}

/// Whether somebody may do this to the monitor of `task`, which is `aim` with
/// this status once their change is saved.
pub(crate) async fn may_change(
    state: &AppState,
    actor: &Actor,
    (task, aim, status): (&Issue, &Issue, IssueStatus),
    wanted: &Wanted,
) -> Result<(), ApiError> {
    let store = &state.store;
    let had = store.task_monitor(task.id).await?;
    if let Actor::Agent { agent_id, .. } = actor {
        if task.assignee_agent_id != Some(*agent_id) {
            return Err(ApiError::forbidden(
                "Only the assignee agent or a board user can manage issue monitors",
            ));
        }
        let had = had.iter().filter(|had| had.is_scheduled);
        let mut both: Vec<_> = had.map(|had| &had.what).collect();
        if let Wanted::Set { what, .. } = wanted {
            both.push(what);
        }
        if !both.into_iter().all(wakes_itself) {
            let place = (task.id, task.project_id);
            let company = task.company_id;
            task_giving::require_trust(state, actor, company, place, refuse_without_trust).await?;
        }
    }
    let Wanted::Set { what, .. } = wanted else {
        return Ok(());
    };
    if refused(status, aim).is_some() {
        return Err(ApiError::validation(
            "Monitor can only be scheduled on issues assigned to an agent in in_progress or \
             in_review",
        ));
    }
    if what.recovery_policy.as_deref() == Some(NEW_TASK) {
        if store.is_for_a_monitor(task.id).await? {
            return Err(ApiError::validation(
                "This task was made for a monitor. Its own can only wake its owner or tell the \
                 board",
            ));
        }
        // The server makes it, but because this agent wants it.
        if matches!(actor, Actor::Agent { .. }) {
            let company = task.company_id;
            let new = Given::New {
                project: task.project_id,
                parent: Some(task.id),
            };
            let to = (aim.assignee_agent_id, None);
            task_giving::may_give(state, actor, company, new, to).await?;
            task_giving::may_reach(state, actor, company, None).await?;
        }
    }
    let count = had.map_or(0, |had| had.attempt_count);
    if what.max_attempts.is_some_and(|most| count >= most) {
        return Err(ApiError::validation(format!(
            "Monitor bounds are already exhausted: it ran {count} times"
        )));
    }
    Ok(())
}

/// Save what was wanted, and file it.
pub(crate) async fn change(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
    wanted: &Wanted,
) -> Result<(), ApiError> {
    let store = &state.store;
    let (action, details) = match wanted {
        Wanted::Set { at, what } => {
            store
                .schedule_monitor(task.company_id, task.id, at, what)
                .await?;
            let details = json!({
                "identifier": task.identifier,
                "nextCheckAt": at,
                "notes": what.notes,
                "serviceName": what.service_name,
                "timeoutAt": what.timeout_at,
                "maxAttempts": what.max_attempts,
                "recoveryPolicy": what.recovery_policy,
                "scheduledBy": what.scheduled_by,
            });
            ("issue.monitor_scheduled", details)
        }
        Wanted::Clear => {
            let Some(had) = store.task_monitor(task.id).await? else {
                return Ok(());
            };
            let Some(next) = &had.next_check_at else {
                return Ok(());
            };
            let end = MonitorEnd::Cleared("manual");
            if !store.end_monitor(task.id, next, end).await? {
                return Ok(());
            }
            ("issue.monitor_cleared", ended(task, &had, "manual"))
        }
    };
    note_change(
        state,
        actor,
        task.company_id,
        action,
        ("issue", task.id),
        &details,
    )
    .await;
    Ok(())
}

fn ended(task: &Issue, monitor: &TaskMonitor, why: &str) -> Value {
    json!({
        "identifier": task.identifier,
        "nextCheckAt": monitor.next_check_at,
        "attemptCount": monitor.attempt_count,
        "notes": monitor.what.notes,
        "serviceName": monitor.what.service_name,
        "timeoutAt": monitor.what.timeout_at,
        "maxAttempts": monitor.what.max_attempts,
        "recoveryPolicy": monitor.what.recovery_policy,
        "clearReason": why,
    })
}

/// End the monitor of a task that was closed, stopped or handed on.
pub(crate) async fn settle(state: &AppState, task: &Issue) {
    if let Err(err) = try_settle(state, task).await {
        // It is looked at again once it is due.
        tracing::error!(%err, issue = %task.id, "the monitor of a task was not ended");
    }
}

async fn try_settle(state: &AppState, task: &Issue) -> Result<(), StoreError> {
    let Some(why) = refused(task.status, task) else {
        return Ok(());
    };
    if let Some(monitor) = state.store.task_monitor(task.id).await? {
        clear(state, task, &monitor, why).await?;
    }
    Ok(())
}

/// Whether this one ended it.
async fn clear(
    state: &AppState,
    task: &Issue,
    monitor: &TaskMonitor,
    why: &str,
) -> Result<bool, StoreError> {
    let Some(next) = &monitor.next_check_at else {
        return Ok(false);
    };
    let end = MonitorEnd::Cleared(why);
    if !state.store.end_monitor(task.id, next, end).await? {
        return Ok(false);
    }
    file(
        state,
        task,
        "issue.monitor_cleared",
        &ended(task, monitor, why),
    )
    .await;
    Ok(true)
}

/// File what the server did.
async fn file(state: &AppState, task: &Issue, action: &str, details: &Value) {
    let (kind, who) = BY_SERVER;
    let id = task.id.to_string();
    let filed = state.store.log_activity(
        task.company_id,
        kind,
        who,
        action,
        "issue",
        &id,
        None,
        None,
        details,
    );
    if let Err(err) = filed.await {
        tracing::error!(%err, action, issue = %task.id, "change not filed in the activity feed");
    }
}

const BY_SERVER: (&str, &str) = ("system", "heartbeat_scheduler");

/// Show the monitor on a task as TS has it.
pub(crate) fn show_on(value: &mut Value, monitor: Option<&TaskMonitor>) {
    let what = monitor.map(|monitor| &monitor.what);
    value["monitorNextCheckAt"] = json!(monitor.and_then(|one| one.next_check_at.as_ref()));
    value["monitorLastTriggeredAt"] = json!(monitor.and_then(|one| one.last_triggered_at.as_ref()));
    value["monitorAttemptCount"] = json!(monitor.map_or(0, |one| one.attempt_count));
    value["monitorNotes"] = json!(what.and_then(|what| what.notes.as_ref()));
    value["monitorScheduledBy"] = json!(what.map(|what| &what.scheduled_by));
    let Some(monitor) = monitor else { return };
    let what = &monitor.what;
    let shared = json!({
        "nextCheckAt": monitor.next_check_at,
        "notes": what.notes,
        "scheduledBy": what.scheduled_by,
        "kind": what.kind,
        "serviceName": what.service_name,
        "externalRef": what.has_external_ref.then_some("[redacted]"),
        "timeoutAt": what.timeout_at,
        "maxAttempts": what.max_attempts,
        "recoveryPolicy": what.recovery_policy,
    });
    if monitor.is_scheduled {
        if !value["executionPolicy"].is_object() {
            value["executionPolicy"] = json!({});
        }
        value["executionPolicy"]["monitor"] = shared.clone();
    }
    let mut now = shared;
    now["status"] = json!(monitor.status);
    now["lastTriggeredAt"] = json!(monitor.last_triggered_at);
    now["attemptCount"] = json!(monitor.attempt_count);
    now["clearedAt"] = json!(monitor.cleared_at);
    now["clearReason"] = json!(monitor.clear_reason);
    if !value["executionState"].is_object() {
        value["executionState"] = json!({});
    }
    value["executionState"]["monitor"] = now;
}

/// Have the agent look now, because somebody wants that.
pub(crate) async fn check_now(
    state: &AppState,
    actor: &Actor,
    task: &Issue,
) -> Result<(), ApiError> {
    let monitor = state.store.task_monitor(task.id).await?;
    let monitor = monitor.filter(|monitor| monitor.is_scheduled);
    let monitor = monitor.ok_or_else(|| ApiError::conflict("Issue has no scheduled monitor"))?;
    let (kind, who) = match actor {
        Actor::Agent { agent_id, .. } => {
            if task.assignee_agent_id != Some(*agent_id) {
                return Err(ApiError::forbidden(
                    "Only the assignee agent or a board user can manage issue monitors",
                ));
            }
            if !wakes_itself(&monitor.what) {
                let (company, place) = (task.company_id, (task.id, task.project_id));
                task_giving::require_trust(state, actor, company, place, refuse_without_trust)
                    .await?;
            }
            ("agent", agent_id.to_string())
        }
        Actor::Board { .. } => ("board", board_user_id(actor)),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    // A person can want one look at a task that is blocked.
    let is_blocked = task.status == IssueStatus::Blocked && kind == "board";
    let status = match is_blocked {
        true => IssueStatus::InProgress,
        false => task.status,
    };
    match refused(status, task) {
        Some("invalid_assignee") => {
            return Err(ApiError::conflict(
                "Issue monitor requires an agent assignee",
            ));
        }
        Some(_) => {
            return Err(ApiError::conflict(
                "Issue monitor can only run while the issue is in progress or in review",
            ));
        }
        None => {}
    }
    match look(state, task, &monitor, now(), (kind, &who)).await {
        Ok(Look::Now) => Ok(()),
        Ok(Look::Ended) => Err(ApiError::conflict(
            "The monitor check did not start. Refresh the task to see its current state.",
        )),
        Ok(Look::NotYet(why)) => Err(ApiError::conflict(why)),
        Err(StoreError::IssuePaused(_)) => Err(ApiError::conflict(
            "The work on this task is paused. Resume it before you check.",
        )),
        Err(err) => Err(err.into()),
    }
}

/// What came of a monitor whose time has come.
enum Look {
    /// Its agent looks now.
    Now,
    /// Its agent cannot, for this reason. It is to be tried again.
    NotYet(&'static str),
    /// There is nothing to look at any more, or no more than so many times.
    Ended,
}

/// Why a run of this agent would be stopped before it did anything. The look
/// would be lost with it.
pub(crate) async fn cannot_work(
    state: &AppState,
    company: Uuid,
    agent: Uuid,
) -> Result<Option<&'static str>, StoreError> {
    let who = state.store.get_agent(agent).await?;
    if !paperclip_db::outside_agents::is_started_by_others(&who.runtime_config) {
        return Ok(Some("The agent of this task is not started by others."));
    }
    if matches!(
        who.status,
        AgentStatus::Paused | AgentStatus::Terminated | AgentStatus::PendingApproval
    ) {
        return Ok(Some("The agent of this task does not work at the moment."));
    }
    let spent = state.store.budget_block(company, agent).await?;
    Ok(spent.map(|_| "The agent of this task has reached its budget."))
}

/// Wake the agent of a task for its monitor, or do what was wanted for when a
/// limit is reached.
async fn look(
    state: &AppState,
    task: &Issue,
    monitor: &TaskMonitor,
    at: OffsetDateTime,
    (kind, who): (&str, &str),
) -> Result<Look, StoreError> {
    let (Some(agent), Some(next)) = (task.assignee_agent_id, &monitor.next_check_at) else {
        return Ok(Look::Ended);
    };
    if let Some(limit) = monitor.limit_reached(at)? {
        return recover(state, task, monitor, (agent, limit)).await;
    }
    if let Some(why) = cannot_work(state, task.company_id, agent).await? {
        return Ok(Look::NotYet(why));
    }
    let what = &monitor.what;
    let count = monitor.attempt_count + 1;
    let why = json!({
        "wakeReason": "issue_monitor_due",
        "source": "issue.monitor",
        "issueId": task.id,
        "nextCheckAt": next,
        "monitorAttemptCount": count,
        "monitorNotes": what.notes,
        "serviceName": what.service_name,
        "timeoutAt": what.timeout_at,
        "maxAttempts": what.max_attempts,
    });
    // The same when it is not saved below that the agent was woken.
    let key = format!("issue-monitor:{}:{next}:{count}", task.id);
    wake(state, task, agent, &why, &key, (kind, who)).await?;
    let store = &state.store;
    if store
        .end_monitor(task.id, next, MonitorEnd::Triggered)
        .await?
    {
        let mut details = ended(task, monitor, "triggered");
        details["attemptCount"] = json!(count);
        details["requestedBy"] = json!(kind);
        file(state, task, "issue.monitor_triggered", &details).await;
    }
    Ok(Look::Now)
}

async fn wake(
    state: &AppState,
    task: &Issue,
    agent: Uuid,
    why: &Value,
    key: &str,
    (kind, who): (&str, &str),
) -> Result<(), StoreError> {
    heartbeat::wake(
        &state.store,
        task.company_id,
        agent,
        Some(task.id),
        "automation",
        why,
        Some(key),
        Some(kind),
        Some(who),
    )
    .await
    .map(|_| ())
}

async fn recover(
    state: &AppState,
    task: &Issue,
    monitor: &TaskMonitor,
    (agent, limit): (Uuid, &str),
) -> Result<Look, StoreError> {
    let store = &state.store;
    let what = &monitor.what;
    let policy = what.recovery_policy.as_deref().unwrap_or(WAKE_OWNER);
    let next = monitor.next_check_at.as_deref().unwrap_or_default();
    if policy == WAKE_OWNER {
        if let Some(why) = cannot_work(state, task.company_id, agent).await? {
            return Ok(Look::NotYet(why));
        }
        let why = json!({
            "wakeReason": "issue_monitor_recovery",
            "source": "issue.monitor.recovery",
            "issueId": task.id,
            "monitorAttemptCount": monitor.attempt_count,
            "monitorNotes": what.notes,
            "clearReason": limit,
            "serviceName": what.service_name,
            "timeoutAt": what.timeout_at,
            "maxAttempts": what.max_attempts,
        });
        let count = monitor.attempt_count;
        let key = format!("issue-monitor-recovery:{}:{next}:{count}", task.id);
        wake(state, task, agent, &why, &key, BY_SERVER).await?;
    }
    let reason = match limit {
        "timeout_exceeded" => "its timeout was reached",
        _ => "its maximum attempt count was reached",
    };
    let name = task.identifier.clone();
    let name = name.unwrap_or_else(|| task.id.to_string());
    let text = format!(
        "Paperclip cleared the scheduled external-service monitor for {name} because {reason}.\n\n\
         - Attempt count: {}\n- Recovery policy: {policy}\n\n\
         Next action: inspect the external service state, record the result on this issue, and \
         restore an explicit execution or waiting path if more work remains.",
        monitor.attempt_count
    );
    // Before the monitor ends, as nothing would come back to it after that.
    let mut details = ended(task, monitor, limit);
    let mut new = None;
    if policy == TELL_BOARD {
        let said = NewComment {
            company: task.company_id,
            issue: task.id,
            agent: None,
            user: None,
            run: None,
            body: &text,
            client_request_id: None,
            source_trust: None,
            on_behalf_of: None,
            files: &[],
            program: None,
        };
        store.create_comment_with_files(&said).await?;
    } else if policy == NEW_TASK {
        let wanted = NewIssue {
            project_id: task.project_id,
            goal_id: task.goal_id,
            parent_id: Some(task.id),
            title: format!("Recover external-service monitor for {name}"),
            description: Some(text),
            priority: IssuePriority::High,
            assignee_agent_id: Some(agent),
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let id = store.recovery_task(task, &wanted, what.set_by_run).await?;
        new = Some(store.get_issue(id).await?);
    }
    // One goes on when two look at it. The board can be told twice then, which
    // is better than not at all.
    if !clear(state, task, monitor, limit).await? {
        return Ok(Look::Ended);
    }
    if policy == TELL_BOARD {
        file(state, task, "issue.monitor_escalated_to_board", &details).await;
    }
    if let Some(new) = new {
        details["recoveryIssueId"] = json!(new.id);
        details["recoveryIdentifier"] = json!(new.identifier);
        let action = "issue.monitor_recovery_issue_created";
        file(state, task, action, &details).await;
        begin_recovery(state, &new, next).await;
    }
    Ok(Look::Ended)
}

/// Wake whoever has the task that was made for a monitor.
async fn begin_recovery(state: &AppState, new: &Issue, next: &str) {
    let Some(agent) = new.assignee_agent_id else {
        return;
    };
    let why = json!({
        "wakeReason": "issue_monitor_recovery_issue",
        "source": "issue.monitor.recovery_issue",
        "issueId": new.id,
    });
    let key = format!("issue-monitor-recovery-issue:{}:{next}", new.id);
    let wake = || wake(state, new, agent, &why, &key, BY_SERVER);
    let mut woken = wake().await;
    if let Err(StoreError::IssuePaused(gate)) = &woken {
        let owed = state.store.owe_run(new.company_id, agent, new.id, gate);
        woken = match owed.await {
            // It is made up for when the work goes on.
            Ok(true) => Ok(()),
            Ok(false) => wake().await,
            Err(err) => Err(err),
        };
    }
    match woken {
        // It finds the task by itself.
        Ok(()) | Err(StoreError::NotStartedByOthers) => {}
        Err(err) => {
            tracing::warn!(%err, issue = %new.id, "nobody was woken for a task made for a monitor");
        }
    }
}

/// Look at each monitor whose time has come, and say how many agents look now.
pub(crate) async fn check_due(state: &AppState, at: OffsetDateTime) -> Result<usize, StoreError> {
    let mut looking = 0;
    for monitor in state.store.due_monitors(at).await? {
        match check(state, &monitor, at).await {
            Ok(Look::Now) => looking += 1,
            Ok(Look::Ended) => {}
            Ok(Look::NotYet(why)) => {
                tracing::debug!(why, issue = %monitor.task, "a monitor waits for its agent");
                state.store.defer_monitor(&monitor).await?;
            }
            // The others are not to wait for this one.
            Err(err) => {
                tracing::warn!(%err, issue = %monitor.task, "a monitor could not wake its agent");
                state.store.defer_monitor(&monitor).await?;
            }
        }
    }
    Ok(looking)
}

async fn check(
    state: &AppState,
    monitor: &TaskMonitor,
    at: OffsetDateTime,
) -> Result<Look, StoreError> {
    // The ones before it took their time.
    let now = state.store.task_monitor(monitor.task).await?;
    if now.is_none_or(|now| now.next_check_at != monitor.next_check_at) {
        return Ok(Look::Ended);
    }
    let task = state.store.get_issue(monitor.task).await?;
    if let Some(why) = refused(task.status, &task) {
        clear(state, &task, monitor, why).await?;
        return Ok(Look::Ended);
    }
    look(state, &task, monitor, at, BY_SERVER).await
}

pub async fn watch(state: AppState, every: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            () = shutdown.cancelled() => return,
            _ = tick.tick() => {}
        }
        let Some(_under_way) = state.drain.wake() else {
            continue;
        };
        match check_due(&state, now()).await {
            Ok(0) => {}
            Ok(count) => tracing::info!(count, "agents look at what their tasks wait for"),
            Err(err) => tracing::error!(%err, "could not look which monitors are due"),
        }
    }
}
