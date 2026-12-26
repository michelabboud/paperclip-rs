//! Heartbeat service: wake → claim → checkout → execute → settle.
//!
//! What budgets allow is asked once, when a run begins (`Store::admit_run`):
//! those of the company, of its agent and of the project of its task.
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
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use paperclip_adapters::{
    AGENT_HOME_ENV, API_URL_ENV, Adapter, AdapterError, AdapterEvent, ExecCtx, ExecResult,
    LocalChild, LocalChildSpawn, LocalSpawnGuard, Registry, ToolServer, terminate_group,
};
use paperclip_db::budgets::Admission;
use paperclip_db::run_logs::MOST_CHARS;
use paperclip_db::tree_control::{EXECUTION_LEASE_DURATION, VerifiedComment};
use paperclip_db::{NewSecretAccessEvent, RunSettlement, Store, StoreError};
use paperclip_domain::{AgentStatus, HeartbeatRun, HeartbeatRunStatus, Issue, now};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::auth::UNKNOWN_RESPONSIBLE_USER;
use crate::error::ApiError;
use crate::routes_assigned_tools;
use crate::routes_routine_offers;
use crate::services::account_requests;
use crate::services::agent_accounts::Ready;
use crate::services::agent_file_copies;
use crate::services::agent_identity;
use crate::services::agent_observability;
use crate::services::automation_guidance;
use crate::services::bar_guidance;
use crate::services::dashboard_guidance;
use crate::services::fast_responses;
use crate::services::project_checkout::RunHost;
use crate::services::routine_env::{SecretUser, add_agent_secrets, add_routine_env, refuse_shown};
use crate::services::run_accounts;
use crate::services::run_costs;
use crate::services::run_folder::{RunFolderError, folder_of_run};
use crate::services::run_instructions;
use crate::services::run_retries;
use crate::services::run_secrets;
use crate::services::run_services;
use crate::services::run_skills;
use crate::services::run_token;
use crate::services::run_wake;
use crate::services::secrets::{SecretProvider, record_secret_access_event};
use crate::services::signed_out;
use crate::services::standing_checks;
use crate::services::status_guidance;
use crate::services::task_sessions::{self, SESSION, SessionEnd, SessionPlan, Terms};
use crate::services::used_up_accounts;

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
    /// Where a run reaches this server.
    pub api_url: Option<String>,
}

/// Where a program on this host reaches a server that listens at `bind`.
pub fn local_url(bind: std::net::SocketAddr) -> String {
    match bind.ip().is_unspecified() {
        true => format!("http://localhost:{}", bind.port()),
        false => format!("http://{bind}"),
    }
}

impl RunAuthContext {
    /// `Some` context iff `secret` is present and non-empty.
    pub fn from_signing_secret(secret: Option<&str>, instance_id: &str) -> Option<Self> {
        let secret = secret.filter(|s| !s.is_empty())?;
        Some(Self {
            master: secret.as_bytes().to_vec(),
            instance_id: instance_id.to_owned(),
            api_url: None,
        })
    }

    pub fn reached_at(mut self, url: String) -> Self {
        self.api_url = Some(url);
        self
    }
}

/// Default execute timeout when `adapter_config.timeoutSec` is absent.
const DEFAULT_TIMEOUT_SECS: f64 = 300.0;
/// Bounded event channel between an adapter and the store pump.
const EVENT_CHANNEL_CAPACITY: usize = 64;
/// Fallback for durable tree cancellation committed by another server.
const DURABLE_CANCEL_INTERVAL: Duration = Duration::from_secs(1);
const EXECUTION_LEASE_RENEW_INTERVAL: Duration = Duration::from_secs(10);
const INITIAL_SETTLEMENT_RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_SETTLEMENT_RETRY_DELAY: Duration = Duration::from_secs(2);
const LAUNCH_RECORD_FAILURE_GRACE: Duration = Duration::from_millis(250);
const SERVER_SHUTDOWN_ERROR: &str = "interrupted by server shutdown";

/// Live cancellation tokens by run id: [`run_once`] registers its token
/// before executing and removes it after settlement, so a cancel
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

/// Whether this server still sees to a run, also when it is over for others.
pub(super) fn is_seen_to(run_id: Uuid) -> bool {
    cancellation_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains_key(&run_id)
}

/// Run IDs with locally registered cancellation tokens, for shutdown diagnostics.
pub fn try_registered_run_ids() -> Option<Vec<Uuid>> {
    let registry = CANCELLATION_REGISTRY.get()?;
    let tokens = registry.try_lock().ok()?;
    Some(tokens.keys().copied().collect())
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
    /// True when a budget did not let the run begin.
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
    if error == SERVER_SHUTDOWN_ERROR {
        let settled = store.settle_run_at_shutdown(run_id, error, run_retries::SHUTDOWN);
        return accept_durable_cancel(store, run_id, settled.await).await;
    }
    let settled = store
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
        .await;
    accept_durable_cancel(store, run_id, settled).await
}

async fn accept_durable_cancel(
    store: &Store,
    run_id: Uuid,
    outcome: Result<HeartbeatRun, StoreError>,
) -> Result<HeartbeatRun, ServiceError> {
    if matches!(&outcome, Err(StoreError::Conflict(_))) {
        let current = store.get_run(run_id).await?;
        if current.status == HeartbeatRunStatus::Cancelled {
            return Ok(current);
        }
    }
    Ok(outcome?)
}

/// Returns whether the durable state was read. A failed read leaves it unknown.
async fn check_durable_cancel(
    store: &Store,
    run_id: Uuid,
    cancellation: &CancellationToken,
) -> bool {
    match store.get_run(run_id).await {
        Ok(run) => {
            if run.status != HeartbeatRunStatus::Running {
                cancellation.cancel();
            }
            true
        }
        Err(err) => {
            tracing::warn!(%run_id, %err, "could not verify continued run admission");
            false
        }
    }
}

async fn watch_durable_cancel(
    store: &Store,
    run_id: Uuid,
    cancellation: &CancellationToken,
    execution_done: &CancellationToken,
    launched: &Notify,
    first_read: oneshot::Sender<()>,
) {
    let mut first_read = Some(first_read);
    let mut poll = tokio::time::interval(DURABLE_CANCEL_INTERVAL);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => return,
            _ = execution_done.cancelled() => return,
            _ = launched.notified() => {}
            _ = poll.tick() => {}
        }
        // Let the pool finish an in-flight read when execution stops.
        if check_durable_cancel(store, run_id, cancellation).await
            && let Some(first_read) = first_read.take()
        {
            let _ = first_read.send(());
        }
    }
}

#[derive(Clone)]
struct HeartbeatSpawnGuard {
    store: Store,
    run: HeartbeatRun,
    prepared_comment: Option<paperclip_db::tree_control::VerifiedComment>,
    cancellation: CancellationToken,
    launched: Arc<Notify>,
    panic_children: mpsc::UnboundedSender<LocalChild>,
}

impl std::fmt::Debug for HeartbeatSpawnGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeartbeatSpawnGuard")
            .field("run_id", &self.run.id)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl LocalSpawnGuard for HeartbeatSpawnGuard {
    async fn spawn(&self, spawn: LocalChildSpawn) -> Result<LocalChild, AdapterError> {
        let guard = self.clone();
        let spawned = tokio::task::spawn_blocking(move || {
            let admitted = tokio::runtime::Handle::current().block_on(
                guard.store.check_heartbeat_spawn(&guard.run, guard.prepared_comment.as_ref()),
            );
            match admitted {
                Ok(true) => spawn(),
                Ok(false) => Err(AdapterError::Cancelled),
                Err(err) => {
                    tracing::warn!(run_id = %guard.run.id, %err, "could not verify local spawn admission");
                    Err(AdapterError::Spawn("could not verify local spawn admission".into()))
                }
            }
        })
        .await
        .map_err(|err| AdapterError::Spawn(format!("local spawn task failed: {err}")))??;
        let mut child = spawned.recover_on_unwind(self.panic_children.clone());

        if let Some(pid) = child.id() {
            let recorded = tokio::select! {
                biased;
                result = self.store.record_heartbeat_process(&self.run, pid) => result,
                _ = self.cancellation.cancelled() => Ok(false),
            };
            let failure = match recorded {
                Ok(true) => None,
                Ok(false) => Some(AdapterError::Cancelled),
                Err(err) => {
                    tracing::warn!(run_id = %self.run.id, %err, "could not record local launch");
                    Some(AdapterError::Spawn("could not record local launch".into()))
                }
            };
            if let Some(error) = failure {
                if !matches!(error, AdapterError::Cancelled)
                    || !matches!(child.try_wait(), Ok(Some(_)))
                {
                    let _ = terminate_group(&mut child, LAUNCH_RECORD_FAILURE_GRACE).await;
                }
                return Err(error);
            }
        }
        // Trigger a durable check as soon as the child is under supervision.
        self.launched.notify_one();
        Ok(child)
    }

    async fn finish_probe(&self, pid: u32) -> Result<(), AdapterError> {
        self.store.forget_heartbeat_process(&self.run, pid).await.map_err(|err| {
            tracing::warn!(run_id = %self.run.id, %err, "could not clear completed local probe");
            AdapterError::Spawn("could not clear completed local probe".into())
        })
    }
}

async fn watch_execution_lease(
    store: &Store,
    run: &HeartbeatRun,
    admitted_at: Instant,
    cancellation: &CancellationToken,
    lease_lost: &CancellationToken,
    done: &CancellationToken,
) {
    let mut poll = tokio::time::interval_at(
        admitted_at + EXECUTION_LEASE_RENEW_INTERVAL,
        EXECUTION_LEASE_RENEW_INTERVAL,
    );
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let deadline = tokio::time::sleep_until(admitted_at + EXECUTION_LEASE_DURATION);
    tokio::pin!(deadline);
    loop {
        let renew = async {
            poll.tick().await;
            let started = Instant::now();
            (started, store.renew_heartbeat_execution(run).await)
        };
        let (started, renewed) = tokio::select! {
            biased;
            _ = done.cancelled() => return,
            _ = &mut deadline => break,
            renewal = renew => renewal,
        };
        match renewed {
            Ok(true) => deadline.as_mut().reset(started + EXECUTION_LEASE_DURATION),
            Ok(false) => break,
            Err(err) => tracing::warn!(run_id = %run.id, %err, "could not renew execution lease"),
        }
    }
    tracing::warn!(run_id = %run.id, "execution lease lost");
    lease_lost.cancel();
    cancellation.cancel();
}

async fn settle_execution(
    store: &Store,
    run: &HeartbeatRun,
    status: HeartbeatRunStatus,
    result: &RunSettlement<'_>,
    lease_lost: &CancellationToken,
) -> Result<HeartbeatRun, ServiceError> {
    let settled = retry_execution_settlement(run.id, || async {
        if lease_lost.is_cancelled() {
            return Err(StoreError::Conflict(format!(
                "execution lease lost for run {}",
                run.id
            )));
        }
        store.settle_heartbeat_execution(run, status, result).await
    })
    .await?;
    Ok(settled)
}

