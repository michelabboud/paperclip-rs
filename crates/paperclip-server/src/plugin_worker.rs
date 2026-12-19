//! Plugin worker supervision (Phase 4 contract section 7).
//!
//! Real spawn only: the resolved `entrypoints.worker` path is
//! executed directly (argv only, never through a shell), with a
//! cleared environment plus `PATH` and `PAPERCLIP_PLUGIN_ID`.
//! Framing is NDJSON JSON-RPC 2.0 (upstream `protocol.ts`): a
//! writer task owns stdin, a reader task demultiplexes stdout into
//! host-to-worker responses (pending-map id to oneshot),
//! worker-to-host requests (dispatched to [`PluginHost`]), and
//! notifications (logged). Lifecycle numbers are upstream's:
//! `initialize` 15s, shutdown drain 10s then SIGTERM 5s then
//! SIGKILL, crash restart backoff `1s * 2^n` capped at 300s, at
//! most 10 restarts per 10 minutes before staying `Crashed`.
//! Anything beyond this slice is deferred in the contract and is
//! never registered here.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, oneshot};

use super::plugin_host::{PluginHost, PluginManifest};

/// Bounded stderr excerpt kept per worker (lines and per-line bytes).
const STDERR_RING_LINES: usize = 50;
const STDERR_LINE_MAX: usize = 500;

#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    #[error("plugin not found: {0}")]
    NotFound(String),
    #[error("plugin not running: {0}")]
    NotRunning(String),
    #[error("plugin api routes not declared or not advertised: {0}")]
    ApiNotDeclared(String),
    #[error("worker unavailable: {0}")]
    WorkerUnavailable(String),
    #[error("worker rpc error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("timeout waiting for worker reply to {0}")]
    Timeout(String),
    #[error("worker initialize failed: {0}")]
    Initialize(String),
    #[error("io error: {0}")]
    Io(String),
}

/// Upstream lifecycle numbers, overridable for tests. Production
/// wiring uses [`SupervisorConfig::default`].
#[derive(Debug, Clone)]
pub struct SupervisorConfig {
    pub backoff_base: Duration,
    pub backoff_cap: Duration,
    pub max_restarts: usize,
    pub restart_window: Duration,
    pub initialize_timeout: Duration,
    pub shutdown_drain: Duration,
    pub term_grace: Duration,
    pub call_timeout: Duration,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            backoff_base: Duration::from_secs(1),
            backoff_cap: Duration::from_secs(300),
            max_restarts: 10,
            restart_window: Duration::from_secs(600),
            initialize_timeout: Duration::from_secs(15),
            shutdown_drain: Duration::from_secs(10),
            term_grace: Duration::from_secs(5),
            call_timeout: Duration::from_secs(15),
        }
    }
}

/// Restart delay for the `attempt`-th consecutive restart (1-based):
/// `base * 2^(attempt-1)`, capped.
fn backoff_delay(base: Duration, cap: Duration, attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(30);
    base.checked_mul(1u32 << shift)
        .map(|delay| delay.min(cap))
        .unwrap_or(cap)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Starting,
    Running,
    BackingOff,
    Crashed,
    Stopped,
}

impl WorkerState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::BackingOff => "backing_off",
            Self::Crashed => "crashed",
            Self::Stopped => "stopped",
        }
    }
}

/// Spawn incarnation key (Phase 8 contract section 6.2):
/// workers are keyed by `(plugin_id, Option<company_id>)` —
/// one `None` instance incarnation plus one incarnation per
/// bound company. Owner-set divergence from upstream (which
/// spawns once per plugin); never claim parity for it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WorkerKey {
    pub plugin_id: String,
    pub company_id: Option<uuid::Uuid>,
}

impl WorkerKey {
    pub fn instance(plugin_id: impl Into<String>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            company_id: None,
        }
    }

    pub fn company(plugin_id: impl Into<String>, company_id: uuid::Uuid) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            company_id: Some(company_id),
        }
    }
}

/// One scoped API call forwarded to a worker's `handleApiRequest`.
#[derive(Debug, Clone)]
pub struct PluginApiRequest {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub body: Value,
    pub headers: Vec<(String, String)>,
    /// Host-sourced company scope: the server actor's company
    /// scope on the proxy path. It selects the bound
    /// incarnation that receives the call (Phase 8 section
    /// 6.2) and is forwarded to the worker as params
    /// `companyId`; the incarnation's own worker-to-host calls
    /// are bound by its spawn company, independent of this
    /// field. `None` routes to the instance incarnation and
    /// omits the params field, preserving the prior wire.
    pub company_id: Option<uuid::Uuid>,
}

#[derive(Debug, Clone)]
pub struct PluginApiResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

/// Headers that carry caller credentials and must never reach a
/// worker process: the host authenticates boards via `Authorization`
/// bearers and the `pc_session` cookie (see `auth`), and a worker
/// runs with host network access, so forwarding either would let
/// even a zero-capability plugin replay board credentials and
/// bypass the capability gate. Matched case-insensitively.
pub(crate) fn is_credential_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("proxy-authorization")
}

struct RpcFailure {
    code: i64,
    message: String,
}

/// State shared by the reader, writer, waiter, watcher, and stop
/// paths of one spawned incarnation.
struct Shared {
    pending: Mutex<HashMap<i64, oneshot::Sender<Result<Value, RpcFailure>>>>,
    exited: Mutex<Option<ExitStatus>>,
    exit_notify: Notify,
    intentional_stop: AtomicBool,
    stderr_ring: Mutex<VecDeque<String>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            exited: Mutex::new(None),
            exit_notify: Notify::new(),
            intentional_stop: AtomicBool::new(false),
            stderr_ring: Mutex::new(VecDeque::new()),
        }
    }

    fn mark_exited(&self, status: ExitStatus) {
        *self.exited.lock().expect("exit lock poisoned") = Some(status);
        self.pending.lock().expect("pending lock poisoned").clear();
        self.exit_notify.notify_waiters();
    }

    fn fail_pending(&self, message: &str) {
        let pending: Vec<_> = self
            .pending
            .lock()
            .expect("pending lock poisoned")
            .drain()
            .map(|(_, tx)| tx)
            .collect();
        for tx in pending {
            // W3-37 Q9: TS rejects every pending call with
            // WORKER_UNAVAILABLE when the process exits.
            let _ = tx.send(Err(RpcFailure {
                code: super::plugin_host::WORKER_UNAVAILABLE_ERROR,
                message: format!("Worker process exited ({message})"),
            }));
        }
    }

    async fn wait_exited(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.exited.lock().expect("exit lock poisoned").is_some() {
                return true;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return false;
            }
            match tokio::time::timeout(remaining, self.exit_notify.notified()).await {
                Ok(()) => {}
                Err(_) => {
                    return self.exited.lock().expect("exit lock poisoned").is_some();
                }
            }
        }
    }

    fn push_stderr(&self, line: &str) {
        let trimmed: String = line.chars().take(STDERR_LINE_MAX).collect();
        let mut ring = self.stderr_ring.lock().expect("stderr lock poisoned");
        ring.push_back(trimmed);
        while ring.len() > STDERR_RING_LINES {
            ring.pop_front();
        }
    }
}

struct Session {
    tx: mpsc::Sender<String>,
    next_id: AtomicI64,
    pid: Option<u32>,
    shared: Arc<Shared>,
}

impl Session {
    async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PluginError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.shared
            .pending
            .lock()
            .expect("pending lock poisoned")
            .insert(id, tx);
        let line = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        })
        .to_string();
        if self.tx.send(line).await.is_err() {
            self.shared
                .pending
                .lock()
                .expect("pending lock poisoned")
                .remove(&id);
            return Err(PluginError::WorkerUnavailable(
                "worker stdin closed".to_owned(),
            ));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(value))) => Ok(value),
            Ok(Ok(Err(failure))) => Err(PluginError::Rpc {
                code: failure.code,
                message: failure.message,
            }),
            Ok(Err(_)) => Err(PluginError::WorkerUnavailable(
                "worker exited without replying".to_owned(),
            )),
            Err(_) => {
                self.shared
                    .pending
                    .lock()
                    .expect("pending lock poisoned")
                    .remove(&id);
                Err(PluginError::Timeout(method.to_owned()))
            }
        }
    }
}

struct WorkerRecord {
    state: WorkerState,
    company_id: Option<uuid::Uuid>,
    manifest: PluginManifest,
    root: PathBuf,
    worker_path: PathBuf,
    supported_methods: Vec<String>,
    session: Option<Arc<Session>>,
    crashes: Vec<Instant>,
    consecutive: u32,
}

struct Discovered {
    manifest: PluginManifest,
    root: PathBuf,
    worker_path: PathBuf,
    package_name: Option<String>,
}

fn is_plugin_package_name(name: &str) -> bool {
    name.starts_with("paperclip-plugin-")
        || (name.starts_with('@')
            && name
                .split('/')
                .nth(1)
                .map(|segment| segment.starts_with("plugin-"))
                .unwrap_or(false))
}

