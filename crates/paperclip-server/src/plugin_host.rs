//! Plugin host side (Phase 4 contract section 7).
//!
//! Manifest types, the worker-to-host capability gate, and the
//! bounded host handlers this slice actually implements:
//! `config.get` and `log` (ungated upstream), `state.get`/`state.set`/
//! `state.delete` behind the `plugin.state.read`/`plugin.state.write`
//! capabilities backed by the Phase 5 plugin-state store (no store
//! wired means method-not-implemented behind the gate, never faked),
//! and ungated `entities.upsert`/`entities.list`, plus the bounded
//! in-process events bus (`events.emit`/`events.subscribe` behind
//! the `events.emit`/`events.subscribe` capabilities; Phase 6
//! contract section 6.1 — only plugin-emitted events flow: no
//! core-domain publication, lifecycle inbox, or persistence).
//! `http.fetch` dispatches through a strict-seam fetcher
//! (Phase 8 contract section 6.1): capability `http.outbound`
//! first, then a missing seam stays method-not-implemented
//! (`-32004`), never a fabricated success. Worker-initiated
//! calls are company-bound by spawn incarnation (section 6.2):
//! a bound incarnation's context company is the spawn binding,
//! so the `state.*`/`events.*`/`config.get`/`entities.*`
//! scope checks are live, not self-asserted. Every other
//! worker-to-host method outside the lifecycle read/ack pair
//! is method-not-implemented. The plugin id is bound from the
//! worker session, never from params.
//!
//! Phase 7 S4 (contract section 7): `config.get` resolves
//! per-company config from the call context only — never from
//! params. Worker-initiated calls carry no company (the
//! long-running worker has no trustworthy company source), so
//! they read the global seeded config, byte-unchanged; host-API
//! calls may carry a context company, and then a params
//! `companyId` that disagrees is `UNKNOWN_ERROR`. Capability
//! gates still run first in every gated handler. Handlers
//! return the contract reply
//! envelope `{ok:true, result}` or `{ok:false, error:{code,
//! message}}`; the worker reader wraps it with the request id in
//! JSON-RPC 2.0 form (upstream `protocol.ts`).

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use paperclip_db::NewSecretAccessEvent;

use crate::services::secrets::{SecretProvider, record_secret_access_event};

#[path = "plugin_secrets.rs"]
pub mod plugin_secrets;

/// JSON-RPC server-error code: worker unavailable (upstream
/// `PLUGIN_RPC_ERROR_CODES.WORKER_UNAVAILABLE`).
pub const WORKER_UNAVAILABLE_ERROR: i64 = -32000;
/// JSON-RPC server-error code: capability denied (upstream
/// `PLUGIN_RPC_ERROR_CODES.CAPABILITY_DENIED`).
pub const CAPABILITY_DENIED: i64 = -32001;
/// JSON-RPC server-error code: invocation scope denied (upstream
/// `PLUGIN_RPC_ERROR_CODES.INVOCATION_SCOPE_DENIED`).
pub const INVOCATION_SCOPE_DENIED: i64 = -32005;
/// JSON-RPC server-error code: method not implemented (upstream
/// `PLUGIN_RPC_ERROR_CODES.METHOD_NOT_IMPLEMENTED`).
pub const METHOD_NOT_IMPLEMENTED: i64 = -32004;
/// JSON-RPC server-error code: catch-all (upstream
/// `PLUGIN_RPC_ERROR_CODES.UNKNOWN`).
pub const UNKNOWN_ERROR: i64 = -32099;

/// Capability required for `state.get` (upstream
/// `host-client-factory.ts` method-to-capability map).
pub const STATE_READ_CAPABILITY: &str = "plugin.state.read";
/// Capability required for `state.set`/`state.delete`.
pub const STATE_WRITE_CAPABILITY: &str = "plugin.state.write";
/// Capability required for `events.emit` (upstream
/// `host-client-factory.ts` method-to-capability map).
pub const EVENTS_EMIT_CAPABILITY: &str = "events.emit";
/// Capability required for `events.subscribe`.
pub const EVENTS_SUBSCRIBE_CAPABILITY: &str = "events.subscribe";
/// Capability `http.fetch` will require when built (Phase 6
/// contract section 6.2). The method stays
/// method-not-implemented until the owner SSRF-seam decision.
pub const HTTP_OUTBOUND_CAPABILITY: &str = "http.outbound";
/// Capability `secrets.resolve` requires (Phase 10 S5.2; upstream
/// `plugin-capability-validator.ts` method-to-capability map).
pub const SECRETS_READ_REF_CAPABILITY: &str = "secrets.read-ref";

/// Invocation context for one worker-to-host call (Phase 7
/// contract section 7.1). `plugin_id` is bound from the worker
/// session by the caller, never taken from params.
/// `company_id` is host-sourced only: worker-initiated calls
/// carry their spawn incarnation's bound company (Phase 8
/// section 6.2 — `Some` for a company-bound incarnation,
/// `None` for the instance incarnation) from the
/// `plugin_worker` reader demux, the one production dispatch
/// path, while host-API callers may supply the server actor's
/// company scope. `delivery` is the calling incarnation's
/// stdin-writer sender for `events.subscribe`.
#[derive(Debug, Clone)]
pub struct WorkerHostCallContext {
    pub plugin_id: String,
    pub company_id: Option<uuid::Uuid>,
    pub delivery: Option<tokio::sync::mpsc::Sender<String>>,
}

impl WorkerHostCallContext {
    pub fn new(plugin_id: impl Into<String>, company_id: Option<uuid::Uuid>) -> Self {
        Self {
            plugin_id: plugin_id.into(),
            company_id,
            delivery: None,
        }
    }
}

/// One outbound fetch requested by a worker via `http.fetch`
/// (Phase 8 contract section 6.1): `params {url, init?}` with
/// `init {method?, headers?, body?}`.
#[derive(Debug, Clone)]
pub struct HttpFetchRequest {
    pub url: String,
    pub method: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
}

/// Result of one seam fetch, shaped `{status, statusText,
/// headers, body}` on the wire.
#[derive(Debug, Clone)]
pub struct HttpFetchResult {
    pub status: u16,
    pub status_text: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

/// The `http.fetch` seam (Phase 8 section 6.1). `None` on the
/// host means the method stays loud `-32004` behind its
/// capability gate; production wiring injects
/// [`StrictHttpFetcher`]. Boxed futures keep the trait
/// object-safe without a new dependency.
pub trait HttpFetcher: Send + Sync {
    fn fetch<'a>(
        &'a self,
        req: HttpFetchRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpFetchResult, String>> + Send + 'a>>;
}

/// Production fetcher: owner-strictest SSRF posture (Phase 8
/// section 6.1). http/https only; any non-public resolved
/// address refused (adapters `guard_url` semantics with
/// `allow_private=false` — stricter than upstream filter-to-
/// safe, divergence recorded here); first vetted address
/// pinned via reqwest `resolve` (no DNS TOCTOU); redirects
/// never followed and proxy env ignored; 30s total timeout;
/// 1 MiB streamed body cap (exceeding is a loud error, never
/// truncation); cloud-metadata addresses refused
/// unconditionally by the guard; URL userinfo rejected
/// outright (stricter than upstream, recorded divergence);
/// `allow_private` is hard-false with no plugin opt-in.
/// Explicit non-claim: worker egress otherwise is
/// unsandboxed — this gate is not network isolation.
#[derive(Debug, Default)]
pub struct StrictHttpFetcher;

const FETCH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const FETCH_BODY_CAP: usize = 1024 * 1024;

impl HttpFetcher for StrictHttpFetcher {
    fn fetch<'a>(
        &'a self,
        req: HttpFetchRequest,
    ) -> Pin<Box<dyn Future<Output = Result<HttpFetchResult, String>> + Send + 'a>> {
        Box::pin(async move { strict_fetch(req).await })
    }
}

async fn strict_fetch(req: HttpFetchRequest) -> Result<HttpFetchResult, String> {
    let url = reqwest::Url::parse(&req.url).map_err(|e| format!("invalid url: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(format!(
            "unsupported url scheme {:?}; expected http or https",
            url.scheme()
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("http.fetch rejects URLs with userinfo".to_owned());
    }
    let pinned = paperclip_adapters::guard_url(&url, false)
        .await
        .map_err(|e| e.to_string())?;
    let mut client_builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(FETCH_TIMEOUT);
    if let Some((host, vetted_addr)) = pinned {
        client_builder = client_builder.resolve(&host, vetted_addr);
    }
    let client = client_builder
        .build()
        .map_err(|e| format!("failed to build http client: {e}"))?;
    let method = reqwest::Method::from_bytes(req.method.as_bytes())
        .map_err(|e| format!("invalid method {:?}: {e}", req.method))?;
    let mut request = client.request(method, url);
    for (name, value) in &req.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    if let Some(body) = &req.body {
        request = request.body(body.clone());
    }
    let response = request
        .send()
        .await
        .map_err(|e| format!("http.fetch request failed: {e}"))?;
    let status = response.status();
    let headers: Vec<(String, String)> = response
        .headers()
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_owned(), value.to_owned()))
        })
        .collect();
    let mut body_bytes: Vec<u8> = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = futures::StreamExt::next(&mut stream).await {
        let chunk = chunk.map_err(|e| format!("reading response body failed: {e}"))?;
        if body_bytes.len() + chunk.len() > FETCH_BODY_CAP {
            return Err(format!(
                "http.fetch response body exceeds the {FETCH_BODY_CAP}-byte cap"
            ));
        }
        body_bytes.extend_from_slice(&chunk);
    }
    Ok(HttpFetchResult {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or_default().to_owned(),
        headers,
        body: String::from_utf8_lossy(&body_bytes).into_owned(),
    })
}

/// Bounds for the events bus (Phase 6 contract section 6.1).
const EVENT_NAME_MAX_CHARS: usize = 128;
const EVENT_PATTERN_MAX_CHARS: usize = 128;
const EVENT_PAYLOAD_MAX_BYTES: usize = 64 * 1024;
const MAX_SUBSCRIPTIONS_PER_PLUGIN: usize = 100;

