//! Paperclip agent execution adapters.
//!
//! Phase 1 ships two pure-config substrates (ARCHITECTURE.md §Execution):
//! [`ProcessAdapter`] (tokio process, piped stdout/stderr streamed as log
//! events, process-group SIGTERM→grace→SIGKILL) and [`HttpAdapter`]
//! (single reqwest request behind an SSRF guard). Every vendor CLI is a
//! Phase-2 `CliAdapter` config over the same process substrate; the
//! [`Registry`] falls back to [`ProcessAdapter`] for those built-in types.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use paperclip_domain::BUILT_IN_ADAPTER_TYPES;
use serde_json::{Map, Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Maximum bytes kept in each of `stdout_tail` / `stderr_tail`.
pub const TAIL_CAP_BYTES: usize = 8 * 1024;

/// Errors returned by adapters.
#[derive(Debug, thiserror::Error)]
pub enum AdapterError {
    #[error("invalid adapter config: {0}")]
    Config(String),
    #[error("adapter spawn failed: {0}")]
    Spawn(String),
    #[error("ssrf blocked: {0}")]
    SsrfBlocked(String),
    #[error("http request failed: {0}")]
    Http(String),
    #[error("probe failed: {0}")]
    Probe(String),
    #[error("cancelled")]
    Cancelled,
}

/// Successful probe result.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOk {
    pub message: String,
    pub details: Value,
}

impl ProbeOk {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            details: json!({}),
        }
    }

    pub fn with_details(message: impl Into<String>, details: Value) -> Self {
        Self {
            message: message.into(),
            details,
        }
    }
}

/// Everything an adapter needs for one execution.
#[derive(Debug, Clone)]
pub struct ExecCtx {
    pub run_id: Uuid,
    pub agent_id: Uuid,
    pub company_id: Uuid,
    /// Adapter-specific JSON config; merged over the adapter's stored
    /// config (per-run fields win) when the adapter was built with one.
    pub config: Value,
    pub cwd: PathBuf,
    pub env: BTreeMap<String, String>,
    /// Execute timeout; a `timeoutSec` in config takes precedence.
    /// `Duration::ZERO` means "no ctx timeout".
    pub timeout: Duration,
    pub prompt: String,
    pub cancellation: CancellationToken,
}

impl ExecCtx {
    pub fn new(
        run_id: Uuid,
        agent_id: Uuid,
        company_id: Uuid,
        config: Value,
        cwd: PathBuf,
    ) -> Self {
        Self {
            run_id,
            agent_id,
            company_id,
            config,
            cwd,
            env: BTreeMap::new(),
            timeout: Duration::ZERO,
            prompt: String::new(),
            cancellation: CancellationToken::new(),
        }
    }

    /// Values that must never appear in log output or result tails:
    /// every ctx env value of at least 4 bytes, longest first so longer
    /// secrets are replaced before their prefixes can match.
    pub fn secret_values(&self) -> Vec<String> {
        let mut secrets: Vec<String> = self
            .env
            .values()
            .filter(|v| v.len() >= 4)
            .cloned()
            .collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets
    }

    /// Effective timeout: config `timeoutSec` beats `ctx.timeout`.
    fn effective_timeout(&self, config_timeout_sec: Option<f64>) -> Option<Duration> {
        if let Some(secs) = config_timeout_sec {
            if secs > 0.0 {
                return Some(Duration::from_secs_f64(secs));
            }
            return None;
        }
        if self.timeout > Duration::ZERO {
            return Some(self.timeout);
        }
        None
    }
}

/// Events streamed out of [`Adapter::execute`] while a run is in flight.
#[derive(Debug, Clone, PartialEq)]
pub enum AdapterEvent {
    Log { stream: &'static str, chunk: String },
    Spawn { pid: u32 },
    Dispatched,
    Meta(Value),
    Usage(Value),
}

/// Terminal result of one execution.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecResult {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub error: Option<String>,
    pub stdout_tail: String,
    pub stderr_tail: String,
}

/// One agent-runtime adapter. `probe` is mandatory; `cancel` defaults to a
/// no-op because cancellation normally flows through the
/// [`ExecCtx::cancellation`] token handed to `execute`.
#[async_trait]
pub trait Adapter: Send + Sync {
    fn type_id(&self) -> &str;

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError>;

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError>;