async fn child_dirs(dir: &Path) -> Result<Vec<PathBuf>, PluginError> {
    let mut read_dir = tokio::fs::read_dir(dir)
        .await
        .map_err(|e| PluginError::Io(e.to_string()))?;
    let mut dirs = Vec::new();
    while let Some(entry) = read_dir
        .next_entry()
        .await
        .map_err(|e| PluginError::Io(e.to_string()))?
    {
        let path = entry.path();
        if path.is_dir() {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

/// Clonable supervision core. The crash watcher holds one of these
/// (field clones) so it can restart a worker without needing an
/// `Arc<PluginManager>` of its own.
#[derive(Clone)]
struct Supervisor {
    host: Arc<PluginHost>,
    dir: Option<PathBuf>,
    workers: Arc<AsyncMutex<HashMap<WorkerKey, WorkerRecord>>>,
    cfg: SupervisorConfig,
}

impl Supervisor {
    async fn discover_full(&self) -> Result<Vec<Discovered>, PluginError> {
        let Some(dir) = self.dir.clone() else {
            return Ok(Vec::new());
        };
        if !dir.exists() {
            return Ok(Vec::new());
        }
        // Local roots first (sorted, unfiltered), then
        // `<dir>/node_modules` roots (sorted, name-filtered):
        // first-wins dedup below therefore prefers a local copy.
        let mut roots: Vec<(PathBuf, bool)> = child_dirs(&dir)
            .await?
            .into_iter()
            .map(|path| (path, false))
            .collect();
        let node_modules = dir.join("node_modules");
        if node_modules.is_dir() {
            for child in child_dirs(&node_modules).await? {
                let scoped = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .map(|name| name.starts_with('@'))
                    .unwrap_or(false);
                if scoped {
                    for grandchild in child_dirs(&child).await? {
                        roots.push((grandchild, true));
                    }
                } else {
                    roots.push((child, true));
                }
            }
        }
        let mut found: Vec<Discovered> = Vec::new();
        for (root, name_filtered) in roots {
            let Some(discovered) = parse_package(&root) else {
                continue;
            };
            if name_filtered
                && !discovered
                    .package_name
                    .as_deref()
                    .map(is_plugin_package_name)
                    .unwrap_or(false)
            {
                tracing::warn!(
                    root = %root.display(),
                    package = ?discovered.package_name,
                    "node_modules package name does not match plugin convention; skipped"
                );
                continue;
            }
            if found
                .iter()
                .any(|d| d.manifest.id == discovered.manifest.id)
            {
                tracing::warn!(
                    plugin = %discovered.manifest.id,
                    root = %root.display(),
                    "duplicate plugin id in discovery; keeping the first"
                );
                continue;
            }
            self.host.register(discovered.manifest.clone());
            found.push(discovered);
        }
        Ok(found)
    }

    async fn set_state(&self, key: &WorkerKey, state: WorkerState) {
        let mut workers = self.workers.lock().await;
        if let Some(record) = workers.get_mut(key) {
            record.state = state;
        }
    }

    async fn record_crash_for(&self, key: &WorkerKey, session: Option<&Arc<Session>>) {
        let mut workers = self.workers.lock().await;
        if let Some(record) = workers.get_mut(key) {
            record.crashes.push(Instant::now());
            record.consecutive = record.consecutive.saturating_add(1);
            let is_current = match session {
                Some(session) => record
                    .session
                    .as_ref()
                    .map(|current| Arc::ptr_eq(current, session))
                    .unwrap_or(false),
                None => true,
            };
            if is_current {
                record.session = None;
            }
        }
    }

    /// Crashes inside the restart window, pruning older entries.
    async fn crashes_in_window(&self, key: &WorkerKey) -> (usize, u32) {
        let mut workers = self.workers.lock().await;
        match workers.get_mut(key) {
            Some(record) => {
                let cutoff = Instant::now() - self.cfg.restart_window;
                record.crashes.retain(|at| *at >= cutoff);
                (record.crashes.len(), record.consecutive)
            }
            None => (0, 0),
        }
    }

    async fn start_internal(
        &self,
        key: &WorkerKey,
        reset_crashes: bool,
    ) -> Result<(), PluginError> {
        let plugin_id = key.plugin_id.as_str();
        let discovered = self
            .discover_full()
            .await?
            .into_iter()
            .find(|d| d.manifest.id == plugin_id)
            .ok_or_else(|| PluginError::NotFound(plugin_id.to_owned()))?;
        {
            let mut workers = self.workers.lock().await;
            let record = workers.entry(key.clone()).or_insert_with(|| WorkerRecord {
                state: WorkerState::Stopped,
                company_id: key.company_id,
                manifest: discovered.manifest.clone(),
                root: discovered.root.clone(),
                worker_path: discovered.worker_path.clone(),
                supported_methods: Vec::new(),
                session: None,
                crashes: Vec::new(),
                consecutive: 0,
            });
            record.company_id = key.company_id;
            record.manifest = discovered.manifest.clone();
            record.root = discovered.root.clone();
            record.worker_path = discovered.worker_path.clone();
            if reset_crashes {
                record.crashes.clear();
                record.consecutive = 0;
            }
            record.state = WorkerState::Starting;
            record.session = None;
        }
        match self.spawn_and_handshake(key, &discovered).await {
            Ok(()) => {
                self.sync_job_declarations(&discovered).await;
                Ok(())
            }
            Err(err) => {
                self.record_crash_for(key, None).await;
                self.set_state(key, WorkerState::Crashed).await;
                Err(err)
            }
        }
    }

    /// W3-39 Q6 disk-start sync hook: after a successful
    /// handshake, sync the discovered manifest's declared
    /// jobs into `plugin_jobs` (TS loader/start sync). Never
    /// fails the start: disk-only plugins without a registry
    /// row warn and skip (loader registration deferred,
    /// W3-36), store errors warn.
    async fn sync_job_declarations(&self, discovered: &Discovered) {
        let Some(store) = self.host.store() else {
            return;
        };
        let plugin_key = discovered.manifest.id.as_str();
        let row = match store.resolve_plugin(plugin_key).await {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(plugin = %plugin_key, error = %err, "job declaration sync resolve failed");
                return;
            }
        };
        let Some(row) = row else {
            tracing::warn!(plugin = %plugin_key, "job declaration sync skipped: no registry row");
            return;
        };
        let declarations = crate::plugin_jobs::declarations_from_manifest(&discovered.manifest);
        if let Err(err) = store.sync_job_declarations(row.id, &declarations).await {
            tracing::warn!(plugin = %plugin_key, error = %err, "job declaration sync failed");
        }
    }

    async fn spawn_and_handshake(
        &self,
        key: &WorkerKey,
        discovered: &Discovered,
    ) -> Result<(), PluginError> {
        let plugin_id = key.plugin_id.as_str();
        let manifest = &discovered.manifest;
        let mut command = Command::new(&discovered.worker_path);
        command
            .current_dir(&discovered.root)
            .env_clear()
            .env("PAPERCLIP_PLUGIN_ID", plugin_id)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        #[cfg(unix)]
        {
            command.process_group(0);
        }
        let mut child = command.spawn().map_err(|e| {
            PluginError::Io(format!("spawn {}: {e}", discovered.worker_path.display()))
        })?;
        let pid = child.id();
        let stdin = child.stdin.take().expect("stdin piped");
        let stdout = child.stdout.take().expect("stdout piped");
        let stderr = child.stderr.take().expect("stderr piped");

        let shared = Arc::new(Shared::new());
        let (tx, mut rx) = mpsc::channel::<String>(64);
        let session = Arc::new(Session {
            tx: tx.clone(),
            next_id: AtomicI64::new(1),
            pid,
            shared: shared.clone(),
        });

        // Waiter: owns the child, publishes its exit exactly once.
        {
            let shared = shared.clone();
            tokio::spawn(async move {
                match child.wait().await {
                    Ok(status) => shared.mark_exited(status),
                    Err(_) => {
                        shared.fail_pending("failed to wait for worker exit");
                    }
                }
            });
        }
        // Writer: owns stdin for the incarnation's lifetime.
        tokio::spawn(async move {
            let mut stdin = stdin;
            while let Some(mut line) = rx.recv().await {
                line.push('\n');
                if stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if stdin.flush().await.is_err() {
                    break;
                }
            }
        });
        // Stderr: tracing plus the bounded excerpt ring.
        {
            let shared = shared.clone();
            let plugin_id = plugin_id.to_owned();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::warn!(plugin = %plugin_id, stderr = %line, "plugin worker stderr");
                    shared.push_stderr(&line);
                }
            });
        }
        // Reader: demultiplexes stdout for the incarnation.
        {
            let shared = shared.clone();
            let host = self.host.clone();
            let plugin_id_owned = plugin_id.to_owned();
            let bound_company_id = key.company_id;
            tokio::spawn(async move {
                read_worker_stdout(stdout, shared, host, plugin_id_owned, bound_company_id, tx)
                    .await;
            });
        }

        {
            let mut workers = self.workers.lock().await;
            if let Some(record) = workers.get_mut(key) {
                record.session = Some(session.clone());
            }
        }

        // Spawn-per-company initialize (Phase 8 section 6.2):
        // `companyId` names the bound company (null for the
        // instance incarnation) and `config` is that company's
        // row or the `{}` bootstrap via the host reader.
        let init_config = self.host.config_value_for(plugin_id, key.company_id).await;
        let init_company_id = key.company_id.map(|id| json!(id.to_string()));
        let init_params = json!({
            "manifest": serde_json::to_value(manifest).map_err(|e| PluginError::Io(e.to_string()))?,
            "companyId": init_company_id,
            "config": init_config,
            "instanceInfo": {
                "instanceId": uuid::Uuid::new_v4().to_string(),
                "hostVersion": env!("CARGO_PKG_VERSION"),
            },
            "apiVersion": 1,
            "databaseNamespace": null,
        });
        let init_result = session
            .call("initialize", init_params, self.cfg.initialize_timeout)
            .await;
        let supported = match init_result {
            Ok(result) if result.get("ok").and_then(Value::as_bool) == Some(true) => result
                .get("supportedMethods")
                .and_then(Value::as_array)
                .map(|methods| {
                    methods
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect::<Vec<String>>()
                })
                .unwrap_or_default(),
            Ok(_) => {
                self.kill_session(&session).await;
                return Err(PluginError::Initialize(
                    "worker initialize did not return ok=true".to_owned(),
                ));
            }
            Err(err) => {
                self.kill_session(&session).await;
                return Err(PluginError::Initialize(err.to_string()));
            }
        };
        // Required-method probe (upstream: initialize, health,
        // shutdown). An error reply or ok=false fails the start.
        match session
            .call("health", json!({}), self.cfg.initialize_timeout)
            .await
        {
            Ok(result) if result.get("ok").and_then(Value::as_bool) != Some(false) => {}
            Ok(_) => {
                self.kill_session(&session).await;
                return Err(PluginError::Initialize(
                    "worker health probe returned ok=false".to_owned(),
                ));
            }
            Err(err) => {
                self.kill_session(&session).await;
                return Err(PluginError::Initialize(format!(
                    "worker health probe failed: {err}"
                )));
            }
        }

        {
            let mut workers = self.workers.lock().await;
            if let Some(record) = workers.get_mut(key) {
                record.state = WorkerState::Running;
                record.supported_methods = supported;
                record.consecutive = 0;
            }
        }
        self.spawn_watcher(key.clone(), session.clone());
        Ok(())
    }

    fn spawn_watcher(&self, key: WorkerKey, session: Arc<Session>) {
        let supervisor = self.clone();
        tokio::spawn(async move {
            supervisor.watch_session(&key, &session).await;
        });
    }

    /// Crash supervision for one incarnation: on an unexpected exit
    /// (not an intentional stop, not a failed initialize kill),
    /// restart with capped exponential backoff, at most
    /// `max_restarts` crashes per window, then stay `Crashed`.
    /// Budgets are per incarnation: one company's crash loop
    /// never stops a sibling incarnation (Phase 8 section 6.2).
    async fn watch_session(&self, key: &WorkerKey, session: &Arc<Session>) {
        let plugin_id = key.plugin_id.as_str();
        let shared = session.shared.clone();
        loop {
            if shared.exited.lock().expect("exit lock poisoned").is_some() {
                break;
            }
            shared.exit_notify.notified().await;
        }
        if shared.intentional_stop.load(Ordering::SeqCst) {
            return;
        }
        // Only the current incarnation's watcher may act.
        let is_current = {
            let workers = self.workers.lock().await;
            workers.get(key).map(|record| {
                record
                    .session
                    .as_ref()
                    .map(|current| Arc::ptr_eq(current, session))
                    .unwrap_or(false)
            })
        };
        if !is_current.unwrap_or(false) {
            return;
        }
        self.record_crash_for(key, Some(session)).await;
        loop {
            if shared.intentional_stop.load(Ordering::SeqCst) {
                return;
            }
            // A stop or an explicit start during supervision
            // supersedes this watcher; only states this loop itself
            // drives (Running after the crash, BackingOff, Crashed
            // from a failed restart attempt) may continue.
            match self.state_for(key).await {
                Some(WorkerState::Running | WorkerState::BackingOff | WorkerState::Crashed) => {}
                _ => return,
            }
            let (crashes, consecutive) = self.crashes_in_window(key).await;
            if crashes > self.cfg.max_restarts {
                tracing::error!(
                    plugin = %plugin_id,
                    company = ?key.company_id,
                    crashes,
                    "plugin crash-restart budget exhausted; staying crashed"
                );
                self.set_state(key, WorkerState::Crashed).await;
                return;
            }
            self.set_state(key, WorkerState::BackingOff).await;
            let delay = backoff_delay(self.cfg.backoff_base, self.cfg.backoff_cap, consecutive);
            tokio::time::sleep(delay).await;
            if self.state_for(key).await != Some(WorkerState::BackingOff) {
                return;
            }
            match self.start_internal(key, false).await {
                Ok(()) => return,
                // start_internal already recorded this crash and
                // set Crashed; the loop re-checks the budget.
                Err(_) => continue,
            }
        }
    }

    async fn state_for(&self, key: &WorkerKey) -> Option<WorkerState> {
        self.workers.lock().await.get(key).map(|r| r.state)
    }

    /// Canonical UI dir for a plugin (Phase 5 section 6C): the
    /// declared `entrypoints.ui` resolved inside the package root,
    /// else `None` (unknown plugin, no ui entrypoint, or the ui
    /// path escapes the root / is not a directory).
    async fn ui_dir(&self, plugin_id: &str) -> Result<Option<PathBuf>, PluginError> {
        let Some(discovered) = self
            .discover_full()
            .await?
            .into_iter()
            .find(|d| d.manifest.id == plugin_id)
        else {
            return Ok(None);
        };
        let Some(ui) = discovered.manifest.entrypoints.ui.clone() else {
            return Ok(None);
        };
        let Ok(root) = discovered.root.canonicalize() else {
            return Ok(None);
        };
        let Ok(candidate) = root.join(&ui).canonicalize() else {
            return Ok(None);
        };
        if !candidate.starts_with(&root) || !candidate.is_dir() {
            return Ok(None);
        }
        Ok(Some(candidate))
    }

    async fn kill_session(&self, session: &Arc<Session>) {
        session
            .shared
            .intentional_stop
            .store(true, Ordering::SeqCst);
        if session.shared.wait_exited(Duration::ZERO).await {
            return;
        }
        if let Some(pid) = session.pid {
            signal_group(pid, false);
        }
        if session.shared.wait_exited(self.cfg.term_grace).await {
            return;
        }
        if let Some(pid) = session.pid {
            signal_group(pid, true);
        }
        let _ = session.shared.wait_exited(Duration::from_secs(2)).await;
    }

    async fn stop(&self, key: &WorkerKey) -> Result<(), PluginError> {
        let plugin_id = key.plugin_id.as_str();
        let session = {
            let workers = self.workers.lock().await;
            let record = workers
                .get(key)
                .ok_or_else(|| PluginError::NotFound(plugin_id.to_owned()))?;
            record.session.clone()
        };
        // Stopping drops only this incarnation's event
        // subscriptions (sender-scoped); sibling incarnations
        // keep theirs. A later start re-registers from scratch.
        if let Some(existing) = session.as_ref() {
            self.host
                .clear_subscriptions_for_sender(plugin_id, &existing.tx);
        }
        let Some(session) = session else {
            self.set_state(key, WorkerState::Stopped).await;
            return Ok(());
        };
        session
            .shared
            .intentional_stop
            .store(true, Ordering::SeqCst);
        // Step 1: shutdown RPC raced against the drain timeout
        // (call timeout below) and against process exit.
        let _ = session
            .call("shutdown", json!({}), self.cfg.shutdown_drain)
            .await;
        // Brief exit window after a successful shutdown reply,
        // scaled down for test configurations.
        let brief =
            Duration::from_millis(500).min(self.cfg.shutdown_drain.max(Duration::from_millis(50)));
        if !session.shared.wait_exited(brief).await {
            // Step 2: SIGTERM to the process group, grace period.
            if let Some(pid) = session.pid {
                signal_group(pid, false);
            }
            if !session.shared.wait_exited(self.cfg.term_grace).await {
                // Step 3: SIGKILL to the process group.
                if let Some(pid) = session.pid {
                    signal_group(pid, true);
                }
                let _ = session.shared.wait_exited(Duration::from_secs(2)).await;
            }
        }
        session.shared.fail_pending("worker stopped");
        let mut workers = self.workers.lock().await;
        if let Some(record) = workers.get_mut(key) {
            record.session = None;
            record.state = WorkerState::Stopped;
        }
        Ok(())
    }

    async fn restart(&self, key: &WorkerKey) -> Result<(), PluginError> {
        let has_session = {
            let workers = self.workers.lock().await;
            match workers.get(key) {
                Some(record) => record.session.is_some(),
                None => false,
            }
        };
        if has_session {
            self.stop(key).await?;
        }
        self.start_internal(key, true).await
    }

    /// Deliver a `configChanged` RPC to one incarnation after
    /// its per-company config row was persisted (Phase 8
    /// section 6.2). A worker that answers
    /// `METHOD_NOT_IMPLEMENTED` does not know the notification,
    /// so that incarnation is restarted (upstream parity) to
    /// re-read config at `initialize`; other failures are
    /// logged — the config row is already durable.
    async fn deliver_config_changed(
        &self,
        key: &WorkerKey,
        config: &Value,
    ) -> Result<(), PluginError> {
        let session = {
            let workers = self.workers.lock().await;
            workers.get(key).and_then(|record| record.session.clone())
        };
        let Some(session) = session else {
            return Ok(());
        };
        let params = json!({
            "companyId": key.company_id.map(|id| id.to_string()),
            "config": config,
        });
        match session
            .call("configChanged", params, self.cfg.call_timeout)
            .await
        {
            Ok(_) => Ok(()),
            Err(PluginError::Rpc {
                code: super::plugin_host::METHOD_NOT_IMPLEMENTED,
                ..
            }) => {
                tracing::warn!(
                    plugin = %key.plugin_id,
                    company = ?key.company_id,
                    "worker does not implement configChanged; restarting incarnation"
                );
                self.restart(key).await
            }
            Err(err) => {
                tracing::warn!(
                    plugin = %key.plugin_id,
                    company = ?key.company_id,
                    error = %err,
                    "configChanged delivery failed; config row is persisted"
                );
                Ok(())
            }
        }
    }

    /// Generic host→worker call (W3-37 bridge substrate).
    /// Company-scoped calls route to that incarnation; `None`
    /// selects the instance incarnation only. Default timeout
    /// 30s (TS); explicit timeouts honoured uncapped (Q8).
    async fn call(
        &self,
        plugin_id: &str,
        company_id: Option<uuid::Uuid>,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        let key = WorkerKey {
            plugin_id: plugin_id.to_owned(),
            company_id,
        };
        let (session, state) = {
            let workers = self.workers.lock().await;
            let record = workers.get(&key).ok_or_else(|| {
                PluginError::WorkerUnavailable(format!("plugin worker {plugin_id} is not running"))
            })?;
            (record.session.clone(), record.state)
        };
        let Some(session) = session else {
            return Err(PluginError::NotRunning(plugin_id.to_owned()));
        };
        if state != WorkerState::Running {
            return Err(PluginError::NotRunning(plugin_id.to_owned()));
        }
        let timeout = timeout.unwrap_or(Duration::from_secs(30));
        session.call(method, params, timeout).await
    }

    async fn call_api(
        &self,
        plugin_id: &str,
        req: PluginApiRequest,
    ) -> Result<PluginApiResponse, PluginError> {
        // Incarnation routing (Phase 8 section 6.2): the
        // request's host-sourced company selects the bound
        // incarnation; a call naming a company with no running
        // incarnation fails here and is never routed to a
        // sibling incarnation (`None` selects the instance
        // incarnation only).
        let key = WorkerKey {
            plugin_id: plugin_id.to_owned(),
            company_id: req.company_id,
        };
        let (session, api_routes, supported, state) = {
            let workers = self.workers.lock().await;
            let record = workers
                .get(&key)
                .ok_or_else(|| PluginError::NotFound(plugin_id.to_owned()))?;
            (
                record.session.clone(),
                record.manifest.api_routes,
                record.supported_methods.clone(),
                record.state,
            )
        };
        if !api_routes {
            return Err(PluginError::ApiNotDeclared(plugin_id.to_owned()));
        }
        let Some(session) = session else {
            return Err(PluginError::NotRunning(plugin_id.to_owned()));
        };
        if state != WorkerState::Running {
            return Err(PluginError::NotRunning(plugin_id.to_owned()));
        }
        if !supported.iter().any(|m| m == "handleApiRequest") {
            return Err(PluginError::ApiNotDeclared(plugin_id.to_owned()));
        }
        let query: serde_json::Map<String, Value> = req
            .query
            .iter()
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        let headers: serde_json::Map<String, Value> = req
            .headers
            .iter()
            .filter(|(k, _)| !is_credential_header(k))
            .map(|(k, v)| (k.clone(), json!(v)))
            .collect();
        let mut params = json!({
            "method": req.method,
            "path": req.path,
            "query": Value::Object(query),
            "body": req.body,
            "headers": Value::Object(headers),
        });
        if let Some(company_id) = req.company_id {
            params["companyId"] = json!(company_id.to_string());
        }
        let result = session
            .call("handleApiRequest", params, self.cfg.call_timeout)
            .await?;
        if !result.is_object() {
            return Err(PluginError::WorkerUnavailable(format!(
                "malformed handleApiRequest reply from {plugin_id}"
            )));
        }
        let status = result
            .get("status")
            .and_then(Value::as_u64)
            .filter(|s| (200..=599).contains(s))
            .unwrap_or(200) as u16;
        Ok(PluginApiResponse {
            status,
            headers: parse_api_headers(result.get("headers")),
            body: result.get("body").cloned().unwrap_or(Value::Null),
        })
    }
}

