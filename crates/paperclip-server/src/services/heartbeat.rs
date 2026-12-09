//! Heartbeat service: wake → claim → checkout → execute → settle.
//!
//! Phase-1 budget admission evaluates the **company axis only**
//! (`company.budget_monthly_cents` vs `Store::spent_this_month`). There is
//! deliberately no policy-scope budget evaluation here yet — agent/policy
//! scopes are a later phase (see the modular phases plan, §2.4).
//!
//! Two store/domain gaps shape this module (noted, not patched here):
//! - `HeartbeatRun` has no `context_snapshot` field, so the wakeup payload
//!   stored in that column is read back through `Store::pool()` (see
//!   [`context_snapshot_json`]). If that read fails, the prompt falls back
//!   to the issue text alone.
//! - `ExecResult` carries no usage; usage arrives only as
//!   [`AdapterEvent::Usage`], so the event pump captures the last one.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use paperclip_adapters::{AdapterError, AdapterEvent, ExecCtx, Registry};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{
    AgentStatus, ApprovalType, HeartbeatRun, HeartbeatRunStatus, Issue, budget_exceeded,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Default execute timeout when `adapter_config.timeoutSec` is absent.
const DEFAULT_TIMEOUT_SECS: f64 = 300.0;
/// Bounded event channel between an adapter and the store pump.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Errors returned by the heartbeat service.
#[derive(Debug)]
pub enum ServiceError {
    /// A store operation failed.
    Store(StoreError),
    /// An adapter operation failed (kept as its Display text).
    Adapter(String),
}

impl fmt::Display for ServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ServiceError::Store(e) => write!(f, "{e}"),
            ServiceError::Adapter(e) => write!(f, "adapter error: {e}"),
        }
    }
}

impl std::error::Error for ServiceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ServiceError::Store(e) => Some(e),
            ServiceError::Adapter(_) => None,
        }
    }
}

impl From<StoreError> for ServiceError {
    fn from(e: StoreError) -> Self {
        ServiceError::Store(e)
    }
}

impl From<AdapterError> for ServiceError {
    fn from(e: AdapterError) -> Self {
        ServiceError::Adapter(e.to_string())
    }
}

/// Outcome of one [`run_once`] pass.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    pub run: HeartbeatRun,
    /// True when the run was stopped by the company budget hard-stop.
    pub budget_blocked: bool,
}

/// Enqueue a wakeup for an agent; thin delegating wrapper over
/// [`Store::enqueue_wakeup`] (idempotent replay returns the first run).
#[allow(clippy::too_many_arguments)]
pub async fn wake(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Option<Uuid>,
    source: &str,
    payload: &Value,
    idempotency_key: Option<&str>,
    actor_type: Option<&str>,
    actor_id: Option<&str>,
) -> Result<HeartbeatRun, StoreError> {
    store
        .enqueue_wakeup(
            company_id,
            agent_id,
            issue_id,
            source,
            None,
            payload,
            idempotency_key,
            actor_type,
            actor_id,
        )
        .await
}

/// Settle a claimed run as cancelled with `error`; terminal settle also
/// releases any issue lock the run held (store-side).
async fn settle_cancelled(
    store: &Store,
    run_id: Uuid,
    error: &str,
) -> Result<HeartbeatRun, ServiceError> {
    Ok(store
        .settle_run(
            run_id,
            HeartbeatRunStatus::Cancelled,
            None,
            None,
            Some(error),
            None,
            None,
            None,
            None,
            None,
        )
        .await?)
}

