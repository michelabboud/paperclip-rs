//! What is told of a run that works, waits or just ended (P06; TS
//! `services/execution-projection.ts`, `issue-run-presence.ts`,
//! `company-live-runs.ts` and `modules/active-run-watchdog`). Plan:
//! `docs/plans/parity/p05-p06-sidebar-counts-live-runs.md`.

use paperclip_db::live_runs::{ShownRun, WaitsFor};
use paperclip_domain::Issue;
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A run at work that said nothing for so long may hang, and after the second
/// time most likely does.
const SUSPICIOUS_AFTER_MS: i64 = 60 * 60 * 1000;
const CRITICAL_AFTER_MS: i64 = 4 * 60 * 60 * 1000;
const MOST_ATTEMPTS: i64 = 3;

fn moment(text: Option<&str>) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text?, &Rfc3339).ok()
}

/// Where a run is, in one word for the app and a few for people.
struct Phase {
    phase: &'static str,
    label: &'static str,
    /// Instead of the error of the run.
    cause: Option<String>,
    next: Option<String>,
    owner: Option<&'static str>,
}

fn phase(phase: &'static str, label: &'static str) -> Phase {
    Phase {
        phase,
        label,
        cause: None,
        next: None,
        owner: None,
    }
}

fn waits(label: &'static str, cause: &str, next: &str) -> Phase {
    Phase {
        cause: Some(cause.to_owned()),
        next: Some(next.to_owned()),
        ..phase("queued", label)
    }
}

fn phase_of(run: &ShownRun, now: OffsetDateTime) -> Phase {
    if run.status == "scheduled_retry" {
        let is_later = moment(run.retry_at.as_deref()).is_some_and(|at| at > now);
        let shown = if is_later {
            phase("retry_scheduled", "Retry scheduled")
        } else {
            phase("reconnecting", "Reconnecting")
        };
        return Phase {
            owner: Some("agent"),
            ..shown
        };
    }
    if let Some(recovery) = &run.recovery {
        return Phase {
            cause: Some(recovery.cause.clone()),
            next: Some(recovery.next_action.clone()),
            owner: Some("board"),
            ..phase("recovery_needed", "Recovery needed")
        };
    }
    let asks_access = || run.questions.iter().any(|kind| kind == "connection_intent");
    match run.status.as_str() {
        "succeeded" if run.questions.is_empty() => phase("completed", "Completed"),
        "succeeded" if asks_access() => phase("waiting_for_access", "Waiting for access"),
        "succeeded" => phase("waiting_for_answer", "Waiting for answer"),
        "cancelled" => phase("failed", "Cancelled"),
        "running" if run.is_confirmed => phase("working", "Working"),
        "running" => phase("reconnecting", "Confirming execution"),
        "queued" => match run.waits_for {
            None => phase("queued", "Queued"),
            Some(WaitsFor::Predecessor) => waits(
                "Waiting for previous run to stop",
                "previous_run_settling",
                "The previous run on this task is still releasing its runner. \
                 This turn starts automatically when it settles.",
            ),
            Some(WaitsFor::Workspace) => waits(
                "Waiting for workspace",
                "workspace_busy",
                "Another run works in the same workspace. \
                 This turn starts automatically when that one finishes.",
            ),
            Some(WaitsFor::Maintenance) => waits(
                "Waiting for maintenance",
                "task_drain",
                "This turn will start automatically when maintenance finishes.",
            ),
        },
        _ => phase("failed", "Failed"),
    }
}

/// How it stands with a run (TS `projectExecution`).
pub(crate) fn execution(run: &ShownRun, now: OffsetDateTime) -> Value {
    let shown = phase_of(run, now);
    let mut may = vec!["inspect_run"];
    if shown.phase == "recovery_needed" {
        may.push("inspect_recovery");
    }
    let last_output = run.last_output.as_ref().map(|last| &last.at);
    json!({
        "canStop": is_live(run),
        "phase": shown.phase,
        "label": shown.label,
        "cause": shown.cause.as_ref().or(run.error_code.as_ref()),
        "lastConfirmedActivityAt": last_output.or(run.started_at.as_ref()),
        "retryAt": run.retry_at,
        "attempt": run.retries + 1,
        "maxAttempts": MOST_ATTEMPTS,
        "recoveryOwner": shown.owner,
        "nextAction": shown.next,
        "permittedActions": may,
        "predecessorRunId": run.retry_of,
        "successorRunId": Value::Null,
    })
}

