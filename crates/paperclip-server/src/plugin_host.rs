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
//! `http.fetch` stays method-not-implemented behind its
//! `http.outbound` gate (section 6.2, owner decision pending).
//! Every other worker-to-host method is method-not-implemented.
//! The plugin id is bound from the worker session, never from
//! params.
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

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// JSON-RPC server-error code: capability denied (upstream
/// `PLUGIN_RPC_ERROR_CODES.CAPABILITY_DENIED`).
pub const CAPABILITY_DENIED: i64 = -32001;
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

/// Invocation context for one worker-to-host call (Phase 7
/// contract section 7.1). `plugin_id` is bound from the worker
/// session by the caller, never taken from params.
/// `company_id` is host-sourced only: worker-initiated calls
/// (the `plugin_worker` reader demux, the one production
/// dispatch path) carry `None` — a long-running singleton
/// worker has no trustworthy company — while host-API callers
/// may supply the server actor's company scope. Context
/// threading therefore binds only host-API calls; it does not
/// claim worker-initiated calls are company-bound (that needs
/// spawn-per-company workers, out of scope). `delivery` is the
/// calling incarnation's stdin-writer sender for
/// `events.subscribe`.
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
    subscriptions: Mutex<HashMap<String, Vec<Subscription>>>,
}

impl PluginHost {
    pub fn new(config: Value) -> Self {
        Self::with_store(config, None)
    }

    pub fn with_store(config: Value, store: Option<paperclip_db::Store>) -> Self {
        Self {
            config,
            manifests: Mutex::new(HashMap::new()),
            store,
            subscriptions: Mutex::new(HashMap::new()),
        }
    }

    /// The seeded config value handed to workers at `initialize`
    /// and returned by `config.get`.
    pub fn config_value(&self) -> Value {
        self.config.clone()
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
                let message = params
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let level = params
                    .get("level")
                    .and_then(Value::as_str)
                    .unwrap_or("info");
                match level {
                    "error" => tracing::error!(plugin = %plugin_id, "{message}"),
                    "warn" => tracing::warn!(plugin = %plugin_id, "{message}"),
                    "debug" => tracing::debug!(plugin = %plugin_id, "{message}"),
                    _ => tracing::info!(plugin = %plugin_id, "{message}"),
                }
                ok_envelope(Value::Null)
            }
            "state.get" | "state.set" | "state.delete" => {
                self.handle_state(plugin_id, method, &params).await
            }
            "entities.upsert" | "entities.list" => {
                self.handle_entities(plugin_id, company_id, method, &params)
                    .await
            }
            "events.emit" => self.handle_events_emit(plugin_id, company_id, &params),
            "events.subscribe" => self.handle_events_subscribe(plugin_id, &params, delivery),
            other => err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!("worker-to-host method {other} is not implemented in this slice"),
            ),
        }
    }

    /// `config.get` (ungated, Phase 7 S4): keys off the call
    /// context ONLY, never params. Context company `Some` reads
    /// that company's row, falling back to the global seeded
    /// config when no row exists; a params `companyId` that
    /// disagrees with the context is `UNKNOWN_ERROR`. Context
    /// `None` (every worker-initiated call) reads the global
    /// seeded config exactly as before — a params `companyId`
    /// never falls through to a per-company row.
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
            return err_envelope(
                UNKNOWN_ERROR,
                "params companyId does not match the call context company",
            );
        }
        let Some(store) = self.store.as_ref() else {
            return ok_envelope(self.config.clone());
        };
        match store.get_plugin_config(plugin_id, company_id).await {
            Ok(Some(value)) => ok_envelope(value),
            Ok(None) => ok_envelope(self.config.clone()),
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

    fn is_registered(&self, plugin_id: &str) -> bool {
        self.manifests
            .lock()
            .expect("manifest lock poisoned")
            .contains_key(plugin_id)
    }

    async fn handle_state(&self, plugin_id: &str, method: &str, params: &Value) -> Value {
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
            // handler rule). Absent params stay self-asserted.
            if let Some(expected) = ctx_company_id
                && company_id.is_some_and(|actual| actual != expected)
            {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "params companyId does not match the call context company",
                );
            }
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
        match store
            .list_plugin_entities(
                plugin_id,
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
        let filter = match event_filter_param(params) {
            Ok(value) => value,
            Err(message) => return err_envelope(UNKNOWN_ERROR, message),
        };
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
            None => {
                return err_envelope(
                    UNKNOWN_ERROR,
                    "events.emit requires companyId to be a valid id",
                );
            }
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
        "events.subscribe" => Some(EVENTS_SUBSCRIBE_CAPABILITY),
        "http.fetch" => Some(HTTP_OUTBOUND_CAPABILITY),
        _ => Some(""),
    }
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
        for method in [
            "http.fetch",
            "db.query",
            "secrets.resolve",
            "events.listLifecycle",
            "events.acknowledgeLifecycle",
        ] {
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
        // Params spoof against a Some context is UNKNOWN_ERROR.
        let spoof = host
            .handle_request_with_ctx(
                WorkerHostCallContext::new("acme.test", Some(company)),
                "config.get",
                json!({ "companyId": other.to_string() }),
            )
            .await;
        assert_eq!(error_code(&spoof), UNKNOWN_ERROR, "{spoof}");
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
    async fn http_fetch_stays_method_not_implemented_with_capability() {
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
}