pub struct PluginManager {
    pub host: Arc<PluginHost>,
    pub dir: Option<PathBuf>,
    workers: Arc<AsyncMutex<HashMap<WorkerKey, WorkerRecord>>>,
    cfg: SupervisorConfig,
}

impl PluginManager {
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self::new_with_store(dir, None)
    }

    /// Manager whose host carries the plugin-state store (Phase 5
    /// section 6). Without a store, state/entity worker calls stay
    /// method-not-implemented behind the capability gate.
    pub fn new_with_store(dir: Option<PathBuf>, store: Option<paperclip_db::Store>) -> Self {
        Self::new_with_store_and_secrets(dir, store, None)
    }

    /// Manager with store + `secrets.resolve` provider seam
    /// (Phase 10 S5.2). Production wiring injects the strict
    /// `http.fetch` fetcher (Phase 8 section 6.1) and the global
    /// secrets provider; hosts built any other way keep the loud
    /// no-seam `-32004`.
    pub fn new_with_store_and_secrets(
        dir: Option<PathBuf>,
        store: Option<paperclip_db::Store>,
        secrets: Option<Arc<dyn crate::services::secrets::SecretProvider>>,
    ) -> Self {
        Self::with_config(
            dir,
            SupervisorConfig::default(),
            Arc::new(PluginHost::with_secrets(
                json!({}),
                store,
                Some(Arc::new(super::plugin_host::StrictHttpFetcher)),
                secrets,
            )),
        )
    }

    /// Full constructor (tests inject tiny lifecycle durations and
    /// a seeded host config).
    pub fn with_config(dir: Option<PathBuf>, cfg: SupervisorConfig, host: Arc<PluginHost>) -> Self {
        Self {
            host,
            dir,
            workers: Arc::new(AsyncMutex::new(HashMap::new())),
            cfg,
        }
    }

    fn supervisor(&self) -> Supervisor {
        Supervisor {
            host: self.host.clone(),
            dir: self.dir.clone(),
            workers: self.workers.clone(),
            cfg: self.cfg.clone(),
        }
    }

    /// Scan the configured dir (contract section 7.2); empty when
    /// unset. Unparseable/missing manifests are skipped, never
    /// fabricated.
    pub async fn discover(&self) -> Result<Vec<PluginManifest>, PluginError> {
        Ok(self
            .supervisor()
            .discover_full()
            .await?
            .into_iter()
            .map(|d| d.manifest)
            .collect())
    }

    pub async fn start(&self, plugin_id: &str) -> Result<(), PluginError> {
        self.start_key(&WorkerKey::instance(plugin_id)).await
    }

    /// Start the company-bound incarnation of a plugin (Phase 8
    /// section 6.2). Its worker-to-host calls carry the bound
    /// company; sibling incarnations are unaffected.
    pub async fn start_for_company(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
    ) -> Result<(), PluginError> {
        self.start_key(&WorkerKey::company(plugin_id, company_id))
            .await
    }

    async fn start_key(&self, key: &WorkerKey) -> Result<(), PluginError> {
        let supervisor = self.supervisor();
        if matches!(
            supervisor.state_for(key).await,
            Some(WorkerState::Starting | WorkerState::Running | WorkerState::BackingOff)
        ) {
            return Ok(());
        }
        supervisor.start_internal(key, true).await
    }

    pub async fn stop(&self, plugin_id: &str) -> Result<(), PluginError> {
        self.supervisor()
            .stop(&WorkerKey::instance(plugin_id))
            .await
    }

    /// Stop only the company-bound incarnation (Phase 8
    /// section 6.2); siblings keep running.
    pub async fn stop_for_company(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
    ) -> Result<(), PluginError> {
        self.supervisor()
            .stop(&WorkerKey::company(plugin_id, company_id))
            .await
    }

    pub async fn restart(&self, plugin_id: &str) -> Result<(), PluginError> {
        let key = WorkerKey::instance(plugin_id);
        let supervisor = self.supervisor();
        if supervisor.state_for(&key).await.is_none()
            && !supervisor
                .discover_full()
                .await?
                .iter()
                .any(|d| d.manifest.id == plugin_id)
        {
            return Err(PluginError::NotFound(plugin_id.to_owned()));
        }
        supervisor.restart(&key).await
    }

    /// Restart only the company-bound incarnation (Phase 9
    /// section 3.1), mirroring [`Self::restart`]: an unknown
    /// plugin with no record answers `NotFound`; a known plugin
    /// with no record yet spawns fresh.
    pub async fn restart_for_company(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
    ) -> Result<(), PluginError> {
        let key = WorkerKey::company(plugin_id, company_id);
        let supervisor = self.supervisor();
        if supervisor.state_for(&key).await.is_none()
            && !supervisor
                .discover_full()
                .await?
                .iter()
                .any(|d| d.manifest.id == plugin_id)
        {
            return Err(PluginError::NotFound(plugin_id.to_owned()));
        }
        supervisor.restart(&key).await
    }

    /// Plugin ids present in the configured dir (Phase 9 section
    /// 3.1 boot-seed input for INT `main.rs`). Discovery failure
    /// logs loud and yields none — boot must never fail on it.
    pub async fn discovered_plugin_ids(&self) -> Vec<String> {
        match self.discover().await {
            Ok(manifests) => manifests.into_iter().map(|manifest| manifest.id).collect(),
            Err(err) => {
                tracing::warn!(error = %err, "plugin discovery failed; boot seed skipped");
                Vec::new()
            }
        }
    }

    /// Start the bound incarnation of every company holding a
    /// persisted config row for this plugin (Phase 9 section
    /// 3.1). Per-company failures are logged and siblings are
    /// still attempted; `Err` only when enumeration itself
    /// fails.
    pub async fn start_configured_companies(&self, plugin_id: &str) -> Result<(), PluginError> {
        let companies = self
            .host
            .list_plugin_config_companies(plugin_id)
            .await
            .map_err(PluginError::WorkerUnavailable)?;
        for company_id in companies {
            if let Err(err) = self.start_for_company(plugin_id, company_id).await {
                tracing::warn!(
                    plugin = %plugin_id,
                    company = %company_id,
                    error = %err,
                    "configured-company start failed; siblings still attempted"
                );
            }
        }
        Ok(())
    }

    /// In-memory capability probe (W3-41 plan step 2): true
    /// only when the instance incarnation is Running with a
    /// live session advertising `method`. Sends nothing, does
    /// no discovery. A company incarnation alone gives false.
    pub(crate) async fn instance_supports_method(&self, plugin_key: &str, method: &str) -> bool {
        let key = WorkerKey::instance(plugin_key);
        let workers = self.workers.lock().await;
        let Some(record) = workers.get(&key) else {
            return false;
        };
        record.state == WorkerState::Running
            && record.session.is_some()
            && record.supported_methods.iter().any(|m| m == method)
    }

    pub async fn state(&self, plugin_id: &str) -> Option<WorkerState> {
        self.supervisor()
            .state_for(&WorkerKey::instance(plugin_id))
            .await
    }

    /// Instance-incarnation liveness (W3-39 scheduler gates;
    /// TS `workerManager.isRunning`).
    pub async fn is_running(&self, plugin_id: &str) -> bool {
        matches!(self.state(plugin_id).await, Some(WorkerState::Running))
    }

    /// Instance-incarnation diagnostics for the dashboard
    /// (W3-39 U1; TS `handle.diagnostics()`). Fields with no
    /// Rust source yet — `uptime`, `nextRestartAt` — are null.
    /// `None` when no incarnation record exists (TS: no handle).
    pub async fn diagnostics(&self, plugin_id: &str) -> Option<serde_json::Value> {
        let key = WorkerKey::instance(plugin_id);
        let workers = self.workers.lock().await;
        let record = workers.get(&key)?;
        let (pid, pending) = match &record.session {
            Some(session) => (
                session.pid,
                session
                    .shared
                    .pending
                    .lock()
                    .expect("pending lock poisoned")
                    .len(),
            ),
            None => (None, 0),
        };
        let last_crash_ms = record.crashes.last().map(|instant| {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            now_ms - instant.elapsed().as_millis() as i64
        });
        Some(serde_json::json!({
            "status": record.state.as_str(),
            "pid": pid,
            "uptime": null,
            "consecutiveCrashes": record.consecutive,
            "totalCrashes": record.crashes.len(),
            "pendingRequests": pending,
            "lastCrashAt": last_crash_ms,
            "nextRestartAt": null,
        }))
    }

    /// State of one company's bound incarnation (Phase 8
    /// section 6.2).
    pub async fn state_for_company(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
    ) -> Option<WorkerState> {
        self.supervisor()
            .state_for(&WorkerKey::company(plugin_id, company_id))
            .await
    }

    /// Notify the company-bound incarnation that its config row
    /// changed (Phase 8 section 6.2); restarts that incarnation
    /// when it answers `METHOD_NOT_IMPLEMENTED` for
    /// `configChanged`. No running incarnation is a no-op (the
    /// row is read fresh at the next spawn).
    pub async fn notify_config_changed(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
        config: &Value,
    ) -> Result<(), PluginError> {
        self.supervisor()
            .deliver_config_changed(&WorkerKey::company(plugin_id, company_id), config)
            .await
    }

    pub async fn ui_dir(&self, plugin_id: &str) -> Result<Option<PathBuf>, PluginError> {
        self.supervisor().ui_dir(plugin_id).await
    }

    /// `handleApiRequest` RPC to a running worker (section 7.4).
    pub async fn call_api(
        &self,
        plugin_id: &str,
        req: PluginApiRequest,
    ) -> Result<PluginApiResponse, PluginError> {
        self.supervisor().call_api(plugin_id, req).await
    }

    /// Generic host→worker RPC call (W3-37). See
    /// `Supervisor::call` for routing/timeout semantics.
    pub async fn call(
        &self,
        plugin_id: &str,
        company_id: Option<uuid::Uuid>,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value, PluginError> {
        self.supervisor()
            .call(plugin_id, company_id, method, params, timeout)
            .await
    }
}