/// How long a run has said nothing.
fn silence(run: &ShownRun, now: OffsetDateTime) -> Value {
    let last = run.last_output.as_ref();
    let since = last.map(|last| &last.at).or(run.started_at.as_ref());
    let since = since.unwrap_or(&run.created_at);
    let age = moment(Some(since)).filter(|_| run.status == "running");
    let age = age.map(|at| (now - at).whole_milliseconds().max(0) as i64);
    let until = moment(run.quiet_until.as_deref()).filter(|until| *until > now);
    let level = match age {
        _ if run.status != "running" || run.is_dismissed => "not_applicable",
        _ if until.is_some() => "snoozed",
        Some(CRITICAL_AFTER_MS..) => "critical",
        Some(SUSPICIOUS_AFTER_MS..) => "suspicious",
        _ => "ok",
    };
    json!({
        "lastOutputAt": last.map(|last| &last.at),
        "lastOutputSeq": last.map_or(0, |last| last.seq),
        "lastOutputStream": last.and_then(|last| last.stream.as_ref()),
        "silenceStartedAt": since,
        "silenceAgeMs": age,
        "level": level,
        "suspicionThresholdMs": SUSPICIOUS_AFTER_MS,
        "criticalThresholdMs": CRITICAL_AFTER_MS,
        "snoozedUntil": until.and(run.quiet_until.as_ref()),
        "evaluationIssueId": Value::Null,
        "evaluationIssueIdentifier": Value::Null,
        "evaluationIssueAssigneeAgentId": Value::Null,
    })
}

fn is_live(run: &ShownRun) -> bool {
    ["queued", "running"].contains(&run.status.as_str())
}

/// The first of these keys that holds a number, also one written as a text.
fn number(source: Option<&Value>, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        let value = source?.get(key)?;
        let number = value
            .as_f64()
            .or_else(|| value.as_str()?.trim().parse().ok());
        number.filter(|number: &f64| number.is_finite())
    })
}

/// What a run cost in dollars, and its tokens when some were counted.
pub(crate) fn spent(usage: Option<&Value>, result: Option<&Value>) -> (Option<f64>, Value) {
    // Token counts are whole numbers; keep them so in JSON.
    let count = |keys: &[&str]| number(usage, keys).map(|count| count.round() as i64);
    let tokens = [
        count(&["inputTokens", "input_tokens"]),
        count(&["cachedInputTokens", "cached_input_tokens"]),
        count(&["outputTokens", "output_tokens"]),
        count(&["totalTokens", "total_tokens"]),
    ];
    let costs = ["costUsd", "cost_usd", "total_cost_usd"];
    let cost = number(result, &costs).or_else(|| number(usage, &costs));
    let [input, cached, output, total] = tokens;
    let shown = json!({
        "inputTokens": input,
        "cachedInputTokens": cached,
        "outputTokens": output,
        "totalTokens": total,
    });
    let is_counted = tokens.iter().any(Option::is_some);
    (cost, if is_counted { shown } else { Value::Null })
}

/// A run for those who may read its task. What this port does not know of a
/// run is null.
fn shown(run: &ShownRun, now: OffsetDateTime) -> Value {
    let said = |key: &str| {
        run.context
            .as_ref()
            .and_then(|context| context[key].as_str())
    };
    let last = run.last_output.as_ref();
    let mut row = json!({
        "id": run.id,
        "companyId": run.company,
        "scopeKind": run.scope,
        "issueId": run.task,
        "agentId": run.agent,
        "agentName": run.agent_name,
        "agentAppearance": run.appearance,
        "avatarUrl": run.appearance.avatar_url(),
        "adapterType": run.adapter,
        "status": run.status,
        "invocationSource": run.source,
        "triggerDetail": run.trigger,
        "startedAt": run.started_at,
        "finishedAt": run.finished_at,
        "createdAt": run.created_at,
        "contextCommentId": said("commentId"),
        "contextWakeCommentId": said("wakeCommentId"),
        "lastOutputAt": last.map(|last| &last.at),
        "lastOutputSeq": last.map_or(0, |last| last.seq),
        "lastOutputStream": last.and_then(|last| last.stream.as_ref()),
        "execution": execution(run, now),
        "outputSilence": silence(run, now),
        "logBytes": run.log_bytes,
        "lastOutputBytes": run.log_bytes,
        "startupSessionResumed": false,
    });
    for key in [
        "runtimeMode",
        "livenessState",
        "livenessReason",
        "continuationAttempt",
        "lastUsefulActionAt",
        "nextAction",
        "processStartedAt",
        "currentStatusMessage",
        "currentStatusUpdatedAt",
        "currentToolName",
        "lastAssistantSnippet",
        "lastEventAt",
        "startupStage",
    ] {
        row[key] = Value::Null;
    }
    row
}