/// The 8 upstream scope kinds (`constants.ts` scope list).
pub const SCOPE_KINDS: [&str; 8] = [
    "instance",
    "company",
    "project",
    "project_workspace",
    "agent",
    "issue",
    "goal",
    "run",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    #[serde(rename = "apiVersion")]
    pub api_version: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
    pub entrypoints: PluginEntrypoints,
    #[serde(default, rename = "apiRoutes")]
    pub api_routes: bool,
    /// Instance config JSON schema (Phase 10 S5.2 manifest widening;
    /// `format: "secret-ref"` paths drive binding extraction).
    #[serde(default, rename = "instanceConfigSchema")]
    pub instance_config_schema: Option<Value>,
    /// Declared tools passthrough (Phase 10 S5.3 bounded registry
    /// slice; execution stays `-32004` loud).
    #[serde(default)]
    pub tools: Vec<Value>,
    /// Declared jobs passthrough (Phase 10 S5.3; scheduling stays
    /// `-32004` loud).
    #[serde(default)]
    pub jobs: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PluginEntrypoints {
    pub worker: String,
    #[serde(default)]
    pub ui: Option<String>,
}

/// One `events.subscribe` registration: event pattern, optional
/// delivery filter, and the subscribing worker incarnation's
/// stdin-writer sender (delivery lines are `onEvent`
/// notifications on that channel).
struct Subscription {
    pattern: String,
    filter: Option<EventFilter>,
    tx: tokio::sync::mpsc::Sender<String>,
}

/// Delivery filter (`passesFilter`): every specified field must
/// match (ANDed). `companyId` compares against the event's
/// company; `projectId`/`agentId` resolve from the payload's
/// string fields, mirroring upstream for plugin-emitted events.
#[derive(Debug, Clone, Default)]
struct EventFilter {
    company_id: Option<String>,
    project_id: Option<String>,
    agent_id: Option<String>,
}

/// Seeded host config plus the manifests workers may call against.
/// Carries the plugin-state store when wired (Phase 5 section 6);
/// without one, state/entity methods stay method-not-implemented
/// behind the capability gate, never fake success. Also carries
/// the in-process events-bus registry (Phase 6 section 6.1).
pub struct PluginHost {
    config: Value,
    manifests: Mutex<HashMap<String, PluginManifest>>,
    store: Option<paperclip_db::Store>,
    fetcher: Option<Arc<dyn HttpFetcher>>,
    subscriptions: Mutex<HashMap<String, Vec<Subscription>>>,
    /// `secrets.resolve` decrypt seam (Phase 10 S5.2). `None`
    /// keeps the method loud `-32004` behind its capability gate.
    secrets: Option<Arc<dyn SecretProvider>>,
    /// Sliding-window resolve attempts per `(company, plugin)`
    /// (30/60s; Phase 10 S5.2 step 5).
    secret_rate: Mutex<HashMap<(uuid::Uuid, String), VecDeque<Instant>>>,
}

impl PluginHost {
    /// Store clone for host-adjacent subsystems (W3-39 job
    /// declaration sync at worker start).
    pub fn store(&self) -> Option<paperclip_db::Store> {
        self.store.clone()
    }

    pub fn new(config: Value) -> Self {
        Self::with_store(config, None)
    }

    pub fn with_store(config: Value, store: Option<paperclip_db::Store>) -> Self {
        Self::with_fetcher(config, store, None)
    }

    /// Host with an explicit `http.fetch` seam (Phase 8 section
    /// 6.1). `None` keeps `http.fetch` loud `-32004` behind the
    /// capability gate; production wiring passes
    /// [`StrictHttpFetcher`].
    pub fn with_fetcher(
        config: Value,
        store: Option<paperclip_db::Store>,
        fetcher: Option<Arc<dyn HttpFetcher>>,
    ) -> Self {
        Self::with_secrets(config, store, fetcher, None)
    }

    /// Host with an explicit `secrets.resolve` provider seam
    /// (Phase 10 S5.2). `None` keeps `secrets.resolve` loud
    /// `-32004` behind its capability gate (step 6); production
    /// wiring passes `services::secrets::global_provider`.
    pub fn with_secrets(
        config: Value,
        store: Option<paperclip_db::Store>,
        fetcher: Option<Arc<dyn HttpFetcher>>,
        secrets: Option<Arc<dyn SecretProvider>>,
    ) -> Self {
        Self {
            config,
            manifests: Mutex::new(HashMap::new()),
            store,
            fetcher,
            subscriptions: Mutex::new(HashMap::new()),
            secrets,
            secret_rate: Mutex::new(HashMap::new()),
        }
    }

    /// The seeded config value handed to workers at `initialize`
    /// and returned by `config.get`.
    pub fn config_value(&self) -> Value {
        self.config.clone()
    }

    /// Config for one spawn incarnation's `initialize` (Phase 8
    /// section 6.2): the `None` (instance) incarnation keeps the
    /// seeded global config; a company-bound incarnation gets
    /// its per-company row, or the `{}` bootstrap when no row
    /// exists (never another company's row, never the seeded
    /// global).
    pub async fn config_value_for(&self, plugin_id: &str, company_id: Option<uuid::Uuid>) -> Value {
        let Some(company_id) = company_id else {
            return self.config.clone();
        };
        let Some(store) = self.store.as_ref() else {
            return json!({});
        };
        match store.get_plugin_config(plugin_id, company_id).await {
            Ok(Some(value)) => value,
            _ => json!({}),
        }
    }

    /// Record a discovered manifest so capability checks for its
    /// worker-to-host calls can see its declared capabilities.
    pub fn register(&self, manifest: PluginManifest) {
        self.manifests
            .lock()
            .expect("manifest lock poisoned")
            .insert(manifest.id.clone(), manifest);
    }

    /// Capability gate (upstream `METHOD_CAPABILITY_MAP`): a method
    /// maps to the capability it requires, or `None` when ungated.
    /// Unknown methods require a capability no manifest carries, so
    /// they are never allowed.
    pub fn allows(&self, manifest: &PluginManifest, method: &str) -> bool {
        match required_capability(method) {
            None => is_known_ungated(method),
            Some(capability) => manifest.capabilities.iter().any(|c| c == capability),
        }
    }

    /// Worker-to-host request dispatch. Always answers with a real
    /// reply envelope; a denied or unimplemented method is an error
    /// reply, never a fabricated success payload. Delegates with
    /// the instance context (no company, no delivery channel), so
    /// `events.subscribe` here answers `UNKNOWN_ERROR` (no
    /// delivery channel) and `config.get` reads the global seeded
    /// config.
    pub async fn handle_request(&self, plugin_id: &str, method: &str, params: Value) -> Value {
        self.handle_request_with_ctx(WorkerHostCallContext::new(plugin_id, None), method, params)
            .await
    }

    /// Dispatch like [`Self::handle_request`], carrying the
    /// calling worker incarnation's stdin-writer sender so
    /// `events.subscribe` can register `onEvent` delivery on it.
    /// `plugin_id` is bound from the worker session by the
    /// caller, never taken from `params`.
    pub async fn handle_request_with_delivery(
        &self,
        plugin_id: &str,
        method: &str,
        params: Value,
        delivery: Option<tokio::sync::mpsc::Sender<String>>,
    ) -> Value {
        let mut ctx = WorkerHostCallContext::new(plugin_id, None);
        ctx.delivery = delivery;
        self.handle_request_with_ctx(ctx, method, params).await
    }

    /// Dispatch under an explicit [`WorkerHostCallContext`]
    /// (Phase 7 S4). The context's plugin id is authoritative;
    /// gated handlers check their capability before any
    /// context-company rule applies.
    pub async fn handle_request_with_ctx(
        &self,
        ctx: WorkerHostCallContext,
        method: &str,
        params: Value,
    ) -> Value {
        let WorkerHostCallContext {
            plugin_id,
            company_id,
            delivery,
        } = ctx;
        let plugin_id = plugin_id.as_str();
        match method {
            "config.get" => self.handle_config_get(plugin_id, company_id, &params).await,
            "log" => {
                let message = log_message_text(params.get("message"));
                let truncated = truncate_log_text(&message, 10_000);
                let level = params
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or("info");
                match level {
                    "error" => tracing::error!(plugin = %plugin_id, "{truncated}"),
                    "warn" => tracing::warn!(plugin = %plugin_id, "{truncated}"),
                    "debug" => tracing::debug!(plugin = %plugin_id, "{truncated}"),
                    _ => tracing::info!(plugin = %plugin_id, "{truncated}"),
                }
                // W3-39 Q11: also persist to plugin_logs (TS
                // buffered flush; direct insert here — recorded
                // divergence). Insert failure warns, never fails
                // the call (TS flush swallows).
                self.persist_plugin_log(
                    plugin_id,
                    company_id,
                    level,
                    &truncated,
                    params.get("meta"),
                )
                .await;
                ok_envelope(Value::Null)
            }
            "state.get" | "state.set" | "state.delete" => {
                self.handle_state(plugin_id, company_id, method, &params)
                    .await
            }
            "entities.upsert" | "entities.list" => {
                self.handle_entities(plugin_id, company_id, method, &params)
                    .await
            }
            "events.emit" => self.handle_events_emit(plugin_id, company_id, &params),
            "events.subscribe" => {
                self.handle_events_subscribe(plugin_id, company_id, &params, delivery)
            }
            "http.fetch" => self.handle_http_fetch(plugin_id, &params).await,
            "secrets.resolve" => {
                self.handle_secrets_resolve(plugin_id, company_id, &params)
                    .await
            }
            "events.listLifecycle" | "events.acknowledgeLifecycle" => {
                self.handle_lifecycle(plugin_id, company_id, method, &params)
                    .await
            }
            other => err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!("worker-to-host method {other} is not implemented in this slice"),
            ),
        }
    }

    /// `config.get` (ungated, Phase 7 S4 / Phase 8 section 6.2):
    /// keys off the call context ONLY, never params. Context
    /// company `Some` (a company-bound incarnation) reads that
    /// company's row, with the `{}` bootstrap when no row
    /// exists — the global seeded fallback applies only to the
    /// `None` incarnation; a params `companyId` that disagrees
    /// with the context is `UNKNOWN_ERROR`. Context `None`
    /// reads the global seeded config exactly as before — a
    /// params `companyId` never falls through to a per-company
    /// row.
    /// W3-39 Q11: persist one worker log line to
    /// `plugin_logs` when the host carries a store and the
    /// plugin resolves to a registry row. Company comes from
    /// the bound call context (TS host-injected companyId).
    async fn persist_plugin_log(
        &self,
        plugin_id: &str,
        company_id: Option<uuid::Uuid>,
        level: &str,
        message: &str,
        meta: Option<&Value>,
    ) {
        let Some(store) = &self.store else {
            return;
        };
        let row = match store.resolve_plugin(plugin_id).await {
            Ok(row) => row,
            Err(err) => {
                tracing::warn!(plugin = %plugin_id, error = %err, "plugin log persist resolve failed");
                return;
            }
        };
        let Some(row) = row else {
            return;
        };
        let meta_json = sanitise_log_meta(meta).map(|value| value.to_string());
        if let Err(err) = store
            .insert_plugin_log(row.id, company_id, level, message, meta_json.as_deref())
            .await
        {
            tracing::warn!(plugin = %plugin_id, error = %err, "plugin log persist failed");
        }
    }

    async fn handle_config_get(
        &self,
        plugin_id: &str,
        company_id: Option<uuid::Uuid>,
        params: &Value,
    ) -> Value {
        let Some(company_id) = company_id else {
            return ok_envelope(self.config.clone());
        };
        if params_company_mismatch(params, company_id) {
            // W3-37 Q10: TS factory scope gate answers -32005.
            return err_envelope(INVOCATION_SCOPE_DENIED, "company context is required");
        }
        let Some(store) = self.store.as_ref() else {
            return ok_envelope(json!({}));
        };
        match store.get_plugin_config(plugin_id, company_id).await {
            Ok(Some(value)) => ok_envelope(value),
            Ok(None) => ok_envelope(json!({})),
            Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
        }
    }

    /// `http.fetch` (Phase 8 section 6.1): capability gate
    /// FIRST (`http.outbound`), then the seam. No fetcher
    /// injected means loud `METHOD_NOT_IMPLEMENTED` — never a
    /// fabricated response. Wire shape: params `{url, init?}`,
    /// result `{status, statusText, headers, body}`.
    async fn handle_http_fetch(&self, plugin_id: &str, params: &Value) -> Value {
        if !self.capability_allowed(plugin_id, HTTP_OUTBOUND_CAPABILITY) {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("http.fetch requires capability {HTTP_OUTBOUND_CAPABILITY}"),
            );
        }
        let Some(fetcher) = self.fetcher.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                "http.fetch is not implemented in this slice (no http fetcher configured)",
            );
        };
        let url = match params.get("url").and_then(Value::as_str) {
            Some(text) if !text.is_empty() => text.to_owned(),
            _ => {
                return err_envelope(UNKNOWN_ERROR, "http.fetch requires a non-empty url string");
            }
        };
        let init = params.get("init").filter(|v| !v.is_null());
        let method = match init.and_then(|v| v.get("method")) {
            None | Some(Value::Null) => "GET".to_owned(),
            Some(Value::String(text)) if !text.is_empty() => text.to_owned(),
            Some(_) => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "http.fetch init.method must be a non-empty string",
                );
            }
        };
        let headers = match init.and_then(|v| v.get("headers")) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Object(map)) => map
                .iter()
                .map(|(name, value)| {
                    let text = value
                        .as_str()
                        .map(str::to_owned)
                        .unwrap_or_else(|| value.to_string());
                    (name.clone(), text)
                })
                .collect(),
            Some(_) => {
                return err_envelope(UNKNOWN_ERROR, "http.fetch init.headers must be an object");
            }
        };
        let body = match init.and_then(|v| v.get("body")) {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(other) => Some(other.to_string()),
        };
        match fetcher
            .fetch(HttpFetchRequest {
                url,
                method,
                headers,
                body,
            })
            .await
        {
            Ok(result) => ok_envelope(json!({
                "status": result.status,
                "statusText": result.status_text,
                "headers": result.headers
                    .iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect::<Vec<Value>>(),
                "body": result.body,
            })),
            Err(message) => err_envelope(UNKNOWN_ERROR, message),
        }
    }

    /// `secrets.resolve` (Phase 10 S5.2, handler order pinned):
    /// capability `secrets.read-ref` first, then bound-company
    /// required, params-company match, well-formed `secretRef`,
    /// 30/60s sliding limiter per `(company, plugin)`, provider
    /// seam (`-32004` when absent), exactly-one binding at the
    /// requested version selector (else loud `binding_missing` /
    /// `binding_ambiguous`), company-scoped secret load with the
    /// latest-only version deviation loud, AAD decrypt. Success
    /// audits ids only — never the value — and returns the bare
    /// plaintext string.
    async fn handle_secrets_resolve(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        params: &Value,
    ) -> Value {
        // 1. Capability first (also for the instance incarnation).
        if !self.capability_allowed(plugin_id, SECRETS_READ_REF_CAPABILITY) {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("secrets.resolve requires capability {SECRETS_READ_REF_CAPABILITY}"),
            );
        }
        // 2. Bound company required (lifecycle precedent).
        let Some(company_id) = ctx_company_id else {
            return err_envelope(
                UNKNOWN_ERROR,
                "secrets.resolve requires a company-bound incarnation",
            );
        };
        // 3. Params company must match the context company.
        if params_company_mismatch(params, company_id) {
            return err_envelope(
                UNKNOWN_ERROR,
                "params companyId does not match the call context company",
            );
        }
        // 4. `secretRef` must be a binding object (string refs are
        // invalid upstream: `InvalidSecretRefError`).
        let secret_ref_value = params.get("secretRef");
        let binding = match secret_ref_value {
            Some(value) if !value.is_string() => plugin_secrets::parse_secret_ref_binding(value),
            _ => None,
        };
        let Some(binding) = binding else {
            let rendered = match secret_ref_value {
                Some(Value::String(text)) => {
                    if text.trim().is_empty() {
                        "<empty>".to_owned()
                    } else {
                        text.trim().to_owned()
                    }
                }
                Some(other) => other.to_string(),
                None => "<empty>".to_owned(),
            };
            return err_envelope(
                UNKNOWN_ERROR,
                format!(
                    "Invalid secret reference for plugin: {rendered}. \
                     Use {{ type: \"secret_ref\", secretId, version? }}"
                ),
            );
        };
        let config_path = match params.get("configPath") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) => Some(text.clone()),
            Some(_) => {
                return err_envelope(UNKNOWN_ERROR, "secrets.resolve configPath must be a string");
            }
        };
        // 5. Rate limit (30 attempts / 60s per (company, plugin)).
        if !self.check_secret_rate_limit(company_id, plugin_id) {
            return err_envelope(UNKNOWN_ERROR, "Rate limit exceeded for secret resolution");
        }
        // 6. Provider seam, then store (loud `-32004`, never faked).
        let Some(provider) = self.secrets.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                "secrets.resolve is not implemented in this slice (no secret provider configured)",
            );
        };
        let Some(store) = self.store.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                "secrets.resolve is not implemented in this slice (no plugin store configured)",
            );
        };
        // 7. Exactly one binding at the requested version selector.
        let rows = match store
            .list_plugin_secret_bindings(
                company_id,
                plugin_id,
                binding.secret_id,
                config_path.as_deref(),
            )
            .await
        {
            Ok(rows) => rows,
            Err(err) => return err_envelope(UNKNOWN_ERROR, err.to_string()),
        };
        let requested = binding.version.render();
        let matching: Vec<&Value> = rows
            .iter()
            .filter(|row| binding_version_selector(row) == requested.as_str())
            .collect();
        if matching.is_empty() {
            return err_envelope(
                UNKNOWN_ERROR,
                match &config_path {
                    Some(path) => format!(
                        "binding_missing: Secret is not bound to plugin:{plugin_id} at {path}"
                    ),
                    None => {
                        format!("binding_missing: Secret is not bound to plugin:{plugin_id}")
                    }
                },
            );
        }
        if matching.len() > 1 {
            return err_envelope(
                UNKNOWN_ERROR,
                "binding_ambiguous: Plugin secret reference is ambiguous; \
                 pass configPath when resolving this secret",
            );
        }
        let bound_config_path = matching[0]
            .get("configPath")
            .or_else(|| matching[0].get("config_path"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(config_path.clone())
            .unwrap_or_default();
        // 8. Secret load: same company, company scope, version pin.
        let secret = match store.get_secret(binding.secret_id).await {
            Ok(Some(secret)) => secret,
            Ok(None) => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    format!("secret {} not found", binding.secret_id),
                );
            }
            Err(err) => return err_envelope(UNKNOWN_ERROR, err.to_string()),
        };
        if secret.company_id != company_id {
            return err_envelope(
                UNKNOWN_ERROR,
                format!("secret {} belongs to another company", binding.secret_id),
            );
        }
        if secret.scope != "company" {
            return err_envelope(
                UNKNOWN_ERROR,
                format!(
                    "secret {} is not a company-scoped secret",
                    binding.secret_id
                ),
            );
        }
        if let plugin_secrets::VersionSelector::Number(requested_version) = binding.version
            && requested_version != secret.version
        {
            return err_envelope(
                UNKNOWN_ERROR,
                format!(
                    "secret version {requested_version} is not available: \
                     only latest version {} is stored (version history deferred)",
                    secret.version
                ),
            );
        }
        // 9. Decrypt under company AAD; audit ids only, never value.
        // Phase 16 X2 pin 4c: record the matching best-effort
        // access event beside the decrypt (success, or
        // `provider_error` failure) — every refusal above this
        // point (binding missing/ambiguous, version, scope)
        // records nothing, and the replies never change.
        let mut event = NewSecretAccessEvent {
            company_id,
            secret_id: Some(secret.id),
            user_secret_definition_id: secret.user_secret_definition_id.clone(),
            secret_scope: secret.scope.clone(),
            version: Some(secret.version),
            provider: secret.provider.clone(),
            responsible_user_id: None,
            credential_owner_user_id: secret.owner_user_id.clone(),
            credential_subject_type: (secret.scope == "user").then(|| "user".to_owned()),
            credential_subject_id: None,
            actor_type: "plugin".to_owned(),
            actor_id: Some(plugin_id.to_owned()),
            consumer_type: "plugin_worker".to_owned(),
            consumer_id: plugin_id.to_owned(),
            config_path: Some(bound_config_path.clone()),
            issue_id: None,
            heartbeat_run_id: None,
            plugin_id: Some(plugin_id.to_owned()),
            outcome: "success".to_owned(),
            error_code: None,
        };
        match provider.decrypt(&company_id.to_string(), &secret.ciphertext) {
            Ok(plaintext) => {
                tracing::info!(
                    plugin = %plugin_id,
                    company = %company_id,
                    secret_id = %binding.secret_id,
                    config_path = %bound_config_path,
                    "plugin secret resolved"
                );
                record_secret_access_event(store, event).await;
                ok_envelope(json!(plaintext))
            }
            Err(err) => {
                event.outcome = "failure".to_owned();
                event.error_code = Some("provider_error".to_owned());
                record_secret_access_event(store, event).await;
                err_envelope(UNKNOWN_ERROR, err.to_string())
            }
        }
    }

    /// Sliding-window limiter step (Phase 10 S5.2 step 5): prune
    /// the touched key to the trailing 60s, refuse at 30, else
    /// record the attempt. Clear-all past 4096 keys bounds memory.
    fn check_secret_rate_limit(&self, company_id: uuid::Uuid, plugin_id: &str) -> bool {
        const MAX_ATTEMPTS: usize = 30;
        const WINDOW: Duration = Duration::from_secs(60);
        const MAX_KEYS: usize = 4096;
        let now = Instant::now();
        let cutoff = now.checked_sub(WINDOW).unwrap_or(now);
        let mut rate = self.secret_rate.lock().expect("secret rate lock poisoned");
        if rate.len() > MAX_KEYS {
            rate.clear();
        }
        let attempts = rate.entry((company_id, plugin_id.to_owned())).or_default();
        while attempts.front().is_some_and(|t| *t <= cutoff) {
            attempts.pop_front();
        }
        if attempts.len() >= MAX_ATTEMPTS {
            return false;
        }
        attempts.push_back(now);
        true
    }

    /// `events.listLifecycle` / `events.acknowledgeLifecycle`
    /// (Phase 8 section 6.5): capability `events.subscribe`
    /// first, then the bound-company context — the `None`
    /// incarnation has no lifecycle scope and is refused. The
    /// inbox producer (core-domain publication) is deferred,
    /// so an empty inbox honestly returns `[]`; acknowledging
    /// an unknown id is a loud `UNKNOWN_ERROR`, never a fake
    /// ack.
    async fn handle_lifecycle(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        method: &str,
        params: &Value,
    ) -> Value {
        if !self.capability_allowed(plugin_id, EVENTS_SUBSCRIBE_CAPABILITY) {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("{method} requires capability {EVENTS_SUBSCRIBE_CAPABILITY}"),
            );
        }
        let Some(company_id) = ctx_company_id else {
            return err_envelope(
                UNKNOWN_ERROR,
                format!("{method} requires a company-bound incarnation"),
            );
        };
        let Some(store) = self.store.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!("{method} is not implemented in this slice (no plugin store configured)"),
            );
        };
        if method == "events.listLifecycle" {
            return match store.list_plugin_lifecycle(plugin_id, company_id).await {
                Ok(rows) => ok_envelope(Value::Array(rows)),
                Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
            };
        }
        let inbox_id = match params
            .get("inboxId")
            .and_then(Value::as_str)
            .and_then(|text| text.parse::<uuid::Uuid>().ok())
        {
            Some(id) => id,
            None => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "events.acknowledgeLifecycle requires a valid inboxId",
                );
            }
        };
        match store
            .acknowledge_plugin_lifecycle(plugin_id, company_id, inbox_id)
            .await
        {
            Ok(true) => ok_envelope(json!({ "acknowledged": true })),
            Ok(false) => err_envelope(
                UNKNOWN_ERROR,
                format!("unknown lifecycle inbox id {inbox_id} for this plugin and company"),
            ),
            Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
        }
    }

    /// Per-company config row read via Lane D's pinned store op
    /// (migration 0013).
    pub async fn get_plugin_config(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
    ) -> Result<Option<Value>, String> {
        let Some(store) = self.store.as_ref() else {
            return Err("no plugin config store configured".to_owned());
        };
        store
            .get_plugin_config(plugin_id, company_id)
            .await
            .map_err(|err| err.to_string())
    }

    /// Companies holding a persisted config row for one plugin
    /// (Phase 9 section 3.1 boot-seed enumeration) via the pinned
    /// store op; the manager spawns each returned company.
    pub async fn list_plugin_config_companies(
        &self,
        plugin_id: &str,
    ) -> Result<Vec<uuid::Uuid>, String> {
        let Some(store) = self.store.as_ref() else {
            return Err("no plugin config store configured".to_owned());
        };
        store
            .list_plugin_config_companies(plugin_id)
            .await
            .map_err(|err| err.to_string())
    }

    /// Per-company config upsert (board write path, Phase 7 S4)
    /// via Lane D's pinned store op: inserts or replaces the row
    /// and bumps `updated_at`.
    pub async fn set_plugin_config(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
        config: &Value,
    ) -> Result<(), String> {
        let Some(store) = self.store.as_ref() else {
            return Err("no plugin config store configured".to_owned());
        };
        store
            .set_plugin_config(plugin_id, company_id, config)
            .await
            .map_err(|err| err.to_string())
    }

    /// Atomic config-plus-bindings write (Phase 10 S5.2 PUT path):
    /// replaces the company's plugin bindings with `refs` and
    /// upserts the config row in one store transaction.
    pub async fn sync_and_set_plugin_config(
        &self,
        plugin_id: &str,
        company_id: uuid::Uuid,
        config: &Value,
        refs: &[Value],
    ) -> Result<(), String> {
        let Some(store) = self.store.as_ref() else {
            return Err("no plugin config store configured".to_owned());
        };
        store
            .sync_and_set_plugin_config(plugin_id, company_id, config, refs)
            .await
            .map_err(|err| err.to_string())
    }

    fn is_registered(&self, plugin_id: &str) -> bool {
        self.manifests
            .lock()
            .expect("manifest lock poisoned")
            .contains_key(plugin_id)
    }

    async fn handle_state(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        method: &str,
        params: &Value,
    ) -> Value {
        let capability = required_capability(method).unwrap_or_default();
        let allowed = self
            .manifests
            .lock()
            .expect("manifest lock poisoned")
            .get(plugin_id)
            .map(|manifest| manifest.capabilities.iter().any(|c| c == capability))
            .unwrap_or(false);
        if !allowed {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("{method} requires capability {capability}"),
            );
        }
        let Some(store) = self.store.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!(
                    "{method} is not implemented in this slice (no plugin state store configured)"
                ),
            );
        };
        let scope_kind = match required_scope_kind(params) {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        let scope_id = match optional_string_param(params, "scopeId") {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        // Spawn-per-company binding (Phase 8 section 6.2): a
        // bound incarnation may only touch its own company
        // scope. The `None` incarnation keeps the prior
        // self-asserted scope behavior.
        if let Some(bound) = ctx_company_id {
            let bound_text = bound.to_string();
            if scope_kind != "company" || scope_id.as_deref() != Some(bound_text.as_str()) {
                return err_envelope(
                    UNKNOWN_ERROR,
                    format!(
                        "{method} from a company-bound incarnation requires \
                         scopeKind=company with its own scopeId"
                    ),
                );
            }
        }
        let namespace = match namespace_param(params) {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        let state_key = match params.get("stateKey").and_then(Value::as_str) {
            Some(key) if !key.is_empty() => key.to_owned(),
            _ => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    format!("{method} requires a non-empty stateKey"),
                );
            }
        };
        match method {
            "state.get" => match store
                .get_plugin_state(
                    plugin_id,
                    &scope_kind,
                    scope_id.as_deref(),
                    &namespace,
                    &state_key,
                )
                .await
            {
                Ok(value) => ok_envelope(value.unwrap_or(Value::Null)),
                Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
            },
            "state.set" => {
                let Some(value) = params.get("value") else {
                    return err_envelope(UNKNOWN_ERROR, "state.set requires value");
                };
                if !self.is_registered(plugin_id) {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        format!("plugin {plugin_id} is not registered"),
                    );
                }
                match store
                    .set_plugin_state(
                        plugin_id,
                        &scope_kind,
                        scope_id.as_deref(),
                        &namespace,
                        &state_key,
                        value,
                    )
                    .await
                {
                    Ok(()) => ok_envelope(Value::Null),
                    Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
                }
            }
            _ => match store
                .delete_plugin_state(
                    plugin_id,
                    &scope_kind,
                    scope_id.as_deref(),
                    &namespace,
                    &state_key,
                )
                .await
            {
                Ok(()) => ok_envelope(Value::Null),
                Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
            },
        }
    }

    async fn handle_entities(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        method: &str,
        params: &Value,
    ) -> Value {
        let Some(store) = self.store.as_ref() else {
            return err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!(
                    "{method} is not implemented in this slice (no plugin state store configured)"
                ),
            );
        };
        if method == "entities.upsert" {
            let entity_type = match params.get("entityType").and_then(Value::as_str) {
                Some(value) if !value.is_empty() => value.to_owned(),
                _ => {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        "entities.upsert requires a non-empty entityType",
                    );
                }
            };
            let scope_kind = match required_scope_kind(params) {
                Ok(value) => value,
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            let data = match params.get("data") {
                Some(value @ Value::Object(_)) => value.clone(),
                _ => {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        "entities.upsert requires data to be a JSON object",
                    );
                }
            };
            let scope_id = match optional_string_param(params, "scopeId") {
                Ok(value) => value,
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            let external_id = match optional_string_param(params, "externalId") {
                Ok(value) => value,
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            let title = match optional_string_param(params, "title") {
                Ok(value) => value,
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            let status = match optional_string_param(params, "status") {
                Ok(value) => value,
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            let company_id = match optional_string_param(params, "companyId") {
                Ok(None) => None,
                Ok(Some(text)) => match text.parse::<uuid::Uuid>() {
                    Ok(id) => Some(id),
                    Err(_) => {
                        return err_envelope(UNKNOWN_ERROR, "companyId is not a valid id");
                    }
                },
                Err(message) => return err_envelope(UNKNOWN_ERROR, message),
            };
            // Ungated method: with a context company, a params
            // companyId that disagrees is refused (Phase 7 S4
            // handler rule). Absent params on a company-bound
            // incarnation are stamped with the bound company
            // (Phase 8 section 6.2), never left company-less
            // for the instance incarnation to read.
            if let Some(expected) = ctx_company_id
                && company_id.is_some_and(|actual| actual != expected)
            {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "params companyId does not match the call context company",
                );
            }
            let company_id = company_id.or(ctx_company_id);
            return match store
                .upsert_plugin_entity(
                    plugin_id,
                    company_id,
                    &entity_type,
                    &scope_kind,
                    scope_id.as_deref(),
                    external_id.as_deref(),
                    title.as_deref(),
                    status.as_deref(),
                    &data,
                )
                .await
            {
                Ok(row) => ok_envelope(entity_record(&row)),
                Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
            };
        }
        let scope_kind = match optional_string_param(params, "scopeKind") {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        let scope_id = match optional_string_param(params, "scopeId") {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        let entity_type = match optional_string_param(params, "entityType") {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        let external_id = match optional_string_param(params, "externalId") {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        if let Some(expected) = ctx_company_id
            && params_company_mismatch(params, expected)
        {
            return err_envelope(
                UNKNOWN_ERROR,
                "params companyId does not match the call context company",
            );
        }
        let limit = params
            .get("limit")
            .and_then(Value::as_i64)
            .unwrap_or(100)
            .clamp(0, 1000);
        let offset = params
            .get("offset")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        // Company enforcement (Phase 8 section 6.4): the
        // context company is the filter — a bound incarnation
        // passes `Some(bound)` and reads only its own company's
        // rows; the `None` incarnation passes `None` and reads
        // instance rows only, never another company's rows.
        match store
            .list_plugin_entities(
                plugin_id,
                ctx_company_id,
                scope_kind.as_deref(),
                scope_id.as_deref(),
                entity_type.as_deref(),
                external_id.as_deref(),
                limit,
                offset,
            )
            .await
        {
            Ok(rows) => ok_envelope(Value::Array(rows.iter().map(entity_record).collect())),
            Err(err) => err_envelope(UNKNOWN_ERROR, err.to_string()),
        }
    }

    fn capability_allowed(&self, plugin_id: &str, capability: &str) -> bool {
        self.manifests
            .lock()
            .expect("manifest lock poisoned")
            .get(plugin_id)
            .map(|manifest| manifest.capabilities.iter().any(|c| c == capability))
            .unwrap_or(false)
    }

    /// Drop every subscription registered for `plugin_id` (worker
    /// stop; reader EOF uses the sender-scoped variant so a stale
    /// incarnation cannot clear its successor's subscriptions).
    pub fn clear_subscriptions(&self, plugin_id: &str) {
        self.subscriptions
            .lock()
            .expect("subscription lock poisoned")
            .remove(plugin_id);
    }

    /// Drop only subscriptions registered on `tx`'s channel.
    pub fn clear_subscriptions_for_sender(
        &self,
        plugin_id: &str,
        tx: &tokio::sync::mpsc::Sender<String>,
    ) {
        let mut subscriptions = self
            .subscriptions
            .lock()
            .expect("subscription lock poisoned");
        if let Some(subs) = subscriptions.get_mut(plugin_id) {
            subs.retain(|sub| !sub.tx.same_channel(tx));
            if subs.is_empty() {
                subscriptions.remove(plugin_id);
            }
        }
    }

    fn handle_events_subscribe(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        params: &Value,
        delivery: Option<tokio::sync::mpsc::Sender<String>>,
    ) -> Value {
        if !self.capability_allowed(plugin_id, EVENTS_SUBSCRIBE_CAPABILITY) {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("events.subscribe requires capability {EVENTS_SUBSCRIBE_CAPABILITY}"),
            );
        }
        let Some(tx) = delivery else {
            return err_envelope(UNKNOWN_ERROR, "events.subscribe: no delivery channel");
        };
        let pattern = match params.get("eventPattern").and_then(Value::as_str) {
            Some(text) if valid_event_pattern(text) => text.to_owned(),
            _ => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "events.subscribe requires eventPattern to be a non-empty string \
                     of at most 128 chars, exact or with a single trailing .*",
                );
            }
        };
        let mut filter = match event_filter_param(params) {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
        // Spawn-per-company binding (Phase 8 section 6.2): a
        // bound incarnation's delivery filter must name its own
        // company — a disagreeing filter is denied and an
        // absent one is filled with the bound company, so a
        // wildcard (all-companies) subscription is never
        // granted to a bound incarnation.
        if let Some(bound) = ctx_company_id {
            let bound_text = bound.to_string();
            match &filter {
                Some(existing)
                    if existing.company_id.is_some()
                        && existing.company_id.as_deref() != Some(bound_text.as_str()) =>
                {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        "events.subscribe filter companyId does not match \
                         the incarnation company",
                    );
                }
                _ => {
                    let filled = filter.get_or_insert_with(EventFilter::default);
                    if filled.company_id.is_none() {
                        filled.company_id = Some(bound_text);
                    }
                }
            }
        }
        let mut subscriptions = self
            .subscriptions
            .lock()
            .expect("subscription lock poisoned");
        let subs = subscriptions.entry(plugin_id.to_owned()).or_default();
        if subs.len() >= MAX_SUBSCRIPTIONS_PER_PLUGIN {
            return err_envelope(
                UNKNOWN_ERROR,
                format!(
                    "events.subscribe exceeds the maximum of {MAX_SUBSCRIPTIONS_PER_PLUGIN} \
                     subscriptions per plugin incarnation"
                ),
            );
        }
        subs.push(Subscription {
            pattern,
            filter,
            tx,
        });
        ok_envelope(Value::Null)
    }

    fn handle_events_emit(
        &self,
        plugin_id: &str,
        ctx_company_id: Option<uuid::Uuid>,
        params: &Value,
    ) -> Value {
        // Capability gate first (Phase 7 S4 ordering): a denied
        // caller learns nothing about context-company rules.
        if !self.capability_allowed(plugin_id, EVENTS_EMIT_CAPABILITY) {
            return err_envelope(
                CAPABILITY_DENIED,
                format!("events.emit requires capability {EVENTS_EMIT_CAPABILITY}"),
            );
        }
        if let Some(expected) = ctx_company_id
            && params_company_mismatch(params, expected)
        {
            return err_envelope(
                UNKNOWN_ERROR,
                "params companyId does not match the call context company",
            );
        }
        let name = match params.get("name").and_then(Value::as_str) {
            Some(text)
                if !text.trim().is_empty()
                    && text.chars().count() <= EVENT_NAME_MAX_CHARS
                    && !text.starts_with("plugin.") =>
            {
                text.to_owned()
            }
            _ => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "events.emit requires a non-empty name of at most 128 chars \
                     without the plugin. prefix",
                );
            }
        };
        // Fill-if-absent / deny-if-disagrees (Phase 8 section
        // 6.2): the mismatch check above already denied a
        // disagreeing params companyId for a bound incarnation;
        // an absent one is stamped with the bound company. The
        // `None` incarnation keeps requiring an explicit valid
        // params companyId.
        let company_id = match params.get("companyId").and_then(Value::as_str) {
            Some(text) => match text.parse::<uuid::Uuid>() {
                Ok(id) => id.to_string(),
                Err(_) => {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        "events.emit requires companyId to be a valid id",
                    );
                }
            },
            None => match ctx_company_id {
                Some(bound) => bound.to_string(),
                None => {
                    return err_envelope(
                        UNKNOWN_ERROR,
                        "events.emit requires companyId to be a valid id",
                    );
                }
            },
        };
        let payload = params.get("payload").cloned().unwrap_or(Value::Null);
        let serialized = match serde_json::to_string(&payload) {
            Ok(text) => text,
            Err(err) => return err_envelope(UNKNOWN_ERROR, err.to_string()),
        };
        if serialized.len() > EVENT_PAYLOAD_MAX_BYTES {
            return err_envelope(
                UNKNOWN_ERROR,
                format!("events.emit payload exceeds the {EVENT_PAYLOAD_MAX_BYTES}-byte limit"),
            );
        }
        // plugin_id is bound from the worker session, never from
        // params; the bus namespaces the bare name under it
        // (upstream scoped emit, plugin-event-bus.ts).
        let event = json!({
            "eventId": uuid::Uuid::new_v4().to_string(),
            "eventType": format!("plugin.{plugin_id}.{name}"),
            "companyId": company_id,
            "occurredAt": occurred_at_now(),
            "actorType": "plugin",
            "actorId": plugin_id,
            "payload": payload,
        });
        self.deliver_event(&event);
        ok_envelope(Value::Null)
    }

    fn deliver_event(&self, event: &Value) {
        let event_type = event["eventType"].as_str().unwrap_or_default();
        let line = json!({
            "jsonrpc": "2.0",
            "method": "onEvent",
            "params": { "event": event },
        })
        .to_string();
        let mut snapshot: Vec<tokio::sync::mpsc::Sender<String>> = Vec::new();
        {
            let subscriptions = self
                .subscriptions
                .lock()
                .expect("subscription lock poisoned");
            for subs in subscriptions.values() {
                for sub in subs {
                    if matches_pattern(event_type, &sub.pattern)
                        && passes_filter(event, sub.filter.as_ref())
                    {
                        snapshot.push(sub.tx.clone());
                    }
                }
            }
        }
        let mut saw_closed = false;
        for tx in &snapshot {
            match tx.try_send(line.clone()) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        eventType = %event_type,
                        "plugin event dropped: subscriber channel full"
                    );
                }
                Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                    saw_closed = true;
                }
            }
        }
        if saw_closed {
            // Prune dead incarnations so later emits stay cheap
            // and a restarted plugin starts from a clean slate.
            let mut subscriptions = self
                .subscriptions
                .lock()
                .expect("subscription lock poisoned");
            for subs in subscriptions.values_mut() {
                subs.retain(|sub| !sub.tx.is_closed());
            }
            subscriptions.retain(|_, subs| !subs.is_empty());
        }
    }
}