fn parse_package(root: &Path) -> Option<Discovered> {
    let mut manifest_value: Option<Value> = None;
    let mut package_name: Option<String> = None;
    let package_json = root.join("package.json");
    if package_json.is_file()
        && let Ok(text) = std::fs::read_to_string(&package_json)
        && let Ok(parsed) = serde_json::from_str::<Value>(&text)
    {
        package_name = parsed
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_owned);
        manifest_value = parsed
            .get("paperclipPlugin")
            .and_then(|p| p.get("manifest"))
            .cloned();
    } else if package_json.is_file() {
        tracing::warn!(root = %root.display(), "unparseable package.json; skipped");
    }
    let manifest_value = match manifest_value {
        Some(value) => value,
        None => {
            let manifest_json = root.join("manifest.json");
            if !manifest_json.is_file() {
                tracing::warn!(root = %root.display(), "no plugin manifest; skipped");
                return None;
            }
            match std::fs::read_to_string(&manifest_json)
                .ok()
                .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            {
                Some(value) => value,
                None => {
                    tracing::warn!(root = %root.display(), "unparseable manifest.json; skipped");
                    return None;
                }
            }
        }
    };
    let manifest: PluginManifest = match serde_json::from_value(manifest_value) {
        Ok(manifest) => manifest,
        Err(err) => {
            tracing::warn!(root = %root.display(), error = %err, "invalid plugin manifest; skipped");
            return None;
        }
    };
    if manifest.api_version != 1 {
        tracing::warn!(
            plugin = %manifest.id,
            api_version = manifest.api_version,
            "unsupported plugin apiVersion; skipped"
        );
        return None;
    }
    if manifest.entrypoints.worker.trim().is_empty() {
        tracing::warn!(plugin = %manifest.id, "plugin manifest has no worker entrypoint; skipped");
        return None;
    }
    // Canonical containment (mirrors `ui_dir`): the declared
    // worker must resolve inside the package root. A `../`
    // escape, an absolute path, or a symlink pointing outside
    // would otherwise execute arbitrary files outside the
    // package on board start.
    let Ok(root_canonical) = root.canonicalize() else {
        tracing::warn!(
            plugin = %manifest.id,
            root = %root.display(),
            "plugin package root cannot be canonicalized; skipped"
        );
        return None;
    };
    let Ok(worker_path) = root_canonical
        .join(&manifest.entrypoints.worker)
        .canonicalize()
    else {
        tracing::warn!(
            plugin = %manifest.id,
            worker = %manifest.entrypoints.worker,
            "plugin worker entrypoint does not exist; skipped"
        );
        return None;
    };
    if !worker_path.starts_with(&root_canonical) || !worker_path.is_file() {
        tracing::warn!(
            plugin = %manifest.id,
            worker = %worker_path.display(),
            "plugin worker entrypoint escapes the package root; skipped"
        );
        return None;
    }
    Some(Discovered {
        manifest,
        root: root.to_path_buf(),
        worker_path,
        package_name,
    })
}