async fn retry_execution_settlement<T, F>(
    run_id: Uuid,
    mut settle: impl FnMut() -> F,
) -> Result<T, StoreError>
where
    F: std::future::Future<Output = Result<T, StoreError>>,
{
    let mut delay = INITIAL_SETTLEMENT_RETRY_DELAY;
    loop {
        match settle().await {
            Err(StoreError::Database(err)) => {
                tracing::warn!(%run_id, %err, ?delay, "retrying execution settlement");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(MAX_SETTLEMENT_RETRY_DELAY);
            }
            outcome => return outcome,
        }
    }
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
        Ok(_) => UNKNOWN_RESPONSIBLE_USER.to_owned(),
        Err(err) => {
            tracing::warn!(run_id = %run_id, error = %err, "failed to read responsible_user_id");
            UNKNOWN_RESPONSIBLE_USER.to_owned()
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

/// What an agent is told that its timer woke, as it has no task to read.
const TIMER_PROMPT: &str = "Your heartbeat woke you, not a task. Continue your Paperclip work: \
     look at the tasks assigned to you and go on with the one that matters most. When nothing \
     needs you, say so in one sentence and stop.";

/// What the agent of a task is told, when the task is a conversation or a
/// report of a kind of its own.
async fn task_guidance(
    store: &Store,
    run: &HeartbeatRun,
    issue: &Issue,
    is_local: bool,
) -> Result<Option<String>, StoreError> {
    if let Some(told) = dashboard_guidance::for_run(store, run.agent_id, issue.id).await? {
        return Ok(Some(told));
    }
    if let Some(told) = bar_guidance::for_run(store, run, issue.id).await? {
        return Ok(Some(told));
    }
    if let Some(told) = automation_guidance::for_run(store, run, issue.id).await? {
        return Ok(Some(told));
    }
    status_guidance::for_run(store, run, issue, is_local).await
}

/// `adapter_config.env` object, texts only, bare or as `{type: plain}`,
/// the form people are shown; others are skipped.
/// Loader-injection keys (`LD_*` / `DYLD_*`) are never folded into the
/// child environment: a poisoned agent config must not be able to
/// hijack the dynamic linker of the executed process. The run-token
/// keys are likewise stripped: `PAPERCLIP_RUN_TOKEN` and
/// `PAPERCLIP_RUN_ID` are only ever set by the minted-token path in
/// [`run_once`], never by agent config.
pub(crate) fn config_env(config: &Value) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = config.get("env").and_then(Value::as_object) {
        for (k, v) in obj {
            if k.starts_with("LD_") || k.starts_with("DYLD_") {
                continue;
            }
            if k == "PAPERCLIP_RUN_TOKEN" || k == "PAPERCLIP_RUN_ID" {
                continue;
            }
            let plain = (v["type"] == "plain").then(|| v["value"].as_str());
            if let Some(s) = v.as_str().or(plain.flatten()) {
                out.insert(k.clone(), s.to_owned());
            }
        }
    }
    out
}

/// The run's raw `responsible_user_id` column (`None` when the row
/// is missing or the column is NULL/blank): the declarations guard
/// needs the absent case distinct from the token path's `"unknown"`
/// fallback (see [`responsible_user_id`]).
async fn run_responsible_user_id_raw(store: &Store, run_id: Uuid) -> Option<String> {
    let stored: Result<Option<Option<String>>, sqlx::Error> =
        sqlx::query_scalar("SELECT responsible_user_id FROM heartbeat_runs WHERE id = ?")
            .bind(run_id.to_string())
            .fetch_optional(store.pool())
            .await;
    match stored {
        // Run-identity step 1 (D1): `"unknown"` is not a person.
        Ok(Some(Some(id))) if !id.trim().is_empty() && id.trim() != "unknown" => Some(id),
        _ => None,
    }
}

/// One best-effort guard access event (Phase 23 E2 pin 1a): the
/// landed funnel swallows store errors. No plaintext or ciphertext
/// ever enters a field; `error_code` is the widened subset
/// (`definition_missing`, `definition_inactive`, `binding_invalid`,
/// `binding_missing`, `responsible_user_missing`,
/// `user_secret_missing`, `version_missing`,
/// `provider_unavailable`, `provider_error`).
#[allow(clippy::too_many_arguments)]
async fn record_guard_access_event(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    consumer: (&str, Uuid),
    run_id: Option<Uuid>,
    responsible_user_id: Option<&str>,
    definition_id: Option<Uuid>,
    secret_id: Option<Uuid>,
    secret_version: Option<i64>,
    provider_name: &str,
    config_path: &str,
    outcome: &str,
    error_code: Option<&str>,
) {
    record_secret_access_event(
        store,
        NewSecretAccessEvent {
            company_id,
            secret_id,
            user_secret_definition_id: definition_id.map(|id| id.to_string()),
            secret_scope: "user".to_owned(),
            version: secret_version,
            provider: provider_name.to_owned(),
            responsible_user_id: responsible_user_id.map(str::to_owned),
            credential_owner_user_id: responsible_user_id.map(str::to_owned),
            credential_subject_type: Some("user".to_owned()),
            credential_subject_id: None,
            actor_type: "agent".to_owned(),
            actor_id: Some(agent_id.to_string()),
            consumer_type: consumer.0.to_owned(),
            consumer_id: consumer.1.to_string(),
            config_path: Some(config_path.to_owned()),
            issue_id: None,
            heartbeat_run_id: run_id,
            plugin_id: None,
            outcome: outcome.to_owned(),
            error_code: error_code.map(str::to_owned),
        },
    )
    .await;
}

/// Whether an env key is stripped before any binding parse (the
/// same loader-injection / run-token stripping as [`config_env`]).
pub(crate) fn env_key_skipped(key: &str) -> bool {
    key.starts_with("LD_")
        || key.starts_with("DYLD_")
        || key == "PAPERCLIP_RUN_TOKEN"
        || key == "PAPERCLIP_RUN_ID"
}

/// Low-trust boundary allowlist from a retained execution policy
/// (run-identity D7): `Some` only when the snapshot carries a
/// `low_trust_review` boundary; the list is then exhaustive
/// (absent key = empty = no binding allowed).
fn low_trust_bindings_from_policy(policy: Option<&Value>) -> Option<Vec<Uuid>> {
    let boundary = policy?.get("authorizationPolicy")?.get("trustBoundary")?;
    if boundary.get("mode").and_then(Value::as_str) != Some("low_trust_review") {
        return None;
    }
    let ids = boundary
        .get("allowedSecretBindingIds")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str())
                .filter_map(|s| Uuid::parse_str(s).ok())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(ids)
}

/// Heartbeat declarations guard (Phase 23 E2, guard-only):
/// resolve agent `env` entries of shape
/// `{type:"user_secret_ref", key, version?, required?,
/// allowMissingOverride?}` through the landed 0045 declaration
/// substrate into `out`, in key order. Mirrors upstream
/// `resolveUserSecretValue` step order: definition by key →
/// active → responsible user → declaration tuple
/// `(company, definition, agent, agentId, env.{KEY})` → owner
/// value → `latest`-only selector → provider decrypt. Every
/// attempt records one access event. Optional refs
/// (`required == false || allowMissingOverride == true`) omit the
/// env var on steps 1–6 and provider-unavailable; decrypt errors
/// (and store failures) always fail. Returns `Err(message)` for a
/// fatal failure — the caller settles the run Failed and never
/// executes the adapter. All other object values are skipped
/// here: `plain` ones are taken by [`config_env`], and company `secret_ref` env resolution is a separate slice and
/// no value is ever invented for them. Route declaration-sync
/// writers stay deferred loud; nothing here writes declarations.
#[allow(clippy::too_many_arguments)]
async fn resolve_user_secret_env(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    responsible_user_id: Option<&str>,
    low_trust_allowed_bindings: Option<&[Uuid]>,
    env_config: &Value,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    resolve_user_secret_env_for(
        store,
        provider,
        company_id,
        agent_id,
        ("agent", agent_id),
        Some(run_id),
        responsible_user_id,
        low_trust_allowed_bindings,
        env_config,
        out,
    )
    .await
}

/// The same for the environment of anything a run works for: `consumer`
/// is what the secrets are declared for.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_user_secret_env_for(
    store: &Store,
    provider: Option<&Arc<dyn SecretProvider>>,
    company_id: Uuid,
    agent_id: Uuid,
    consumer: (&str, Uuid),
    run_id: Option<Uuid>,
    responsible_user_id: Option<&str>,
    low_trust_allowed_bindings: Option<&[Uuid]>,
    env_config: &Value,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let Some(obj) = env_config.as_object() else {
        return Ok(());
    };
    let mut entries: Vec<(&String, &Value)> = obj.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    for (env_key, value) in entries {
        if env_key_skipped(env_key) {
            continue;
        }
        let Some(binding) = value.as_object() else {
            continue;
        };
        if binding.get("type").and_then(Value::as_str) != Some("user_secret_ref") {
            continue;
        }
        refuse_shown(env_key)?;
        let config_path = format!("env.{env_key}");
        // Parse: a malformed user_secret_ref counts as a required
        // failure (fatal), code `binding_invalid` — never a silent
        // skip and never `binding_missing`.
        let parsed = (|| -> Option<(String, String, bool, bool)> {
            let key = binding.get("key")?.as_str()?.to_owned();
            let version = match binding.get("version") {
                None | Some(Value::Null) => "latest".to_owned(),
                Some(v) => v.as_str()?.to_owned(),
            };
            let required = match binding.get("required") {
                None | Some(Value::Null) => true,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return None,
            };
            let allow_missing = match binding.get("allowMissingOverride") {
                None | Some(Value::Null) => false,
                Some(Value::Bool(flag)) => *flag,
                Some(_) => return None,
            };
            Some((key, version, required, allow_missing))
        })();
        let Some((key, version, required, allow_missing)) = parsed else {
            record_guard_access_event(
                store,
                company_id,
                agent_id,
                consumer,
                run_id,
                responsible_user_id,
                None,
                None,
                None,
                "local_encrypted",
                &config_path,
                "failure",
                Some("binding_invalid"),
            )
            .await;
            return Err(format!("Invalid user secret binding for env key {env_key}"));
        };
        let optional = !required || allow_missing;
        let mut definition_id: Option<Uuid> = None;
        let mut provider_name = "local_encrypted".to_owned();
        let mut secret_id: Option<Uuid> = None;
        let mut secret_version: Option<i64> = None;
        // One failure class: record its event, then omit (optional)
        // or fail the run (required / fatal).
        macro_rules! fail {
            ($code:expr, $message:expr) => {{
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some($code),
                )
                .await;
                if optional {
                    continue;
                }
                return Err($message);
            }};
        }
        // Fatal failure: records its event and fails the run even
        // for optional refs (run-identity D7 low-trust allowlist).
        macro_rules! fail_fatal {
            ($code:expr, $message:expr) => {{
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some($code),
                )
                .await;
                return Err($message);
            }};
        }
        // Step 1–2: definition by key, then active.
        let definition = match store
            .get_user_secret_definition_by_key(company_id, &key)
            .await
        {
            Ok(Some(definition)) => definition,
            Ok(None) => {
                fail!(
                    "definition_missing",
                    "User secret definition not found".to_owned()
                )
            }
            Err(err) => {
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some("provider_error"),
                )
                .await;
                return Err(err.to_string());
            }
        };
        definition_id = Some(definition.id);
        provider_name.clone_from(&definition.provider);
        if definition.status != "active" {
            fail!(
                "definition_inactive",
                "User secret definition is not active".to_owned()
            );
        }
        // Step 3: responsible user present.
        let Some(responsible) = responsible_user_id.filter(|s| !s.trim().is_empty()) else {
            fail!(
                "responsible_user_missing",
                "Responsible user is required for user secret resolution".to_owned()
            )
        };
        // Step 3b (run-identity D6): the responsible person must
        // hold an active membership at use time; left/archived or
        // unparseable ids read as absent and reuse the missing
        // class (fail-closed).
        let responsible_active = match Uuid::parse_str(responsible) {
            Ok(user_id) => match store
                .get_active_user_company_role(company_id, user_id)
                .await
            {
                Ok(Some(_)) => true,
                Ok(None) => false,
                Err(err) => {
                    record_guard_access_event(
                        store,
                        company_id,
                        agent_id,
                        consumer,
                        run_id,
                        responsible_user_id,
                        definition_id,
                        secret_id,
                        secret_version,
                        &provider_name,
                        &config_path,
                        "failure",
                        Some("provider_error"),
                    )
                    .await;
                    return Err(err.to_string());
                }
            },
            Err(_) => false,
        };
        if !responsible_active {
            fail!(
                "responsible_user_missing",
                "Responsible user is required for user secret resolution".to_owned()
            )
        }
        // Step 4: declaration for the exact tuple.
        let declaration = match store
            .get_user_secret_declaration(
                company_id,
                definition.id,
                consumer.0,
                &consumer.1.to_string(),
                &config_path,
            )
            .await
        {
            Ok(declaration) => declaration,
            Err(err) => {
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some("provider_error"),
                )
                .await;
                return Err(err.to_string());
            }
        };
        if declaration.is_none() {
            fail!(
                "binding_missing",
                format!(
                    "User secret is not declared for {}:{} at env.{env_key}",
                    consumer.0, consumer.1
                )
            );
        }
        // Step 4b (run-identity D7): under a low-trust boundary the
        // declaration id must be allowlisted; fatal even when the
        // ref is optional.
        if let Some(allowed) = low_trust_allowed_bindings {
            let declaration_id = declaration.as_ref().map(|row| row.id);
            if !matches!(declaration_id, Some(id) if allowed.contains(&id)) {
                fail_fatal!(
                    "binding_not_allowed",
                    format!(
                        "Low-trust boundary does not allow secret binding for env key {env_key}"
                    )
                )
            }
        }
        // Step 5: owner value.
        let secret = match store
            .get_user_secret_value(company_id, responsible, definition.id)
            .await
        {
            Ok(secret) => secret,
            Err(err) => {
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some("provider_error"),
                )
                .await;
                return Err(err.to_string());
            }
        };
        // One its owner has turned off is not to be used.
        let Some(secret) = secret.filter(|secret| secret.status == "active") else {
            fail!(
                "user_secret_missing",
                "User secret value is not configured".to_owned()
            )
        };
        secret_id = Some(secret.id);
        secret_version = Some(secret.version);
        provider_name.clone_from(&secret.provider);
        // Step 6: latest-only selector (pinned versions deferred).
        if version != "latest" {
            fail!(
                "version_missing",
                "User secret version is not available".to_owned()
            );
        }
        // Step 7: provider decrypt. Unavailable omits when optional;
        // a decrypt error always fails the run, even when optional.
        let Some(provider) = provider else {
            fail!(
                "provider_unavailable",
                "Secret provider is unavailable".to_owned()
            )
        };
        match provider.decrypt(&company_id.to_string(), &secret.ciphertext) {
            Ok(plaintext) => {
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "success",
                    None,
                )
                .await;
                out.insert(env_key.clone(), plaintext);
            }
            Err(err) => {
                record_guard_access_event(
                    store,
                    company_id,
                    agent_id,
                    consumer,
                    run_id,
                    responsible_user_id,
                    definition_id,
                    secret_id,
                    secret_version,
                    &provider_name,
                    &config_path,
                    "failure",
                    Some("provider_error"),
                )
                .await;
                return Err(err.to_string());
            }
        }
    }
    Ok(())
}