fn required_scope_kind(params: &Value) -> Result<String, String> {
    match params.get("scopeKind").and_then(Value::as_str) {
        Some(kind) if SCOPE_KINDS.contains(&kind) => Ok(kind.to_owned()),
        Some(kind) => Err(format!("unknown scopeKind {kind}")),
        None => Err("scopeKind is required".to_owned()),
    }
}

fn optional_string_param(params: &Value, name: &str) -> Result<Option<String>, String> {
    match params.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("{name} must be a string")),
    }
}

fn namespace_param(params: &Value) -> Result<String, String> {
    match params.get("namespace") {
        None | Some(Value::Null) => Ok("default".to_owned()),
        Some(Value::String(text)) => Ok(text.clone()),
        Some(_) => Err("namespace must be a string".to_owned()),
    }
}

/// True when params carry a `companyId` that is not exactly the
/// context company (unparseable or non-string counts as mismatch;
/// absent/null params do not — callers requiring the field report
/// that separately). Phase 7 S4 handler rule.
fn params_company_mismatch(params: &Value, expected: uuid::Uuid) -> bool {
    match params.get("companyId") {
        None | Some(Value::Null) => false,
        Some(value) => match value
            .as_str()
            .and_then(|text| text.parse::<uuid::Uuid>().ok())
        {
            Some(actual) => actual != expected,
            None => true,
        },
    }
}