/// Send SIGTERM (or SIGKILL) to the worker's whole process group,
/// replicating the adapters crate's `terminate_group` shape
/// locally (`pub(crate)` there, not importable). Off-unix there is
/// no process-group signalling; the caller's kill-on-drop and
/// drain path still apply.
fn signal_group(pid: u32, kill: bool) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill as nix_kill, killpg};
        use nix::unistd::{Pid, getpgid};
        let sig = if kill {
            Signal::SIGKILL
        } else {
            Signal::SIGTERM
        };
        let child_pid = Pid::from_raw(pid as i32);
        let own_pgid = getpgid(None).ok();
        match getpgid(Some(child_pid)) {
            Ok(pgid) if Some(pgid) != own_pgid => {
                let _ = killpg(pgid, sig);
            }
            _ => {
                let _ = nix_kill(child_pid, sig);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, kill);
    }
}

fn envelope_to_wire(id: &Value, envelope: &Value) -> Value {
    if envelope.get("ok").and_then(Value::as_bool) == Some(true) {
        json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "result": envelope.get("result").cloned().unwrap_or(Value::Null),
        })
    } else {
        let (code, message) = failure_parts(envelope.get("error"));
        json!({
            "jsonrpc": "2.0",
            "id": id.clone(),
            "error": { "code": code, "message": message },
        })
    }
}

fn failure_parts(error: Option<&Value>) -> (i64, String) {
    match error {
        Some(Value::Object(map)) => (
            map.get("code")
                .and_then(Value::as_i64)
                .unwrap_or(super::plugin_host::UNKNOWN_ERROR),
            map.get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| "worker error".to_owned()),
        ),
        Some(Value::String(text)) => (super::plugin_host::UNKNOWN_ERROR, text.clone()),
        Some(other) => (super::plugin_host::UNKNOWN_ERROR, other.to_string()),
        None => (super::plugin_host::UNKNOWN_ERROR, "worker error".to_owned()),
    }
}

fn deliver_response(shared: &Shared, id: &Value, message: &Value) {
    let Some(key) = id.as_i64() else {
        tracing::warn!(id = %id, "plugin response with non-numeric id dropped");
        return;
    };
    let Some(tx) = shared
        .pending
        .lock()
        .expect("pending lock poisoned")
        .remove(&key)
    else {
        tracing::warn!(id = key, "plugin response for unknown id dropped");
        return;
    };
    let result = if message.get("error").is_some()
        || message.get("ok").and_then(Value::as_bool) == Some(false)
    {
        let (code, message_text) = failure_parts(message.get("error"));
        Err(RpcFailure {
            code,
            message: message_text,
        })
    } else if let Some(result) = message.get("result") {
        Ok(result.clone())
    } else if message.get("ok").and_then(Value::as_bool) == Some(true) {
        Ok(Value::Null)
    } else {
        Err(RpcFailure {
            code: super::plugin_host::UNKNOWN_ERROR,
            message: "malformed worker response".to_owned(),
        })
    };
    let _ = tx.send(result);
}