    async fn cancel(&self) -> Result<(), AdapterError> {
        Ok(())
    }
}

/// Merge per-run ctx config over the adapter's stored config. Non-object
/// or empty configs fall back to the other side wholesale.
fn merged_config(stored: &Value, ctx_config: &Value) -> Value {
    match (stored, ctx_config) {
        (Value::Object(a), Value::Object(b)) if !b.is_empty() => {
            let mut out = a.clone();
            for (k, v) in b {
                out.insert(k.clone(), v.clone());
            }
            Value::Object(out)
        }
        (_, Value::Object(b)) if !b.is_empty() => Value::Object(b.clone()),
        (Value::Object(a), _) => Value::Object(a.clone()),
        _ => json!({}),
    }
}

fn get_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key).and_then(Value::as_str)
}

fn get_secs(obj: &Map<String, Value>, key: &str) -> Option<f64> {
    obj.get(key).and_then(Value::as_f64)
}

fn get_string_map(
    obj: &Map<String, Value>,
    key: &str,
) -> Result<BTreeMap<String, String>, AdapterError> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(m)) => {
            let mut out = BTreeMap::new();
            for (k, v) in m {
                let s = v
                    .as_str()
                    .ok_or_else(|| AdapterError::Config(format!("{key}.{k} must be a string")))?;
                out.insert(k.clone(), s.to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(AdapterError::Config(format!("{key} must be an object"))),
    }
}

fn as_object(config: &Value, what: &str) -> Result<Map<String, Value>, AdapterError> {
    match config {
        Value::Object(m) => Ok(m.clone()),
        Value::Null => Ok(Map::new()),
        _ => Err(AdapterError::Config(format!(
            "{what} config must be a JSON object"
        ))),
    }
}

/// Replace every occurrence of each secret (already filtered to
/// length >= 4, longest first) with `***`.
fn redact_secrets(text: &str, secrets: &[String]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        if out.contains(secret.as_str()) {
            out = out.replace(secret.as_str(), "***");
        }
    }
    out
}

/// Append `chunk` to a tail buffer, keeping only the last
/// [`TAIL_CAP_BYTES`] bytes on a char boundary.
async fn append_tail_async(tail: &Arc<Mutex<String>>, chunk: &str) {
    let mut guard = tail.lock().await;
    guard.push_str(chunk);
    if guard.len() > TAIL_CAP_BYTES {
        let mut cut = guard.len() - TAIL_CAP_BYTES;
        while cut < guard.len() && !guard.is_char_boundary(cut) {
            cut += 1;
        }
        guard.drain(..cut);
    }
}

// ---------------------------------------------------------------------------
// ProcessAdapter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ProcessConfig {
    command: String,
    args: Vec<String>,
    cwd: Option<PathBuf>,
    // NOTE: a config `env` object is intentionally not applied. The
    // child environment is exactly ctx.env plus PATH (review ruling):
    // per-agent env must be folded into ExecCtx.env by the caller.
    timeout_sec: Option<f64>,
    grace_sec: Option<f64>,
}

impl ProcessConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "process")?;
        let command = get_str(&obj, "command").unwrap_or("").trim().to_owned();
        let args: Vec<String> = match obj.get("args") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    out.push(
                        item.as_str()
                            .ok_or_else(|| {
                                AdapterError::Config("args entries must be strings".into())
                            })?
                            .to_owned(),
                    );
                }
                out
            }
            Some(_) => {
                return Err(AdapterError::Config(
                    "args must be an array of strings".into(),
                ));
            }
        };
        Ok(Self {
            command,
            args,
            cwd: get_str(&obj, "cwd").map(PathBuf::from),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            grace_sec: get_secs(&obj, "graceSec"),
        })
    }

    fn grace(&self) -> Duration {
        match self.grace_sec {
            Some(secs) if secs > 0.0 => Duration::from_secs_f64(secs),
            Some(_) => Duration::ZERO,
            None => Duration::from_secs(15),
        }
    }
}