fn entity_record(row: &paperclip_db::PluginEntityRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "entityType": row.entity_type,
        "scopeKind": row.scope_kind,
        "scopeId": row.scope_id,
        "externalId": row.external_id,
        "title": row.title,
        "status": row.status,
        "data": row.data,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

/// Subscription pattern validity (Phase 6 contract section 6.1):
/// non-empty, at most 128 chars, exact or a single trailing `.*`
/// with no other `*`.
fn valid_event_pattern(pattern: &str) -> bool {
    if pattern.is_empty() || pattern.chars().count() > EVENT_PATTERN_MAX_CHARS {
        return false;
    }
    match pattern.strip_suffix(".*") {
        Some(prefix) => !prefix.contains('*'),
        None => !pattern.contains('*'),
    }
}

/// Parse the optional subscribe `filter`: object with known
/// string fields `companyId`/`projectId`/`agentId`; unknown
/// fields ignored (upstream semantics).
fn event_filter_param(params: &Value) -> Result<Option<EventFilter>, String> {
    match params.get("filter") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Object(_)) => {
            let filter = params["filter"].clone();
            Ok(Some(EventFilter {
                company_id: filter_string_field(&filter, "companyId")?,
                project_id: filter_string_field(&filter, "projectId")?,
                agent_id: filter_string_field(&filter, "agentId")?,
            }))
        }
        Some(_) => Err("events.subscribe filter must be an object".to_owned()),
    }
}

fn filter_string_field(filter: &Value, name: &str) -> Result<Option<String>, String> {
    match filter.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("events.subscribe filter {name} must be a string")),
    }
}