async fn read_worker_stdout(
    stdout: tokio::process::ChildStdout,
    shared: Arc<Shared>,
    host: Arc<PluginHost>,
    plugin_id: String,
    bound_company_id: Option<uuid::Uuid>,
    tx: mpsc::Sender<String>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(&line) {
            Ok(value) => value,
            Err(err) => {
                tracing::warn!(plugin = %plugin_id, error = %err, "malformed plugin stdout line dropped");
                continue;
            }
        };
        let method = parsed
            .get("method")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let id = parsed.get("id").cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                let params = parsed.get("params").cloned().unwrap_or(Value::Null);
                // Pass this incarnation's writer sender so
                // events.subscribe can register onEvent delivery.
                // Plugin id and company are session-bound
                // (captured at spawn, Phase 8 section 6.2): a
                // company-bound incarnation's calls carry its
                // bound company, never a params assertion. The
                // host-to-worker `PluginApiRequest.company_id`
                // is a separate routing input, not this binding.
                let envelope = host
                    .handle_request_with_ctx(
                        super::plugin_host::WorkerHostCallContext {
                            plugin_id: plugin_id.clone(),
                            company_id: bound_company_id,
                            delivery: Some(tx.clone()),
                        },
                        &method,
                        params,
                    )
                    .await;
                let reply = envelope_to_wire(&id, &envelope).to_string();
                if tx.send(reply).await.is_err() {
                    break;
                }
            }
            (Some(method), None) if method.starts_with("streams.") => {
                // W3-37 parity-501: the SSE bus is unwired (as in
                // TS prod), so stream notifications drop here
                // with no delivery and no open-channel tracking.
                tracing::trace!(
                    plugin = %plugin_id,
                    method = %method,
                    company = ?bound_company_id,
                    "plugin stream notification dropped (stream bus unwired)"
                );
            }
            (Some(method), None) => {
                tracing::debug!(plugin = %plugin_id, method = %method, "plugin notification");
            }
            (None, Some(id)) => deliver_response(&shared, &id, &parsed),
            (None, None) => {
                tracing::warn!(plugin = %plugin_id, "plugin stdout message without method or id dropped");
            }
        }
    }
    // This incarnation is gone: drop only its own subscriptions
    // so a successor incarnation's registrations survive.
    host.clear_subscriptions_for_sender(&plugin_id, &tx);
    shared.fail_pending("worker stdout closed");
}

fn parse_api_headers(value: Option<&Value>) -> Vec<(String, String)> {
    match value {
        Some(Value::Object(map)) => map
            .iter()
            .map(|(k, v)| {
                let text = v
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| v.to_string());
                (k.clone(), text)
            })
            .collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::Object(map) => {
                    let name = map
                        .get("name")
                        .or_else(|| map.get("key"))
                        .and_then(Value::as_str)?;
                    let val = map
                        .get("value")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .unwrap_or_default();
                    Some((name.to_owned(), val))
                }
                Value::Array(pair) if pair.len() == 2 => {
                    let name = pair.first().and_then(Value::as_str)?;
                    let val = pair.get(1).and_then(Value::as_str).unwrap_or_default();
                    Some((name.to_owned(), val.to_owned()))
                }
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Fake NDJSON worker (python, shebang-executed). On
    /// `initialize` it issues `config.get` then `log` worker-to-host
    /// requests and only then replies `ok:true`; `health` echoes
    /// what it saw. Modes: `normal`, `crash-once` (crashes after its
    /// first health reply, marker file prevents the repeat),
    /// `crash-always`, `ignore-term` (ignores shutdown RPC and
    /// SIGTERM), `hang` (never replies).
    fn fake_worker_script(mode: &str, marker: &Path) -> String {
        let mode_json = serde_json::to_string(mode).expect("mode json");
        let marker_json = serde_json::to_string(&marker.to_string_lossy()).expect("marker json");
        format!(
            r#"#!/usr/bin/env python3
import json, os, signal, sys
MODE = {mode_json}
MARKER = {marker_json}
if MODE == "ignore-term":
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
seen_config = None
seen_log = None
seen_init_company_id = None
seen_init_config = None
seen_config_changed = None
pending_init = None

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def maybe_crash():
    if MODE == "crash-always":
        os._exit(3)
    if MODE == "crash-once" and not os.path.exists(MARKER):
        with open(MARKER, "w") as fh:
            fh.write("x")
        os._exit(3)

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    if "method" in msg:
        method = msg.get("method")
        mid = msg.get("id")
        if MODE == "hang":
            continue
        if method == "initialize":
            pending_init = mid
            seen_init_company_id = msg.get("params", {{}}).get("companyId")
            seen_init_config = msg.get("params", {{}}).get("config")
            send({{"jsonrpc": "2.0", "id": 9001, "method": "config.get", "params": {{}}}})
        elif method == "health":
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True, "seenConfig": seen_config, "seenLog": seen_log, "seenInitCompanyId": seen_init_company_id, "seenInitConfig": seen_init_config, "seenConfigChanged": seen_config_changed}}}})
            maybe_crash()
        elif method == "shutdown":
            if MODE in ("ignore-term",):
                continue
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True}}}})
            os._exit(0)
        elif method == "configChanged":
            seen_config_changed = msg.get("params")
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"ok": True}}}})
        elif method == "handleApiRequest":
            send({{"jsonrpc": "2.0", "id": mid, "result": {{"status": 200, "headers": {{"x-fake": "1"}}, "body": {{"echo": msg.get("params"), "seenConfig": seen_config, "seenLog": seen_log, "initCompanyId": seen_init_company_id, "initConfig": seen_init_config, "configChanged": seen_config_changed}}}}}})
        else:
            send({{"jsonrpc": "2.0", "id": mid, "error": {{"code": -32004, "message": "no such method"}}}})
    else:
        rid = msg.get("id")
        if rid == 9001:
            seen_config = msg.get("result")
            send({{"jsonrpc": "2.0", "id": 9002, "method": "log", "params": {{"level": "info", "message": "hello from fake"}}}})
        elif rid == 9002:
            seen_log = "replied"
            if pending_init is not None:
                pid = pending_init
                pending_init = None
                send({{"jsonrpc": "2.0", "id": pid, "result": {{"ok": True, "supportedMethods": ["initialize", "health", "shutdown", "handleApiRequest"]}}}})