/// Read the wakeup payload stored as the run's `context_snapshot`.
/// `HeartbeatRun` exposes no such field, so this goes through the pool;
/// any failure (missing row, bad JSON) yields `None`.
async fn context_snapshot_json(store: &Store, run_id: Uuid) -> Option<Value> {
    let raw: Option<String> =
        sqlx::query_scalar("SELECT context_snapshot FROM heartbeat_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_optional(store.pool())
            .await
            .ok()
            .flatten();
    raw.and_then(|text| serde_json::from_str(&text).ok())
}

/// Prompt = context-snapshot JSON, then issue title/description if any.
fn build_prompt(snapshot: Option<&Value>, issue: Option<&Issue>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(snap) = snapshot
        && !snap.is_null()
    {
        parts.push(snap.to_string());
    }
    if let Some(issue) = issue {
        parts.push(issue.title.clone());
        if let Some(desc) = &issue.description
            && !desc.is_empty()
        {
            parts.push(desc.clone());
        }
    }
    parts.join("\n\n")
}

/// `adapter_config.cwd` (string) or `"."`.
fn config_cwd(config: &Value) -> PathBuf {
    config
        .get("cwd")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `adapter_config.env` object, string values only; others are skipped.
fn config_env(config: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = config.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

/// `adapter_config.timeoutSec` (positive number) or the 300s default.
fn config_timeout(config: &Value) -> Duration {
    match config.get("timeoutSec").and_then(Value::as_f64) {
        Some(secs) if secs > 0.0 => Duration::from_secs_f64(secs),
        _ => Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS),
    }
}

/// Claim and execute at most one queued run for `agent_id`.
///
/// Returns `Ok(None)` when no run is queued. A claimed run always ends
/// settled (succeeded/failed/cancelled/timed_out) on every path below
/// except a non-conflict store error during checkout, which propagates
/// and leaves the run `running` for the caller's watchdog.
pub async fn run_once(
    store: &Store,
    registry: &Registry,
    agent_id: Uuid,
) -> Result<Option<RunOutcome>, ServiceError> {
    let Some(run) = store.claim_next_run(agent_id).await? else {
        return Ok(None);
    };
    let agent = store.get_agent(agent_id).await?;

    // Runnable gate: paused/terminated/pending-approval agents never execute.
    if matches!(
        agent.status,
        AgentStatus::Paused | AgentStatus::Terminated | AgentStatus::PendingApproval
    ) {
        let settled = settle_cancelled(store, run.id, "agent not runnable").await?;
        return Ok(Some(RunOutcome {
            run: settled,
            budget_blocked: false,
        }));
    }

    // Budget admission, company axis only (Phase 1; no policy scopes yet).
    let company = store.get_company(run.company_id).await?;
    let spent = store.spent_this_month(run.company_id).await?;
    if budget_exceeded(company.budget_monthly_cents, spent) {
        let settled = settle_cancelled(store, run.id, "budget_exceeded").await?;
        store
            .set_agent_status(agent_id, AgentStatus::Paused)
            .await?;
        store
            .create_approval(
                run.company_id,
                ApprovalType::BudgetOverrideRequired,
                Some(agent_id),
                None,
                &json!({
                    "runId": run.id.to_string(),
                    "budgetMonthlyCents": company.budget_monthly_cents,
                    "spentSubCents": spent,
                }),
            )
            .await?;
        return Ok(Some(RunOutcome {
            run: settled,
            budget_blocked: true,
        }));
    }

    // Atomic issue checkout; a conflict settles the run cancelled.
    let mut issue: Option<Issue> = None;
    if let Some(issue_id) = run.issue_id {
        match store.checkout_issue(issue_id, agent_id, run.id).await {
            Ok(checked_out) => issue = Some(checked_out),
            Err(StoreError::Conflict(_)) => {
                let settled = settle_cancelled(store, run.id, "checkout_conflict").await?;
                return Ok(Some(RunOutcome {
                    run: settled,
                    budget_blocked: false,
                }));
            }
            Err(e) => return Err(ServiceError::Store(e)),
        }
    }

    // Build the adapter from the agent's stored config (registry falls
    // back to the process substrate for built-in vendor CLI types).
    let adapter =
        match registry.from_config(agent.adapter_type.as_str(), agent.adapter_config.clone()) {
            Ok(adapter) => adapter,
            Err(e) => {
                let settled = store
                    .settle_run(
                        run.id,
                        HeartbeatRunStatus::Failed,
                        None,
                        None,
                        Some(&e.to_string()),
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await?;
                return Ok(Some(RunOutcome {
                    run: settled,
                    budget_blocked: false,
                }));
            }
        };

    let snapshot = context_snapshot_json(store, run.id).await;
    let cancellation = CancellationToken::new();
    let mut ctx = ExecCtx::new(
        run.id,
        agent_id,
        run.company_id,
        agent.adapter_config.clone(),
        config_cwd(&agent.adapter_config),
    );
    ctx.env = config_env(&agent.adapter_config);
    ctx.timeout = config_timeout(&agent.adapter_config);
    ctx.prompt = build_prompt(snapshot.as_ref(), issue.as_ref());
    ctx.cancellation = cancellation.clone();

    // Event pump: stream adapter events into heartbeat_run_events and
    // capture the last Usage payload for settle.
    let (tx, mut rx) = mpsc::channel::<AdapterEvent>(EVENT_CHANNEL_CAPACITY);
    let last_usage: Arc<StdMutex<Option<Value>>> = Arc::new(StdMutex::new(None));
    let pump_usage = Arc::clone(&last_usage);
    let pump_store = store.clone();
    let run_id = run.id;
    let pump = tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            let (event_type, stream, message, payload) = match event {
                AdapterEvent::Log { stream, chunk } => ("log", Some(stream), Some(chunk), None),
                AdapterEvent::Spawn { pid } => ("spawn", None, None, Some(json!({ "pid": pid }))),
                AdapterEvent::Dispatched => ("dispatched", None, None, None),
                AdapterEvent::Meta(value) => ("meta", None, None, Some(value)),
                AdapterEvent::Usage(value) => {
                    if let Ok(mut slot) = pump_usage.lock() {
                        *slot = Some(value.clone());
                    }
                    ("usage", None, None, Some(value))
                }
            };
            if let Err(e) = pump_store
                .append_run_event(
                    run_id,
                    event_type,
                    stream,
                    Some("info"),
                    message.as_deref(),
                    payload.as_ref(),
                )
                .await
            {
                tracing::warn!(run_id = %run_id, event_type, error = %e, "failed to append run event");
            }
        }
    });

    let executed = adapter.execute(&ctx, tx).await;
    // All senders are dropped once execute returns; drain the pump so
    // events (and the captured usage) land before settle.
    let _ = pump.await;

    let usage = last_usage.lock().ok().and_then(|slot| slot.clone());
    let (stdout_excerpt, stderr_excerpt) = match &executed {
        Ok(result) => (
            Some(result.stdout_tail.clone()),
            Some(result.stderr_tail.clone()),
        ),
        Err(_) => (None, None),
    };
    let (status, exit_code, signal, error) = match executed {
        Ok(result) => {
            let status = if result.exit_code == Some(0) && result.error.is_none() {
                HeartbeatRunStatus::Succeeded
            } else if result.timed_out {
                HeartbeatRunStatus::TimedOut
            } else if cancellation.is_cancelled() {
                HeartbeatRunStatus::Cancelled
            } else {
                HeartbeatRunStatus::Failed
            };
            (status, result.exit_code, result.signal, result.error)
        }
        Err(e) => (HeartbeatRunStatus::Failed, None, None, Some(e.to_string())),
    };
    let settled = store
        .settle_run(
            run.id,
            status,
            exit_code,
            signal.as_deref(),
            error.as_deref(),
            usage.as_ref(),
            None,
            stdout_excerpt.as_deref(),
            stderr_excerpt.as_deref(),
            None,
        )
        .await?;
    Ok(Some(RunOutcome {
        run: settled,
        budget_blocked: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};

    async fn seeded(config: Value) -> (Store, Uuid, Uuid) {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Acme", "ACM").await.unwrap();
        let adapter_type = AdapterType::new("process").unwrap();
        let agent = store
            .create_agent(
                company.id,
                "Echo",
                AgentRole::Engineer,
                &adapter_type,
                &config,
                None,
                false,
            )
            .await
            .unwrap();
        (store, company.id, agent.id)
    }

    fn issue_for(agent_id: Uuid) -> NewIssue {
        NewIssue {
            project_id: None,
            goal_id: None,
            parent_id: None,
            title: "Say hello".to_owned(),
            description: Some("Print the greeting".to_owned()),
            priority: IssuePriority::Medium,
            assignee_agent_id: Some(agent_id),
            assignee_user_id: None,
        }
    }

    #[tokio::test]
    async fn echo_run_succeeds_and_releases_issue() {
        let (store, company_id, agent_id) =
            seeded(json!({ "command": "printf", "args": ["hello"] })).await;
        let issue = store
            .create_issue(company_id, issue_for(agent_id))
            .await
            .unwrap();
        let status_before = issue.status;

        wake(
            &store,
            company_id,
            agent_id,
            Some(issue.id),
            "test",
            &json!({ "note": "hi" }),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let outcome = run_once(&store, &Registry::new(), agent_id)
            .await
            .unwrap()
            .expect("one queued run");
        assert!(!outcome.budget_blocked);
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Succeeded,
            "{outcome:?}"
        );
        assert_eq!(outcome.run.exit_code, Some(0));

        let after = store.get_issue(issue.id).await.unwrap();
        assert_eq!(after.checkout_run_id, None, "issue lock released");
        assert_eq!(after.execution_run_id, None, "issue lock released");
        assert_eq!(after.status, status_before, "settle does not move status");

        let events = store.list_run_events(outcome.run.id).await.unwrap();
        let logged_hello = events.iter().any(|e| {
            e.get("message")
                .and_then(Value::as_str)
                .is_some_and(|m| m.contains("hello"))
        });
        assert!(logged_hello, "log event with hello expected in {events:?}");
    }

    #[tokio::test]
    async fn failing_command_settles_failed() {
        let (store, company_id, agent_id) = seeded(json!({ "command": "false", "args": [] })).await;
        wake(
            &store,
            company_id,
            agent_id,
            None,
            "test",
            &json!({}),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let outcome = run_once(&store, &Registry::new(), agent_id)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Failed,
            "{outcome:?}"
        );
        assert_eq!(outcome.run.exit_code, Some(1));
    }

    #[tokio::test]
    async fn paused_agent_run_settles_cancelled_without_executing() {
        let marker = std::env::temp_dir().join(format!(
            "paperclip-hb-paused-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let config = json!({ "command": "touch", "args": [marker.to_string_lossy().into_owned()] });
        let (store, company_id, agent_id) = seeded(config).await;

        wake(
            &store,
            company_id,
            agent_id,
            None,
            "test",
            &json!({}),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        store
            .set_agent_status(agent_id, AgentStatus::Paused)
            .await
            .unwrap();

        let outcome = run_once(&store, &Registry::new(), agent_id)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Cancelled,
            "{outcome:?}"
        );
        assert_eq!(outcome.run.error.as_deref(), Some("agent not runnable"));
        assert!(!marker.exists(), "paused agent must not execute");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn empty_queue_returns_none() {
        let (_store, _company_id, agent_id) =
            seeded(json!({ "command": "printf", "args": ["hello"] })).await;
        let outcome = run_once(&_store, &Registry::new(), agent_id).await.unwrap();
        assert!(outcome.is_none());
    }
}