/// Runs a configured command directly (never through a shell): the binary
/// and argv come from config, `command` + `args` only.
#[derive(Debug, Clone)]
pub struct ProcessAdapter {
    type_id: String,
    config: Value,
}

impl ProcessAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        Self::with_type_id("process", config)
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    pub fn with_type_id(type_id: impl Into<String>, config: Value) -> Result<Self, AdapterError> {
        // Validate shape eagerly, but allow an empty config at build time:
        // per-run ctx config may supply the command at execute time.
        let _ = ProcessConfig::parse(&config)?;
        Ok(Self {
            type_id: type_id.into(),
            config,
        })
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<ProcessConfig, AdapterError> {
        let cfg = ProcessConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if cfg.command.is_empty() {
            return Err(AdapterError::Config(
                "process adapter requires a non-empty `command`".into(),
            ));
        }
        Ok(cfg)
    }
}

impl Default for ProcessAdapter {
    fn default() -> Self {
        Self {
            type_id: "process".to_owned(),
            config: json!({}),
        }
    }
}

/// Resolve a binary the way execvp would: literal path if it contains a
/// separator, otherwise search `PATH` from `path_env` (falling back to the
/// process PATH).
fn resolve_binary(command: &str, path_env: Option<&str>) -> Option<PathBuf> {
    let candidate = PathBuf::from(command);
    if command.contains('/') {
        return if candidate.exists() {
            Some(candidate)
        } else {
            None
        };
    }
    let path_var = path_env
        .map(str::to_owned)
        .or_else(|| std::env::var_os("PATH").map(|v| v.to_string_lossy().into_owned()))?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join(command);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

#[cfg(unix)]
fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        3 => "SIGQUIT".into(),
        9 => "SIGKILL".into(),
        15 => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

#[cfg(unix)]
fn status_signal(status: std::process::ExitStatus) -> Option<String> {
    use std::os::unix::process::ExitStatusExt;
    status.signal().map(signal_name)
}

#[cfg(not(unix))]
fn status_signal(_status: std::process::ExitStatus) -> Option<String> {
    None
}

/// Send `SIGTERM`/`SIGKILL` to the child's whole process group (unix,
/// via nix `killpg`), so grandchildren spawned by the command are killed
/// too. The target group is the child's actual pgid; if that were ever
/// our own process group (process-group setup failed), fall back to
/// signalling only the child rather than killing ourselves. Off-unix,
/// signalling only the child is all that is available.
async fn kill_group(child: &mut tokio::process::Child, grace_kill: bool) {
    #[cfg(unix)]
    {
        use nix::sys::signal::{Signal, kill, killpg};
        use nix::unistd::{Pid, getpgid};
        if let Some(pid) = child.id() {
            let sig = if grace_kill {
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
                    let _ = kill(child_pid, sig);
                }
            }
            return;
        }
    }
    #[cfg(not(unix))]
    let _ = grace_kill;
    let _ = child.start_kill();
}

/// TERM the group, wait out the grace period, then KILL the group.
/// Returns the final exit status.
async fn terminate_group(
    child: &mut tokio::process::Child,
    grace: Duration,
) -> std::io::Result<std::process::ExitStatus> {
    kill_group(child, false).await;
    match tokio::time::timeout(grace, child.wait()).await {
        Ok(status) => status,
        Err(_) => {
            kill_group(child, true).await;
            child.wait().await
        }
    }
}