"#
        )
    }

    fn temp_plugins_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "paperclip-plugin-test-{name}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp plugin dir");
        dir
    }

    fn write_plugin(parent: &Path, dir_name: &str, manifest: Value, mode: &str) -> PathBuf {
        let root = parent.join(dir_name);
        std::fs::create_dir_all(&root).expect("plugin root");
        let script = root.join("worker.py");
        let marker = root.join("crashed.marker");
        std::fs::write(&script, fake_worker_script(mode, &marker)).expect("worker script");
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
            .expect("chmod worker");
        std::fs::write(
            root.join("manifest.json"),
            serde_json::to_string(&manifest).expect("manifest json"),
        )
        .expect("manifest file");
        root
    }

    fn manifest(id: &str, api_routes: bool) -> Value {
        json!({
            "id": id,
            "apiVersion": 1,
            "capabilities": [],
            "entrypoints": { "worker": "worker.py" },
            "apiRoutes": api_routes,
        })
    }

    fn test_cfg() -> SupervisorConfig {
        SupervisorConfig {
            backoff_base: Duration::from_millis(20),
            backoff_cap: Duration::from_millis(100),
            max_restarts: 2,
            restart_window: Duration::from_secs(60),
            initialize_timeout: Duration::from_secs(3),
            shutdown_drain: Duration::from_millis(200),
            term_grace: Duration::from_millis(200),
            call_timeout: Duration::from_secs(3),
        }
    }

    fn manager(dir: &Path, cfg: SupervisorConfig) -> PluginManager {
        PluginManager::with_config(
            Some(dir.to_path_buf()),
            cfg,
            Arc::new(PluginHost::new(json!({ "seeded": true }))),
        )
    }

    async fn wait_for_state(
        manager: &PluginManager,
        id: &str,
        want: WorkerState,
        timeout: Duration,
    ) -> WorkerState {
        let deadline = Instant::now() + timeout;
        loop {
            let state = manager.state(id).await;
            if state == Some(want) {
                return want;
            }
            assert!(
                Instant::now() < deadline,
                "state {id} did not reach {want:?} (last: {state:?})"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn backoff_delay_doubles_and_caps() {
        let base = Duration::from_secs(1);
        let cap = Duration::from_secs(300);
        assert_eq!(backoff_delay(base, cap, 1), Duration::from_secs(1));
        assert_eq!(backoff_delay(base, cap, 2), Duration::from_secs(2));
        assert_eq!(backoff_delay(base, cap, 3), Duration::from_secs(4));
        assert_eq!(backoff_delay(base, cap, 20), cap);
    }

    #[tokio::test]
    async fn discovery_skips_invalid_packages() {
        let dir = temp_plugins_dir("discovery");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        write_plugin(
            &dir,
            "bad-version",
            json!({ "id": "acme.badver", "apiVersion": 2, "entrypoints": { "worker": "worker.py" } }),
            "normal",
        );
        write_plugin(
            &dir,
            "no-worker",
            json!({ "id": "acme.noworker", "apiVersion": 1, "entrypoints": {} }),
            "normal",
        );
        write_plugin(
            &dir,
            "missing-file",
            json!({ "id": "acme.missing", "apiVersion": 1, "entrypoints": { "worker": "nope.py" } }),
            "normal",
        );
        let garbage = dir.join("garbage");
        std::fs::create_dir_all(&garbage).expect("garbage dir");
        std::fs::write(garbage.join("manifest.json"), "{not json").expect("garbage manifest");

        let mgr = manager(&dir, test_cfg());
        let found = mgr.discover().await.expect("discover");
        let ids: Vec<&str> = found.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["acme.good"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn handshake_config_log_round_trip_and_proxy() {
        let dir = temp_plugins_dir("handshake");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let mgr = manager(&dir, test_cfg());
        mgr.start("acme.good").await.expect("start");
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Running));

        let response = mgr
            .call_api(
                "acme.good",
                PluginApiRequest {
                    method: "POST".to_owned(),
                    path: "echo/path".to_owned(),
                    query: vec![("x".to_owned(), "1".to_owned())],
                    body: json!({ "a": 1 }),
                    headers: vec![("x-test".to_owned(), "yes".to_owned())],
                    company_id: None,
                },
            )
            .await
            .expect("call_api");
        assert_eq!(response.status, 200);
        assert_eq!(response.body["seenConfig"], json!({ "seeded": true }));
        assert_eq!(response.body["seenLog"], "replied");
        assert_eq!(response.body["echo"]["path"], "echo/path");
        assert_eq!(response.body["echo"]["body"], json!({ "a": 1 }));
        assert_eq!(response.body["echo"]["query"]["x"], "1");
        assert!(
            response
                .headers
                .iter()
                .any(|(k, v)| k == "x-fake" && v == "1")
        );

        mgr.stop("acme.good").await.expect("stop");
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Stopped));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credential_header_matching_is_case_insensitive() {
        for name in [
            "authorization",
            "Authorization",
            "AUTHORIZATION",
            "cookie",
            "Cookie",
            "COOKIE",
            "proxy-authorization",
            "Proxy-Authorization",
        ] {
            assert!(is_credential_header(name), "{name} must be stripped");
        }
        for name in [
            "x-request-id",
            "content-type",
            "x-paperclip-run-id",
            "x-test",
        ] {
            assert!(!is_credential_header(name), "{name} must be forwarded");
        }
    }

    /// Regression: a zero-capability `apiRoutes` plugin must never
    /// receive the caller's board credentials. The worker runs with
    /// host network access and could replay them, bypassing the
    /// capability gate.
    #[tokio::test]
    async fn call_api_strips_credential_headers() {
        let dir = temp_plugins_dir("strip-creds");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let mgr = manager(&dir, test_cfg());
        mgr.start("acme.good").await.expect("start");

        let response = mgr
            .call_api(
                "acme.good",
                PluginApiRequest {
                    method: "POST".to_owned(),
                    path: "echo/path".to_owned(),
                    query: Vec::new(),
                    body: json!({ "a": 1 }),
                    headers: vec![
                        (
                            "Authorization".to_owned(),
                            "Bearer board-secret-value".to_owned(),
                        ),
                        (
                            "cookie".to_owned(),
                            "pc_session=session-secret-value".to_owned(),
                        ),
                        (
                            "Proxy-Authorization".to_owned(),
                            "Basic proxy-secret-value".to_owned(),
                        ),
                        ("x-test".to_owned(), "yes".to_owned()),
                    ],
                    company_id: None,
                },
            )
            .await
            .expect("call_api");
        let echoed_headers = response.body["echo"]["headers"]
            .as_object()
            .expect("echoed headers object");
        for key in echoed_headers.keys() {
            assert!(
                !is_credential_header(key),
                "credential header {key} reached the worker"
            );
        }
        let echoed = serde_json::to_string(&response.body["echo"]).expect("echo json");
        assert!(!echoed.contains("board-secret-value"), "echo: {echoed}");
        assert!(!echoed.contains("session-secret-value"), "echo: {echoed}");
        assert!(!echoed.contains("proxy-secret-value"), "echo: {echoed}");
        assert_eq!(echoed_headers.get("x-test"), Some(&json!("yes")));

        mgr.stop("acme.good").await.expect("stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn crash_once_restarts_to_running() {
        let dir = temp_plugins_dir("crash-once");
        write_plugin(&dir, "good", manifest("acme.good", true), "crash-once");
        let mgr = manager(&dir, test_cfg());
        mgr.start("acme.good").await.expect("start");
        // Wait until supervision leaves the first incarnation, then
        // until the restarted worker is Running again.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut saw_non_running = false;
        loop {
            match mgr.state("acme.good").await {
                Some(WorkerState::BackingOff | WorkerState::Starting) => {
                    saw_non_running = true;
                }
                Some(WorkerState::Running) if saw_non_running => break,
                _ => {}
            }
            assert!(
                Instant::now() < deadline,
                "restarted worker did not reach Running"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        mgr.stop("acme.good").await.expect("stop");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn crash_loop_stops_at_restart_cap() {
        let dir = temp_plugins_dir("crash-always");
        write_plugin(&dir, "good", manifest("acme.good", true), "crash-always");
        let mgr = manager(&dir, test_cfg());
        mgr.start("acme.good").await.expect("start");
        wait_for_state(
            &mgr,
            "acme.good",
            WorkerState::Crashed,
            Duration::from_secs(15),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Crashed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn stop_escalates_past_ignored_shutdown_and_term() {
        let dir = temp_plugins_dir("ignore-term");
        write_plugin(&dir, "good", manifest("acme.good", true), "ignore-term");
        let mgr = manager(&dir, test_cfg());
        mgr.start("acme.good").await.expect("start");
        let started = Instant::now();
        mgr.stop("acme.good").await.expect("stop");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Stopped));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn initialize_timeout_fails_start_and_marks_crashed() {
        let dir = temp_plugins_dir("hang");
        write_plugin(&dir, "good", manifest("acme.good", true), "hang");
        let mut cfg = test_cfg();
        cfg.initialize_timeout = Duration::from_millis(300);
        cfg.term_grace = Duration::from_millis(100);
        let mgr = manager(&dir, cfg);
        let err = mgr.start("acme.good").await.expect_err("hang start");
        assert!(matches!(err, PluginError::Initialize(_)), "{err:?}");
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Crashed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn api_request(company_id: Option<uuid::Uuid>) -> PluginApiRequest {
        PluginApiRequest {
            method: "GET".to_owned(),
            path: "echo/path".to_owned(),
            query: Vec::new(),
            body: json!({}),
            headers: Vec::new(),
            company_id,
        }
    }

    /// Phase 8 section 6.2: incarnations for the instance and
    /// two companies coexist; `call_api` reaches only the
    /// incarnation its company names; stopping one leaves the
    /// siblings Running.
    #[tokio::test]
    async fn spawn_per_company_incarnations_are_isolated() {
        let dir = temp_plugins_dir("per-company");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let mgr = manager(&dir, test_cfg());
        let company_a = uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let company_b = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        mgr.start("acme.good").await.expect("start instance");
        mgr.start_for_company("acme.good", company_a)
            .await
            .expect("start A");
        mgr.start_for_company("acme.good", company_b)
            .await
            .expect("start B");
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Running));
        assert_eq!(
            mgr.state_for_company("acme.good", company_a).await,
            Some(WorkerState::Running)
        );
        assert_eq!(
            mgr.state_for_company("acme.good", company_b).await,
            Some(WorkerState::Running)
        );

        let resp_a = mgr
            .call_api("acme.good", api_request(Some(company_a)))
            .await
            .expect("call A");
        assert_eq!(resp_a.body["initCompanyId"], json!(company_a.to_string()));
        // No store in this harness: bound incarnations get the
        // `{}` bootstrap config, the instance keeps the seeded
        // global config.
        assert_eq!(resp_a.body["initConfig"], json!({}));
        let resp_b = mgr
            .call_api("acme.good", api_request(Some(company_b)))
            .await
            .expect("call B");
        assert_eq!(resp_b.body["initCompanyId"], json!(company_b.to_string()));
        let resp_none = mgr
            .call_api("acme.good", api_request(None))
            .await
            .expect("call instance");
        assert_eq!(resp_none.body["initCompanyId"], Value::Null);
        assert_eq!(resp_none.body["initConfig"], json!({ "seeded": true }));

        // A company with no incarnation is never routed to a
        // sibling.
        let unbound = uuid::Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        let err = mgr
            .call_api("acme.good", api_request(Some(unbound)))
            .await
            .expect_err("unbound company must not reach a sibling");
        assert!(
            matches!(err, PluginError::NotFound(_)),
            "unexpected routing error: {err:?}"
        );

        mgr.stop_for_company("acme.good", company_a)
            .await
            .expect("stop A");
        assert_eq!(
            mgr.state_for_company("acme.good", company_a).await,
            Some(WorkerState::Stopped)
        );
        assert_eq!(
            mgr.state_for_company("acme.good", company_b).await,
            Some(WorkerState::Running)
        );
        assert_eq!(mgr.state("acme.good").await, Some(WorkerState::Running));
        let resp_b2 = mgr
            .call_api("acme.good", api_request(Some(company_b)))
            .await
            .expect("B still serves after A stopped");
        assert_eq!(resp_b2.body["initCompanyId"], json!(company_b.to_string()));

        mgr.stop_for_company("acme.good", company_b)
            .await
            .expect("stop B");
        mgr.stop("acme.good").await.expect("stop instance");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 8 section 6.2: a persisted per-company config
    /// change is delivered to the bound incarnation as
    /// `configChanged`.
    #[tokio::test]
    async fn config_changed_reaches_bound_incarnation() {
        let dir = temp_plugins_dir("config-changed");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let mgr = manager(&dir, test_cfg());
        let company_a = uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        mgr.start_for_company("acme.good", company_a)
            .await
            .expect("start A");
        mgr.notify_config_changed("acme.good", company_a, &json!({ "theme": "company" }))
            .await
            .expect("notify");
        let resp = mgr
            .call_api("acme.good", api_request(Some(company_a)))
            .await
            .expect("call A");
        assert_eq!(
            resp.body["configChanged"]["config"],
            json!({ "theme": "company" })
        );
        assert_eq!(
            resp.body["configChanged"]["companyId"],
            json!(company_a.to_string())
        );
        mgr.stop_for_company("acme.good", company_a)
            .await
            .expect("stop A");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn manager_with_store(
        dir: &Path,
        cfg: SupervisorConfig,
        store: paperclip_db::Store,
    ) -> PluginManager {
        PluginManager::with_config(
            Some(dir.to_path_buf()),
            cfg,
            Arc::new(PluginHost::with_store(json!({}), Some(store))),
        )
    }

    /// Phase 9 section 3.1: `restart_for_company` respawns only
    /// the named company's incarnation; siblings keep serving,
    /// and an unknown plugin answers `NotFound`.
    #[tokio::test]
    async fn restart_for_company_isolates_siblings() {
        let dir = temp_plugins_dir("restart-company");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let mgr = manager(&dir, test_cfg());
        let company_a = uuid::Uuid::parse_str("11111111-1111-4111-8111-111111111111").unwrap();
        let company_b = uuid::Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap();
        mgr.start_for_company("acme.good", company_a)
            .await
            .expect("start A");
        mgr.start_for_company("acme.good", company_b)
            .await
            .expect("start B");

        mgr.restart_for_company("acme.good", company_a)
            .await
            .expect("restart A");
        assert_eq!(
            mgr.state_for_company("acme.good", company_a).await,
            Some(WorkerState::Running)
        );
        assert_eq!(
            mgr.state_for_company("acme.good", company_b).await,
            Some(WorkerState::Running)
        );
        let resp_a = mgr
            .call_api("acme.good", api_request(Some(company_a)))
            .await
            .expect("call A after restart");
        assert_eq!(resp_a.body["initCompanyId"], json!(company_a.to_string()));
        let resp_b = mgr
            .call_api("acme.good", api_request(Some(company_b)))
            .await
            .expect("call B after A restart");
        assert_eq!(resp_b.body["initCompanyId"], json!(company_b.to_string()));

        // Known plugin, company with no record yet: spawns fresh
        // (mirrors the instance `restart` guard).
        let company_c = uuid::Uuid::parse_str("33333333-3333-4333-8333-333333333333").unwrap();
        mgr.restart_for_company("acme.good", company_c)
            .await
            .expect("restart absent record spawns");
        assert_eq!(
            mgr.state_for_company("acme.good", company_c).await,
            Some(WorkerState::Running)
        );

        let err = mgr
            .restart_for_company("acme.unknown", company_a)
            .await
            .expect_err("unknown plugin restart must fail");
        assert!(matches!(err, PluginError::NotFound(_)), "{err:?}");

        for company in [company_a, company_b, company_c] {
            mgr.stop_for_company("acme.good", company)
                .await
                .expect("stop");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 9 section 3.1: boot-seed enumeration spawns every
    /// company holding a config row, each reading its own row at
    /// `initialize`; without a store, enumeration itself fails.
    #[tokio::test]
    async fn start_configured_companies_spawns_seeded_rows() {
        let dir = temp_plugins_dir("configured-companies");
        write_plugin(&dir, "good", manifest("acme.good", true), "normal");
        let store = paperclip_db::Store::connect_memory().await.expect("store");
        let company_a = store
            .create_company("A Co", "ACA")
            .await
            .expect("company A");
        let company_b = store
            .create_company("B Co", "BCB")
            .await
            .expect("company B");
        store
            .set_plugin_config("acme.good", company_a.id, &json!({ "theme": "a" }))
            .await
            .expect("seed A");
        store
            .set_plugin_config("acme.good", company_b.id, &json!({ "theme": "b" }))
            .await
            .expect("seed B");
        let mgr = manager_with_store(&dir, test_cfg(), store);

        mgr.start_configured_companies("acme.good")
            .await
            .expect("seeded start");
        assert_eq!(
            mgr.state_for_company("acme.good", company_a.id).await,
            Some(WorkerState::Running)
        );
        assert_eq!(
            mgr.state_for_company("acme.good", company_b.id).await,
            Some(WorkerState::Running)
        );
        let resp_a = mgr
            .call_api("acme.good", api_request(Some(company_a.id)))
            .await
            .expect("call A");
        assert_eq!(
            resp_a.body["initCompanyId"],
            json!(company_a.id.to_string())
        );
        assert_eq!(resp_a.body["initConfig"], json!({ "theme": "a" }));
        let resp_b = mgr
            .call_api("acme.good", api_request(Some(company_b.id)))
            .await
            .expect("call B");
        assert_eq!(resp_b.body["initConfig"], json!({ "theme": "b" }));
        mgr.stop_for_company("acme.good", company_a.id)
            .await
            .expect("stop A");
        mgr.stop_for_company("acme.good", company_b.id)
            .await
            .expect("stop B");

        // No store: enumeration fails loud (Err), never fake-Ok.
        let storeless = manager(&dir, test_cfg());
        let err = storeless
            .start_configured_companies("acme.good")
            .await
            .expect_err("storeless enumeration must fail");
        assert!(matches!(err, PluginError::WorkerUnavailable(_)), "{err:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Phase 9 section 3.1: discovery feeds the INT boot seed.
    #[tokio::test]
    async fn discovered_plugin_ids_lists_manifests() {
        let dir = temp_plugins_dir("discovered-ids");
        write_plugin(&dir, "one", manifest("acme.one", true), "normal");
        write_plugin(&dir, "two", manifest("acme.two", false), "normal");
        let mgr = manager(&dir, test_cfg());
        let mut ids = mgr.discovered_plugin_ids().await;
        ids.sort();
        assert_eq!(ids, vec!["acme.one".to_owned(), "acme.two".to_owned()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// W3-41 pin: instance capability probe reads only the
    /// in-memory instance record (Running + session + advertised).
    #[tokio::test]
    async fn instance_method_uses_only_a_running_instance() {
        use std::sync::atomic::AtomicI64;
        let manager = PluginManager::new(None);
        let manifest: PluginManifest = serde_json::from_value(json!({
            "id": "acme.probe",
            "apiVersion": 1,
            "entrypoints": { "worker": "worker.py" }
        }))
        .expect("manifest");
        let (tx, mut rx) = mpsc::channel(4);
        let session = Arc::new(Session {
            tx,
            next_id: AtomicI64::new(1),
            pid: None,
            shared: Arc::new(Shared::new()),
        });
        let company_record = WorkerRecord {
            state: WorkerState::Running,
            company_id: Some(uuid::Uuid::new_v4()),
            manifest: manifest.clone(),
            root: PathBuf::from("."),
            worker_path: PathBuf::from("worker.py"),
            supported_methods: vec!["validateConfig".to_owned()],
            session: Some(Arc::clone(&session)),
            crashes: Vec::new(),
            consecutive: 0,
        };
        {
            let mut workers = manager.workers.lock().await;
            workers.insert(
                WorkerKey::company("acme.probe", company_record.company_id.expect("cid")),
                company_record,
            );
        }
        // Company incarnation alone never counts.
        assert!(
            !manager
                .instance_supports_method("acme.probe", "validateConfig")
                .await
        );
        // Stopped instance with session + method advertised: false.
        {
            let mut workers = manager.workers.lock().await;
            workers.insert(
                WorkerKey::instance("acme.probe"),
                WorkerRecord {
                    state: WorkerState::Stopped,
                    company_id: None,
                    manifest: manifest.clone(),
                    root: PathBuf::from("."),
                    worker_path: PathBuf::from("worker.py"),
                    supported_methods: vec!["validateConfig".to_owned()],
                    session: Some(Arc::clone(&session)),
                    crashes: Vec::new(),
                    consecutive: 0,
                },
            );
        }
        assert!(
            !manager
                .instance_supports_method("acme.probe", "validateConfig")
                .await
        );
        // Running but unadvertised: false.
        {
            let mut workers = manager.workers.lock().await;
            if let Some(record) = workers.get_mut(&WorkerKey::instance("acme.probe")) {
                record.state = WorkerState::Running;
                record.supported_methods = vec!["health".to_owned()];
            }
        }
        assert!(
            !manager
                .instance_supports_method("acme.probe", "validateConfig")
                .await
        );
        // Running + session + advertised: true.
        {
            let mut workers = manager.workers.lock().await;
            if let Some(record) = workers.get_mut(&WorkerKey::instance("acme.probe")) {
                record.supported_methods = vec!["validateConfig".to_owned()];
            }
        }
        assert!(
            manager
                .instance_supports_method("acme.probe", "validateConfig")
                .await
        );
        // Probe sent nothing to the worker channel.
        assert!(rx.try_recv().is_err());
    }
}
