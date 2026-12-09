//! Plugin host side (Phase 4 contract section 7).
//!
//! Manifest types, the worker-to-host capability gate, and the
//! bounded host handlers this slice actually implements:
//! `config.get` and `log` (ungated upstream), plus `state.get` as a
//! gated deny proof — denied without the `plugin.state.read`
//! capability, method-not-implemented with it (the DB slice is
//! deferred, never faked). Every other worker-to-host method is
//! method-not-implemented. Handlers return the contract reply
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
/// The only state this slice carries; there is no plugin DB yet.
pub struct PluginHost {
    config: Value,
    manifests: Mutex<HashMap<String, PluginManifest>>,
}

impl PluginHost {
    pub fn new(config: Value) -> Self {
        Self {
            config,
            manifests: Mutex::new(HashMap::new()),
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
            "state.get" => {
                let allowed = self
                    .manifests
                    .lock()
                    .expect("manifest lock poisoned")
                    .get(plugin_id)
                    .map(|manifest| self.allows(manifest, method))
                    .unwrap_or(false);
                if allowed {
                    err_envelope(
                        METHOD_NOT_IMPLEMENTED,
                        "state.get is not implemented in this slice (no plugin state store yet)",
                    )
                } else {
                    err_envelope(
                        CAPABILITY_DENIED,
                        format!("state.get requires capability {STATE_READ_CAPABILITY}"),
                    )
                }
            }
            other => err_envelope(
                METHOD_NOT_IMPLEMENTED,
                format!("worker-to-host method {other} is not implemented in this slice"),
            ),
        }
    }
}

/// Capability a worker-to-host method requires; `None` for the
/// ungated methods. Unknown methods are handled by the caller.
fn required_capability(method: &str) -> Option<&'static str> {
    match method {
        "config.get" | "log" => None,
        "state.get" => Some(STATE_READ_CAPABILITY),
        _ => Some(""),
    }
}

fn is_known_ungated(method: &str) -> bool {
    matches!(method, "config.get" | "log")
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

    #[test]
    fn allows_matches_upstream_capability_map() {
        let host = PluginHost::new(json!({}));
        assert!(host.allows(&manifest(&[]), "config.get"));
        assert!(host.allows(&manifest(&[]), "log"));
        assert!(!host.allows(&manifest(&[]), "state.get"));
        assert!(host.allows(&manifest(&[STATE_READ_CAPABILITY]), "state.get"));
        assert!(!host.allows(
            &manifest(&[STATE_READ_CAPABILITY, "anything.else"]),
            "secrets.get"
        ));
    }
}