#[async_trait]
impl Adapter for ProcessAdapter {
    fn type_id(&self) -> &str {
        &self.type_id
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let path_env = ctx.env.get("PATH").map(String::as_str);
        match resolve_binary(&cfg.command, path_env) {
            Some(path) => Ok(ProbeOk::with_details(
                format!("command {} found", cfg.command),
                json!({ "command": cfg.command, "path": path.to_string_lossy() }),
            )),
            None => Err(AdapterError::Probe(format!(
                "command {:?} not found on PATH",
                cfg.command
            ))),
        }
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let cfg = self.resolved(ctx)?;

        let cwd = cfg.cwd.clone().unwrap_or_else(|| ctx.cwd.clone());
        let mut cmd = tokio::process::Command::new(&cfg.command);
        cmd.args(&cfg.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        #[cfg(unix)]
        {
            cmd.process_group(0); // pgid == pid, for group kill
        }
        if !cwd.as_os_str().is_empty() {
            cmd.current_dir(&cwd);
        }
        // Environment allowlist: never inherit the server process env.
        // The child gets exactly ctx.env plus PATH (from ctx.env when
        // present, else the server's PATH value itself).
        cmd.env_clear();
        match ctx.env.get("PATH") {
            Some(path) => {
                cmd.env("PATH", path);
            }
            None => {
                if let Ok(path) = std::env::var("PATH") {
                    cmd.env("PATH", path);
                }
            }
        }
        for (k, v) in &ctx.env {
            cmd.env(k, v);
        }
        cmd.env("PAPERCLIP_RUN_ID", ctx.run_id.to_string())
            .env("PAPERCLIP_AGENT_ID", ctx.agent_id.to_string())
            .env("PAPERCLIP_COMPANY_ID", ctx.company_id.to_string());

        let mut child = cmd
            .spawn()
            .map_err(|e| AdapterError::Spawn(format!("failed to spawn {:?}: {e}", cfg.command)))?;

        if let Some(pid) = child.id() {
            let _ = events.send(AdapterEvent::Spawn { pid }).await;
        }

        let stdout_tail = Arc::new(Mutex::new(String::new()));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let secrets = ctx.secret_values();
        let mut readers = Vec::new();
        if let Some(stdout) = child.stdout.take() {
            readers.push(tokio::spawn(stream_reader(
                stdout,
                "stdout",
                events.clone(),
                Arc::clone(&stdout_tail),
                secrets.clone(),
            )));
        }
        if let Some(stderr) = child.stderr.take() {
            readers.push(tokio::spawn(stream_reader(
                stderr,
                "stderr",
                events.clone(),
                Arc::clone(&stderr_tail),
                secrets.clone(),
            )));
        }
        if !ctx.prompt.is_empty()
            && let Some(mut stdin) = child.stdin.take()
        {
            let prompt = ctx.prompt.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(prompt.as_bytes()).await;
                let _ = stdin.flush().await;
            });
        }

        let timeout_dur = ctx.effective_timeout(cfg.timeout_sec);
        let grace = cfg.grace();
        let mut timed_out = false;
        let mut cancelled = false;

        let status_result: std::io::Result<std::process::ExitStatus> = tokio::select! {
            biased;
            res = child.wait() => res,
            _ = tokio::time::sleep(timeout_dur.unwrap_or(Duration::MAX)), if timeout_dur.is_some() => {
                timed_out = true;
                terminate_group(&mut child, grace).await
            }
            _ = ctx.cancellation.cancelled() => {
                cancelled = true;
                terminate_group(&mut child, grace).await
            }
        };

        // Readers end when the pipes close (child + group dead); bound the
        // wait so a detached grandchild holding a pipe cannot hang us.
        for reader in readers {
            let _ = tokio::time::timeout(Duration::from_secs(2), reader).await;
        }

        let status = status_result
            .map_err(|e| AdapterError::Spawn(format!("waiting for child failed: {e}")))?;

        let exit_code = status.code();
        let signal = status_signal(status);
        let error = if timed_out {
            Some(format!("timed out after {}", fmt_duration(timeout_dur)))
        } else if cancelled {
            Some("cancelled".to_owned())
        } else if let Some(code) = exit_code {
            if code == 0 {
                None
            } else {
                Some(format!("exit code {code}"))
            }
        } else if let Some(sig) = &signal {
            Some(format!("terminated by signal {sig}"))
        } else {
            Some("terminated without exit code".to_owned())
        };

        Ok(ExecResult {
            exit_code,
            signal,
            timed_out,
            error,
            stdout_tail: redact_secrets(&stdout_tail.lock().await.clone(), &secrets),
            stderr_tail: redact_secrets(&stderr_tail.lock().await.clone(), &secrets),
        })
    }
}

fn fmt_duration(d: Option<Duration>) -> String {
    match d {
        Some(d) => format!("{d:?}"),
        None => "unknown duration".to_owned(),
    }
}

