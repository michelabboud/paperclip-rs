//! Plugin host side (Phase 4 contract section 7).
//!
//! Manifest types, the worker-to-host capability gate, and the
//! bounded host handlers this slice actually implements:
//! `config.get` and `log` (ungated upstream), `state.get`/`state.set`/
//! `state.delete` behind the `plugin.state.read`/`plugin.state.write`
//! capabilities backed by the Phase 5 plugin-state store (no store
//! wired means method-not-implemented behind the gate, never faked),
//! and ungated `entities.upsert`/`entities.list`. Every other
//! worker-to-host method is method-not-implemented. The plugin id
//! is bound from the worker session, never from params. Handlers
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

/// Seeded host config plus the manifests workers may call against.
/// Carries the plugin-state store when wired (Phase 5 section 6);
/// without one, state/entity methods stay method-not-implemented
/// behind the capability gate, never fake success.
pub struct PluginHost {
    config: Value,
    manifests: Mutex<HashMap<String, PluginManifest>>,
    store: Option<paperclip_db::Store>,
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
    /// reply, never a fabricated success payload.
    pub async fn handle_request(&self, plugin_id: &str, method: &str, params: Value) -> Value {
        match method {
            "config.get" => ok_envelope(self.config.clone()),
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
                self.handle_entities(plugin_id, method, &params).await
            }
            other => err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!("worker-to-host method {other} is not implemented in this slice"),
            ),
        }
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

    async fn handle_entities(&self, plugin_id: &str, method: &str, params: &Value) -> Value {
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

/// Capability a worker-to-host method requires; `None` for the
/// ungated methods. Unknown methods are handled by the caller.
fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "config.get" | "log" | "entities.upsert" | "entities.list" => None,
        "state.get" => Some(STATE_READ_CAPABILITY),
        "state.set" | "state.delete" => Some(STATE_WRITE_CAPABILITY),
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
    }
}