/// Whether the program of this type looks for its sign-in below `HOME`, so
/// that it has to be the one of the server's user.
pub(crate) fn signs_in_at_home(adapter_type: &str) -> bool {
    matches!(adapter_type, "claude_local" | "codex_local" | "grok_local")
}

/// Insert the server `HOME` into a child's environment when the
/// agent config did not set a non-empty one (phase 8 contract
/// section 8). Grok locates `~/.grok/auth.json` through `HOME`, and
/// every spawn path clears the environment and applies only
/// `ctx.env`, so the server `HOME` would otherwise never reach it.
/// A config `HOME` always wins; nothing is invented when the server
/// `HOME` is unset or empty, so the run still fails closed.
pub(crate) fn ensure_home_env(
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
/// `provider` is the secret-decryption boundary for the Phase 23
/// E2 declarations guard: agent `env` `user_secret_ref` entries
/// resolve through it after `config_env` folds string values and
/// before run-token insertion. `None` makes required refs fail
/// closed (`provider_unavailable`) instead of executing without
/// the secret.
///
/// Returns `Ok(None)` when no run is queued. Preparation errors trigger
/// bounded settlement of the unleased claim. Adapter results are settled
/// while the executor owns its lease. The watchdog backs up settlement
/// and recovers expired leases and claims abandoned by a server crash.
pub async fn run_once(
    store: &Store,
    registry: &Registry,
    agent_id: Uuid,
    run_auth: Option<RunAuthContext>,
    provider: Option<Arc<dyn SecretProvider>>,
) -> Result<Option<RunOutcome>, ServiceError> {
    run_once_with_shutdown(
        store,
        registry,
        agent_id,
        run_auth,
        provider,
        None,
        &CancellationToken::new(),
    )
    .await
}

/// Without a `host`, runs that have no folder work where the server was
/// started.
pub async fn run_once_with_shutdown(
    store: &Store,
    registry: &Registry,
    agent_id: Uuid,
    run_auth: Option<RunAuthContext>,
    provider: Option<Arc<dyn SecretProvider>>,
    host: Option<&RunHost>,
    shutdown: &CancellationToken,
) -> Result<Option<RunOutcome>, ServiceError> {
    if shutdown.is_cancelled() {
        return Ok(None);
    }
    let Some(run) = store.claim_next_run(agent_id).await? else {
        return Ok(None);
    };
    // On the heap, as all that a run awaits would else be on the stack.
    let done = one_run(store, registry, &run, run_auth, provider, host, shutdown);
    let done = Box::pin(done).await;
    // Else whoever looks for them from time to time does it after the start.
    if let Some(task) = run.issue_id.filter(|_| !shutdown.is_cancelled()) {
        run_services::release_after(store, task).await;
    }
    done
}

/// Prepare a run that was claimed, and see to it until it is settled.
async fn one_run(
    store: &Store,
    registry: &Registry,
    run: &HeartbeatRun,
    run_auth: Option<RunAuthContext>,
    provider: Option<Arc<dyn SecretProvider>>,
    host: Option<&RunHost>,
    shutdown: &CancellationToken,
) -> Result<Option<RunOutcome>, ServiceError> {
    let own_provider = provider.clone();
    let prepared =
        prepare_heartbeat_execution(store, registry, run, run_auth, provider, host, shutdown);
    let prepared = Box::pin(prepared).await;
    if !matches!(prepared, Ok(ControlFlow::Continue(_))) {
        // Nothing has worked in it, so that this only removes it.
        Box::pin(agent_file_copies::collect(store, host, run.id)).await;
        Box::pin(run_skills::clear(host, run)).await;
    }
    match prepared {
        Ok(ControlFlow::Continue(prepared)) => {
            let provider = own_provider.as_ref();
            let done = execute_heartbeat_run(store, run, prepared, (host, provider), shutdown);
            Box::pin(done).await.map(Some)
        }
        Ok(ControlFlow::Break(outcome)) => {
            unregister_cancellation(run.id);
            Ok(Some(outcome))
        }
        Err(err) => {
            unregister_cancellation(run.id);
            let message = format!("execution preparation failed: {err}");
            // Unleased claims have no lease watcher to bound the retries.
            let settlement = tokio::time::timeout(
                EXECUTION_LEASE_DURATION,
                retry_execution_settlement(run.id, || {
                    store.fail_unadmitted_heartbeat_execution(run, &message)
                }),
            )
            .await;
            match settlement {
                Ok(Ok(())) => {}
                Ok(Err(settlement_error)) => {
                    tracing::error!(run_id = %run.id, %settlement_error, "could not settle failed execution preparation");
                }
                Err(_) => {
                    tracing::error!(run_id = %run.id, "timed out settling failed execution preparation");
                }
            }
            Err(err)
        }
    }
}

/// End a run that got no account to work with, and say why.
async fn not_lent(
    store: &Store,
    run: &HeartbeatRun,
    host: Option<&RunHost>,
    why: &ApiError,
) -> Result<ControlFlow<RunOutcome, PreparedHeartbeatExecution>, ServiceError> {
    let is_local = host.is_some_and(RunHost::is_local_trusted);
    let settled = Box::pin(account_requests::not_lent(store, run, is_local, why)).await;
    Ok(ControlFlow::Break(RunOutcome {
        run: settled?,
        budget_blocked: false,
    }))
}

struct PreparedHeartbeatExecution {
    adapter: Arc<dyn Adapter>,
    ctx: ExecCtx,
    issue: Option<Issue>,
    admitted: HeartbeatRun,
    interaction_comment: Option<VerifiedComment>,
    session: Option<SessionPlan>,
    account: Option<Ready>,
    /// What the prompt begins with.
    instructions: String,
    /// Up to when `wake` says what was said, if it does.
    told_at: Option<time::OffsetDateTime>,
    /// Why it runs, and for what.
    wake: String,
    admitted_at: Instant,
}

async fn prepare_heartbeat_execution(
    store: &Store,
    registry: &Registry,
    run: &HeartbeatRun,
    run_auth: Option<RunAuthContext>,
    provider: Option<Arc<dyn SecretProvider>>,
    host: Option<&RunHost>,
    shutdown: &CancellationToken,
) -> Result<ControlFlow<RunOutcome, PreparedHeartbeatExecution>, ServiceError> {
    let agent_id = run.agent_id;
    let mut agent = store.get_agent(agent_id).await?;

    // One that a budget paused goes on later with what it was woken for.
    if agent.status == AgentStatus::Paused {
        if let Some(settled) = store.stop_for_paused_budget(run).await? {
            return Ok(ControlFlow::Break(RunOutcome {
                run: settled,
                budget_blocked: true,
            }));
        }
        agent = store.get_agent(agent_id).await?;
    }

    // Runnable gate: paused/terminated/pending-approval agents never execute.
    if matches!(
        agent.status,
        AgentStatus::Paused | AgentStatus::Terminated | AgentStatus::PendingApproval
    ) {
        let settled = settle_cancelled(store, run.id, "agent not runnable").await?;
        return Ok(ControlFlow::Break(RunOutcome {
            run: settled,
            budget_blocked: false,
        }));
    }

    // sourceTrust retain (Phase 11 S1.2): resolve the run preset
    // from server sources and overwrite the snapshot policy for
    // low-trust runs before budget/checkout/adapter/token. Denied
    // settles Failed and the adapter never executes.
    let retain_outcome = match crate::services::trust_preset::resolve_and_retain_run_trust_preset(
        store,
        run.company_id,
        agent_id,
        run.id,
    )
    .await
    {
        Ok(outcome) => outcome,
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
            return Ok(ControlFlow::Break(RunOutcome {
                run: settled,
                budget_blocked: false,
            }));
        }
        Err(crate::services::trust_preset::RetainError::Store(err)) => {
            return Err(ServiceError::Store(err));
        }
    };

    // Run-identity D7: a retained low-trust boundary constrains
    // which user-secret declarations this run may resolve.
    let low_trust_allowed_bindings =
        low_trust_bindings_from_policy(retain_outcome.execution_policy.as_ref());

    // Nobody asked for a run by the timer, so it does not go on when the
    // company stopped since it was queued.
    if run.invocation_source == "timer" {
        let company = store.get_company(run.company_id).await?;
        if company.status != paperclip_domain::CompanyStatus::Active {
            return Ok(ControlFlow::Break(RunOutcome {
                run: settle_cancelled(store, run.id, "company_not_active").await?,
                budget_blocked: false,
            }));
        }
    }
    let admission = store.admit_run(run, now()).await?;
    if matches!(admission, Admission::Over(_)) {
        // It is stopped already, and its log says why.
        return Ok(ControlFlow::Break(RunOutcome {
            run: settle_cancelled(store, run.id, "budget_exceeded").await?,
            budget_blocked: true,
        }));
    }
    if admission == Admission::Later {
        return Ok(ControlFlow::Break(RunOutcome {
            run: store.wait_for_money(run.id).await?,
            budget_blocked: true,
        }));
    }

    // Before anything is taken or made for it.
    let person = run_responsible_user_id_raw(store, run.id).await;
    let held = used_up_accounts::hold(store, (&agent, run), person.as_deref(), host);
    if let Some(held) = Box::pin(held).await {
        return Ok(ControlFlow::Break(RunOutcome {
            run: held,
            budget_blocked: false,
        }));
    }

    // Atomic issue checkout; a conflict settles the run cancelled.
    let mut issue: Option<Issue> = None;
    if let Some(issue_id) = run.issue_id {
        let mut taken = store.checkout_issue(issue_id, agent_id, run.id).await;
        if matches!(taken, Err(StoreError::Conflict(_))) {
            // Two runs can be claimed for one task before either has it.
            let waits = store.wait_for_task(run.company_id, issue_id, run.id);
            if waits.await? {
                return Ok(ControlFlow::Break(RunOutcome {
                    run: store.get_run(run.id).await?,
                    budget_blocked: false,
                }));
            }
            // The other one could have let go of it by now.
            taken = store.checkout_issue(issue_id, agent_id, run.id).await;
        }
        match taken {
            Ok(checked_out) => issue = Some(checked_out),
            Err(StoreError::IssuePaused(_)) => {
                let settled = store.get_run(run.id).await?;
                return Ok(ControlFlow::Break(RunOutcome {
                    run: settled,
                    budget_blocked: false,
                }));
            }
            Err(StoreError::Conflict(_)) => {
                let settled = settle_cancelled(store, run.id, "checkout_conflict").await?;
                return Ok(ControlFlow::Break(RunOutcome {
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
                return Ok(ControlFlow::Break(RunOutcome {
                    run: settled,
                    budget_blocked: false,
                }));
            }
        }
    }

    // From here on, as a folder can take a while.
    let cancellation = shutdown.child_token();
    register_cancellation(run.id, cancellation.clone());
    let folder = folder_of_run(store, &agent, run, issue.as_ref(), host, &cancellation);
    let folder = Box::pin(folder).await;
    let folder = match folder {
        Ok(folder) => folder,
        Err(err @ RunFolderError::Cancelled) => {
            let why = err.to_string();
            let stops = shutdown.is_cancelled();
            let why = if stops { SERVER_SHUTDOWN_ERROR } else { &why };
            let settled = settle_cancelled(store, run.id, why).await?;
            return Ok(ControlFlow::Break(RunOutcome {
                run: settled,
                budget_blocked: false,
            }));
        }
        Err(err) => {
            if matches!(err, RunFolderError::Own(_) | RunFolderError::Store(_)) {
                tracing::error!(run_id = %run.id, %err, "no folder for a run");
            }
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
            return Ok(ControlFlow::Break(RunOutcome {
                run: settled,
                budget_blocked: false,
            }));
        }
    };
    let told = Box::pin(run_instructions::told(store, host, &agent, run)).await;
    let skills = Box::pin(run_skills::given(
        store,
        host,
        provider.as_ref(),
        (&agent, run),
    ))
    .await;
    let warnings = folder.warnings.iter().chain(&told.warnings);
    for warning in warnings.chain(&skills.warnings) {
        let said = (Some("system"), Some("warn"), Some(warning.as_str()));
        let (stream, level, message) = said;
        let filed = store.append_run_event(run.id, "log", stream, level, message, None);
        if let Err(err) = filed.await {
            tracing::error!(run_id = %run.id, ?err, warning, "a warning of a run was not filed");
        }
    }
    if folder.settle_in(&mut agent.adapter_config) {
        tracing::info!(run_id = %run.id, "a session of the agent's settings is left out, as it began in another folder");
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
                return Ok(ControlFlow::Break(RunOutcome {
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

    let responsible_raw = run_responsible_user_id_raw(store, run.id).await;
    let person = responsible_raw.as_deref();
    let chosen = match run_accounts::chosen(store, &agent, person, host).await {
        Ok(chosen) => chosen,
        Err(err) => return not_lent(store, run, host, &err).await,
    };
    let snapshot = context_snapshot_json(store, run.id).await;
    let mut ctx = ExecCtx::new(
        run.id,
        agent_id,
        run.company_id,
        agent.adapter_config.clone(),
        folder.cwd.clone(),
    );
    ctx.env = config_env(&agent.adapter_config);
    ctx.skills = skills.folder;
    let reads_open_only = store.rules_of_run(run.id).await?.reads_open_only;
    let terms = Terms {
        settings: &agent.adapter_config,
        cwd: &folder.cwd,
        instructions: &told.text,
        home: told.home.as_deref(),
        skills: skills.digest.as_deref(),
        policy: retain_outcome.execution_policy.as_ref(),
        reads_open_only,
        account: chosen.as_ref().map(|chosen| chosen.key()),
    };
    let task = issue.as_ref();
    let session = task_sessions::plan(store, &agent, run, task, &terms, snapshot.as_ref()).await?;
    if let Some(plan) = &session {
        if let Some(resumed) = &plan.resumed
            && let Some(config) = ctx.config.as_object_mut()
        {
            // Not in the settings the adapter was made from, so that it can be
            // left out when the program no longer knows it.
            config.insert(SESSION.to_owned(), json!(resumed));
        }
        if let Some(word) = &plan.word {
            note(store, run.id, "info", word).await;
        }
    }
    // Phase 23 E2 declarations guard: resolve `user_secret_ref`
    // env entries now (after the string fold, before run-token
    // insertion). A required-ref failure settles the claimed run
    // Failed with the guard message and returns Err — the adapter
    // never executes. Optional failures omit the env var.
    let mut env_config = agent
        .adapter_config
        .get("env")
        .cloned()
        .unwrap_or(Value::Null);
    if let Some(chosen) = &chosen {
        chosen.without_others(&mut env_config);
    }
    let mut resolved = resolve_user_secret_env(
        store,
        provider.as_ref(),
        run.company_id,
        agent_id,
        run.id,
        responsible_raw.as_deref(),
        low_trust_allowed_bindings.as_deref(),
        &env_config,
        &mut ctx.env,
    )
    .await;
    if resolved.is_ok() {
        let user = SecretUser {
            company: run.company_id,
            agent: agent_id,
            run: Some(run.id),
            issue: run.issue_id,
            person: responsible_raw.as_deref(),
            owner: ("agent", agent_id),
            allowed: low_trust_allowed_bindings.as_deref(),
        };
        let provider = provider.as_ref();
        resolved = add_agent_secrets(store, provider, &user, &env_config, &mut ctx.env).await;
    }
    // What the routine sets goes over what the agent has.
    if resolved.is_ok() {
        resolved = add_routine_env(
            store,
            provider.as_ref(),
            run,
            issue.as_ref(),
            responsible_raw.as_deref(),
            low_trust_allowed_bindings.as_deref(),
            &mut ctx.env,
        )
        .await;
    }
    // Last, so that no setting takes its place.
    if resolved.is_ok() {
        resolved = agent_identity::give(store, provider.as_ref(), &agent, &mut ctx).await;
    }
    if let Err(message) = resolved {
        let settled = store
            .settle_run(
                run.id,
                HeartbeatRunStatus::Failed,
                None,
                None,
                Some(&message),
                None,
                None,
                None,
                None,
                None,
            )
            .await;
        return match settled {
            Ok(_) => Err(ServiceError::Adapter(message)),
            Err(err) => Err(ServiceError::Store(err)),
        };
    }
    ensure_home_env(
        &mut ctx.env,
        signs_in_at_home(agent.adapter_type.as_str()),
        std::env::var("HOME").ok(),
    );
    for (key, value) in folder.variables() {
        // What the server says of it, whatever the settings say.
        match value {
            Some(value) => ctx.env.insert(key.to_owned(), value),
            None => ctx.env.remove(key),
        };
    }
    let mut account = None;
    if let Some(chosen) = chosen {
        let is_trusted = retain_outcome.execution_policy.is_none();
        let lent = run_accounts::lend(
            store,
            provider.as_ref(),
            host,
            (&agent, run),
            chosen,
            is_trusted,
            &mut ctx,
        );
        // Its sign-in may just be renewed, which can take a minute. A run that is
        // called off meanwhile goes on without one, and starts nothing below.
        let lent = tokio::select! {
            lent = Box::pin(lent) => Some(lent),
            () = cancellation.cancelled() => None,
        };
        match lent {
            Some(Ok(ready)) => account = Some(ready),
            Some(Err(err)) => return not_lent(store, run, host, &err).await,
            None => {}
        }
    }
    let task = issue.as_ref().map(|issue| issue.id);
    run_wake::set(store, &mut ctx.env, snapshot.as_ref(), task).await?;
    let (whose, has_account) = ((&agent, run), account.is_some());
    // After all settings, as the company says this.
    Box::pin(agent_observability::lend(
        store,
        provider.as_ref(),
        whose,
        person,
        has_account,
        &mut ctx,
    ))
    .await;
    if let Some(home) = &told.home {
        let home = home.to_string_lossy().into_owned();
        ctx.env.insert(AGENT_HOME_ENV.to_owned(), home);
    }
    // A key of the agent would get past what its task lets it read, also where
    // runs get no token.
    if reads_open_only {
        ctx.env.remove("PAPERCLIP_API_KEY");
    }
    if let Some(token) = &minted_token {
        // Inserted after config env so agent config cannot spoof them.
        ctx.env
            .insert("PAPERCLIP_RUN_TOKEN".to_owned(), token.clone());
        ctx.env
            .insert("PAPERCLIP_RUN_ID".to_owned(), run.id.to_string());
        // Under the names that skills use, unless the settings of the agent
        // say otherwise.
        let mut default = |key: &str, value: &String| {
            let set = ctx.env.entry(key.to_owned());
            set.or_insert_with(|| value.clone());
        };
        default("PAPERCLIP_API_KEY", token);
        if let Some(url) = run_auth.as_ref().and_then(|auth| auth.api_url.as_ref()) {
            default(API_URL_ENV, url);
            let url = url.trim_end_matches('/');
            let mut lend = |name, path: &str| {
                let url = format!("{url}{path}");
                ctx.tools.push(ToolServer { name, url });
            };
            if task.is_some() {
                lend(ToolServer::PROJECTS, "/api/mcp/project-tools");
            }
            if !reads_open_only && routes_assigned_tools::may_have_some(store, &agent).await? {
                lend(ToolServer::ASSIGNED, "/api/mcp/assigned-tools");
            }
        }
    }
    ctx.timeout = config_timeout(&agent.adapter_config);
    ctx.cancellation = cancellation;
    // Registered before. A cancellation committed before registration is visible
    // in the admission check; a later commit can reach the token.
    let admitted_at = Instant::now();
    let (admitted, interaction_comment) = store.admit_heartbeat_execution(run).await?;
    if admitted.status != HeartbeatRunStatus::Running {
        return Ok(ControlFlow::Break(RunOutcome {
            run: admitted,
            budget_blocked: false,
        }));
    }
    let told_at = interaction_comment.is_none().then(now);
    let wake = match &interaction_comment {
        None => run_wake::told(store, &agent, run, issue.as_ref(), snapshot.as_ref()).await,
        // It hears only that comment.
        Some(_) => String::new(),
    };
    Ok(ControlFlow::Continue(PreparedHeartbeatExecution {
        adapter,
        ctx,
        issue,
        admitted,
        interaction_comment,
        session,
        account,
        instructions: told.text + &skills.text,
        told_at,
        wake,
        admitted_at,
    }))
}

/// A word of the server in the log of a run.
async fn note(store: &Store, run_id: Uuid, level: &str, word: &str) {
    let filed =
        store.append_run_event(run_id, "log", Some("system"), Some(level), Some(word), None);
    if let Err(err) = filed.await {
        tracing::error!(%run_id, ?err, word, "a word on a run was not filed");
    }
}

/// A chunk of output without secrets, in parts that an event has room for.
fn pieces(chunk: &str) -> Vec<String> {
    let chunk = paperclip_domain::redaction::redact_text(chunk);
    let mut pieces = Vec::new();
    let mut rest = chunk.as_str();
    while let Some((end, _)) = rest.char_indices().nth(MOST_CHARS) {
        pieces.push(rest[..end].to_owned());
        rest = &rest[end..];
    }
    pieces.push(rest.to_owned());
    pieces
}

/// How one start of the program of an agent ended.
struct Attempt {
    ended: Result<ExecResult, AdapterError>,
    /// What the adapter said when it panicked.
    panicked: Option<String>,
    /// Whether it was to stop, and whether the server does, when it ended.
    is_cancelled: bool,
    is_shutdown: bool,
    /// The last it told of what it used, and of its session.
    usage: Option<Value>,
    session: Option<String>,
}

impl Attempt {
    /// It could not go on with the session it was given, and did nothing.
    fn has_lost(&self, plan: &SessionPlan) -> bool {
        let ended = self.ended.as_ref();
        !self.is_cancelled && ended.is_ok_and(|end| plan.is_lost(end, self.usage.as_ref()))
    }
}

/// Start the program of an agent once, and file what it says as it comes.
async fn attempt(
    store: &Store,
    adapter: &dyn Adapter,
    ctx: &ExecCtx,
    (may_start, is_paid): (bool, bool),
    abandoned_children: &mut mpsc::UnboundedReceiver<LocalChild>,
    lease_lost: &CancellationToken,
    shutdown: &CancellationToken,
) -> Attempt {
    let run_id = ctx.run_id;
    let (tx, mut rx) = mpsc::channel::<AdapterEvent>(EVENT_CHANNEL_CAPACITY);
    let last_usage: Arc<StdMutex<Option<Value>>> = Arc::default();
    let last_session: Arc<StdMutex<Option<String>>> = Arc::default();
    let (pump_usage, pump_session) = (Arc::clone(&last_usage), Arc::clone(&last_session));
    let pump_store = store.clone();
    let drain_events = async move {
        while let Some(event) = rx.recv().await {
            let (event_type, payload) = match event {
                AdapterEvent::Log { stream, chunk } => {
                    let chunk = run_secrets::without(run_id, chunk);
                    for piece in pieces(&chunk) {
                        let filed = pump_store.append_run_event(
                            run_id,
                            "log",
                            Some(stream),
                            Some("info"),
                            Some(&piece),
                            None,
                        );
                        if let Err(error) = filed.await {
                            tracing::warn!(%run_id, %error, "failed to append output of a run");
                        }
                    }
                    continue;
                }
                AdapterEvent::Spawn { pid } => ("spawn", Some(json!({ "pid": pid }))),
                AdapterEvent::Dispatched => ("dispatched", None),
                AdapterEvent::Meta(value) => {
                    if let Some(session) = value[SESSION].as_str()
                        && let Ok(mut slot) = pump_session.lock()
                    {
                        *slot = Some(session.to_owned());
                    }
                    ("meta", Some(value))
                }
                AdapterEvent::Usage(value) => {
                    if is_paid || !value["apiKeySource"].is_null() {
                        run_costs::count_so_far(&pump_store, run_id, &value).await;
                    }
                    if let Ok(mut slot) = pump_usage.lock() {
                        *slot = Some(value.clone());
                    }
                    ("usage", Some(value))
                }
            };
            if let Err(e) = pump_store
                .append_run_event(
                    run_id,
                    event_type,
                    None,
                    Some("info"),
                    None,
                    payload.as_ref(),
                )
                .await
            {
                tracing::warn!(run_id = %run_id, event_type, error = %e, "failed to append run event");
            }
        }
    };
    let pump_lease_lost = lease_lost.clone();
    let pump = tokio::spawn(async move {
        // Dropping the receiver unblocks adapter event sends on lease loss.
        tokio::select! {
            biased;
            _ = pump_lease_lost.cancelled() => {}
            _ = drain_events => {}
        }
    });

    // A panicking adapter must not unwind the dispatcher: catch it, and the
    // run is settled Failed.
    let mut panicked: Option<String> = None;
    let ended = {
        let outcome = if !may_start || ctx.cancellation.is_cancelled() {
            // No adapter will take the sender on this path.
            drop(tx);
            Ok(Err(AdapterError::Cancelled))
        } else {
            futures::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(adapter.execute(ctx, tx)))
                .await
        };
        match outcome {
            Ok(result) => result,
            Err(payload) => {
                panicked = Some(panic_text(&payload));
                Err(AdapterError::Cancelled)
            }
        }
    };
    let is_cancelled = ctx.cancellation.is_cancelled();
    let is_shutdown = shutdown.is_cancelled();
    // Before the pump, as what reads the output of a child holds a sender for
    // as long as the child lives.
    while let Ok(mut child) = abandoned_children.try_recv() {
        if let Err(error) = terminate_group(&mut child, LAUNCH_RECORD_FAILURE_GRACE).await {
            tracing::warn!(%run_id, %error, "could not reap local child after adapter panic");
        }
    }
    // All senders are dropped once execute returns; drain the pump so
    // events (and the captured usage) land before settle.
    let _ = pump.await;
    let usage = last_usage.lock().ok().and_then(|slot| slot.clone());
    let session = last_session.lock().ok().and_then(|slot| slot.clone());
    Attempt {
        ended,
        panicked,
        is_cancelled,
        is_shutdown,
        usage,
        session,
    }
}

async fn execute_heartbeat_run(
    store: &Store,
    run: &HeartbeatRun,
    prepared: PreparedHeartbeatExecution,
    (host, provider): (Option<&RunHost>, Option<&Arc<dyn SecretProvider>>),
    shutdown: &CancellationToken,
) -> Result<RunOutcome, ServiceError> {
    let PreparedHeartbeatExecution {
        adapter,
        mut ctx,
        issue,
        admitted,
        interaction_comment,
        mut session,
        account,
        instructions,
        told_at,
        wake,
        admitted_at,
    } = prepared;
    let cancellation = ctx.cancellation.clone();
    let lease_lost = CancellationToken::new();
    let lease_done = CancellationToken::new();
    let lease_guard = lease_done.clone().drop_guard();
    let (lease_store, lease_run) = (store.clone(), admitted.clone());
    let (lease_stop, lease_failure) = (cancellation.clone(), lease_lost.clone());
    tokio::spawn(async move {
        watch_execution_lease(
            &lease_store,
            &lease_run,
            admitted_at,
            &lease_stop,
            &lease_failure,
            &lease_done,
        )
        .await;
    });

    if let Some(comment) = &interaction_comment {
        let issue_context = issue.as_ref().map_or_else(
            || {
                run.issue_id
                    .map_or_else(String::new, |id| format!("Issue {id}"))
            },
            |issue| {
                let label = issue
                    .identifier
                    .clone()
                    .unwrap_or_else(|| issue.id.to_string());
                format!("Issue {label}: {}", issue.title)
            },
        );
        ctx.prompt = format!(
            "The issue is paused. Respond only to the verified human comment and leave the paused work stopped.\n\n{issue_context}\n\nVerified human comment:\n{}",
            comment.body,
        );
    } else {
        ctx.prompt = wake;
        if issue.is_none() && run.invocation_source == "timer" {
            ctx.prompt.push_str("\n\n");
            ctx.prompt.push_str(TIMER_PROMPT);
            match standing_checks::for_run(store, run).await {
                Ok(Some(checks)) => {
                    ctx.prompt.push_str("\n\n");
                    ctx.prompt.push_str(&checks);
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::error!(run_id = %run.id, %err, "a run without its standing checks");
                }
            }
        }
        // Written anew for each run, as the dashboard changes in between.
        if let Some(issue) = &issue {
            let is_local = host.is_some_and(RunHost::is_local_trusted);
            let guidance = task_guidance(store, run, issue, is_local).await;
            let offer = routes_routine_offers::guidance(store, run.agent_id, issue).await;
            let receipt = fast_responses::guidance(store, issue.company_id, issue.id).await;
            for guidance in [guidance, offer, receipt] {
                match guidance {
                    Ok(Some(guidance)) => {
                        ctx.prompt.push_str("\n\n");
                        ctx.prompt.push_str(&guidance);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::error!(run_id = %run.id, %err, "a run without the guidance for its task");
                    }
                }
            }
        }
    }
    if let Some(handoff) = session.as_ref().and_then(|plan| plan.handoff.as_ref()) {
        ctx.prompt.push_str("\n\n");
        ctx.prompt.push_str(handoff);
    }
    ctx.prompt = run_wake::fitted(&instructions, &ctx.prompt);
    let launched = Arc::new(Notify::new());
    let (panic_children, mut abandoned_children) = mpsc::unbounded_channel();
    ctx.local_spawn_guard = Some(Arc::new(HeartbeatSpawnGuard {
        store: store.clone(),
        run: admitted,
        prepared_comment: interaction_comment,
        cancellation: cancellation.clone(),
        launched: launched.clone(),
        panic_children,
    }));
    // Complete a durable check before polling any adapter. Local commands
    // also recheck just before launch and see stops committed during launch.
    let run_id = run.id;
    // Until it is settled, as it can write for others so long.
    let _kept = run_secrets::keep(run_id, ctx.secret_values());
    let done = CancellationToken::new();
    let stop_watching = done.clone().drop_guard();
    let (first_read, verified) = oneshot::channel();
    let (watch_store, watch_cancel) = (store.clone(), cancellation.clone());
    tokio::spawn(async move {
        watch_durable_cancel(
            &watch_store,
            run_id,
            &watch_cancel,
            &done,
            &launched,
            first_read,
        )
        .await;
    });
    let can_poll_adapter = tokio::select! {
        biased;
        _ = cancellation.cancelled() => false,
        result = verified => result.is_ok(),
    };

    let is_paid = {
        let mut usage = json!({});
        run_accounts::bill(account.as_ref(), &mut usage);
        run_costs::is_paid_by_use(usage, (adapter.type_id(), &ctx.env))
    };

    // Boxed, as it holds all that an adapter does.
    let mut done_with = Box::pin(attempt(
        store,
        &*adapter,
        &ctx,
        (can_poll_adapter, is_paid),
        &mut abandoned_children,
        &lease_lost,
        shutdown,
    ))
    .await;
    if let Some(plan) = &mut session
        && done_with.has_lost(plan)
    {
        if let Err(err) = plan.begin_anew(store, run).await {
            tracing::error!(%run_id, %err, "a lost session was not forgotten");
        }
        let word =
            "The program no longer knows the session of the last run, so it begins a new one.";
        note(store, run_id, "warn", word).await;
        if let Some(config) = ctx.config.as_object_mut() {
            config.remove(SESSION);
        }
        done_with = Box::pin(attempt(
            store,
            &*adapter,
            &ctx,
            (can_poll_adapter, is_paid),
            &mut abandoned_children,
            &lease_lost,
            shutdown,
        ))
        .await;
    }
    drop(stop_watching);
    let Attempt {
        ended: executed,
        panicked: panic_message,
        is_cancelled: was_cancelled,
        is_shutdown: interrupted_by_shutdown,
        usage,
        session: own_session,
    } = done_with;
    let billed_to = (adapter.type_id(), &ctx.env);
    let mut usage = usage;
    if let Some(usage) = &mut usage {
        let resumed = ctx.config[SESSION].as_str();
        run_costs::only_of_this(
            store,
            (run.company_id, run.agent_id, run_id),
            resumed,
            usage,
        )
        .await;
    }
    let usage = usage.map(|mut usage| {
        run_accounts::bill(account.as_ref(), &mut usage);
        run_costs::complete(usage, billed_to, issue.as_ref())
    });
    if let Some(account) = &account {
        run_accounts::give_back(store, provider, run, account).await;
    }
    Box::pin(run_skills::clear(host, run)).await;
    // Before the run is over, as the next one of the agent begins with it.
    if let Some(files) = Box::pin(agent_file_copies::collect(store, host, run_id)).await {
        let level = if files.is_fine { "info" } else { "warn" };
        let (stream, level) = (Some("system"), Some(level));
        let filed =
            store.append_run_event(run_id, "log", stream, level, Some(&files.message), None);
        if let Err(err) = filed.await {
            tracing::error!(%run_id, ?err, files.message, "a word on the files of a run was not filed");
        }
    }
    let (stdout_excerpt, stderr_excerpt) = match &executed {
        Ok(result) => (
            Some(run_secrets::without(run_id, result.stdout_tail.clone())),
            Some(run_secrets::without(run_id, result.stderr_tail.clone())),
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
                } else if was_cancelled {
                    HeartbeatRunStatus::Cancelled
                } else {
                    HeartbeatRunStatus::Failed
                };
                (status, result.exit_code, result.signal, result.error)
            }
            Err(e @ AdapterError::Cancelled) => (
                HeartbeatRunStatus::Cancelled,
                None,
                None,
                Some(e.to_string()),
            ),
            Err(e) => (HeartbeatRunStatus::Failed, None, None, Some(e.to_string())),
        }
    };
    let error = error.map(|error| run_secrets::without(run_id, error));
    let error = if interrupted_by_shutdown && status == HeartbeatRunStatus::Cancelled {
        Some(SERVER_SHUTDOWN_ERROR.to_owned())
    } else {
        error
    };
    let rest = stderr_excerpt.as_deref().unwrap_or_default();
    let ended = match status {
        HeartbeatRunStatus::Cancelled if interrupted_by_shutdown => Some(run_retries::SHUTDOWN),
        HeartbeatRunStatus::Failed => {
            let said = error.as_deref().unwrap_or_default();
            run_retries::ended(adapter.type_id(), said, rest, now())
        }
        _ => None,
    };
    let refused = match status {
        HeartbeatRunStatus::Failed if ended.is_none() => signed_out::code(
            adapter.type_id(),
            error.as_deref().unwrap_or_default(),
            rest,
        ),
        _ => None,
    };
    // Before the run is over, as the next one would only be told the same.
    if let Some(code) = refused
        && let Some(account) = &account
        && let Err(err) =
            account_requests::mark(store, (account, code), run.company_id, Some(run)).await
    {
        tracing::error!(%run_id, %err, "an account that does not work was not marked");
    }
    // Not when no model heard it, as for a login that has expired: the next run
    // is told the same again, rather than nobody.
    let has_heard =
        status == HeartbeatRunStatus::Succeeded || task_sessions::used_tokens(usage.as_ref());
    if let Some(at) = told_at.filter(|_| has_heard)
        && let Err(err) = store.note_told(run_id, at).await
    {
        tracing::error!(%run_id, %err, "the next run is told again what this one was");
    }
    // Before the run is over, as the next one on the task goes on with it.
    if let Some(plan) = &session
        && !lease_lost.is_cancelled()
    {
        let end = SessionEnd {
            session: own_session.as_deref(),
            succeeded: status == HeartbeatRunStatus::Succeeded,
            is_cancelled: status == HeartbeatRunStatus::Cancelled,
            usage: usage.as_ref(),
            error: error.as_deref(),
        };
        if let Err(err) = plan.keep(store, run, &end).await {
            tracing::error!(%run_id, %err, "the session of a run was not kept");
        }
    }
    let settled = settle_execution(
        store,
        run,
        status,
        &RunSettlement {
            exit_code,
            signal: signal.as_deref(),
            error: error.as_deref(),
            usage: usage.as_ref(),
            stdout_excerpt: stdout_excerpt.as_deref(),
            stderr_excerpt: stderr_excerpt.as_deref(),
            ended,
            code: refused,
            ..Default::default()
        },
        &lease_lost,
    )
    .await;
    drop(lease_guard);
    if let Some(usage) = &usage {
        run_costs::keep_and_book(store, run_id, usage).await;
    }
    unregister_cancellation(run_id);
    if refused.is_some() && settled.is_ok() {
        let is_local = host.is_some_and(RunHost::is_local_trusted);
        Box::pin(account_requests::ask(store, run, is_local)).await;
    }
    Ok(RunOutcome {
        run: settled?,
        budget_blocked: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority, IssueStatus};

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
    async fn store_error_during_preparation_fails_claim_and_unblocks_next_run() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let issue = store
            .create_issue(company_id, issue_for(agent_id))
            .await
            .unwrap();
        store
            .set_issue_execution_policy(
                company_id,
                issue.id,
                &json!({
                    "trustPreset": "low_trust_review",
                    "authorizationPolicy": {"trustBoundary": {
                        "mode": "low_trust_review",
                        "companyId": company_id,
                        "rootIssueId": issue.id,
                    }},
                }),
            )
            .await
            .unwrap();
        let run = wake(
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
        let next = wake(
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
        sqlx::query(
            "CREATE TRIGGER refuse_policy_stamp BEFORE UPDATE OF context_snapshot ON heartbeat_runs
             WHEN NEW.id = OLD.id AND OLD.status = 'running'
             BEGIN SELECT RAISE(ABORT, 'fixture policy stamp failed'); END",
        )
        .execute(store.pool())
        .await
        .unwrap();

        let error = run_once(&store, &Registry::new(), agent_id, None, None)
            .await
            .unwrap_err();
        assert!(matches!(error, ServiceError::Store(_)), "{error}");
        assert!(error.to_string().contains("fixture policy stamp failed"));
        assert_eq!(
            store.get_run(run.id).await.unwrap().status,
            HeartbeatRunStatus::Failed
        );
        assert!(!store.get_issue(issue.id).await.unwrap().is_locked());
        assert_eq!(
            store.claim_next_run(agent_id).await.unwrap().unwrap().id,
            next.id
        );
        assert!(
            !cancellation_registry()
                .lock()
                .unwrap()
                .contains_key(&run.id)
        );
    }

    #[tokio::test]
    async fn durable_cancel_watch_checks_before_the_first_interval() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let run = wake(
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
        store.cancel_run(run.id).await.unwrap();
        let token = CancellationToken::new();
        tokio::time::timeout(
            DURABLE_CANCEL_INTERVAL / 2,
            watch_durable_cancel(
                &store,
                run.id,
                &token,
                &CancellationToken::new(),
                &Notify::new(),
                oneshot::channel().0,
            ),
        )
        .await
        .expect("durable cancellation must be checked without waiting a full poll interval");
        assert!(token.is_cancelled());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_lease_renewal_stops_execution_and_prevents_settlement() {
        use paperclip_adapters::{Adapter, ProcessAdapter};

        let (store, company, agent) = seeded(json!({})).await;
        let issue = store.create_issue(company, issue_for(agent)).await.unwrap();
        wake(
            &store,
            company,
            agent,
            Some(issue.id),
            "test",
            &json!({}),
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let run = store.claim_next_run(agent).await.unwrap().unwrap();
        store.checkout_issue(issue.id, agent, run.id).await.unwrap();
        store.admit_heartbeat_execution(&run).await.unwrap();
        sqlx::query("CREATE TRIGGER refuse_renewal BEFORE UPDATE OF tree_executor_lease_until ON heartbeat_runs
            WHEN NEW.tree_executor_lease_until IS NOT NULL
            BEGIN SELECT RAISE(ABORT, 'injected renewal error'); END")
            .execute(store.pool()).await.unwrap();
        let failure = store.renew_heartbeat_execution(&run).await.unwrap_err();
        assert!(failure.to_string().contains("injected renewal error"));

        let ctx = ExecCtx::new(run.id, agent, company, json!({}), PathBuf::new());
        let cancellation = ctx.cancellation.clone();
        let (events, mut observed) = mpsc::channel(4);
        let child = tokio::spawn(async move {
            let adapter = ProcessAdapter::new(
                json!({"command": "/bin/sleep", "args": ["8"], "graceSec": 0.1}),
            )
            .unwrap();
            adapter.execute(&ctx, events).await.unwrap()
        });
        assert!(matches!(
            observed.recv().await,
            Some(AdapterEvent::Spawn { .. })
        ));
        let lost = CancellationToken::new();
        // Emulate admission just before the local deadline, keeping the DB
        // lease valid to distinguish the local fence from the SQL fence.
        let admitted_at = Instant::now() - EXECUTION_LEASE_DURATION + Duration::from_millis(300);
        watch_execution_lease(
            &store,
            &run,
            admitted_at,
            &cancellation,
            &lost,
            &CancellationToken::new(),
        )
        .await;
        assert_eq!(child.await.unwrap().error.as_deref(), Some("cancelled"));
        let outcome = settle_execution(
            &store,
            &run,
            HeartbeatRunStatus::Cancelled,
            &RunSettlement::default(),
            &lost,
        )
        .await;
        assert!(matches!(
            outcome,
            Err(ServiceError::Store(StoreError::Conflict(_)))
        ));
        assert_eq!(
            store.get_run(run.id).await.unwrap().status,
            HeartbeatRunStatus::Running
        );
        assert_eq!(
            store.get_issue(issue.id).await.unwrap().checkout_run_id,
            Some(run.id)
        );
    }

    #[tokio::test]
    async fn echo_run_succeeds_and_releases_issue() {
        let (store, company_id, agent_id) =
            seeded(json!({ "command": "printf", "args": ["hello"] })).await;
        let issue = store
            .create_issue(company_id, issue_for(agent_id))
            .await
            .unwrap();
        assert_eq!(issue.status, IssueStatus::Todo);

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

        let outcome = tokio::time::timeout(
            Duration::from_secs(12),
            run_once(&store, &Registry::new(), agent_id, None, None),
        )
        .await
        .expect("a completed subprocess must finish settlement")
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
        // It was taken up, and only the agent says that it is done.
        assert_eq!(after.status, IssueStatus::InProgress);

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

        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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

        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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

        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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
            "env": { "LD_PRELOAD": "/tmp/evil.so", "DYLD_INSERT_LIBRARIES": "/tmp/evil.dylib", "KEEP": "1",
                "SHOWN": { "type": "plain", "value": "2" }, "ODD": { "value": "3" } }
        }));
        assert_eq!(env.get("SHOWN").map(String::as_str), Some("2"));
        assert!(!env.contains_key("ODD"));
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
            "printf '%s\\n%s\\n%s\\n%s' \"$PAPERCLIP_RUN_TOKEN\" \"$PAPERCLIP_RUN_ID\" \
             \"$PAPERCLIP_API_KEY\" \"$PAPERCLIP_API_URL\" > {}",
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
        .expect("non-empty secret yields a context")
        .reached_at(local_url("0.0.0.0:3199".parse().unwrap()));
        assert!(RunAuthContext::from_signing_secret(None, "default").is_none());
        assert!(RunAuthContext::from_signing_secret(Some(""), "default").is_none());

        let outcome = run_once(&store, &Registry::new(), agent_id, Some(auth), None)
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
        assert_eq!(lines.next(), Some(token));
        assert_eq!(lines.next(), Some("http://localhost:3199"));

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
        let outcome = run_once(&_store, &Registry::new(), agent_id, None, None)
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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

    /// It writes down which session it goes on with, and has a new one after
    /// each run. With a file `lost` it knows none, and with `worked` it says so
    /// after it did something.
    #[cfg(unix)]
    const FORGETFUL: &str = r#"#!/bin/sh
cd "$(dirname "$0")" || exit 9
session=new
for word in "$@"; do
  case "$word" in --resume=*) session="${word#--resume=}" ;; esac
done
echo "$session" >> sessions
if [ -f worked ]; then
  echo '{"type":"text","data":"Done"}'
  echo "Session $session not found" >&2
  exit 1
fi
if [ -f lost ] && [ "$session" != new ]; then
  echo "Session $session not found" >&2
  exit 1
fi
count=$(($(wc -l < sessions)))
printf '{"type":"result","sessionId":"s-%s","usage":{"input_tokens":5}}\n' "$count"
"#;

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_on_a_task_go_on_with_its_session() {
        let base = grok_test_base("sessions");
        let command = base.join("forgetful");
        std::fs::write(&command, FORGETFUL).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&command, mode).unwrap();
        let config = json!({
            "command": command.to_string_lossy(),
            "cwd": base.to_string_lossy(),
        });
        let (store, company, agent) = seeded_typed("grok_local", config).await;
        let task = store.create_issue(company, issue_for(agent)).await.unwrap();
        for person in ["ann", "ben"] {
            let joins = store.ensure_membership(company, "user", person, Some("operator"));
            joins.await.unwrap();
        }
        let start = async |payload: Value, task: Option<Uuid>, person: Option<&str>| {
            let woken = wake(
                &store, company, agent, task, "test", &payload, None, None, None,
            );
            let run = woken.await.unwrap();
            if person.is_some() {
                let (id, about) = (run.id.to_string(), "dispatch");
                let whose = store.insert_run_identity_context(
                    company, &id, person, None, None, about, about, "accepted", None,
                );
                whose.await.unwrap();
            }
            let types = Registry::new();
            let done = run_once(&store, &types, agent, None, None);
            let done = done.await.unwrap().unwrap().run;
            let had = "SELECT COALESCE(session_id_before, '-') || ' ' || \
                       COALESCE(session_id_after, '-') FROM heartbeat_runs WHERE id = ?";
            let had: String = sqlx::query_scalar(had)
                .bind(done.id.to_string())
                .fetch_one(store.pool())
                .await
                .unwrap();
            (done, had)
        };
        let work = async |payload: Value, task: Option<Uuid>, person: Option<&str>| {
            let (done, had) = start(payload, task, person).await;
            assert_eq!(done.status, HeartbeatRunStatus::Succeeded, "{done:?}");
            had
        };
        let (none, on) = (json!({}), Some(task.id));
        assert_eq!(work(none.clone(), on, None).await, "- s-1");
        assert_eq!(work(none.clone(), on, None).await, "s-1 s-2");
        // Work without a task has nothing to go on with.
        assert_eq!(work(none.clone(), None, None).await, "- -");
        // One that the program lost is begun anew in the same run.
        std::fs::write(base.join("lost"), "").unwrap();
        assert_eq!(work(none.clone(), on, None).await, "- s-5");
        std::fs::remove_file(base.join("lost")).unwrap();
        let assigned = json!({ "wakeReason": "issue_assigned" });
        assert_eq!(work(assigned, on, None).await, "- s-6");
        // What was read for one person is not for another.
        assert_eq!(work(none.clone(), on, Some("ann")).await, "- s-7");
        assert_eq!(work(none.clone(), on, Some("ann")).await, "s-7 s-8");
        assert_eq!(work(none.clone(), on, Some("ben")).await, "- s-9");
        let settings = "UPDATE agents SET adapter_config = \
                        json_set(adapter_config, '$.model', 'other')";
        sqlx::query(settings).execute(store.pool()).await.unwrap();
        assert_eq!(work(none.clone(), on, Some("ben")).await, "- s-10");
        let scope = paperclip_db::resource_visibility::ReadScope::System;
        let reset = store.reset_sessions(company, agent, None, &scope, "ann");
        assert_eq!(reset.await.unwrap(), 1);
        assert_eq!(work(none.clone(), on, Some("ben")).await, "- s-11");
        // What was done is not done again, whatever the program says then.
        std::fs::write(base.join("worked"), "").unwrap();
        let (done, had) = start(none, on, Some("ben")).await;
        assert_eq!(done.status, HeartbeatRunStatus::Failed);
        assert_eq!(had, "s-11 s-11");
        let seen = std::fs::read_to_string(base.join("sessions")).unwrap();
        let seen: Vec<_> = seen.lines().collect();
        assert_eq!(
            seen,
            [
                "new", "s-1", "new", "s-2", "new", "new", "new", "s-7", "new", "new", "new", "s-11"
            ]
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn long_output_is_kept_in_parts() {
        let long = "é".repeat(MOST_CHARS + 1);
        let parts = pieces(&long);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts.concat(), long);
        assert_eq!(pieces("a"), ["a"]);
        // A secret does not come through where the parts meet.
        let secret = format!("{} Bearer abcdefghijklmnop", "x".repeat(MOST_CHARS - 12));
        assert!(!pieces(&secret).concat().contains("abcdefghij"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_a_run_that_worked_counts_as_told() {
        for (command, is_told) in [("exit 1", false), ("exit 0", true)] {
            let config = json!({ "command": "sh", "args": ["-c", command] });
            let (store, company, agent) = seeded_typed("process", config).await;
            let task = store.create_issue(company, issue_for(agent)).await.unwrap();
            let none = json!({});
            let queued = wake(
                &store,
                company,
                agent,
                Some(task.id),
                "test",
                &none,
                None,
                None,
                None,
            );
            queued.await.unwrap();
            let types = Registry::new();
            let done = run_once(&store, &types, agent, None, None).await;
            done.unwrap().expect("one queued run");
            let told_at: Option<String> = sqlx::query_scalar("SELECT told_at FROM heartbeat_runs")
                .fetch_one(store.pool())
                .await
                .unwrap();
            assert_eq!(told_at.is_some(), is_told, "{command}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_begins_with_the_instructions_of_its_agent() {
        let base = grok_test_base("instructions");
        let command = base.join("told");
        let capture = base.join("capture.txt");
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$*\" > '{}'\nmkdir \"$AGENT_HOME/life\"\n\
             printf learned > \"$AGENT_HOME/life/a.md\"\n",
            capture.display()
        );
        std::fs::write(&command, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&command, mode).unwrap();
        let config = json!({ "command": command.to_str(), "cwd": base.to_str() });
        let (store, company, agent) = seeded_typed("grok_local", config).await;
        let root = (base.join("companies").join(company.to_string()))
            .join(format!("agents/{agent}/instructions"));
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("AGENTS.md"), "Be kind.").unwrap();
        let task = store.create_issue(company, issue_for(agent)).await.unwrap();
        let none = json!({});
        wake(
            &store,
            company,
            agent,
            Some(task.id),
            "test",
            &none,
            None,
            None,
            None,
        )
        .await
        .unwrap();
        let types = Registry::new();
        let host = RunHost::at(&base).trusting_all(true);
        let on = CancellationToken::new();
        let done = run_once_with_shutdown(&store, &types, agent, None, None, Some(&host), &on);
        done.await.unwrap().expect("one queued run");
        let told = std::fs::read_to_string(&capture).unwrap();
        let (instructions, task) = told.split_once("Resolve any").unwrap();
        assert!(
            instructions.contains("Be kind.") && task.contains("Say hello"),
            "{told}"
        );
        let told_at: Option<String> = sqlx::query_scalar("SELECT told_at FROM heartbeat_runs")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert!(told_at.is_some());
        // What it wrote down is there for the next one, and its copy is gone.
        assert_eq!(std::fs::read(root.join("life/a.md")).unwrap(), b"learned");
        let copies = root.parent().unwrap().join("file-sync/runs");
        assert_eq!(std::fs::read_dir(copies).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_run_has_the_skills_of_its_agent() {
        let base = grok_test_base("skills");
        let command = base.join("told");
        let capture = base.join("capture.txt");
        // It reads the first one, wherever it is told that it is.
        let script = format!(
            "#!/bin/sh\nprintf '%s' \"$*\" > '{0}'\n\
             all=$(sed -n 's/^Each is a folder in \\(.*\\), with a SKILL.md .*/\\1/p' '{0}')\n\
             cat \"$all\"/review--*/SKILL.md >> '{0}'\n",
            capture.display()
        );
        std::fs::write(&command, script).unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o755);
        std::fs::set_permissions(&command, mode).unwrap();
        let config = json!({
            "command": command.to_str(), "cwd": base.to_str(),
            "paperclipSkillSync": { "desiredSkills": ["review", "gone", "secret"] },
        });
        let (store, company, agent) = seeded_typed("grok_local", config).await;
        for (key, text) in [("review", "Look twice."), ("plan", "Think.")] {
            store
                .insert_company_skill(company, key, key, text)
                .await
                .unwrap();
        }
        // One from a place the run may not look at.
        let secret = store.insert_company_skill(company, "secret", "secret", "Psst.");
        secret.await.unwrap();
        sqlx::query("UPDATE company_skills SET access_source_id = '' WHERE slug = 'secret'")
            .execute(store.pool())
            .await
            .unwrap();
        // What an earlier run left, as the server stopped.
        let all = (base.join("companies").join(company.to_string()))
            .join(format!("agents/{agent}/run-skills"));
        let host = RunHost::at(&base).trusting_all(true);
        let on = CancellationToken::new();
        let mut before: Option<Uuid> = None;
        for _ in 0..2 {
            let task = store.create_issue(company, issue_for(agent)).await.unwrap();
            let none = json!({});
            wake(
                &store,
                company,
                agent,
                Some(task.id),
                "test",
                &none,
                None,
                None,
                None,
            )
            .await
            .unwrap();
            if let Some(run) = before {
                std::fs::create_dir_all(all.join(run.to_string()).join("a")).unwrap();
                std::fs::create_dir_all(all.join("other")).unwrap();
            }
            let types = Registry::new();
            let done = run_once_with_shutdown(&store, &types, agent, None, None, Some(&host), &on);
            let done = done.await.unwrap().expect("one queued run");
            before = Some(done.run.id);
        }
        let told = std::fs::read_to_string(&capture).unwrap();
        assert!(told.ends_with("Look twice."), "{told}");
        assert!(told.contains("not enabled for you: plan."), "{told}");
        assert!(
            told.contains("Say hello") && !told.contains("gone"),
            "{told}"
        );
        assert!(!told.contains("secret"), "{told}");
        // The agent may never run again.
        std::fs::create_dir_all(all.join(before.unwrap().to_string()).join("a")).unwrap();
        run_skills::tidy(&store, &host, None).await.unwrap();
        let left: Vec<_> = std::fs::read_dir(&all).unwrap().collect();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].as_ref().unwrap().file_name(), "other");
        let events = store.list_run_events(before.unwrap()).await.unwrap();
        let is_told = |event: &Value| event.to_string().contains("The skill gone is enabled");
        assert!(events.iter().any(is_told));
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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
        let outcome = run_once(&store, &Registry::new(), agent_id, None, None)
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

    // -- Phase 23 E2 declarations guard (T1-T9) -------------------------

    use paperclip_db::{NewSecret, NewUserSecretDefinition, UserSecretDeclarationRef};
    use sqlx::Row as _;

    use crate::auth::sha256_hex;
    use crate::services::secrets::LocalEncryptedProvider;

    fn guard_provider() -> std::sync::Arc<dyn crate::services::secrets::SecretProvider> {
        std::sync::Arc::new(LocalEncryptedProvider::from_master_key(&[7u8; 32]))
    }

    async fn guard_definition(store: &Store, company_id: Uuid, key: &str, status: &str) -> Uuid {
        store
            .create_user_secret_definition(NewUserSecretDefinition {
                company_id,
                key: key.to_owned(),
                name: format!("Definition {key}"),
                description: None,
                status: Some(status.to_owned()),
                provider: None,
                managed_mode: None,
                provider_config_id: None,
                provider_metadata: None,
                usage_guidance: None,
                created_by_agent_id: None,
                created_by_user_id: Some("user-1".to_owned()),
            })
            .await
            .expect("create definition")
            .id
    }

    async fn guard_value_raw(
        store: &Store,
        company_id: Uuid,
        definition_id: Uuid,
        owner: &str,
        ciphertext: String,
    ) -> Uuid {
        store
            .create_secret_wide(NewSecret {
                company_id,
                name: format!("value-{definition_id}"),
                key: Some(format!("value-{definition_id}")),
                scope: "user".to_owned(),
                ciphertext: ciphertext.clone(),
                created_by_user_id: Some("user-1".to_owned()),
                provider: Some("local_encrypted".to_owned()),
                description: None,
                external_ref: None,
                provider_config_id: None,
                owner_user_id: Some(owner.to_owned()),
                user_secret_definition_id: Some(definition_id.to_string()),
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: sha256_hex("guard-value"),
                fingerprint_sha256: sha256_hex(&ciphertext),
            })
            .await
            .expect("seed user secret value")
            .id
    }

    /// Seed a real user with an active company membership and
    /// return its id string (run-identity D6 seeding).
    async fn guard_responsible(store: &Store, company_id: Uuid) -> String {
        let user = store
            .create_user("Guard User", "guard-user@example.com", None)
            .await
            .expect("seed responsible user");
        store
            .ensure_membership(company_id, "user", &user.id.to_string(), Some("member"))
            .await
            .expect("seed responsible membership");
        user.id.to_string()
    }

    async fn guard_declare(
        store: &Store,
        company_id: Uuid,
        agent_id: Uuid,
        definition_id: Uuid,
        config_path: &str,
    ) {
        store
            .sync_user_secret_declarations_for_target(
                company_id,
                "agent",
                &agent_id.to_string(),
                &[UserSecretDeclarationRef {
                    definition_id,
                    config_path: config_path.to_owned(),
                    env_key: config_path
                        .strip_prefix("env.")
                        .unwrap_or(config_path)
                        .to_owned(),
                    version_selector: None,
                    required: None,
                    allow_missing_override: None,
                    label: None,
                }],
                true,
                None,
            )
            .await
            .expect("sync declaration");
    }

    async fn guard_run_id(store: &Store, company_id: Uuid, agent_id: Uuid) -> Uuid {
        wake(
            store,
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
        .expect("wake")
        .id
    }

    async fn guard_events(store: &Store, run_id: Uuid) -> Vec<Value> {
        let rows = sqlx::query(
            "SELECT outcome, error_code, config_path, consumer_type, consumer_id, \
             heartbeat_run_id, responsible_user_id, actor_type, actor_id \
             FROM secret_access_events WHERE heartbeat_run_id = ? \
             ORDER BY rowid ASC",
        )
        .bind(run_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("guard events");
        rows.iter()
            .map(|row| {
                json!({
                    "outcome": row.try_get::<String, _>("outcome").expect("outcome"),
                    "errorCode": row.try_get::<Option<String>, _>("error_code").expect("code"),
                    "configPath": row.try_get::<Option<String>, _>("config_path").expect("path"),
                    "consumerType": row.try_get::<String, _>("consumer_type").expect("ct"),
                    "consumerId": row.try_get::<String, _>("consumer_id").expect("cid"),
                    "heartbeatRunId": row.try_get::<Option<String>, _>("heartbeat_run_id").expect("run"),
                    "responsibleUserId": row.try_get::<Option<String>, _>("responsible_user_id").expect("resp"),
                    "actorType": row.try_get::<String, _>("actor_type").expect("at"),
                    "actorId": row.try_get::<Option<String>, _>("actor_id").expect("aid"),
                })
            })
            .collect()
    }

    fn user_ref(key: &str) -> Value {
        json!({ "type": "user_secret_ref", "key": key })
    }

    #[tokio::test]
    async fn guard_t1_non_user_secret_objects_skipped_unchanged() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let env_config = json!({
            "PLAIN": "x",
            "OBJ_PLAIN": { "type": "plain", "value": "y" },
            "OBJ_SECRET": { "type": "secret_ref", "secretId": "s1" },
            "OBJ_UNKNOWN": { "type": "mystery", "key": "k" },
            "LD_PRELOAD": { "type": "user_secret_ref", "key": "k" },
            "PAPERCLIP_RUN_TOKEN": { "type": "user_secret_ref", "key": "k" },
            "NUM": 42,
        });
        let mut out = BTreeMap::from([("PLAIN".to_owned(), "x".to_owned())]);
        resolve_user_secret_env(
            &store,
            Some(&guard_provider()),
            company_id,
            agent_id,
            run_id,
            Some("user-1"),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect("skips never fail");
        assert_eq!(out.len(), 1);
        assert_eq!(out.get("PLAIN").map(String::as_str), Some("x"));
        assert!(guard_events(&store, run_id).await.is_empty());
    }

    #[tokio::test]
    async fn guard_t2_declared_ref_resolves_with_success_event() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        guard_declare(&store, company_id, agent_id, definition_id, "env.MY_KEY").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let env_config = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect("declared ref resolves");
        assert_eq!(out.get("MY_KEY").map(String::as_str), Some("s3cr3t-value"));
        let events = guard_events(&store, run_id).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["outcome"], "success");
        assert_eq!(events[0]["errorCode"], Value::Null);
        assert_eq!(events[0]["consumerType"], "agent");
        assert_eq!(events[0]["consumerId"], agent_id.to_string());
        assert_eq!(events[0]["configPath"], "env.MY_KEY");
        assert_eq!(events[0]["heartbeatRunId"], run_id.to_string());
        assert_eq!(events[0]["actorType"], "agent");
        assert_eq!(events[0]["responsibleUserId"], responsible.as_str());
    }

    #[tokio::test]
    async fn guard_t3_undeclared_required_fails_binding_missing() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let env_config = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect_err("undeclared required ref fails");
        assert_eq!(
            err,
            format!("User secret is not declared for agent:{agent_id} at env.MY_KEY")
        );
        assert!(!out.contains_key("MY_KEY"));
        let events = guard_events(&store, run_id).await;
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["outcome"], "failure");
        assert_eq!(events[0]["errorCode"], "binding_missing");
    }

    #[tokio::test]
    async fn guard_t4_undeclared_optional_refs_omit() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        guard_definition(&store, company_id, "api_key", "active").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let env_config = json!({
            "OPT_REQUIRED_FALSE": { "type": "user_secret_ref", "key": "api_key", "required": false },
            "OPT_OVERRIDE": { "type": "user_secret_ref", "key": "api_key", "allowMissingOverride": true },
        });
        let mut out = BTreeMap::new();
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect("optional refs omit");
        assert!(out.is_empty());
        let events = guard_events(&store, run_id).await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            events
                .iter()
                .all(|e| e["errorCode"] == "binding_missing" && e["outcome"] == "failure")
        );
    }

    #[tokio::test]
    async fn guard_t5_responsible_missing_required_fails_optional_omits() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let provider = guard_provider();
        guard_definition(&store, company_id, "api_key", "active").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let required_env = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            None,
            None,
            &required_env,
            &mut out,
        )
        .await
        .expect_err("required ref without responsible fails");
        assert_eq!(
            err,
            "Responsible user is required for user secret resolution"
        );
        let events = guard_events(&store, run_id).await;
        assert_eq!(
            events.last().expect("event")["errorCode"],
            "responsible_user_missing"
        );

        let optional_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "api_key", "required": false },
        });
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            None,
            None,
            &optional_env,
            &mut out,
        )
        .await
        .expect("optional ref without responsible omits");
        assert!(!out.contains_key("MY_KEY"));
    }

    #[tokio::test]
    async fn guard_t6_missing_and_inactive_definition() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let provider = guard_provider();
        guard_definition(&store, company_id, "dormant_key", "inactive").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;

        let missing_env = json!({ "MY_KEY": user_ref("no_such_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some("user-1"),
            None,
            &missing_env,
            &mut out,
        )
        .await
        .expect_err("missing definition fails required");
        assert_eq!(err, "User secret definition not found");

        let inactive_env = json!({ "MY_KEY": user_ref("dormant_key") });
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some("user-1"),
            None,
            &inactive_env,
            &mut out,
        )
        .await
        .expect_err("inactive definition fails required");
        assert_eq!(err, "User secret definition is not active");

        let optional_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "no_such_key", "required": false },
        });
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some("user-1"),
            None,
            &optional_env,
            &mut out,
        )
        .await
        .expect("optional missing definition omits");
        assert!(!out.contains_key("MY_KEY"));

        let events = guard_events(&store, run_id).await;
        let codes: Vec<&str> = events
            .iter()
            .filter_map(|e| e["errorCode"].as_str())
            .collect();
        assert_eq!(
            codes,
            vec![
                "definition_missing",
                "definition_inactive",
                "definition_missing"
            ],
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn guard_t7_value_version_provider_and_decrypt_failures() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        guard_declare(&store, company_id, agent_id, definition_id, "env.MY_KEY").await;

        let env_config = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect_err("missing value fails required");
        assert_eq!(err, "User secret value is not configured");

        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        let pinned_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "api_key", "version": "v3" },
        });
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &pinned_env,
            &mut out,
        )
        .await
        .expect_err("pinned version fails");
        assert_eq!(err, "User secret version is not available");

        let err = resolve_user_secret_env(
            &store,
            None,
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect_err("provider unavailable fails required");
        assert_eq!(err, "Secret provider is unavailable");

        // Decrypt error fails even when optional: corrupt the
        // stored ciphertext (fake fixture bytes, never a real key).
        sqlx::query(
            "UPDATE company_secrets SET ciphertext = 'garbage-not-base64!!' \
             WHERE company_id = ? AND scope = 'user'",
        )
        .bind(company_id.to_string())
        .execute(store.pool())
        .await
        .expect("corrupt ciphertext");
        let optional_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "api_key", "required": false },
        });
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &optional_env,
            &mut out,
        )
        .await
        .expect_err("decrypt error fails even when optional");
        assert!(!err.is_empty());

        let events = guard_events(&store, run_id).await;
        let codes: Vec<&str> = events
            .iter()
            .filter_map(|e| e["errorCode"].as_str())
            .collect();
        assert_eq!(
            codes,
            vec![
                "user_secret_missing",
                "version_missing",
                "provider_unavailable",
                "provider_error"
            ],
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn guard_t8_declaration_tuple_must_match_exactly() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let other_agent = Uuid::now_v7();
        guard_declare(&store, company_id, other_agent, definition_id, "env.MY_KEY").await;
        guard_declare(&store, company_id, agent_id, definition_id, "env.OTHER").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let env_config = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &env_config,
            &mut out,
        )
        .await
        .expect_err("wrong-tuple declaration does not satisfy the guard");
        assert_eq!(
            err,
            format!("User secret is not declared for agent:{agent_id} at env.MY_KEY")
        );
        let events = guard_events(&store, run_id).await;
        assert_eq!(
            events.last().expect("event")["errorCode"],
            "binding_missing"
        );
    }

    #[tokio::test]
    async fn guard_t9_run_level_required_fails_closed_optional_executes() {
        let marker = std::env::temp_dir().join(format!(
            "pl23-hb-guard-{}-{}",
            std::process::id(),
            Uuid::now_v7()
        ));
        let marker_text = marker.to_string_lossy().into_owned();
        let env_binding = |extra: Value| {
            let mut binding = json!({ "type": "user_secret_ref", "key": "api_key" });
            binding
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().cloned().unwrap_or_default());
            json!({
                "command": "touch",
                "args": [marker_text.clone()],
                "env": { "MY_KEY": binding },
            })
        };
        let provider = guard_provider();

        // Required + undeclared: adapter never executes, run is
        // settled Failed with the guard message, run_once errs.
        let (store, company_id, agent_id) = seeded(env_binding(json!({}))).await;
        let responsible = guard_responsible(&store, company_id).await;
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        let run = wake(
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
        .expect("wake");
        sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?")
            .bind(responsible.as_str())
            .bind(run.id.to_string())
            .execute(store.pool())
            .await
            .expect("set responsible");
        let expected = format!("User secret is not declared for agent:{agent_id} at env.MY_KEY");
        let err = run_once(
            &store,
            &Registry::new(),
            agent_id,
            None,
            Some(provider.clone()),
        )
        .await
        .expect_err("required undeclared ref fails the run");
        assert!(err.to_string().contains(&expected), "{err}");
        assert!(!marker.exists(), "adapter must never execute");
        let settled = store.get_run(run.id).await.expect("settled run");
        assert_eq!(settled.status, HeartbeatRunStatus::Failed);
        assert_eq!(settled.error.as_deref(), Some(expected.as_str()));

        // Optional + undeclared: adapter executes.
        let (store, company_id, agent_id) = seeded(env_binding(json!({ "required": false }))).await;
        let responsible = guard_responsible(&store, company_id).await;
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        let run = wake(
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
        .expect("wake");
        sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = ? WHERE id = ?")
            .bind(responsible.as_str())
            .bind(run.id.to_string())
            .execute(store.pool())
            .await
            .expect("set responsible");
        let outcome = run_once(&store, &Registry::new(), agent_id, None, Some(provider))
            .await
            .expect("optional ref runs")
            .expect("one queued run");
        assert_eq!(outcome.run.status, HeartbeatRunStatus::Succeeded);
        assert!(marker.exists(), "adapter must execute when ref optional");
        let _ = std::fs::remove_file(&marker);
    }

    #[tokio::test]
    async fn guard_t10_inactive_responsible_reads_as_missing() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let provider = guard_provider();
        // A real user with NO membership: left/absent at use time
        // (run-identity D6) reads as responsible_user_missing.
        let user = store
            .create_user("Left User", "left-user@example.com", None)
            .await
            .expect("seed user without membership");
        let responsible = user.id.to_string();
        guard_definition(&store, company_id, "api_key", "active").await;
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let required_env = json!({ "MY_KEY": user_ref("api_key") });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &required_env,
            &mut out,
        )
        .await
        .expect_err("inactive responsible fails required ref");
        assert_eq!(
            err,
            "Responsible user is required for user secret resolution"
        );
        let optional_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "api_key", "required": false },
        });
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            None,
            &optional_env,
            &mut out,
        )
        .await
        .expect("inactive responsible omits optional ref");
        assert!(!out.contains_key("MY_KEY"));
        let events = guard_events(&store, run_id).await;
        assert_eq!(events.len(), 2, "{events:?}");
        assert!(
            events
                .iter()
                .all(|e| e["errorCode"] == "responsible_user_missing"),
            "{events:?}"
        );
    }

    #[tokio::test]
    async fn guard_t11_low_trust_allowlist_fatal_even_optional() {
        let (store, company_id, agent_id) = seeded(json!({})).await;
        let responsible = guard_responsible(&store, company_id).await;
        let provider = guard_provider();
        let definition_id = guard_definition(&store, company_id, "api_key", "active").await;
        let ciphertext = provider
            .encrypt(&company_id.to_string(), "s3cr3t-value")
            .expect("encrypt");
        guard_value_raw(&store, company_id, definition_id, &responsible, ciphertext).await;
        guard_declare(&store, company_id, agent_id, definition_id, "env.MY_KEY").await;
        let declaration = store
            .get_user_secret_declaration(
                company_id,
                definition_id,
                "agent",
                &agent_id.to_string(),
                "env.MY_KEY",
            )
            .await
            .expect("load declaration")
            .expect("declaration exists");
        let run_id = guard_run_id(&store, company_id, agent_id).await;
        let optional_env = json!({
            "MY_KEY": { "type": "user_secret_ref", "key": "api_key", "required": false },
        });
        let mut out = BTreeMap::new();
        let err = resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            Some(&[]),
            &optional_env,
            &mut out,
        )
        .await
        .expect_err("disallowed binding fails even when optional");
        assert!(err.contains("does not allow"), "{err}");
        resolve_user_secret_env(
            &store,
            Some(&provider),
            company_id,
            agent_id,
            run_id,
            Some(responsible.as_str()),
            Some(&[declaration.id]),
            &optional_env,
            &mut out,
        )
        .await
        .expect("allowlisted binding resolves");
        assert_eq!(out.get("MY_KEY").map(String::as_str), Some("s3cr3t-value"));
        let events = guard_events(&store, run_id).await;
        assert_eq!(
            events.first().expect("event")["errorCode"],
            "binding_not_allowed"
        );
    }
}