/// A run in the list of a company.
pub(crate) fn listed(run: &ShownRun, now: OffsetDateTime) -> Value {
    let (cost, tokens) = spent(run.usage.as_ref(), run.result.as_ref());
    let mut row = shown(run, now);
    for key in [
        "inputTokens",
        "cachedInputTokens",
        "outputTokens",
        "totalTokens",
    ] {
        row[key] = tokens.get(key).cloned().unwrap_or_default();
    }
    row["costUsd"] = json!(cost);
    row
}

/// The same for who may not read its task (TS `redactHeartbeatRunListRow`):
/// who ran, when, how it ended and what it cost.
pub(crate) fn locked(run: &ShownRun, now: OffsetDateTime) -> Value {
    let (cost, tokens) = spent(run.usage.as_ref(), run.result.as_ref());
    let ended = moment(run.finished_at.as_deref()).unwrap_or(now);
    let took = moment(run.started_at.as_deref())
        .map(|started| (ended - started).whole_milliseconds().max(0) as i64);
    json!({
        "id": run.id,
        "companyId": run.company,
        "agentId": run.agent,
        "agentName": run.agent_name,
        "adapterType": run.adapter,
        "invocationSource": run.source,
        "status": run.status,
        "startedAt": run.started_at,
        "finishedAt": run.finished_at,
        "createdAt": run.created_at,
        "updatedAt": run.updated_at,
        "durationMs": took,
        "costUsd": cost,
        "usageJson": tokens,
        "redacted": true,
    })
}

/// A run on the page of its task. What woke it is for people only.
pub(crate) fn on_task(run: &ShownRun, now: OffsetDateTime, with_wakeup: bool) -> Value {
    let mut row = shown(run, now);
    row["wakeupRequestId"] = json!(run.wakeup);
    if !with_wakeup {
        row["triggerDetail"] = Value::Null;
        row["wakeupRequestId"] = Value::Null;
    }
    let context = run.context.as_ref();
    let wakes = context.and_then(|context| context.get("queuedCommentSourceWakeIds"));
    row["queuedCommentSourceWakeIds"] = wakes.cloned().unwrap_or_default();
    row
}

/// The run that holds the task, else one of its assignee while it is worked
/// on. `runs` are those of the task that wait or work, the newest first.
pub(crate) fn active<'a>(issue: &Issue, runs: &'a [ShownRun]) -> Option<&'a ShownRun> {
    let holder = issue.execution_run_id.map(|id| id.to_string());
    let holds = runs.iter().find(|run| Some(&run.id) == holder.as_ref());
    if holds.is_some() {
        return holds;
    }
    let assignee = issue.assignee_agent_id?.to_string();
    let is_begun = issue.status == paperclip_domain::IssueStatus::InProgress;
    let mut theirs = runs.iter().filter(|run| is_begun && run.agent == assignee);
    theirs.next()
}

#[cfg(test)]
mod tests {
    use paperclip_db::live_runs::{LastOutput, Recovery};

    use super::*;
    use crate::services::task_drain::{Drain, TaskDrain};

    const NOW: OffsetDateTime = time::macros::datetime!(2026-12-25 12:00 UTC);

    fn run(status: &str) -> ShownRun {
        ShownRun {
            id: "run".to_owned(),
            company: "company".to_owned(),
            agent: "agent".to_owned(),
            agent_name: "Ada".to_owned(),
            appearance: paperclip_domain::appearance::Appearance::default(),
            adapter: "claude_local".to_owned(),
            status: status.to_owned(),
            scope: "issue".to_owned(),
            task: Some("task".to_owned()),
            source: "assignment".to_owned(),
            trigger: Some("said".to_owned()),
            wakeup: None,
            started_at: Some("2026-12-25T10:00:00.000Z".to_owned()),
            finished_at: None,
            created_at: "2026-12-25T09:00:00.000Z".to_owned(),
            updated_at: "2026-12-25T11:00:00.000Z".to_owned(),
            error_code: None,
            retry_of: None,
            retry_at: None,
            retries: 0,
            context: None,
            usage: None,
            result: None,
            is_confirmed: false,
            waits_for: None,
            last_output: None,
            log_bytes: None,
            quiet_until: None,
            is_dismissed: false,
            recovery: None,
            questions: Vec::new(),
        }
    }

    #[test]
    fn only_what_waits_says_that_work_is_held_back() {
        let mut runs = [run("queued"), run("queued"), run("running")];
        runs[0].started_at = None;
        runs[0].waits_for = Some(WaitsFor::Workspace);
        let drain = TaskDrain::default();
        drain.tell(&mut runs);
        assert_eq!(runs[0].waits_for, Some(WaitsFor::Workspace));
        drain.set(Some(Drain::new(None, false)));
        drain.tell(&mut runs);
        let told = runs.map(|run| run.waits_for);
        assert_eq!(told, [Some(WaitsFor::Maintenance), None, None]);
    }