/// Stream one pipe as `Log` events while accumulating its tail. Chunks
/// are redacted (ctx env secrets) before they reach either sink.
async fn stream_reader<R>(
    mut reader: R,
    stream: &'static str,
    events: mpsc::Sender<AdapterEvent>,
    tail: Arc<Mutex<String>>,
    secrets: Vec<String>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let chunk = redact_secrets(&String::from_utf8_lossy(&buf[..n]), &secrets);
                append_tail_async(&tail, &chunk).await;
                if events
                    .send(AdapterEvent::Log { stream, chunk })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// HttpAdapter
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct HttpConfig {
    url: String,
    method: String,
    headers: BTreeMap<String, String>,
    body_template: Option<Value>,
    timeout_sec: Option<f64>,
    allow_private: bool,
}

impl HttpConfig {
    fn parse(config: &Value) -> Result<Self, AdapterError> {
        let obj = as_object(config, "http")?;
        Ok(Self {
            url: get_str(&obj, "url").unwrap_or("").trim().to_owned(),
            method: get_str(&obj, "method")
                .unwrap_or("POST")
                .trim()
                .to_ascii_uppercase(),
            headers: get_string_map(&obj, "headers")?,
            body_template: obj.get("bodyTemplate").cloned(),
            timeout_sec: get_secs(&obj, "timeoutSec"),
            allow_private: matches!(obj.get("allowPrivate"), Some(Value::Bool(true))),
        })
    }
}

/// Whether an IP must never be contacted without `allowPrivate`:
/// private, loopback, link-local, unspecified, multicast, broadcast, or
/// documentation addresses on either family.
fn ip_is_blocked(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_unspecified()
                || v4.is_multicast()
                || v4.is_broadcast()
                || v4.is_documentation()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
                || v6.is_unique_local()
                // 2001:db8::/32 documentation range (no stable std helper).
                || (v6.segments()[0] == 0x2001 && v6.segments()[1] == 0x0db8)
        }
    }
}

/// SSRF guard, run before any bytes are sent: resolve the URL host and
/// refuse if any resolved address is blocked (IP literals are checked
/// directly, without DNS). Note reqwest resolves again at connect time,
/// so a hostile DNS server could rebind between this check and connect;
/// pinning the resolved address is future hardening, not Phase 1.
async fn guard_url(url: &reqwest::Url, allow_private: bool) -> Result<(), AdapterError> {
    let host = url
        .host_str()
        .ok_or_else(|| AdapterError::Config("http adapter requires a URL with a host".into()))?;
    // Cloud metadata endpoints are refused explicitly and unconditionally
    // (both are link-local; allowPrivate does not reopen them).
    if let Ok(ip) = host.parse::<IpAddr>()
        && matches!(ip, IpAddr::V4(v4) if v4 == std::net::Ipv4Addr::new(169, 254, 254, 254) || v4 == std::net::Ipv4Addr::new(169, 254, 169, 254))
    {
        return Err(AdapterError::SsrfBlocked(format!(
            "host {host} ({ip}) is a cloud metadata address; refused unconditionally"
        )));
    }
    if allow_private {
        return Ok(());
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if ip_is_blocked(ip) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} ({ip}) is a private/loopback/link-local address; set allowPrivate to permit"
            )));
        }
        return Ok(());
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Err(AdapterError::SsrfBlocked(
            "host localhost resolves to a loopback address; set allowPrivate to permit".into(),
        ));
    }
    let port = url
        .port_or_known_default()
        .unwrap_or(if url.scheme() == "https" { 443 } else { 80 });
    let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|e| AdapterError::Http(format!("failed to resolve host {host}: {e}")))?
        .collect();
    for addr in &resolved {
        if ip_is_blocked(addr.ip()) {
            return Err(AdapterError::SsrfBlocked(format!(
                "host {host} resolves to blocked address {}; set allowPrivate to permit",
                addr.ip()
            )));
        }
    }
    Ok(())
}

/// Single-request HTTP adapter: one reqwest call per execution.
#[derive(Debug, Clone)]
pub struct HttpAdapter {
    type_id: String,
    config: Value,
}

impl HttpAdapter {
    pub fn new(config: Value) -> Result<Self, AdapterError> {
        Self::with_type_id("http", config)
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }

