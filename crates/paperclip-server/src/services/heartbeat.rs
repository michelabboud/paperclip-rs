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

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use paperclip_adapters::{AdapterError, AdapterEvent, ExecCtx, Registry};
use paperclip_db::{Store, StoreError};
use paperclip_domain::{
    AgentStatus, ApprovalStatus, ApprovalType, CostEvent, CostStatus, HeartbeatRun,
    HeartbeatRunStatus, Issue, budget_exceeded, new_id, now,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::services::run_token;

/// Signing context for minting per-run JWTs in [`run_once`].
///
/// `master` is the raw signing-secret bytes. It must never be logged;
/// note there is deliberately no `Debug` derive, so the secret cannot
/// leak through a stray `{:?}`. Build with
/// [`RunAuthContext::from_signing_secret`], which yields `None` for an
/// absent or empty secret (no token is minted without a real secret).
#[derive(Clone)]
pub struct RunAuthContext {
    pub master: Vec<u8>,
    pub instance_id: String,
}

impl RunAuthContext {
    /// `Some` context iff `secret` is present and non-empty.
    pub fn from_signing_secret(secret: Option<&str>, instance_id: &str) -> Option<Self> {
        let secret = secret.filter(|s| !s.is_empty())?;
        Some(Self {
            master: secret.as_bytes().to_vec(),
            instance_id: instance_id.to_owned(),
        })
    }
}

/// Default execute timeout when `adapter_config.timeoutSec` is absent.
const DEFAULT_TIMEOUT_SECS: f64 = 300.0;
/// Bounded event channel between an adapter and the store pump.
const EVENT_CHANNEL_CAPACITY: usize = 64;

/// Live cancellation tokens by run id: [`run_once`] registers its token
/// before executing and removes it once execution ends, so a cancel
/// request ([`signal_cancel`]) reaches exactly the running execution.
static CANCELLATION_REGISTRY: OnceLock<StdMutex<HashMap<Uuid, CancellationToken>>> =
    OnceLock::new();

fn cancellation_registry() -> &'static StdMutex<HashMap<Uuid, CancellationToken>> {
    CANCELLATION_REGISTRY.get_or_init(|| StdMutex::new(HashMap::new()))
}

fn register_cancellation(run_id: Uuid, token: CancellationToken) {
    cancellation_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(run_id, token);
}

fn unregister_cancellation(run_id: Uuid) {
    cancellation_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&run_id);
}

/// Cancel the in-flight execution of `run_id`, if one is registered.
/// Returns whether a live token was found (and cancelled).
pub fn signal_cancel(run_id: &Uuid) -> bool {
    let token = cancellation_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(run_id)
        .cloned();
    match token {
        Some(token) => {
            token.cancel();
            true
        }
        None => false,
    }
}

/// Human-readable text from a caught panic payload.
fn panic_text(payload: &Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "unknown panic".to_owned()
    }
}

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