/// Upstream `matchesPattern` (plugin-event-bus.ts): exact match,
/// or a trailing `.*` whose prefix (dot kept) is a prefix of the
/// event type.
fn matches_pattern(event_type: &str, pattern: &str) -> bool {
    if pattern == event_type {
        return true;
    }
    if pattern.ends_with(".*") {
        // Upstream keeps the dot: prefix is pattern without '*'.
        let prefix = &pattern[..pattern.len() - 1];
        return event_type.starts_with(prefix);
    }
    false
}

/// Upstream `passesFilter` for plugin-emitted events: specified
/// fields are ANDed; `companyId` compares against the event,
/// `projectId`/`agentId` against string payload fields.
fn passes_filter(event: &Value, filter: Option<&EventFilter>) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    let payload = event.get("payload");
    let payload_string = |name: &str| {
        payload
            .and_then(|value| value.get(name))
            .and_then(Value::as_str)
    };
    if let Some(project_id) = &filter.project_id
        && payload_string("projectId") != Some(project_id.as_str())
    {
        return false;
    }
    if let Some(company_id) = &filter.company_id
        && event.get("companyId").and_then(Value::as_str) != Some(company_id.as_str())
    {
        return false;
    }
    if let Some(agent_id) = &filter.agent_id
        && payload_string("agentId") != Some(agent_id.as_str())
    {
        return false;
    }
    true
}

fn occurred_at_now() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    time::OffsetDateTime::now_utc()
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

/// Capability a worker-to-host method requires; `None` for the
/// ungated methods. Unknown methods are handled by the caller.
fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "config.get" | "log" | "entities.upsert" | "entities.list" => None,
        "state.get" => Some(STATE_READ_CAPABILITY),
        "state.set" | "state.delete" => Some(STATE_WRITE_CAPABILITY),
        "events.emit" => Some(EVENTS_EMIT_CAPABILITY),
        "events.subscribe" | "events.listLifecycle" | "events.acknowledgeLifecycle" => {
            Some(EVENTS_SUBSCRIBE_CAPABILITY)
        }
        "http.fetch" => Some(HTTP_OUTBOUND_CAPABILITY),
        "secrets.resolve" => Some(SECRETS_READ_REF_CAPABILITY),
        _ => Some(""),
    }
}

/// Rendered version selector of one binding row (Phase 10 S5.2
/// step 7): string as stored, integer rendered decimal, absent
/// defaults to `"latest"` (column default).
fn binding_version_selector(row: &Value) -> String {
    let value = row
        .get("versionSelector")
        .or_else(|| row.get("version_selector"));
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => "latest".to_owned(),
    }
}

/// Declared tool names for `GET /api/plugins` (Phase 10 S5.3):
/// `tools[].name` strings only; malformed entries are skipped,
/// never fabricated.
pub fn manifest_declared_tool_names(manifest: &PluginManifest) -> Vec<String> {
    manifest
        .tools
        .iter()
        .filter_map(|tool| tool.get("name").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// TS `String(params.message ?? "")` coercion for log lines.
fn log_message_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Bool(flag)) => flag.to_string(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| log_message_text(Some(item)))
            .collect::<Vec<_>>()
            .join(","),
        Some(Value::Object(_)) => "[object Object]".to_owned(),
    }
}

/// TS `truncStr`: cap at `max` chars plus a truncation marker.
fn truncate_log_text(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}...[truncated]")
}