    pub fn with_type_id(type_id: impl Into<String>, config: Value) -> Result<Self, AdapterError> {
        let _ = HttpConfig::parse(&config)?;
        Ok(Self {
            type_id: type_id.into(),
            config,
        })
    }

    fn resolved(&self, ctx: &ExecCtx) -> Result<HttpConfig, AdapterError> {
        let cfg = HttpConfig::parse(&merged_config(&self.config, &ctx.config))?;
        if cfg.url.is_empty() {
            return Err(AdapterError::Config(
                "http adapter requires a non-empty `url`".into(),
            ));
        }
        Ok(cfg)
    }
}

impl Default for HttpAdapter {
    fn default() -> Self {
        Self {
            type_id: "http".to_owned(),
            config: json!({}),
        }
    }
}

#[async_trait]
impl Adapter for HttpAdapter {
    fn type_id(&self) -> &str {
        &self.type_id
    }

    async fn probe(&self, ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let url = reqwest::Url::parse(&cfg.url)
            .map_err(|e| AdapterError::Probe(format!("invalid url {:?}: {e}", cfg.url)))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AdapterError::Probe(format!(
                "unsupported url scheme {:?}; expected http or https",
                url.scheme()
            )));
        }
        // Probe validates shape only; it must not contact the host (and
        // therefore does not run the SSRF guard, which execute() always
        // enforces before sending).
        Ok(ProbeOk::with_details(
            format!("http adapter configured for {}", cfg.method),
            json!({ "url": cfg.url, "method": cfg.method }),
        ))
    }

    async fn execute(
        &self,
        ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let cfg = self.resolved(ctx)?;
        let url = reqwest::Url::parse(&cfg.url)
            .map_err(|e| AdapterError::Config(format!("invalid url {:?}: {e}", cfg.url)))?;
        if !matches!(url.scheme(), "http" | "https") {
            return Err(AdapterError::Config(format!(
                "unsupported url scheme {:?}; expected http or https",
                url.scheme()
            )));
        }
        let method = reqwest::Method::from_bytes(cfg.method.as_bytes())
            .map_err(|e| AdapterError::Config(format!("invalid method {:?}: {e}", cfg.method)))?;

        // SSRF guard first: a blocked target is refused before Dispatched
        // and before any connection is attempted.
        guard_url(&url, cfg.allow_private).await?;

        let mut client_builder = reqwest::Client::builder()
            // Redirects could bounce a vetted public URL onto a private
            // target, so never follow them.
            .redirect(reqwest::redirect::Policy::none())
            // Env-configured proxies would resolve and connect on our
            // behalf, bypassing the SSRF guard above; always go direct.
            .no_proxy();
        if let Some(timeout) = ctx.effective_timeout(cfg.timeout_sec) {
            client_builder = client_builder.timeout(timeout);
        }
        let client = client_builder
            .build()
            .map_err(|e| AdapterError::Http(format!("failed to build http client: {e}")))?;

        let injection = json!({
            "runId": ctx.run_id.to_string(),
            "agentId": ctx.agent_id.to_string(),
            "prompt": ctx.prompt,
        });
        let body: Option<Value> = match &cfg.body_template {
            Some(Value::Object(template)) => {
                let mut merged = template.clone();
                for (k, v) in injection.as_object().expect("injection is an object") {
                    merged.insert(k.clone(), v.clone());
                }
                Some(Value::Object(merged))
            }
            Some(Value::Null) | None => {
                if method == reqwest::Method::GET || method == reqwest::Method::HEAD {
                    None
                } else {
                    Some(injection)
                }
            }
            Some(other) => Some(other.clone()),
        };

        let mut request = client.request(method, url.clone());
        for (k, v) in &cfg.headers {
            request = request.header(k, v);
        }
        if let Some(body) = &body {
            request = request.json(body);
        }

        let _ = events.send(AdapterEvent::Dispatched).await;

        let send_fut = request.send();
        let response = tokio::select! {
            biased;
            _ = ctx.cancellation.cancelled() => {
                return Ok(ExecResult {
                    error: Some("cancelled".to_owned()),
                    ..ExecResult::default()
                });
            }
            res = send_fut => res.map_err(|e| AdapterError::Http(format!("request to {url} failed: {e}")))?,
        };
        let status = response.status();
        let status_code = status.as_u16() as i32;
        let _ = events
            .send(AdapterEvent::Meta(json!({
                "status": status_code,
                "url": url.to_string(),
            })))
            .await;

        let stdout_tail = Arc::new(Mutex::new(String::new()));
        let mut stream = response.bytes_stream();
        loop {
            tokio::select! {
                biased;
                _ = ctx.cancellation.cancelled() => {
                    return Ok(ExecResult {
                        exit_code: Some(status_code),
                        error: Some("cancelled".to_owned()),
                        stdout_tail: stdout_tail.lock().await.clone(),
                        ..ExecResult::default()
                    });
                }
                chunk = futures::StreamExt::next(&mut stream) => {
                    match chunk {
                        None => break,
                        Some(Err(e)) => {
                            return Err(AdapterError::Http(format!("reading response body failed: {e}")));
                        }
                        Some(Ok(bytes)) => {
                            let text = redact_secrets(&String::from_utf8_lossy(&bytes), &ctx.secret_values());
                            append_tail_async(&stdout_tail, &text).await;
                            if events.send(AdapterEvent::Log { stream: "stdout", chunk: text }).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }

        Ok(ExecResult {
            exit_code: Some(status_code),
            signal: None,
            timed_out: false,
            error: if status.is_success() {
                None
            } else {
                Some(format!("http status {status_code}"))
            },
            stdout_tail: stdout_tail.lock().await.clone(),
            stderr_tail: String::new(),
        })
    }
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Build a fresh adapter for `type_id` from `config`.
///
/// `process` and `http` map to their concrete adapters. Every other
/// built-in type (`BUILT_IN_ADAPTER_TYPES`, i.e. the vendor CLI types)
/// falls back to a [`ProcessAdapter`] built from the same config — in
/// Phase 2 those configs are exactly the `CliAdapter` equivalents
/// (command, args) over this substrate. Unknown non-built-in types are
/// an error; register a custom adapter for them instead.
pub fn adapter_from_config(type_id: &str, config: Value) -> Result<Arc<dyn Adapter>, AdapterError> {
    match type_id {
        "process" => Ok(Arc::new(ProcessAdapter::new(config)?)),
        "http" => Ok(Arc::new(HttpAdapter::new(config)?)),
        other if BUILT_IN_ADAPTER_TYPES.contains(&other) => {
            tracing::warn!(
                adapter_type = other,
                "built-in CLI adapter type has no Phase-1 concrete adapter; falling back to ProcessAdapter"
            );
            Ok(Arc::new(ProcessAdapter::with_type_id(
                other.to_owned(),
                config,
            )?))
        }
        other => Err(AdapterError::Config(format!(
            "unknown adapter type {other:?}; register an adapter for it or use a built-in type"
        ))),
    }
}

/// Explicitly registered adapters, by type id. Registration wins over the
/// built-in factory in [`Registry::from_config`].
#[derive(Default)]
pub struct Registry {
    adapters: HashMap<String, Arc<dyn Adapter>>,
}

impl Registry {
    /// An empty registry: `from_config` still builds process/http/fallback
    /// adapters from config; only custom types need registration.
    pub fn new() -> Self {
        Self {
            adapters: HashMap::new(),
        }
    }

    pub fn register(&mut self, adapter: Arc<dyn Adapter>) {
        self.adapters.insert(adapter.type_id().to_owned(), adapter);
    }

    pub fn get(&self, type_id: &str) -> Option<Arc<dyn Adapter>> {
        self.adapters.get(type_id).cloned()
    }

    pub fn type_ids(&self) -> Vec<String> {
        self.adapters.keys().cloned().collect()
    }

    /// Resolve an adapter for `type_id`: an explicitly registered adapter
    /// wins; otherwise a fresh one is built from `config` (see
    /// [`adapter_from_config`]).
    pub fn from_config(
        &self,
        type_id: &str,
        config: Value,
    ) -> Result<Arc<dyn Adapter>, AdapterError> {
        if let Some(adapter) = self.adapters.get(type_id) {
            return Ok(Arc::clone(adapter));
        }
        adapter_from_config(type_id, config)
    }
}