    #[test]
    fn a_run_says_how_it_stands() {
        let at = |run: &ShownRun| {
            let shown = execution(run, NOW);
            let word = |key: &str| shown[key].as_str().unwrap_or("-").to_owned();
            [word("phase"), word("label"), word("cause")].join("|")
        };
        assert_eq!(at(&run("queued")), "queued|Queued|-");
        assert_eq!(at(&run("running")), "reconnecting|Confirming execution|-");
        assert_eq!(at(&run("succeeded")), "completed|Completed|-");
        assert_eq!(at(&run("cancelled")), "failed|Cancelled|-");
        let mut one = run("queued");
        one.waits_for = Some(WaitsFor::Predecessor);
        assert_eq!(
            at(&one),
            "queued|Waiting for previous run to stop|previous_run_settling"
        );
        one.waits_for = Some(WaitsFor::Workspace);
        assert_eq!(at(&one), "queued|Waiting for workspace|workspace_busy");
        one.waits_for = Some(WaitsFor::Maintenance);
        assert_eq!(at(&one), "queued|Waiting for maintenance|task_drain");
        let mut one = run("running");
        one.is_confirmed = true;
        assert_eq!(at(&one), "working|Working|-");
        let mut one = run("timed_out");
        one.error_code = Some("late".to_owned());
        assert_eq!(at(&one), "failed|Failed|late");
        one.recovery = Some(Recovery {
            cause: "lost".to_owned(),
            next_action: "Look at it".to_owned(),
        });
        assert_eq!(at(&one), "recovery_needed|Recovery needed|lost");
        let shown = execution(&one, NOW);
        assert_eq!(shown["recoveryOwner"], "board");
        assert_eq!(shown["nextAction"], "Look at it");
        assert_eq!(
            shown["permittedActions"],
            json!(["inspect_run", "inspect_recovery"])
        );
        let mut one = run("succeeded");
        one.questions = vec!["ask_user_questions".to_owned()];
        assert_eq!(at(&one), "waiting_for_answer|Waiting for answer|-");
        one.questions.push("connection_intent".to_owned());
        assert_eq!(at(&one), "waiting_for_access|Waiting for access|-");
        let mut one = run("scheduled_retry");
        one.retry_at = Some("2026-12-25T12:01:00.000Z".to_owned());
        one.retries = 1;
        assert_eq!(at(&one), "retry_scheduled|Retry scheduled|-");
        assert_eq!(execution(&one, NOW)["attempt"], 2);
        one.retry_at = Some("2026-12-25T11:59:00.000Z".to_owned());
        assert_eq!(at(&one), "reconnecting|Reconnecting|-");
    }

    #[test]
    fn a_silent_run_is_noticed() {
        let level = |run: &ShownRun| silence(run, NOW)["level"].clone();
        assert_eq!(level(&run("queued")), "not_applicable");
        assert_eq!(silence(&run("queued"), NOW)["silenceAgeMs"], Value::Null);
        // Two hours since it began.
        let mut one = run("running");
        assert_eq!(level(&one), "suspicious");
        one.last_output = Some(LastOutput {
            at: "2026-12-25T11:30:00.000Z".to_owned(),
            seq: 7,
            stream: Some("stdout".to_owned()),
        });
        assert_eq!(level(&one), "ok");
        assert_eq!(silence(&one, NOW)["silenceAgeMs"], 30 * 60 * 1000);
        assert_eq!(
            execution(&one, NOW)["lastConfirmedActivityAt"],
            "2026-12-25T11:30:00.000Z"
        );
        one.last_output = None;
        one.started_at = Some("2026-12-25T08:00:00.000Z".to_owned());
        assert_eq!(level(&one), "critical");
    }

    #[test]
    fn a_locked_run_tells_only_its_cost() {
        let mut one = run("succeeded");
        one.context = Some(json!({ "commentId": "secret" }));
        one.usage = Some(json!({ "input_tokens": 12, "outputTokens": "3" }));
        one.result = Some(json!({ "total_cost_usd": 0.5, "summary": "secret" }));
        one.finished_at = Some("2026-12-25T10:00:02.000Z".to_owned());
        let row = locked(&one, NOW);
        assert_eq!(row["costUsd"], 0.5);
        assert_eq!(row["durationMs"], 2000);
        assert_eq!(row["usageJson"]["inputTokens"], 12);
        assert_eq!(row["usageJson"]["outputTokens"], 3);
        let text = row.to_string();
        assert!(!text.contains("secret") && !text.contains("task") && !text.contains("said"));
        let row = listed(&one, NOW);
        assert_eq!(row["inputTokens"], 12);
        assert_eq!(row["totalTokens"], Value::Null);
        assert_eq!(row["contextCommentId"], "secret");
        assert!(row.get("wakeupRequestId").is_none());
    }
}
