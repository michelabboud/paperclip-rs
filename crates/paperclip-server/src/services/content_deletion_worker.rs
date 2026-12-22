//! Background worker for connection stored-content deletions
//! (W3-14). Ticker-claimed jobs run the phase machine
//! `invocations -> events -> auditEvents -> appViews ->
//! deliveredResults -> runs -> done`, one CAS progress save per
//! step, 10s step budget per pass (TS content-deletion.ts parity).
//! Phase B bodies mask (never delete) invocation/event/audit
//! summaries; appViews rows are deleted outright (W3-30);
//! deliveredResults/runs bodies land in S4/S5.

use std::time::{Duration, Instant};

use paperclip_db::{Store, StoreError, ToolConnectionContentDeletionRow};
use serde_json::{Map, Value, json};

const PHASES: [&str; 7] = [
    "invocations",
    "events",
    "auditEvents",
    "appViews",
    "deliveredResults",
    "runs",
    "done",
];

const STEP_BUDGET: Duration = Duration::from_secs(10);

const OPEN_WORK_WAIT_MS: i64 = 60_000;
const OPEN_WORK_WAIT_MAX_MS: i64 = 5 * 60_000;
const OPEN_WORK_WAIT_LIMIT_MS: i64 = 24 * 60 * 60_000;
const OPEN_WORK_LONG_WAIT_MS: i64 = 60 * 60_000;

fn stamp_now() -> String {
    stamp_at_ms(now_ms())
}