/// The run's `responsible_user_id` column, read through the pool:
/// the domain `HeartbeatRun` has no such field (same gap as
/// [`context_snapshot_json`]). Falls back to `"unknown"` when the
/// row is missing or the column is NULL/empty — the token still
/// names a responsible party rather than carrying an empty claim.
/// A database error is logged (warn) before falling back.
async fn responsible_user_id(store: &Store, run_id: Uuid) -> String {
    let stored: Result<Option<Option<String>>, sqlx::Error> =
        sqlx::query_scalar("SELECT responsible_user_id FROM heartbeat_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_optional(store.pool())
            .await;
    match stored {
        Ok(Some(Some(id))) if !id.is_empty() => id,
        Ok(_) => "unknown".to_owned(),
        Err(err) => {
            tracing::warn!(run_id = %run_id, error = %err, "failed to read responsible_user_id");
            "unknown".to_owned()
        }
    }
}

/// Persist the run-token hash and expiry for `run_id` via
/// `Store::set_run_token`. The caller must inject the plaintext
/// token into the child environment only when this succeeds.
async fn persist_run_token_hash(
    store: &Store,
    run_id: Uuid,
    token: &str,
    expires: time::OffsetDateTime,
) -> Result<(), StoreError> {
    let hash = run_token::token_hash(token);
    store.set_run_token(run_id, &hash, expires).await
}

/// A minted token may enter the child environment only when its hash
/// was persisted and the minted token passed self-verification. On
/// either failure the run still executes, but without API access:
/// no token env vars are injected.
fn resolve_injectable_token(
    minted: String,
    persist_ok: bool,
    self_verified: bool,
) -> Option<String> {
    if persist_ok && self_verified {
        Some(minted)
    } else {
        None
    }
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
/// Loader-injection keys (`LD_*` / `DYLD_*`) are never folded into the
/// child environment: a poisoned agent config must not be able to
/// hijack the dynamic linker of the executed process. The run-token
/// keys are likewise stripped: `PAPERCLIP_RUN_TOKEN` and
/// `PAPERCLIP_RUN_ID` are only ever set by the minted-token path in
/// [`run_once`], never by agent config.
fn config_env(config: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = config.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if k.starts_with("LD_") || k.starts_with("DYLD_") {
                continue;
            }
            if k == "PAPERCLIP_RUN_TOKEN" || k == "PAPERCLIP_RUN_ID" {
                continue;
            }
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

/// Insert the server `HOME` into a grok child's environment when the
/// agent config did not set a non-empty one (phase 8 contract
/// section 8). Grok locates `~/.grok/auth.json` through `HOME`, and
/// every spawn path clears the environment and applies only
/// `ctx.env`, so the server `HOME` would otherwise never reach it.
/// A config `HOME` always wins; nothing is invented when the server
/// `HOME` is unset or empty, so the run still fails closed.
fn ensure_home_env(
    env: &mut BTreeMap<String, String>,
    adapter_type_ok: bool,
    server_home: Option<String>,
) {
    if !adapter_type_ok {
        return;
    }
    if env.get("HOME").is_some_and(|home| !home.is_empty()) {
        return;
    }
    if let Some(home) = server_home.filter(|home| !home.is_empty()) {
        env.insert("HOME".to_owned(), home);
    }
}

/// Maximum execute timeout for `adapter_config.timeoutSec` (one hour).
const MAX_TIMEOUT_SECS: f64 = 3600.0;

/// `adapter_config.timeoutSec` (positive finite number, clamped to one
/// hour) or the 300s default. Never panics on hostile values.
fn config_timeout(config: &Value) -> Duration {
    match config.get("timeoutSec").and_then(Value::as_f64) {
        Some(secs) if secs.is_finite() && secs > 0.0 => {
            Duration::try_from_secs_f64(secs.min(MAX_TIMEOUT_SECS))
                .unwrap_or_else(|_| Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS))
        }
        _ => Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS),
    }
}

/// Cost carried by the last adapter `Usage` payload, in sub-cents
/// (10^-7-cent units: $1 = 100 cents = 10^9 sub-cents). Accepts an exact
/// `amountSubCents`, else `costCents` (×10^7), else `costUsd` (×10^9).
/// Non-positive or non-finite values are not a charge.
fn usage_cost_sub_cents(usage: &Value) -> i64 {
    let sub_cents = if let Some(v) = usage.get("amountSubCents").and_then(Value::as_i64) {
        v
    } else if let Some(v) = usage
        .get("amountSubCents")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
    {
        v.round() as i64
    } else if let Some(cents) = usage
        .get("costCents")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
    {
        (cents * 10_000_000.0).round() as i64
    } else if let Some(usd) = usage
        .get("costUsd")
        .and_then(Value::as_f64)
        .filter(|f| f.is_finite())
    {
        (usd * 1_000_000_000.0).round() as i64
    } else {
        0
    };
    sub_cents.max(0)
}

/// Record the cost a run reported on settle: one idempotent cost event
/// (`run:<run_id>` — a replayed settle cannot double-charge) plus the
/// agent and company spend rollups the budget gates read.
async fn record_run_cost(store: &Store, run: &HeartbeatRun, usage: Option<&Value>) {
    let (Some(usage), amount) = (usage, usage.map(usage_cost_sub_cents).unwrap_or(0)) else {
        return;
    };
    if amount <= 0 {
        return;
    }
    let event = CostEvent {
        id: new_id(),
        company_id: run.company_id,
        agent_id: Some(run.agent_id),
        issue_id: run.issue_id,
        heartbeat_run_id: Some(run.id),
        project_id: None,
        idempotency_key: Some(format!("run:{}", run.id)),
        status: CostStatus::Reported,
        amount_sub_cents: amount,
        provider: usage
            .get("provider")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        model: usage
            .get("model")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        // Phase 9 contract 8.3 widening defaults (mechanical
        // cross-lane compile fix by Lane M; heartbeat records no
        // breakdown dimensions).
        biller: None,
        billing_type: None,
        goal_id: None,
        responsible_user_id: None,
        input_tokens: 0,
        cached_input_tokens: 0,
        output_tokens: 0,
        occurred_at: now(),
        created_at: now(),
    };
    if let Err(err) = store.record_cost(&event).await {
        tracing::error!(run_id = %run.id, error = %err, "failed to record run cost");
        return;
    }
    if let Err(err) = store.add_agent_spend(run.agent_id, amount).await {
        tracing::error!(run_id = %run.id, error = %err, "failed to add agent spend");
        return;
    }
    if let Err(err) = store.add_company_spend(run.company_id, amount).await {
        tracing::error!(run_id = %run.id, error = %err, "failed to add company spend");
    }
}

/// Claim and execute at most one queued run for `agent_id`.
///
/// `run_auth` carries the JWT signing context: when `Some`, a run
/// token is minted after checkout, its SHA-256 hash is persisted on
/// the run row, and only then is the token injected into the child
/// environment as `PAPERCLIP_RUN_TOKEN` (plus `PAPERCLIP_RUN_ID`).
/// If persisting the hash fails or the minted token fails
/// self-verification, the run still executes but no token env vars
/// are set. When `None` (no signing secret configured), execution
/// is unchanged and no token env vars are set.
///
/// Returns `Ok(None)` when no run is queued. A claimed run always ends
/// settled (succeeded/failed/cancelled/timed_out) on every path below
/// except a non-conflict store error during checkout, which propagates
/// and leaves the run `running` for the caller's watchdog.
pub async fn run_once(
    store: &Store,
    registry: &Registry,
    agent_id: Uuid,
    run_auth: Option<RunAuthContext>,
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

    // sourceTrust retain (Phase 11 S1.2): resolve the run preset
    // from server sources and overwrite the snapshot policy for
    // low-trust runs before budget/checkout/adapter/token. Denied
    // settles Failed and the adapter never executes.
    match crate::services::trust_preset::resolve_and_retain_run_trust_preset(
        store,
        run.company_id,
        agent_id,
        run.id,
    )
    .await
    {
        Ok(_) => {}
        Err(
            err @ (crate::services::trust_preset::RetainError::Denied { .. }
            | crate::services::trust_preset::RetainError::Conflict(_)),
        ) => {
            let settled = store
                .settle_run(
                    run.id,
                    HeartbeatRunStatus::Failed,
                    None,
                    None,
                    Some(&err.to_string()),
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
        Err(crate::services::trust_preset::RetainError::Store(err)) => {
            return Err(ServiceError::Store(err));
        }
    }

    // Budget admission, company axis only (Phase 1; no policy scopes yet).
    let company = store.get_company(run.company_id).await?;
    let spent = store.spent_this_month(run.company_id).await?;
    if budget_exceeded(company.budget_monthly_cents, spent) {
        let settled = settle_cancelled(store, run.id, "budget_exceeded").await?;
        store
            .set_agent_status(agent_id, AgentStatus::Paused)
            .await?;
        // Dedupe: at most one pending budget-override approval per agent;
        // later blocked runs only re-pause and settle cancelled.
        let pending = store
            .list_approvals(run.company_id, Some(ApprovalStatus::Pending))
            .await?;
        let already_pending = pending.iter().any(|approval| {
            approval.approval_type == ApprovalType::BudgetOverrideRequired
                && approval.requested_by_agent_id == Some(agent_id)
        });
        if !already_pending {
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
        }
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
            Err(e) => {
                // Non-conflict checkout failure: settle Failed rather
                // than leaving the claimed run wedged in `running`.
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

    // Mint the run token after checkout, before execute: it binds
    // this run to its agent/company/responsible user. Only the hash
    // is stored; the plaintext goes to the child env below (adapters
    // redact env values from logs). Ordering matters: the hash is
    // persisted first and the token is injected only on success. On
    // a hash-store failure or a failed self-verify the run still
    // executes, but without the token env vars (no API access).
    let mut minted_token: Option<String> = None;
    if let Some(auth) = &run_auth {
        let responsible = responsible_user_id(store, run.id).await;
        let token = run_token::mint_run_token(
            &auth.master,
            &auth.instance_id,
            agent_id,
            run.company_id,
            run.id,
            &responsible,
        );
        // Self-verify to learn the exact expiry for the stored row.
        let (self_verified, expires) = match run_token::verify_run_token(
            &token,
            &auth.master,
            &auth.instance_id,
        ) {
            Ok(claims) => (
                true,
                time::OffsetDateTime::from_unix_timestamp(claims.exp)
                    .unwrap_or_else(|_| now() + time::Duration::seconds(run_token::TOKEN_TTL_SECS)),
            ),
            Err(err) => {
                tracing::error!(run_id = %run.id, error = %err, "minted run token failed self-verify; token will not be injected");
                (
                    false,
                    now() + time::Duration::seconds(run_token::TOKEN_TTL_SECS),
                )
            }
        };
        let persist_ok = if self_verified {
            match persist_run_token_hash(store, run.id, &token, expires).await {
                Ok(()) => true,
                Err(err) => {
                    tracing::error!(run_id = %run.id, error = %err, "failed to persist run token hash; token will not be injected");
                    false
                }
            }
        } else {
            false
        };
        minted_token = resolve_injectable_token(token, persist_ok, self_verified);
    }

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
    ensure_home_env(
        &mut ctx.env,
        agent.adapter_type.as_str() == "grok_local",
        std::env::var("HOME").ok(),
    );
    if let Some(token) = &minted_token {
        // Inserted after config env so agent config cannot spoof them.
        ctx.env
            .insert("PAPERCLIP_RUN_TOKEN".to_owned(), token.clone());
        ctx.env
            .insert("PAPERCLIP_RUN_ID".to_owned(), run.id.to_string());
    }
    ctx.timeout = config_timeout(&agent.adapter_config);
    ctx.prompt = build_prompt(snapshot.as_ref(), issue.as_ref());
    ctx.cancellation = cancellation.clone();
    register_cancellation(run.id, cancellation.clone());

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

    // A panicking adapter must not unwind the dispatcher: catch it and
    // settle the run Failed below.
    let mut panic_message: Option<String> = None;
    let executed = {
        let execute = std::panic::AssertUnwindSafe(adapter.execute(&ctx, tx));
        match futures::FutureExt::catch_unwind(execute).await {
            Ok(result) => result,
            Err(payload) => {
                panic_message = Some(panic_text(&payload));
                Err(AdapterError::Cancelled)
            }
        }
    };
    // All senders are dropped once execute returns; drain the pump so
    // events (and the captured usage) land before settle.
    let _ = pump.await;
    unregister_cancellation(run_id);

    let usage = last_usage.lock().ok().and_then(|slot| slot.clone());
    let (stdout_excerpt, stderr_excerpt) = match &executed {
        Ok(result) => (
            Some(result.stdout_tail.clone()),
            Some(result.stderr_tail.clone()),
        ),
        Err(_) => (None, None),
    };
    let (status, exit_code, signal, error) = if let Some(message) = panic_message {
        (
            HeartbeatRunStatus::Failed,
            None,
            None,
            Some(format!("adapter panicked: {message}")),
        )
    } else {
        match executed {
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
        }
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
    record_run_cost(store, &run, usage.as_ref()).await;
    Ok(Some(RunOutcome {
        run: settled,
        budget_blocked: false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};

    async fn seeded(config: Value) -> (Store, Uuid, Uuid) {
        seeded_typed("process", config).await
    }

    async fn seeded_typed(adapter_type_name: &str, config: Value) -> (Store, Uuid, Uuid) {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Acme", "ACM").await.unwrap();
        let adapter_type = AdapterType::new(adapter_type_name).unwrap();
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
            blocked_by_issue_ids: vec![],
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

        let outcome = run_once(&store, &Registry::new(), agent_id, None)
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

        let outcome = run_once(&store, &Registry::new(), agent_id, None)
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

        let outcome = run_once(&store, &Registry::new(), agent_id, None)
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
    async fn trust_denied_run_settles_failed_without_executing() {
        let marker = std::env::temp_dir().join(format!(
            "paperclip-hb-trust-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let config = json!({ "command": "touch", "args": [marker.to_string_lossy().into_owned()] });
        let (store, company_id, agent_id) = seeded(config).await;
        let issue = store
            .create_issue(company_id, issue_for(agent_id))
            .await
            .unwrap();
        // Low preset with no boundary scope resolves Denied at retain.
        store
            .set_issue_execution_policy(
                company_id,
                issue.id,
                &json!({ "trustPreset": "low_trust_review" }),
            )
            .await
            .unwrap();
        wake(
            &store,
            company_id,
            agent_id,
            Some(issue.id),
            "test",
            &json!({}),
            None,
            None,
            None,
        )
        .await
        .unwrap();

        let outcome = run_once(&store, &Registry::new(), agent_id, None)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Failed,
            "{outcome:?}"
        );
        let error = outcome.run.error.as_deref().unwrap_or_default();
        assert!(
            error.starts_with("trust_preset_denied: missing_low_trust_boundary_scope:"),
            "unexpected error: {error}"
        );
        assert!(!marker.exists(), "denied run must not execute the adapter");
        let _ = std::fs::remove_file(&marker);
    }

    #[test]
    fn config_env_skips_loader_injection_keys() {
        let env = config_env(&json!({
            "env": { "LD_PRELOAD": "/tmp/evil.so", "DYLD_INSERT_LIBRARIES": "/tmp/evil.dylib", "KEEP": "1" }
        }));
        assert!(!env.contains_key("LD_PRELOAD"));
        assert!(!env.contains_key("DYLD_INSERT_LIBRARIES"));
        assert_eq!(env.get("KEEP").map(String::as_str), Some("1"));
    }

    #[test]
    fn config_env_strips_run_token_keys() {
        let env = config_env(&json!({
            "env": {
                "PAPERCLIP_RUN_TOKEN": "spoofed-token",
                "PAPERCLIP_RUN_ID": "spoofed-run",
                "KEEP": "1"
            }
        }));
        assert!(!env.contains_key("PAPERCLIP_RUN_TOKEN"));
        assert!(!env.contains_key("PAPERCLIP_RUN_ID"));
        assert_eq!(env.get("KEEP").map(String::as_str), Some("1"));
    }

    #[test]
    fn ensure_home_env_inserts_server_home_for_grok_when_absent() {
        let mut env = config_env(&json!({
            "env": { "LD_PRELOAD": "/tmp/evil.so", "KEEP": "1" }
        }));
        ensure_home_env(&mut env, true, Some("/home/server".to_owned()));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/home/server"));
        assert_eq!(env.get("KEEP").map(String::as_str), Some("1"));
        // Loader-injection stripping in config_env stays untouched.
        assert!(!env.contains_key("LD_PRELOAD"));
    }

    #[test]
    fn ensure_home_env_keeps_config_home_and_other_adapters_untouched() {
        // Config HOME wins over the server HOME.
        let mut env = BTreeMap::from([("HOME".to_owned(), "/from/config".to_owned())]);
        ensure_home_env(&mut env, true, Some("/from/server".to_owned()));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/from/config"));

        // Non-grok adapters never gain a HOME.
        let mut env = BTreeMap::new();
        ensure_home_env(&mut env, false, Some("/from/server".to_owned()));
        assert!(!env.contains_key("HOME"));

        // No invention when the server HOME is unset or empty.
        let mut env = BTreeMap::new();
        ensure_home_env(&mut env, true, None);
        assert!(!env.contains_key("HOME"));
        let mut env = BTreeMap::new();
        ensure_home_env(&mut env, true, Some(String::new()));
        assert!(!env.contains_key("HOME"));

        // An empty config HOME counts as absent and is repaired.
        let mut env = BTreeMap::from([("HOME".to_owned(), String::new())]);
        ensure_home_env(&mut env, true, Some("/from/server".to_owned()));
        assert_eq!(env.get("HOME").map(String::as_str), Some("/from/server"));
    }

    #[test]
    fn resolve_injectable_token_requires_persist_and_verify() {
        // Store failure inducing is not feasible against the in-memory
        // store, so the env decision is unit-tested as a pure helper:
        // the token reaches the child env only when the hash persist
        // succeeded AND self-verification passed.
        assert_eq!(
            resolve_injectable_token("tok".to_owned(), true, true).as_deref(),
            Some("tok")
        );
        assert_eq!(
            resolve_injectable_token("tok".to_owned(), false, true),
            None
        );
        assert_eq!(
            resolve_injectable_token("tok".to_owned(), true, false),
            None
        );
        assert_eq!(
            resolve_injectable_token("tok".to_owned(), false, false),
            None
        );
    }

    #[test]
    fn config_timeout_clamps_and_never_panics() {
        assert_eq!(
            config_timeout(&json!({ "timeoutSec": 999_999 })),
            Duration::from_secs(3600)
        );
        assert_eq!(
            config_timeout(&json!({ "timeoutSec": -5 })),
            Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS)
        );
        assert_eq!(
            config_timeout(&json!({})),
            Duration::from_secs_f64(DEFAULT_TIMEOUT_SECS)
        );
    }

    #[test]
    fn usage_cost_converts_all_key_shapes() {
        // $1.50 = 150 cents = 1.5e9 sub-cents.
        assert_eq!(
            usage_cost_sub_cents(&json!({ "costUsd": 1.5 })),
            1_500_000_000
        );
        assert_eq!(
            usage_cost_sub_cents(&json!({ "costCents": 150 })),
            1_500_000_000
        );
        assert_eq!(usage_cost_sub_cents(&json!({ "amountSubCents": 42 })), 42);
        assert_eq!(usage_cost_sub_cents(&json!({ "costUsd": -1.0 })), 0);
        assert_eq!(usage_cost_sub_cents(&json!({})), 0);
    }

    #[test]
    fn signal_cancel_without_registration_is_false() {
        assert!(!signal_cancel(&Uuid::new_v4()));
    }

    #[tokio::test]
    async fn run_token_minted_injected_and_hashed() {
        let capture = std::env::temp_dir().join(format!(
            "paperclip-hb-token-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let script = format!(
            "printf '%s\\n%s' \"$PAPERCLIP_RUN_TOKEN\" \"$PAPERCLIP_RUN_ID\" > {}",
            capture.display()
        );
        let config = json!({ "command": "sh", "args": ["-c", script] });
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

        let auth = RunAuthContext::from_signing_secret(
            Some("test-master-key-0123456789abcdef"),
            "default",
        )
        .expect("non-empty secret yields a context");
        assert!(RunAuthContext::from_signing_secret(None, "default").is_none());
        assert!(RunAuthContext::from_signing_secret(Some(""), "default").is_none());

        let outcome = run_once(&store, &Registry::new(), agent_id, Some(auth))
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Succeeded,
            "{outcome:?}"
        );

        let captured = std::fs::read_to_string(&capture).unwrap();
        let _ = std::fs::remove_file(&capture);
        let mut lines = captured.lines();
        let token = lines.next().expect("token line captured").trim();
        let run_id_env = lines.next().expect("run id line captured").trim();
        assert_eq!(run_id_env, outcome.run.id.to_string());

        let claims =
            run_token::verify_run_token(token, b"test-master-key-0123456789abcdef", "default")
                .expect("injected token verifies");
        assert_eq!(claims.sub, agent_id.to_string());
        assert_eq!(claims.company_id, company_id.to_string());
        assert_eq!(claims.run_id, outcome.run.id.to_string());
        // Seeded wake carries no responsible user: documented fallback.
        assert_eq!(claims.responsible_user_id, "unknown");

        // The plaintext token must not appear in persisted run logs.
        let events = store.list_run_events(outcome.run.id).await.unwrap();
        let logged = serde_json::to_string(&events).unwrap();
        assert!(!logged.contains(token), "token leaked into run logs");

        // The token hash was persisted before execution (proven by the
        // live smoke + db settle test) and is cleared at settle, so the
        // row binding no longer resolves after the run completes.
        let cleared = store.get_run_token_row(outcome.run.id).await.unwrap();
        assert!(
            cleared.is_none(),
            "run token binding cleared at settle, got {cleared:?}"
        );
    }

    #[tokio::test]
    async fn empty_queue_returns_none() {
        let (_store, _company_id, agent_id) =
            seeded(json!({ "command": "printf", "args": ["hello"] })).await;
        let outcome = run_once(&_store, &Registry::new(), agent_id, None)
            .await
            .unwrap();
        assert!(outcome.is_none());
    }

    /// Serializes the fake-grok tests that mutate the process `HOME`
    /// (the call site reads the real server env var).
    #[cfg(unix)]
    static HOME_ENV_LOCK: StdMutex<()> = StdMutex::new(());

    #[cfg(unix)]
    struct HomeEnvGuard {
        previous: Option<String>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    #[cfg(unix)]
    impl HomeEnvGuard {
        fn set(home: Option<&str>) -> Self {
            let lock = HOME_ENV_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let previous = std::env::var("HOME").ok();
            // SAFETY: HOME_ENV_LOCK serializes every test in this
            // module that sets or restores HOME, and the previous
            // value is restored on drop.
            unsafe {
                match home {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
            }
            Self {
                previous,
                _lock: lock,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for HomeEnvGuard {
        fn drop(&mut self) {
            // SAFETY: same serialization as `set`; restores the
            // value observed on entry while still holding the lock.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("HOME", value),
                    None => std::env::remove_var("HOME"),
                }
            }
        }
    }

    #[cfg(unix)]
    fn grok_test_base(label: &str) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "paperclip-hb-{label}-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        std::fs::create_dir_all(&base).unwrap();
        base
    }

    #[cfg(unix)]
    fn grok_home_with_auth(base: &Path, name: &str) -> PathBuf {
        let home = base.join(name);
        let grok_dir = home.join(".grok");
        std::fs::create_dir_all(&grok_dir).unwrap();
        std::fs::write(grok_dir.join("auth.json"), "{}\n").unwrap();
        home
    }

    /// Fake grok executable (never the real binary): records the
    /// child `HOME` and whether `$HOME/.grok/auth.json` exists to
    /// the capture file, emits one grok-shaped result line, exits 0.
    #[cfg(unix)]
    fn write_fake_grok(dir: &Path, capture: &Path) -> PathBuf {
        use std::io::Write;
        let script_path = dir.join("fake-grok");
        let script = concat!(
            "#!/bin/sh\n",
            "printf 'HOME=%s\\n' \"${HOME:-UNSET}\" > \"__CAPTURE__\"\n",
            "if [ -n \"$HOME\" ] && [ -f \"$HOME/.grok/auth.json\" ]; then\n",
            "printf 'AUTH_OK\\n' >> \"__CAPTURE__\"\n",
            "else\n",
            "printf 'AUTH_MISSING\\n' >> \"__CAPTURE__\"\n",
            "fi\n",
            "printf '%s\\n' '{\"type\":\"result\",\"sessionId\":\"fake-grok-session\"}'\n",
            "exit 0\n",
        )
        .replace("__CAPTURE__", &capture.display().to_string());
        {
            let mut file = std::fs::File::create(&script_path).unwrap();
            file.write_all(script.as_bytes()).unwrap();
            file.sync_all().unwrap();
        }
        std::fs::set_permissions(
            &script_path,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        script_path
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grok_heartbeat_run_sees_server_home_and_auth_file() {
        let base = grok_test_base("grok-home");
        let home = grok_home_with_auth(&base, "home");
        let capture = base.join("capture.txt");
        let fake = write_fake_grok(&base, &capture);
        let _guard = HomeEnvGuard::set(Some(home.to_str().unwrap()));

        // No env.HOME in config: the server HOME must reach grok.
        let config = json!({
            "command": fake.to_string_lossy(),
            "cwd": base.to_string_lossy(),
        });
        let (store, company_id, agent_id) = seeded_typed("grok_local", config).await;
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Succeeded,
            "{outcome:?}"
        );

        let captured = std::fs::read_to_string(&capture).unwrap();
        assert!(
            captured.contains(&format!("HOME={}\n", home.display())),
            "child saw no server HOME: {captured:?}"
        );
        assert!(
            captured.contains("AUTH_OK"),
            "auth file not visible under server HOME: {captured:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grok_heartbeat_run_config_home_wins_over_server_home() {
        let base = grok_test_base("grok-home-config");
        let server_home = grok_home_with_auth(&base, "server-home");
        let config_home = grok_home_with_auth(&base, "config-home");
        let capture = base.join("capture.txt");
        let fake = write_fake_grok(&base, &capture);
        let _guard = HomeEnvGuard::set(Some(server_home.to_str().unwrap()));

        let config = json!({
            "command": fake.to_string_lossy(),
            "cwd": base.to_string_lossy(),
            "env": { "HOME": config_home.to_string_lossy() },
        });
        let (store, company_id, agent_id) = seeded_typed("grok_local", config).await;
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Succeeded,
            "{outcome:?}"
        );

        let captured = std::fs::read_to_string(&capture).unwrap();
        assert!(
            captured.contains(&format!("HOME={}\n", config_home.display())),
            "config HOME must win over server HOME: {captured:?}"
        );
        assert!(captured.contains("AUTH_OK"), "auth check: {captured:?}");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grok_heartbeat_run_without_server_home_invents_no_home() {
        let base = grok_test_base("grok-home-absent");
        let capture = base.join("capture.txt");
        let fake = write_fake_grok(&base, &capture);
        let _guard = HomeEnvGuard::set(None);

        let config = json!({
            "command": fake.to_string_lossy(),
            "cwd": base.to_string_lossy(),
        });
        let (store, company_id, agent_id) = seeded_typed("grok_local", config).await;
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None)
            .await
            .unwrap()
            .expect("one queued run");
        assert_eq!(
            outcome.run.status,
            HeartbeatRunStatus::Succeeded,
            "{outcome:?}"
        );

        // Fail-closed: no HOME is invented when the server has none.
        let captured = std::fs::read_to_string(&capture).unwrap();
        assert!(
            captured.contains("HOME=UNSET"),
            "no HOME must be invented: {captured:?}"
        );
        assert!(
            captured.contains("AUTH_MISSING"),
            "auth must stay missing: {captured:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