/// TS `sanitiseMeta`: strip pino reserved keys, enforce the
/// 50k serialised-size cap with the `_sanitised` marker shape.
fn sanitise_log_meta(meta: Option<&Value>) -> Option<Value> {
    let Value::Object(map) = meta? else {
        return None;
    };
    const RESERVED: [&str; 6] = ["level", "time", "pid", "hostname", "msg", "v"];
    let cleaned: serde_json::Map<String, Value> = map
        .iter()
        .filter(|(key, _)| !RESERVED.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let cleaned = Value::Object(cleaned);
    if cleaned.to_string().chars().count() > 50_000 {
        return Some(serde_json::json!({
            "_sanitised": true,
            "_error": "meta exceeded 50000 chars",
        }));
    }
    Some(cleaned)
}

fn is_known_ungated(method: &str) -> bool {
    matches!(
        method,
        "config.get" | "log" | "entities.upsert" | "entities.list"
    )
}

pub fn ok_envelope(result: Value) -> Value {
    json!({ "ok": true, "result": result })
}

pub fn err_envelope(code: i64, message: impl Into<String>) -> Value {
    json!({ "ok": false, "error": { "code": code, "message": message.into() } })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(capabilities: &[&str]) -> PluginManifest {
        PluginManifest {
            id: "acme.test".to_owned(),
            api_version: 1,
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            entrypoints: PluginEntrypoints {
                worker: "worker.py".to_owned(),
                ui: None,
            },
            api_routes: false,
            instance_config_schema: None,
            tools: Vec::new(),
            jobs: Vec::new(),
        }
    }

    fn error_code(envelope: &Value) -> i64 {
        envelope["error"]["code"].as_i64().expect("error code")
    }

    #[tokio::test]
    async fn config_get_returns_seeded_value_ungated() {
        let host = PluginHost::new(json!({ "theme": "dark" }));
        let reply = host
            .handle_request("acme.test", "config.get", json!({}))
            .await;
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"], json!({ "theme": "dark" }));
    }

    #[tokio::test]
    async fn log_is_ungated_and_ok() {
        let host = PluginHost::new(json!({}));
        let reply = host
            .handle_request(
                "acme.test",
                "log",
                json!({ "level": "info", "message": "hello" }),
            )
            .await;
        assert_eq!(reply["ok"], true);
    }

    #[tokio::test]
    async fn state_get_denied_without_capability() {
        let host = PluginHost::new(json!({}));
        host.register(manifest(&[]));
        let reply = host
            .handle_request("acme.test", "state.get", json!({ "key": "k" }))
            .await;
        assert_eq!(reply["ok"], false);
        assert_eq!(error_code(&reply), CAPABILITY_DENIED);
    }

    #[tokio::test]
    async fn state_get_unimplemented_with_capability_never_fake_success() {
        let host = PluginHost::new(json!({}));
        host.register(manifest(&[STATE_READ_CAPABILITY]));
        let reply = host
            .handle_request("acme.test", "state.get", json!({ "key": "k" }))
            .await;
        assert_eq!(reply["ok"], false);
        assert_eq!(error_code(&reply), METHOD_NOT_IMPLEMENTED);
    }

    #[tokio::test]
    async fn unknown_method_is_method_not_implemented() {
        let host = PluginHost::new(json!({}));
        let reply = host
            .handle_request("acme.test", "secrets.get", json!({}))
            .await;
        assert_eq!(reply["ok"], false);
        assert_eq!(error_code(&reply), METHOD_NOT_IMPLEMENTED);
    }

    async fn host_with_store(capabilities: &[&str]) -> (PluginHost, paperclip_db::Store) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let host = PluginHost::with_store(json!({}), Some(store.clone()));
        host.register(manifest(capabilities));
        (host, store)
    }

    #[tokio::test]
    async fn state_absent_key_with_store_returns_null_result() {
        let (host, _store) = host_with_store(&[STATE_READ_CAPABILITY]).await;
        let reply = host
            .handle_request(
                "acme.test",
                "state.get",
                json!({ "scopeKind": "instance", "stateKey": "absent" }),
            )
            .await;
        assert_eq!(reply["ok"], true);
        assert_eq!(reply["result"], Value::Null);
    }

    #[tokio::test]
    async fn state_round_trip_isolation_and_restart_persistence() {
        let (host, store) = host_with_store(&[STATE_READ_CAPABILITY, STATE_WRITE_CAPABILITY]).await;
        let set = host
            .handle_request(
                "acme.test",
                "state.set",
                json!({ "scopeKind": "instance", "stateKey": "k", "value": { "n": 1 } }),
            )
            .await;
        assert_eq!(set["ok"], true, "set reply: {set}");
        let got = host
            .handle_request(
                "acme.test",
                "state.get",
                json!({ "scopeKind": "instance", "namespace": "default", "stateKey": "k" }),
            )
            .await;
        assert_eq!(got["result"], json!({ "n": 1 }));
        // Another plugin id (bound server-side) sees nothing.
        let other = host
            .handle_request(
                "acme.other",
                "state.get",
                json!({ "scopeKind": "instance", "stateKey": "k" }),
            )
            .await;
        assert_eq!(error_code(&other), CAPABILITY_DENIED);
        // Value survives a fresh host over the same store.
        let host2 = PluginHost::with_store(json!({}), Some(store));
        host2.register(manifest(&[STATE_READ_CAPABILITY]));
        let got2 = host2
            .handle_request(
                "acme.test",
                "state.get",
                json!({ "scopeKind": "instance", "stateKey": "k" }),
            )
            .await;
        assert_eq!(got2["result"], json!({ "n": 1 }));
    }

    #[tokio::test]
    async fn state_set_denied_without_write_capability() {
        let (host, _store) = host_with_store(&[STATE_READ_CAPABILITY]).await;
        let reply = host
            .handle_request(
                "acme.test",
                "state.set",
                json!({ "scopeKind": "instance", "stateKey": "k", "value": 1 }),
            )
            .await;
        assert_eq!(error_code(&reply), CAPABILITY_DENIED);
    }

    #[tokio::test]
    async fn state_validation_errors_are_unknown_error() {
        let (host, _store) =
            host_with_store(&[STATE_READ_CAPABILITY, STATE_WRITE_CAPABILITY]).await;
        let bad_scope = host
            .handle_request(
                "acme.test",
                "state.get",
                json!({ "scopeKind": "bogus", "stateKey": "k" }),
            )
            .await;
        assert_eq!(error_code(&bad_scope), UNKNOWN_ERROR);
        let missing_value = host
            .handle_request(
                "acme.test",
                "state.set",
                json!({ "scopeKind": "instance", "stateKey": "k" }),
            )
            .await;
        assert_eq!(error_code(&missing_value), UNKNOWN_ERROR);
        let null_value = host
            .handle_request(
                "acme.test",
                "state.set",
                json!({ "scopeKind": "instance", "stateKey": "n", "value": null }),
            )
            .await;
        assert_eq!(
            null_value["ok"], true,
            "json null is a real value: {null_value}"
        );
    }

    #[tokio::test]
    async fn entities_upsert_list_ungated_and_scoped() {
        let (host, _store) = host_with_store(&[]).await;
        let upsert = host
            .handle_request(
                "acme.test",
                "entities.upsert",
                json!({
                    "entityType": "thing", "scopeKind": "instance",
                    "externalId": "e1", "title": "T", "data": { "a": 1 }
                }),
            )
            .await;
        assert_eq!(upsert["ok"], true, "upsert reply: {upsert}");
        assert_eq!(upsert["result"]["entityType"], "thing");
        assert!(upsert["result"].get("pluginId").is_none());
        let list = host
            .handle_request(
                "acme.test",
                "entities.list",
                json!({ "entityType": "thing" }),
            )
            .await;
        assert_eq!(list["result"][0]["externalId"], "e1");
        let bogus_company = host
            .handle_request(
                "acme.test",
                "entities.upsert",
                json!({
                    "entityType": "thing", "scopeKind": "instance",
                    "companyId": "not-a-uuid", "data": {}
                }),
            )
            .await;
        assert_eq!(error_code(&bogus_company), UNKNOWN_ERROR);
        let no_store = PluginHost::new(json!({}));
        let denied = no_store
            .handle_request(
                "acme.test",
                "entities.list",
                json!({ "entityType": "thing" }),
            )
            .await;
        assert_eq!(error_code(&denied), METHOD_NOT_IMPLEMENTED);
    }

    #[test]
    fn allows_matches_upstream_capability_map() {
        let host = PluginHost::new(json!({}));
        assert!(host.allows(&manifest(&[]), "config.get"));
        assert!(host.allows(&manifest(&[]), "log"));
        assert!(!host.allows(&manifest(&[]), "state.get"));
        assert!(host.allows(&manifest(&[STATE_READ_CAPABILITY]), "state.get"));
        assert!(!host.allows(&manifest(&[STATE_READ_CAPABILITY]), "state.set"));
        assert!(host.allows(&manifest(&[STATE_WRITE_CAPABILITY]), "state.delete"));
        assert!(host.allows(&manifest(&[]), "entities.upsert"));
        assert!(host.allows(&manifest(&[]), "entities.list"));
        assert!(!host.allows(
            &manifest(&[STATE_READ_CAPABILITY, "anything.else"]),
            "secrets.get"
        ));
        assert!(!host.allows(&manifest(&[]), "events.emit"));
        assert!(!host.allows(&manifest(&[]), "events.subscribe"));
        assert!(host.allows(&manifest(&[EVENTS_EMIT_CAPABILITY]), "events.emit"));
        assert!(host.allows(
            &manifest(&[EVENTS_SUBSCRIBE_CAPABILITY]),
            "events.subscribe"
        ));
        assert!(!host.allows(&manifest(&[EVENTS_EMIT_CAPABILITY]), "http.fetch"));
        assert!(host.allows(&manifest(&[HTTP_OUTBOUND_CAPABILITY]), "http.fetch"));
        assert!(!host.allows(&manifest(&[]), "events.listLifecycle"));
        assert!(host.allows(
            &manifest(&[EVENTS_SUBSCRIBE_CAPABILITY]),
            "events.listLifecycle"
        ));
        assert!(host.allows(
            &manifest(&[EVENTS_SUBSCRIBE_CAPABILITY]),
            "events.acknowledgeLifecycle"
        ));
    }

    const TEST_COMPANY: &str = "11111111-1111-4111-8111-111111111111";

    fn event_manifest(id: &str, capabilities: &[&str]) -> PluginManifest {
        PluginManifest {
            id: id.to_owned(),
            api_version: 1,
            capabilities: capabilities.iter().map(|c| (*c).to_owned()).collect(),
            entrypoints: PluginEntrypoints {
                worker: "worker.py".to_owned(),
                ui: None,
            },
            api_routes: false,
            instance_config_schema: None,
            tools: Vec::new(),
            jobs: Vec::new(),
        }
    }

    fn events_host() -> PluginHost {
        let host = PluginHost::new(json!({}));
        host.register(event_manifest(
            "acme.a",
            &[EVENTS_EMIT_CAPABILITY, EVENTS_SUBSCRIBE_CAPABILITY],
        ));
        host.register(event_manifest(
            "acme.b",
            &[EVENTS_EMIT_CAPABILITY, EVENTS_SUBSCRIBE_CAPABILITY],
        ));
        host
    }

    #[tokio::test]
    async fn events_denied_without_capabilities() {
        let host = PluginHost::new(json!({}));
        host.register(event_manifest("acme.test", &[]));
        let emit = host
            .handle_request(
                "acme.test",
                "events.emit",
                json!({ "name": "x", "companyId": TEST_COMPANY }),
            )
            .await;
        assert_eq!(error_code(&emit), CAPABILITY_DENIED);
        let (tx, _rx) = tokio::sync::mpsc::channel::<String>(4);
        let subscribe = host
            .handle_request_with_delivery(
                "acme.test",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.test.*" }),
                Some(tx),
            )
            .await;
        assert_eq!(error_code(&subscribe), CAPABILITY_DENIED);
    }

    #[tokio::test]
    async fn events_subscribe_without_delivery_channel_is_unknown_error() {
        let host = events_host();
        let reply = host
            .handle_request(
                "acme.b",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.a.*" }),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR);
        assert!(
            reply["error"]["message"]
                .as_str()
                .expect("message")
                .contains("no delivery channel"),
            "reply: {reply}"
        );
    }

    #[tokio::test]
    async fn events_emit_validation_errors() {
        let host = events_host();
        let cases = [
            json!({ "name": "plugin.acme.b.x", "companyId": TEST_COMPANY }),
            json!({ "name": "", "companyId": TEST_COMPANY }),
            json!({ "name": "   ", "companyId": TEST_COMPANY }),
            json!({ "name": "x" }),
            json!({ "name": "x", "companyId": "not-a-uuid" }),
            json!({ "name": "x".repeat(129), "companyId": TEST_COMPANY }),
            json!({ "name": "x", "companyId": TEST_COMPANY, "payload": { "data": "y".repeat(70_000) } }),
        ];
        for params in cases {
            let reply = host.handle_request("acme.a", "events.emit", params).await;
            assert_eq!(error_code(&reply), UNKNOWN_ERROR, "reply: {reply}");
        }
    }

    #[tokio::test]
    async fn events_subscribe_validation_errors() {
        let host = events_host();
        let (tx, _rx) = tokio::sync::mpsc::channel::<String>(4);
        let bad_patterns = ["", "*", "a.*.b", "a*b", "plugin.*.x"];
        for pattern in bad_patterns {
            let reply = host
                .handle_request_with_delivery(
                    "acme.b",
                    "events.subscribe",
                    json!({ "eventPattern": pattern }),
                    Some(tx.clone()),
                )
                .await;
            assert_eq!(
                error_code(&reply),
                UNKNOWN_ERROR,
                "pattern {pattern}: {reply}"
            );
        }
        let long = "x".repeat(129);
        let reply = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({ "eventPattern": long }),
                Some(tx.clone()),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR);
        let bad_filter = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.a.*", "filter": { "companyId": 42 } }),
                Some(tx.clone()),
            )
            .await;
        assert_eq!(error_code(&bad_filter), UNKNOWN_ERROR);
        // Unknown filter fields are ignored (upstream semantics).
        let ok = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.a.*", "filter": { "futureField": 1 } }),
                Some(tx),
            )
            .await;
        assert_eq!(ok["ok"], true, "reply: {ok}");
    }

    #[tokio::test]
    async fn events_delivery_namespaces_filters_and_self_delivers() {
        let host = events_host();
        let (tx_b, mut rx_b) = tokio::sync::mpsc::channel::<String>(64);
        let (tx_wrong, mut rx_wrong) = tokio::sync::mpsc::channel::<String>(64);
        let (tx_a, mut rx_a) = tokio::sync::mpsc::channel::<String>(64);
        let sub = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({
                    "eventPattern": "plugin.acme.a.*",
                    "filter": { "companyId": TEST_COMPANY }
                }),
                Some(tx_b),
            )
            .await;
        assert_eq!(sub["ok"], true, "subscribe reply: {sub}");
        assert_eq!(sub["result"], Value::Null);
        let _ = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({
                    "eventPattern": "plugin.acme.a.*",
                    "filter": { "companyId": "22222222-2222-4222-8222-222222222222" }
                }),
                Some(tx_wrong),
            )
            .await;
        let _ = host
            .handle_request_with_delivery(
                "acme.a",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.a.hello" }),
                Some(tx_a),
            )
            .await;
        let emit = host
            .handle_request(
                "acme.a",
                "events.emit",
                json!({
                    "name": "hello",
                    "companyId": TEST_COMPANY,
                    "payload": { "n": 1 }
                }),
            )
            .await;
        assert_eq!(emit["ok"], true, "emit reply: {emit}");
        assert_eq!(emit["result"], Value::Null);
        let line: Value =
            serde_json::from_str(&rx_b.try_recv().expect("B delivery")).expect("line json");
        assert_eq!(line["method"], "onEvent");
        assert!(line.get("id").is_none(), "notification has no id: {line}");
        let event = &line["params"]["event"];
        assert_eq!(event["eventType"], "plugin.acme.a.hello");
        assert_eq!(event["actorType"], "plugin");
        assert_eq!(event["actorId"], "acme.a");
        assert_eq!(event["companyId"], TEST_COMPANY);
        assert_eq!(event["payload"], json!({ "n": 1 }));
        assert!(
            event["eventId"].as_str().is_some_and(|s| !s.is_empty()),
            "event: {event}"
        );
        assert!(
            event["occurredAt"]
                .as_str()
                .is_some_and(|s| s.ends_with('Z')),
            "event: {event}"
        );
        // Self-delivery (exact pattern) and company-filter exclusion.
        assert!(rx_a.try_recv().is_ok(), "A self-delivery expected");
        assert!(
            rx_wrong.try_recv().is_err(),
            "wrong-company filter must not deliver"
        );
    }

    #[test]
    fn matches_pattern_and_passes_filter_units() {
        assert!(matches_pattern("issue.created", "issue.created"));
        assert!(matches_pattern("plugin.acme.x", "plugin.acme.*"));
        assert!(matches_pattern("plugin.acme.x", "plugin.acme.x"));
        assert!(!matches_pattern("plugin.acme", "plugin.acme.*"));
        assert!(!matches_pattern("plugin.acme2.x", "plugin.acme.*"));
        assert!(!matches_pattern("plugin.acme.x", "plugin.other.*"));
        assert!(!matches_pattern("anything", ".*"));
        let event = json!({
            "companyId": "c1",
            "payload": { "projectId": "p1", "agentId": "a1" }
        });
        assert!(passes_filter(&event, None));
        assert!(passes_filter(
            &event,
            Some(&EventFilter {
                company_id: Some("c1".to_owned()),
                project_id: Some("p1".to_owned()),
                agent_id: Some("a1".to_owned()),
            })
        ));
        assert!(!passes_filter(
            &event,
            Some(&EventFilter {
                company_id: Some("c2".to_owned()),
                ..Default::default()
            })
        ));
        assert!(!passes_filter(
            &event,
            Some(&EventFilter {
                project_id: Some("p2".to_owned()),
                ..Default::default()
            })
        ));
        assert!(!passes_filter(
            &event,
            Some(&EventFilter {
                agent_id: Some("a2".to_owned()),
                ..Default::default()
            })
        ));
    }

    #[tokio::test]
    async fn events_subscription_cap_and_clear() {
        let host = events_host();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(4);
        for _ in 0..MAX_SUBSCRIPTIONS_PER_PLUGIN {
            let reply = host
                .handle_request_with_delivery(
                    "acme.b",
                    "events.subscribe",
                    json!({ "eventPattern": "plugin.acme.a.*" }),
                    Some(tx.clone()),
                )
                .await;
            assert_eq!(reply["ok"], true, "reply: {reply}");
        }
        let overflow = host
            .handle_request_with_delivery(
                "acme.b",
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.a.*" }),
                Some(tx.clone()),
            )
            .await;
        assert_eq!(error_code(&overflow), UNKNOWN_ERROR);
        host.clear_subscriptions("acme.b");
        let emit = host
            .handle_request(
                "acme.a",
                "events.emit",
                json!({ "name": "after-clear", "companyId": TEST_COMPANY }),
            )
            .await;
        assert_eq!(emit["ok"], true, "emit after clear: {emit}");
        assert!(
            rx.try_recv().is_err(),
            "cleared subscriptions receive nothing"
        );
    }

    fn secrets_provider() -> Arc<dyn SecretProvider> {
        Arc::new(crate::services::secrets::LocalEncryptedProvider::from_master_key(&[7u8; 32]))
    }

    async fn secrets_fixture_store() -> (paperclip_db::Store, uuid::Uuid, uuid::Uuid, uuid::Uuid) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company = store
            .create_company("SecCo", "SEC")
            .await
            .expect("company")
            .id;
        let other = store
            .create_company("OtherSecCo", "SO2")
            .await
            .expect("other company")
            .id;
        let provider = secrets_provider();
        let ciphertext = provider
            .encrypt(&company.to_string(), "s3cret-value")
            .expect("encrypt");
        let secret_id = store
            .create_secret(company, "api-key", "company", &ciphertext, Some("user-1"))
            .await
            .expect("secret");
        (store, company, other, secret_id)
    }

    fn secrets_host(
        store: paperclip_db::Store,
        capabilities: &[&str],
        with_provider: bool,
    ) -> PluginHost {
        let provider = if with_provider {
            Some(secrets_provider())
        } else {
            None
        };
        let host = PluginHost::with_secrets(
            json!({}),
            Some(store),
            None,
            provider.map(|p| p as Arc<dyn SecretProvider>),
        );
        host.register(manifest(capabilities));
        host
    }

    fn secret_ref(secret_id: uuid::Uuid) -> Value {
        json!({ "type": "secret_ref", "secretId": secret_id.to_string() })
    }

    #[tokio::test]
    async fn secrets_resolve_denial_order_matrix() {
        let (store, company, _other, secret_id) = secrets_fixture_store().await;
        let params = json!({ "secretRef": secret_ref(secret_id) });

        // 1. No capability: denied even for the instance context.
        let host = secrets_host(store.clone(), &[], true);
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", None),
                "secrets.resolve",
                params.clone(),
            )
            .await;
        assert_eq!(error_code(&reply), CAPABILITY_DENIED, "{reply}");

        // 2. Instance incarnation + capability: bound company required.
        let host = secrets_host(store.clone(), &[SECRETS_READ_REF_CAPABILITY], true);
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", None),
                "secrets.resolve",
                params.clone(),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("company-bound")),
            "{reply}"
        );

        // 3. Params companyId spoof against the bound company.
        let mut spoofed = params.clone();
        spoofed["companyId"] = json!(_other.to_string());
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "secrets.resolve",
                spoofed,
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");

        // 4a. String secretRef is invalid (never a bare lookup).
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "secrets.resolve",
                json!({ "secretRef": secret_id.to_string() }),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("Invalid secret reference")),
            "{reply}"
        );

        // 4b. Malformed binding object.
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "secrets.resolve",
                json!({ "secretRef": { "type": "secret_ref", "secretId": "x" } }),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");

        // 6. No provider injected: loud -32004 behind the gate.
        let host = secrets_host(store.clone(), &[SECRETS_READ_REF_CAPABILITY], false);
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "secrets.resolve",
                params,
            )
            .await;
        assert_eq!(error_code(&reply), METHOD_NOT_IMPLEMENTED, "{reply}");
    }

    #[tokio::test]
    async fn secrets_resolve_happy_binding_version_and_limiter() {
        let (store, company, other, secret_id) = secrets_fixture_store().await;
        let host = secrets_host(store.clone(), &[SECRETS_READ_REF_CAPABILITY], true);
        let ctx = WorkerHostCallContext::new("acme.test", Some(company));
        let ref_value = |extra: Value| {
            let mut value = secret_ref(secret_id);
            value
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("object").clone());
            value
        };
        let sync = |refs: Vec<Value>| {
            let store = store.clone();
            async move {
                store
                    .sync_and_set_plugin_config(
                        "acme.test",
                        company,
                        &json!({ "apiKey": refs.first().cloned().unwrap_or(Value::Null) }),
                        &refs,
                    )
                    .await
                    .expect("sync bindings")
            }
        };
        let binding_row = |path: &str, version: &str| {
            json!({
                "secretId": secret_id.to_string(),
                "configPath": path,
                "versionSelector": version,
                "required": true,
                "label": path,
            })
        };

        // Missing binding is loud, never a bare secret lookup.
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("binding_missing")),
            "{reply}"
        );

        // Happy path: bound company incarnation decrypts its own ref.
        sync(vec![binding_row("apiKey", "latest")]).await;
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["result"], json!("s3cret-value"), "{reply}");

        // Cross-company context sees no binding (loud missing).
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(other)),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("binding_missing")),
            "{reply}"
        );

        // Ambiguous without configPath; disambiguated with it.
        sync(vec![
            binding_row("apiKey", "latest"),
            binding_row("backupKey", "latest"),
        ])
        .await;
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("binding_ambiguous")),
            "{reply}"
        );
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id), "configPath": "apiKey" }),
            )
            .await;
        assert_eq!(reply["result"], json!("s3cret-value"), "{reply}");

        // Numeric version: stored version (1) resolves, others loud.
        sync(vec![binding_row("apiKey", "1")]).await;
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": ref_value(json!({ "version": 1 })), "configPath": "apiKey" }),
            )
            .await;
        assert_eq!(reply["result"], json!("s3cret-value"), "{reply}");
        // Binding filter is by requested selector: version-1 binding
        // does not satisfy a version-99 request.
        let missing = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": ref_value(json!({ "version": 99 })), "configPath": "apiKey" }),
            )
            .await;
        assert!(
            missing["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("binding_missing")),
            "{missing}"
        );
        // A version-99 binding satisfies the filter, then the
        // latest-only storage deviation answers loud.
        sync(vec![binding_row("apiKey", "99")]).await;
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": ref_value(json!({ "version": 99 })), "configPath": "apiKey" }),
            )
            .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("version history deferred")),
            "{reply}"
        );

        // Limiter: fresh host (fresh key), 30 pass, 31st refused.
        sync(vec![binding_row("apiKey", "1")]).await;
        let limited = secrets_host(store.clone(), &[SECRETS_READ_REF_CAPABILITY], true);
        let ok_params = json!({
            "secretRef": ref_value(json!({ "version": 1 })),
            "configPath": "apiKey",
        });
        for attempt in 1..=30 {
            let reply = limited
                .handle_request_with_ctx(ctx.clone(), "secrets.resolve", ok_params.clone())
                .await;
            assert_eq!(reply["ok"], true, "attempt {attempt}: {reply}");
        }
        let reply = limited
            .handle_request_with_ctx(ctx, "secrets.resolve", ok_params)
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("Rate limit exceeded")),
            "{reply}"
        );
    }

    /// Phase 16 X2 pin 4c (INT call site): a bound
    /// `secrets.resolve` decrypt records one `plugin_worker`
    /// access event (success, or `provider_error` failure with
    /// the error reply unchanged); a binding-missing refusal
    /// before decrypt records nothing. Events never carry the
    /// plaintext value.
    #[tokio::test]
    async fn secrets_resolve_records_plugin_worker_access_events() {
        let (store, company, _other, secret_id) = secrets_fixture_store().await;
        let host = secrets_host(store.clone(), &[SECRETS_READ_REF_CAPABILITY], true);
        let ctx = WorkerHostCallContext::new("acme.test", Some(company));
        let events = |store: &paperclip_db::Store, secret: uuid::Uuid| {
            let store = store.clone();
            async move { store.list_secret_access_events(company, secret).await }
        };

        // Binding-missing: loud refusal, no event.
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert!(
            reply["error"]["message"]
                .as_str()
                .is_some_and(|m| m.contains("binding_missing")),
            "{reply}"
        );
        assert!(
            events(&store, secret_id).await.expect("events").is_empty(),
            "binding-missing must record no event"
        );

        // Bound happy path: one success event, no plaintext.
        store
            .sync_and_set_plugin_config(
                "acme.test",
                company,
                &json!({ "apiKey": json!({ "secretId": secret_id.to_string() }) }),
                &[json!({
                    "secretId": secret_id.to_string(),
                    "configPath": "apiKey",
                    "versionSelector": "latest",
                    "required": true,
                    "label": "apiKey",
                })],
            )
            .await
            .expect("sync bindings");
        let reply = host
            .handle_request_with_ctx(
                ctx.clone(),
                "secrets.resolve",
                json!({ "secretRef": secret_ref(secret_id) }),
            )
            .await;
        assert_eq!(reply["result"], json!("s3cret-value"), "{reply}");
        let rows = events(&store, secret_id).await.expect("events");
        assert_eq!(rows.len(), 1, "{rows:?}");
        let event = &rows[0];
        assert_eq!(event["outcome"], json!("success"), "{event}");
        assert_eq!(event["errorCode"], Value::Null, "{event}");
        assert_eq!(event["consumerType"], json!("plugin_worker"), "{event}");
        assert_eq!(event["consumerId"], json!("acme.test"), "{event}");
        assert_eq!(event["actorType"], json!("plugin"), "{event}");
        assert_eq!(event["actorId"], json!("acme.test"), "{event}");
        assert_eq!(event["pluginId"], json!("acme.test"), "{event}");
        assert_eq!(event["configPath"], json!("apiKey"), "{event}");
        assert_eq!(event["companyId"], json!(company.to_string()), "{event}");
        assert_eq!(event["secretId"], json!(secret_id.to_string()), "{event}");
        assert_eq!(event["secretScope"], json!("company"), "{event}");
        assert_eq!(event["version"], json!(1), "{event}");
        assert_eq!(event["provider"], json!("local_encrypted"), "{event}");
        let wire = serde_json::to_string(&rows).expect("serialize");
        assert!(!wire.contains("s3cret-value"), "plaintext leaked: {wire}");

        // Corrupt ciphertext behind a binding: the error reply
        // is unchanged and one failure event is recorded.
        let bad_id = store
            .create_secret(
                company,
                "bad-key",
                "company",
                "not-base64!!",
                Some("user-1"),
            )
            .await
            .expect("bad secret");
        store
            .sync_and_set_plugin_config(
                "acme.test",
                company,
                &json!({ "badKey": json!({ "secretId": bad_id.to_string() }) }),
                &[json!({
                    "secretId": bad_id.to_string(),
                    "configPath": "badKey",
                    "versionSelector": "latest",
                    "required": true,
                    "label": "badKey",
                })],
            )
            .await
            .expect("sync bad binding");
        let reply = host
            .handle_request_with_ctx(
                ctx,
                "secrets.resolve",
                json!({ "secretRef": secret_ref(bad_id) }),
            )
            .await;
        assert_eq!(error_code(&reply), UNKNOWN_ERROR, "{reply}");
        let rows = events(&store, bad_id).await.expect("bad events");
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["outcome"], json!("failure"), "{rows:?}");
        assert_eq!(rows[0]["errorCode"], json!("provider_error"), "{rows:?}");
        assert_eq!(rows[0]["consumerType"], json!("plugin_worker"), "{rows:?}");
        assert_eq!(rows[0]["consumerId"], json!("acme.test"), "{rows:?}");
        assert_eq!(rows[0]["configPath"], json!("badKey"), "{rows:?}");
    }

    #[tokio::test]
    async fn deferred_methods_stay_method_not_implemented_with_caps() {
        let host = PluginHost::new(json!({}));
        host.register(event_manifest(
            "acme.test",
            &[
                HTTP_OUTBOUND_CAPABILITY,
                EVENTS_EMIT_CAPABILITY,
                EVENTS_SUBSCRIBE_CAPABILITY,
                "http.outbound",
            ],
        ));
        // `http.fetch` stays `-32004` here only because this
        // host has no fetcher seam injected (Phase 8 section
        // 6.1; seam tests below cover the injected case). The
        // lifecycle pair left this set when section 6.5 landed
        // its bounded read/ack slice; `secrets.resolve` left it
        // when Phase 10 S5 landed (capability-denied without
        // `secrets.read-ref`, covered in the resolve matrix).
        for method in ["http.fetch", "db.query"] {
            let reply = host.handle_request("acme.test", method, json!({})).await;
            assert_eq!(
                error_code(&reply),
                METHOD_NOT_IMPLEMENTED,
                "{method}: {reply}"
            );
        }
    }

    #[tokio::test]
    async fn config_get_context_company_row_fallback_and_spoof() {
        let (host, store) = host_with_store(&[]).await;
        // Real companies: migration 0013 carries a company FK.
        let company = store
            .create_company("CfgCo", "CFG")
            .await
            .expect("company")
            .id;
        let other = store
            .create_company("OtherCo", "OTH")
            .await
            .expect("other company")
            .id;
        host.set_plugin_config("acme.test", company, &json!({ "theme": "company" }))
            .await
            .expect("set company config");
        // Upsert replaces in place.
        host.set_plugin_config("acme.test", company, &json!({ "theme": "v2" }))
            .await
            .expect("upsert company config");
        assert_eq!(
            host.get_plugin_config("acme.test", company)
                .await
                .expect("get row"),
            Some(json!({ "theme": "v2" }))
        );
        // Context company reads its row (global seeded config is {}).
        let ctx_hit = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "config.get",
                json!({}),
            )
            .await;
        assert_eq!(ctx_hit["result"], json!({ "theme": "v2" }), "{ctx_hit}");
        // Context company without a row falls back to global.
        let ctx_miss = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(other)),
                "config.get",
                json!({}),
            )
            .await;
        assert_eq!(ctx_miss["result"], json!({}), "{ctx_miss}");
        // Params spoof against a Some context is
        // INVOCATION_SCOPE_DENIED (W3-37 Q10, TS parity).
        let spoof = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "config.get",
                json!({ "companyId": other.to_string() }),
            )
            .await;
        assert_eq!(error_code(&spoof), INVOCATION_SCOPE_DENIED, "{spoof}");
        // None context never falls through to params: global wins
        // even when a per-company row exists (worker-initiated pin).
        let none_ctx = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", None),
                "config.get",
                json!({ "companyId": company.to_string() }),
            )
            .await;
        assert_eq!(none_ctx["result"], json!({}), "{none_ctx}");
        // Plugin id is session-bound: another plugin sees no row.
        let other_plugin = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.other", Some(company)),
                "config.get",
                json!({}),
            )
            .await;
        assert_eq!(other_plugin["result"], json!({}), "{other_plugin}");
        // Params companyId equal to the context is accepted.
        let agreeing = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "config.get",
                json!({ "companyId": company.to_string() }),
            )
            .await;
        assert_eq!(agreeing["result"], json!({ "theme": "v2" }), "{agreeing}");
    }

    #[tokio::test]
    async fn capability_gates_run_before_context_company_rules() {
        let company = uuid::Uuid::parse_str(TEST_COMPANY).expect("company id");
        let other = "22222222-2222-4222-8222-222222222222";
        let (host, _store) = host_with_store(&[]).await;
        // events.emit without the capability: denied even though
        // the params company also mismatches the context.
        let emit = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "events.emit",
                json!({ "name": "x", "companyId": other }),
            )
            .await;
        assert_eq!(error_code(&emit), CAPABILITY_DENIED, "{emit}");
        // state.get without the capability stays denied via ctx.
        let state = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "state.get",
                json!({ "scopeKind": "instance", "stateKey": "k" }),
            )
            .await;
        assert_eq!(error_code(&state), CAPABILITY_DENIED, "{state}");
    }

    #[tokio::test]
    async fn http_fetch_without_seam_is_method_not_implemented_with_capability() {
        let host = PluginHost::new(json!({}));
        host.register(event_manifest("acme.test", &[HTTP_OUTBOUND_CAPABILITY]));
        let company = uuid::Uuid::parse_str(TEST_COMPANY).expect("company id");
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "http.fetch",
                json!({ "url": "http://127.0.0.1/never-called" }),
            )
            .await;
        assert_eq!(error_code(&reply), METHOD_NOT_IMPLEMENTED, "{reply}");
    }

    #[tokio::test]
    async fn http_fetch_capability_gate_runs_before_seam_check() {
        let host = PluginHost::new(json!({}));
        host.register(event_manifest("acme.test", &[]));
        let reply = host
            .handle_request(
                "acme.test",
                "http.fetch",
                json!({ "url": "http://127.0.0.1/never-called" }),
            )
            .await;
        assert_eq!(error_code(&reply), CAPABILITY_DENIED, "{reply}");
    }

    /// Test-only fetcher double: real loopback HTTP, no SSRF
    /// guard (tests bind `127.0.0.1:0` only).
    struct LoopbackStubFetcher;

    impl HttpFetcher for LoopbackStubFetcher {
        fn fetch<'a>(
            &'a self,
            req: HttpFetchRequest,
        ) -> Pin<Box<dyn Future<Output = Result<HttpFetchResult, String>> + Send + 'a>> {
            Box::pin(async move {
                let client = reqwest::Client::new();
                let method = reqwest::Method::from_bytes(req.method.as_bytes())
                    .map_err(|e| e.to_string())?;
                let mut request = client.request(method, &req.url);
                for (name, value) in &req.headers {
                    request = request.header(name.as_str(), value.as_str());
                }
                if let Some(body) = &req.body {
                    request = request.body(body.clone());
                }
                let response = request.send().await.map_err(|e| e.to_string())?;
                let status = response.status();
                let headers = response
                    .headers()
                    .iter()
                    .map(|(name, value)| {
                        (
                            name.as_str().to_owned(),
                            value.to_str().unwrap_or_default().to_owned(),
                        )
                    })
                    .collect();
                let body = response.text().await.map_err(|e| e.to_string())?;
                Ok(HttpFetchResult {
                    status: status.as_u16(),
                    status_text: status.canonical_reason().unwrap_or_default().to_owned(),
                    headers,
                    body,
                })
            })
        }
    }

    #[tokio::test]
    async fn http_fetch_with_loopback_stub_fetcher_returns_wire_shape() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback stub");
        let port = listener.local_addr().expect("stub addr").port();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nx-stub: yes\r\n\
                          content-length: 5\r\nconnection: close\r\n\r\nhello",
                    )
                    .await;
            }
        });
        let host = PluginHost::with_fetcher(json!({}), None, Some(Arc::new(LoopbackStubFetcher)));
        host.register(event_manifest("acme.test", &[HTTP_OUTBOUND_CAPABILITY]));
        let reply = host
            .handle_request(
                "acme.test",
                "http.fetch",
                json!({
                    "url": format!("http://127.0.0.1:{port}/stub"),
                    "init": { "method": "POST", "headers": { "x-t": "1" }, "body": "hi" }
                }),
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        assert_eq!(reply["result"]["status"], 200);
        assert_eq!(reply["result"]["statusText"], "OK");
        assert_eq!(reply["result"]["body"], "hello");
        let headers = reply["result"]["headers"]
            .as_array()
            .expect("headers array");
        assert!(
            headers
                .iter()
                .any(|h| h["name"] == "x-stub" && h["value"] == "yes"),
            "headers: {headers:?}"
        );
    }

    #[tokio::test]
    async fn production_fetcher_refuses_loopback_target() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let port = listener.local_addr().expect("addr").port();
        drop(listener);
        let err = StrictHttpFetcher
            .fetch(HttpFetchRequest {
                url: format!("http://127.0.0.1:{port}/"),
                method: "GET".to_owned(),
                headers: Vec::new(),
                body: None,
            })
            .await
            .expect_err("production fetcher must refuse loopback");
        assert!(err.contains("ssrf blocked"), "err: {err}");
    }

    #[tokio::test]
    async fn production_guard_vets_ip_literals() {
        let blocked_mapped = reqwest::Url::parse("https://[::ffff:127.0.0.1]/").unwrap();
        assert!(
            paperclip_adapters::guard_url(&blocked_mapped, false)
                .await
                .is_err()
        );
        let public_mapped = reqwest::Url::parse("https://[::ffff:8.8.8.8]/").unwrap();
        assert!(
            paperclip_adapters::guard_url(&public_mapped, false)
                .await
                .is_ok()
        );
        let metadata = reqwest::Url::parse("http://169.254.169.254/latest/meta-data/").unwrap();
        assert!(
            paperclip_adapters::guard_url(&metadata, false)
                .await
                .is_err()
        );
        assert!(paperclip_adapters::ip_is_blocked(
            "::ffff:127.0.0.1".parse().unwrap()
        ));
        assert!(!paperclip_adapters::ip_is_blocked(
            "::ffff:8.8.8.8".parse().unwrap()
        ));
    }

    #[tokio::test]
    async fn production_fetcher_rejects_userinfo_and_non_http_schemes() {
        let make = |url: &str| HttpFetchRequest {
            url: url.to_owned(),
            method: "GET".to_owned(),
            headers: Vec::new(),
            body: None,
        };
        let scheme_err = StrictHttpFetcher
            .fetch(make("ftp://8.8.8.8/file"))
            .await
            .expect_err("non-http scheme refused");
        assert!(scheme_err.contains("scheme"), "{scheme_err}");
        let userinfo_err = StrictHttpFetcher
            .fetch(make("http://user:pass@8.8.8.8/"))
            .await
            .expect_err("userinfo refused");
        assert!(userinfo_err.contains("userinfo"), "{userinfo_err}");
    }

    #[tokio::test]
    async fn bound_incarnation_state_scope_is_enforced() {
        let (host, store) = host_with_store(&[STATE_READ_CAPABILITY, STATE_WRITE_CAPABILITY]).await;
        let a = store.create_company("StateA", "STA").await.expect("a").id;
        let b = store.create_company("StateB", "STB").await.expect("b").id;
        let ctx_a = || WorkerHostCallContext::new("acme.test", Some(a));
        let set_own = host
            .handle_request_with_ctx(
                ctx_a(),
                "state.set",
                json!({ "scopeKind": "company", "scopeId": a.to_string(), "stateKey": "k", "value": 1 }),
            )
            .await;
        assert_eq!(set_own["ok"], true, "{set_own}");
        let set_other = host
            .handle_request_with_ctx(
                ctx_a(),
                "state.set",
                json!({ "scopeKind": "company", "scopeId": b.to_string(), "stateKey": "k", "value": 2 }),
            )
            .await;
        assert_eq!(error_code(&set_other), UNKNOWN_ERROR, "{set_other}");
        let set_instance = host
            .handle_request_with_ctx(
                ctx_a(),
                "state.set",
                json!({ "scopeKind": "instance", "stateKey": "k", "value": 3 }),
            )
            .await;
        assert_eq!(error_code(&set_instance), UNKNOWN_ERROR, "{set_instance}");
        let get_other = host
            .handle_request_with_ctx(
                ctx_a(),
                "state.get",
                json!({ "scopeKind": "company", "scopeId": b.to_string(), "stateKey": "k" }),
            )
            .await;
        assert_eq!(error_code(&get_other), UNKNOWN_ERROR, "{get_other}");
        let get_own = host
            .handle_request_with_ctx(
                ctx_a(),
                "state.get",
                json!({ "scopeKind": "company", "scopeId": a.to_string(), "stateKey": "k" }),
            )
            .await;
        assert_eq!(get_own["result"], json!(1), "{get_own}");
    }

    #[tokio::test]
    async fn bound_incarnation_events_fill_and_deny() {
        let (host, store) =
            host_with_store(&[EVENTS_EMIT_CAPABILITY, EVENTS_SUBSCRIBE_CAPABILITY]).await;
        let a = store.create_company("EvA", "EVA").await.expect("a").id;
        let b = store.create_company("EvB", "EVB").await.expect("b").id;
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(8);
        let mut sub_ctx = WorkerHostCallContext::new("acme.test", Some(a));
        sub_ctx.delivery = Some(tx);
        let sub = host
            .handle_request_with_ctx(
                sub_ctx,
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.test.*" }),
            )
            .await;
        assert_eq!(sub["ok"], true, "{sub}");
        let (tx_bad, _rx_bad) = tokio::sync::mpsc::channel::<String>(8);
        let mut bad_ctx = WorkerHostCallContext::new("acme.test", Some(a));
        bad_ctx.delivery = Some(tx_bad);
        let bad_sub = host
            .handle_request_with_ctx(
                bad_ctx,
                "events.subscribe",
                json!({ "eventPattern": "plugin.acme.test.*", "filter": { "companyId": b.to_string() } }),
            )
            .await;
        assert_eq!(error_code(&bad_sub), UNKNOWN_ERROR, "{bad_sub}");
        // Absent params companyId is stamped with the bound
        // company and delivered through the filled filter.
        let emit = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(a)),
                "events.emit",
                json!({ "name": "hello" }),
            )
            .await;
        assert_eq!(emit["ok"], true, "{emit}");
        let line: Value = serde_json::from_str(&rx.try_recv().expect("delivery")).expect("json");
        assert_eq!(
            line["params"]["event"]["companyId"],
            json!(a.to_string()),
            "{line}"
        );
        let spoof = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(a)),
                "events.emit",
                json!({ "name": "x", "companyId": b.to_string() }),
            )
            .await;
        assert_eq!(error_code(&spoof), UNKNOWN_ERROR, "{spoof}");
    }

    #[tokio::test]
    async fn bound_incarnation_entities_and_lifecycle_are_scoped() {
        let (host, store) = host_with_store(&[EVENTS_SUBSCRIBE_CAPABILITY]).await;
        let a = store.create_company("EntA", "ENA").await.expect("a").id;
        let b = store.create_company("EntB", "ENB").await.expect("b").id;
        let ctx_a = || WorkerHostCallContext::new("acme.test", Some(a));
        let upsert = host
            .handle_request_with_ctx(
                ctx_a(),
                "entities.upsert",
                json!({ "entityType": "thing", "scopeKind": "company", "scopeId": a.to_string(), "externalId": "e1", "data": {} }),
            )
            .await;
        assert_eq!(upsert["ok"], true, "{upsert}");
        let a_rows = store
            .list_plugin_entities("acme.test", Some(a), None, None, None, None, 100, 0)
            .await
            .expect("a rows");
        assert_eq!(a_rows.len(), 1);
        let instance_rows = store
            .list_plugin_entities("acme.test", None, None, None, None, None, 100, 0)
            .await
            .expect("instance rows");
        assert!(instance_rows.is_empty());
        let list_a = host
            .handle_request_with_ctx(ctx_a(), "entities.list", json!({}))
            .await;
        assert_eq!(
            list_a["result"].as_array().expect("array").len(),
            1,
            "{list_a}"
        );
        let list_instance = host
            .handle_request("acme.test", "entities.list", json!({}))
            .await;
        assert_eq!(
            list_instance["result"].as_array().expect("array").len(),
            0,
            "{list_instance}"
        );
        let id_a = store
            .insert_plugin_lifecycle("acme.test", a, "upgraded", &json!({ "v": 1 }))
            .await
            .expect("seed a");
        let id_b = store
            .insert_plugin_lifecycle("acme.test", b, "upgraded", &json!({ "v": 2 }))
            .await
            .expect("seed b");
        let list = host
            .handle_request_with_ctx(ctx_a(), "events.listLifecycle", json!({}))
            .await;
        assert_eq!(list["result"].as_array().expect("array").len(), 1, "{list}");
        assert_eq!(list["result"][0]["id"], json!(id_a.to_string()));
        let ack_b = host
            .handle_request_with_ctx(
                ctx_a(),
                "events.acknowledgeLifecycle",
                json!({ "inboxId": id_b.to_string() }),
            )
            .await;
        assert_eq!(error_code(&ack_b), UNKNOWN_ERROR, "{ack_b}");
        let ack_a = host
            .handle_request_with_ctx(
                ctx_a(),
                "events.acknowledgeLifecycle",
                json!({ "inboxId": id_a.to_string() }),
            )
            .await;
        assert_eq!(ack_a["ok"], true, "{ack_a}");
        assert_eq!(ack_a["result"]["acknowledged"], true);
        let unbound = host
            .handle_request("acme.test", "events.listLifecycle", json!({}))
            .await;
        assert_eq!(error_code(&unbound), UNKNOWN_ERROR, "{unbound}");
    }

    #[tokio::test]
    async fn bound_config_get_without_row_uses_empty_bootstrap() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let host = PluginHost::with_store(json!({ "theme": "global" }), Some(store.clone()));
        let company = store
            .create_company("BootCo", "BOT")
            .await
            .expect("company")
            .id;
        let bound = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "config.get",
                json!({}),
            )
            .await;
        assert_eq!(bound["result"], json!({}), "{bound}");
        let unbound = host
            .handle_request("acme.test", "config.get", json!({}))
            .await;
        assert_eq!(unbound["result"], json!({ "theme": "global" }), "{unbound}");
    }

    /// Phase 8 section 6.3: concurrent first-writes to the same
    /// (plugin, company) config key both succeed (atomic
    /// upsert), leaving exactly one row. Lives here because
    /// the db test harness has no async task spawner.
    #[tokio::test]
    async fn plugin_config_concurrent_first_writes_both_succeed() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company = store
            .create_company("CfgRace", "CFR")
            .await
            .expect("company")
            .id;
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for version in [1, 2] {
            let store = store.clone();
            let barrier = barrier.clone();
            handles.push(tokio::spawn(async move {
                barrier.wait().await;
                store
                    .set_plugin_config("acme.a", company, &json!({ "v": version }))
                    .await
                    .expect("concurrent first write")
            }));
        }
        for handle in handles {
            handle.await.expect("writer task");
        }
        let row = store
            .get_plugin_config("acme.a", company)
            .await
            .expect("get config")
            .expect("one row");
        assert!(
            row == json!({ "v": 1 }) || row == json!({ "v": 2 }),
            "row: {row}"
        );
    }

    #[tokio::test]
    async fn log_rpc_persists_rows_with_truncation_and_meta_sanitise() {
        let (host, store) = host_with_store(&[]).await;
        let plugin = store
            .install_plugin(&paperclip_db::NewPlugin {
                plugin_key: "acme.test".to_owned(),
                package_name: "acme.test".to_owned(),
                version: "1.0.0".to_owned(),
                api_version: 1,
                categories_json: "[]".to_owned(),
                manifest_json: "{}".to_owned(),
                package_path: None,
            })
            .await
            .expect("seed plugin");
        let company = store.create_company("LogCo", "LOG").await.expect("company");
        let long_message = "x".repeat(10_005);
        let reply = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company.id)),
                "log",
                json!({
                    "level": "warn",
                    "message": long_message,
                    "meta": { "level": "spoof", "keep": 1 }
                }),
            )
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
        let rows = store
            .list_plugin_logs(plugin.id, None, None, 10, None)
            .await
            .expect("logs");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].level, "warn");
        assert_eq!(rows[0].company_id, Some(company.id));
        assert!(
            rows[0].message.ends_with("...[truncated]"),
            "truncated marker"
        );
        assert_eq!(
            rows[0].message.chars().count(),
            10_000 + "...[truncated]".len()
        );
        let meta: Value =
            serde_json::from_str(rows[0].meta.as_deref().expect("meta")).expect("meta json");
        assert_eq!(meta, json!({ "keep": 1 }), "reserved keys stripped");

        // No-store host still answers ok (tracing-only).
        let bare = PluginHost::new(json!({}));
        bare.register(manifest(&[]));
        let reply = bare
            .handle_request("acme.test", "log", json!({ "message": "hi" }))
            .await;
        assert_eq!(reply["ok"], true, "{reply}");
    }
}