fn now_ms() -> i64 {
    (time::OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn stamp_at_ms(ms: i64) -> String {
    // Canonical db stamp form (lib.rs fmt_time): lexical order equals
    // chronological order against stored created_at values.
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::from_unix_timestamp_nanos(ms as i128 * 1_000_000)
        .unwrap_or_else(|_| time::OffsetDateTime::now_utc())
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn parse_stamp_ms(text: &str) -> Option<i64> {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::parse(text, &fmt)
        .ok()
        .map(|dt| (dt.unix_timestamp_nanos() / 1_000_000) as i64)
}

/// TS openWorkWaitMs (content-deletion-request.ts:65-70) with the
/// connection-scope `untilSettled` flag and the connection store's
/// requested-never-waits rule (content-deletion.ts:719).
fn wait_ms_for(reason: &str, requested_at: &str, open: i64) -> Option<i64> {
    if reason == "requested" || open == 0 {
        return None;
    }
    let waited_ms = parse_stamp_ms(requested_at).map_or(0, |start| now_ms() - start);
    if waited_ms >= OPEN_WORK_WAIT_LIMIT_MS {
        return Some(OPEN_WORK_LONG_WAIT_MS);
    }
    Some(
        (waited_ms / 10)
            .clamp(OPEN_WORK_WAIT_MS, OPEN_WORK_WAIT_MAX_MS)
            .max(OPEN_WORK_WAIT_MS),
    )
}

fn count_of(progress: &Value, key: &str) -> i64 {
    progress
        .get("counts")
        .and_then(|counts| counts.get(key))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn set_waiting(progress: &mut Value, waiting: bool) {
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("waiting".into(), json!(waiting));
    }
}

fn run_cursor_str(progress: &Value) -> Option<String> {
    progress
        .get("runCursor")
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn set_run_cursor(progress: &mut Value, cursor: &Option<String>) {
    if let Some(obj) = progress.as_object_mut() {
        obj.insert(
            "runCursor".into(),
            cursor.clone().map_or(Value::Null, Value::String),
        );
    }
}

/// TS waiting-recheck rewind (content-deletion.ts:848): fresh
/// initial progress, cumulative counts kept except the
/// in-progress counters zeroed.
fn rewind_progress(progress: &Value) -> Value {
    let mut counts = counts_of(progress);
    counts.insert("itemsInProgress".into(), json!(0));
    counts.insert("runsInProgress".into(), json!(0));
    json!({
        "phase": "invocations",
        "waiting": false,
        "cursor": Value::Null,
        "runCursor": Value::Null,
        "currentRun": Value::Null,
        "pendingRuns": [],
        "counts": counts,
    })
}

fn read_progress(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap_or_else(|_| {
        json!({
            "phase": "invocations",
            "waiting": false,
            "cursor": null,
            "runCursor": null,
            "currentRun": null,
            "pendingRuns": [],
            "counts": counts_seed(),
        })
    })
}

fn counts_seed() -> Value {
    json!({
        "toolCalls": 0,
        "approvals": 0,
        "auditEvents": 0,
        "appViews": 0,
        "runs": 0,
        "runsInProgress": 0,
        "itemsInProgress": 0,
    })
}

fn counts_of(progress: &Value) -> Map<String, Value> {
    progress
        .get("counts")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| counts_seed().as_object().cloned().unwrap_or_default())
}

fn phase_index(progress: &Value) -> usize {
    let phase = progress.get("phase").and_then(Value::as_str).unwrap_or("");
    PHASES.iter().position(|known| *known == phase).unwrap_or(0)
}

fn bump_count(progress: &mut Value, key: &str, delta: i64) {
    if let Some(counts) = progress.get_mut("counts").and_then(Value::as_object_mut) {
        let current = counts.get(key).and_then(Value::as_i64).unwrap_or(0);
        counts.insert(key.to_string(), json!(current + delta));
    }
}

fn cursor_of(progress: &Value) -> Option<(String, String)> {
    let cursor = progress.get("cursor")?;
    Some((
        cursor.get("createdAt").and_then(Value::as_str)?.to_string(),
        cursor.get("id").and_then(Value::as_str)?.to_string(),
    ))
}

fn set_cursor(progress: &mut Value, cursor: &Option<(String, String)>) {
    let value = match cursor {
        Some((created_at, id)) => json!({"createdAt": created_at, "id": id}),
        None => Value::Null,
    };
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("cursor".into(), value);
    }
}

/// Advance to the next phase with TS reset semantics
/// (content-deletion.ts:863-868).
fn advance_phase(progress: &mut Value) {
    let idx = phase_index(progress);
    let next = PHASES[(idx + 1).min(PHASES.len() - 1)];
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("phase".into(), json!(next));
        obj.insert("cursor".into(), Value::Null);
        obj.insert("runCursor".into(), Value::Null);
        obj.insert("currentRun".into(), Value::Null);
        obj.insert("pendingRuns".into(), json!([]));
    }
}

struct StepOutcome;

/// Run one phase step (batches until page-done or budget), mutating
/// progress in place.
async fn run_step(
    store: &Store,
    job: &ToolConnectionContentDeletionRow,
    progress: &mut Value,
    deadline: Instant,
) -> Result<StepOutcome, StoreError> {
    let phase = progress
        .get("phase")
        .and_then(Value::as_str)
        .unwrap_or("invocations")
        .to_string();
    match phase.as_str() {
        "invocations" => {
            loop {
                let cursor = cursor_of(progress);
                let batch = store
                    .scrub_invocations_batch(
                        job.company_id,
                        job.connection_id,
                        &job.requested_at,
                        &job.requested_at,
                        cursor.as_ref(),
                    )
                    .await?;
                bump_count(progress, "toolCalls", batch.cleared);
                bump_count(progress, "approvals", batch.cleared_secondary);
                bump_count(progress, "itemsInProgress", batch.skipped);
                set_cursor(progress, &batch.last_cursor);
                if batch.done {
                    advance_phase(progress);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            Ok(StepOutcome)
        }
        "events" => {
            loop {
                let cursor = cursor_of(progress);
                let batch = store
                    .scrub_call_events_batch(
                        job.company_id,
                        job.connection_id,
                        &job.requested_at,
                        &job.requested_at,
                        cursor.as_ref(),
                    )
                    .await?;
                bump_count(progress, "auditEvents", batch.cleared);
                bump_count(progress, "itemsInProgress", batch.skipped);
                set_cursor(progress, &batch.last_cursor);
                if batch.done {
                    advance_phase(progress);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            Ok(StepOutcome)
        }
        "auditEvents" => {
            loop {
                let cursor = cursor_of(progress);
                let batch = store
                    .scrub_audit_events_batch(
                        job.company_id,
                        job.connection_id,
                        &job.requested_at,
                        &job.requested_at,
                        cursor.as_ref(),
                    )
                    .await?;
                bump_count(progress, "auditEvents", batch.cleared);
                bump_count(progress, "itemsInProgress", batch.skipped);
                set_cursor(progress, &batch.last_cursor);
                if batch.done {
                    advance_phase(progress);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            Ok(StepOutcome)
        }
        "appViews" => {
            let cleared = store
                .delete_tool_mcp_app_views_for_connection(job.connection_id)
                .await?;
            bump_count(progress, "appViews", cleared as i64);
            advance_phase(progress);
            Ok(StepOutcome)
        }
        "deliveredResults" => {
            loop {
                let cursor = run_cursor_str(progress);
                let batch = store
                    .clear_delivered_results_batch(
                        job.company_id,
                        job.connection_id,
                        &job.requested_at,
                        cursor.as_deref(),
                    )
                    .await?;
                bump_count(progress, "itemsInProgress", batch.skipped);
                set_run_cursor(progress, &batch.last_cursor);
                if batch.done {
                    advance_phase(progress);
                    break;
                }
                if Instant::now() >= deadline {
                    break;
                }
            }
            Ok(StepOutcome)
        }
        "runs" => runs_step(store, job, progress, deadline).await,
        _ => Ok(StepOutcome),
    }
}

#[derive(Clone)]
struct CurrentRun {
    id: String,
    event_after_id: String,
    changed: bool,
    stage_log: bool,
}

fn current_run_of(progress: &Value) -> Option<CurrentRun> {
    let run = progress.get("currentRun")?;
    Some(CurrentRun {
        id: run.get("id").and_then(Value::as_str)?.to_string(),
        event_after_id: run
            .get("eventAfterId")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        changed: run.get("changed").and_then(Value::as_bool).unwrap_or(false),
        stage_log: run.get("stage").and_then(Value::as_str) == Some("log"),
    })
}

fn set_current_run(progress: &mut Value, run: &Option<CurrentRun>) {
    let value = run.as_ref().map_or(Value::Null, |run| {
        json!({
            "id": run.id,
            "eventAfterId": run.event_after_id,
            "changed": run.changed,
            "stage": if run.stage_log { "log" } else { "events" },
        })
    });
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("currentRun".into(), value);
    }
}

fn pending_runs_of(progress: &Value) -> Vec<String> {
    progress
        .get("pendingRuns")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn set_pending_runs(progress: &mut Value, runs: &[String]) {
    if let Some(obj) = progress.as_object_mut() {
        obj.insert("pendingRuns".into(), json!(runs.iter().collect::<Vec<_>>()));
    }
}

/// TS runsStep loop (content-deletion.ts:679-714): discovery
/// batches of 50, dequeue with a fresh settled check (unsettled
/// counts runsInProgress and is dropped this pass), event pages,
/// finish, then the log stage where counts.runs increments only
/// when the run changed. The log stage itself is inert (OD-4:
/// no log columns, no object-store trait).
async fn runs_step(
    store: &Store,
    job: &ToolConnectionContentDeletionRow,
    progress: &mut Value,
    deadline: Instant,
) -> Result<StepOutcome, StoreError> {
    loop {
        if current_run_of(progress).is_none() {
            let mut pending = pending_runs_of(progress);
            if pending.is_empty() {
                let cursor = run_cursor_str(progress);
                let discovered = store
                    .discover_runs_batch(
                        job.company_id,
                        job.connection_id,
                        &job.requested_at,
                        cursor.as_deref(),
                    )
                    .await?;
                set_run_cursor(progress, &discovered.run_cursor);
                pending = discovered.pending_ids;
                set_pending_runs(progress, &pending);
                if discovered.done && pending.is_empty() {
                    advance_phase(progress);
                    return Ok(StepOutcome);
                }
                if Instant::now() >= deadline {
                    return Ok(StepOutcome);
                }
                continue;
            }
            let run_id = pending.remove(0);
            set_pending_runs(progress, &pending);
            let settled = store
                .settled_run_id_set(std::slice::from_ref(&run_id))
                .await?;
            if settled.is_empty() {
                bump_count(progress, "runsInProgress", 1);
                continue;
            }
            set_current_run(
                progress,
                &Some(CurrentRun {
                    id: run_id,
                    event_after_id: String::new(),
                    changed: false,
                    stage_log: false,
                }),
            );
            continue;
        }
        let mut run = current_run_of(progress).expect("current run checked");
        if run.stage_log {
            if run.changed {
                bump_count(progress, "runs", 1);
            }
            set_current_run(progress, &None);
            continue;
        }
        let page = store
            .scrub_run_events_page(job.company_id, &run.id, &run.event_after_id)
            .await?;
        if page.cleared > 0 {
            run.changed = true;
        }
        run.event_after_id = page.next_after_id;
        set_current_run(progress, &Some(run.clone()));
        if !page.done {
            if Instant::now() >= deadline {
                return Ok(StepOutcome);
            }
            continue;
        }
        let changed = store
            .finish_run_scrub(job.company_id, &run.id, &stamp_now())
            .await?;
        if changed {
            run.changed = true;
        }
        run.stage_log = true;
        set_current_run(progress, &Some(run));
        if Instant::now() >= deadline {
            return Ok(StepOutcome);
        }
    }
}

async fn run_job(store: &Store, job: &ToolConnectionContentDeletionRow) -> Result<(), StoreError> {
    let mut progress = read_progress(&job.progress);
    let mut expected = job.updated_at.clone();
    let deadline = Instant::now() + STEP_BUDGET;
    loop {
        let phase = progress
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("invocations")
            .to_string();
        let waiting = progress
            .get("waiting")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if phase == "done" && !waiting {
            let at = stamp_now();
            let counts = counts_of(&progress);
            let completed = store
                .complete_content_deletion(job.id, &expected, &at)
                .await?;
            if !completed {
                return Ok(());
            }
            let actor_type = if job.requested_by_actor_type.is_empty() {
                "system"
            } else {
                &job.requested_by_actor_type
            };
            let actor_id = job
                .requested_by_actor_id
                .clone()
                .unwrap_or_else(|| "tool-connection-content-deletion".to_string());
            store
                .log_activity(
                    job.company_id,
                    actor_type,
                    &actor_id,
                    "tool_connection.content_deleted",
                    "tool_connection",
                    &job.connection_id.to_string(),
                    None,
                    None,
                    &Value::Object(counts),
                )
                .await?;
            return Ok(());
        }
        if waiting {
            // TS waiting recheck (content-deletion.ts:844-855):
            // fresh open-work count decides park vs rewind.
            let open = store
                .count_open_work(job.company_id, job.connection_id, &job.requested_at)
                .await?;
            let wait_ms = wait_ms_for(&job.reason, &job.requested_at, open);
            let at = stamp_now();
            let not_before = wait_ms.map(|w| stamp_at_ms(now_ms() + w));
            let saved = store
                .save_content_deletion_progress(
                    job.id,
                    &expected,
                    &progress.to_string(),
                    not_before.as_deref(),
                    &at,
                )
                .await?;
            if !saved {
                return Ok(());
            }
            expected = at;
            if wait_ms.is_some() {
                return Ok(());
            }
            progress = rewind_progress(&progress);
            let at = stamp_now();
            let saved = store
                .save_content_deletion_progress(job.id, &expected, &progress.to_string(), None, &at)
                .await?;
            if !saved {
                return Ok(());
            }
            expected = at;
            continue;
        }
        run_step(store, job, &mut progress, deadline).await?;
        let at = stamp_now();
        let phase_after = progress
            .get("phase")
            .and_then(Value::as_str)
            .unwrap_or("invocations")
            .to_string();
        let mut not_before: Option<String> = None;
        if phase_after == "done" {
            // TS done-branch wait (content-deletion.ts:871-873):
            // open work is the accumulated in-progress counters.
            let open =
                count_of(&progress, "itemsInProgress") + count_of(&progress, "runsInProgress");
            let wait_ms = wait_ms_for(&job.reason, &job.requested_at, open);
            set_waiting(&mut progress, wait_ms.is_some());
            not_before = wait_ms.map(|w| stamp_at_ms(now_ms() + w));
        } else {
            set_waiting(&mut progress, false);
        }
        let saved = store
            .save_content_deletion_progress(
                job.id,
                &expected,
                &progress.to_string(),
                not_before.as_deref(),
                &at,
            )
            .await?;
        if !saved {
            return Ok(());
        }
        expected = at;
        let parked = progress
            .get("waiting")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if parked || Instant::now() >= deadline {
            return Ok(());
        }
    }
}

/// One drain pass over due content-deletion jobs (W3-14). Mirrors
/// the TS `processPendingContentDeletions` catch-and-continue with
/// first-error rethrow.
pub async fn process_pending_content_deletions(store: &Store) -> Result<(), StoreError> {
    let due = store.claim_due_content_deletions(10, &stamp_now()).await?;
    let mut first_error: Option<StoreError> = None;
    for job in &due {
        if let Err(err) = run_job(store, job).await {
            let at = stamp_now();
            let _ = store
                .fail_content_deletion(job.id, &job.updated_at, &err.to_string(), &at)
                .await;
            if first_error.is_none() {
                first_error = Some(err);
            }
        }
    }
    match first_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

pub fn spawn_ticker(store: Store, interval: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            let _ = process_pending_content_deletions(&store).await;
        }
    })
}
