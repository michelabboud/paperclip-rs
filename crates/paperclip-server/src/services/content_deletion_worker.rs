//! Stored-content deletion worker (W3-14): claims due
//! `tool_connection_content_deletions` jobs and walks the
//! phase machine `invocations → events → auditEvents →
//! appViews → deliveredResults → runs → done`, completing
//! each job with the TS CAS/failure semantics.
//!
//! Phase A bodies are no-ops over the absent invocation-family
//! substrate (documented in the plan): progress still advances
//! phase-by-phase through CAS saves so the lifecycle — claim,
//! resume, failure bookkeeping, completion activity — is
//! exercised exactly as the scrub phases will use it. The
//! waiting/recheck loop for non-`requested` reasons is
//! deferred with the scrub substrate (no open work can exist
//! yet, so jobs never wait).

use std::time::Duration;

use paperclip_db::{Store, StoreError, ToolConnectionContentDeletionRow};
use serde_json::{Map, Value};

const PHASES: [&str; 7] = [
    "invocations",
    "events",
    "auditEvents",
    "appViews",
    "deliveredResults",
    "runs",
    "done",
];

fn stamp_now() -> String {
    paperclip_domain::now()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn read_progress(text: &str) -> Value {
    serde_json::from_str::<Value>(text).unwrap_or(Value::Null)
}

fn phase_index(progress: &Value) -> usize {
    let phase = progress.get("phase").and_then(Value::as_str).unwrap_or("");
    PHASES.iter().position(|known| *known == phase).unwrap_or(0)
}

fn counts_of(progress: &Value) -> Map<String, Value> {
    const KEYS: [&str; 7] = [
        "toolCalls",
        "approvals",
        "auditEvents",
        "appViews",
        "runs",
        "runsInProgress",
        "itemsInProgress",
    ];
    let mut counts = Map::new();
    for key in KEYS {
        let value = progress
            .get("counts")
            .and_then(|counts| counts.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        counts.insert(key.to_owned(), Value::from(value));
    }
    counts
}

fn progress_with_phase(progress: &Value, phase: &str) -> Value {
    serde_json::json!({
        "phase": phase,
        "waiting": false,
        "cursor": progress.get("cursor").cloned().unwrap_or(Value::Null),
        "runCursor": progress.get("runCursor").cloned().unwrap_or(Value::Null),
        "currentRun": progress.get("currentRun").cloned().unwrap_or(Value::Null),
        "pendingRuns": progress.get("pendingRuns").cloned().unwrap_or_else(|| serde_json::json!([])),
        "counts": counts_of(progress),
    })
}

async fn run_job(store: &Store, job: &ToolConnectionContentDeletionRow) -> Result<(), StoreError> {
    let mut expected = job.updated_at.clone();
    let mut progress = read_progress(&job.progress);
    let start = phase_index(&progress);
    for phase in &PHASES[start + 1..] {
        let next = progress_with_phase(&progress, phase);
        let at = stamp_now();
        if !store
            .save_content_deletion_progress(job.id, &expected, &next.to_string(), &at)
            .await?
        {
            // CAS conflict: another pass owns the job (TS
            // ProgressConflict — silent skip).
            return Ok(());
        }
        expected = at;
        progress = next;
    }
    let at = stamp_now();
    if store
        .complete_content_deletion(job.id, &expected, &at)
        .await?
    {
        let (actor_type, actor_id) = match (
            job.requested_by_actor_type.as_str(),
            job.requested_by_actor_id.as_deref(),
        ) {
            (_, Some(id)) => (job.requested_by_actor_type.clone(), id.to_owned()),
            _ => (
                "system".to_owned(),
                "tool-connection-content-deletion".to_owned(),
            ),
        };
        let _ = store
            .log_activity(
                job.company_id,
                &actor_type,
                &actor_id,
                "tool_connection.content_deleted",
                "tool_connection",
                &job.connection_id.to_string(),
                None,
                None,
                &Value::Object(counts_of(&progress)),
            )
            .await;
    }
    Ok(())
}

/// One drain pass: up to 10 due jobs sequentially; a job
/// failure records attempts/error and the pass rethrows the
/// first error after the rest (TS `processPending` parity).
pub async fn process_pending_content_deletions(store: &Store) -> Result<(), StoreError> {
    let now = stamp_now();
    let due = store.claim_due_content_deletions(10, &now).await?;
    let mut first_err: Option<StoreError> = None;
    for job in &due {
        if let Err(err) = run_job(store, job).await {
            let at = stamp_now();
            let _ = store
                .fail_content_deletion(job.id, &job.updated_at, &err.to_string(), &at)
                .await;
            if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Poll ticker mirroring `skill_source_worker::spawn_ticker`:
/// errors are logged, never fatal.
pub fn spawn_ticker(store: Store, interval: Duration) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(interval);
        loop {
            tick.tick().await;
            if let Err(err) = process_pending_content_deletions(&store).await {
                tracing::error!(error = %err, "content deletion drain failed");
            }
        }
    })
}
