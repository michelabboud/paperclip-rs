//! `acpx_local` parity tombstone (Phase 4 contract section 8).
//!
//! Upstream retired the standalone ACPX adapter
//! (`server/src/adapters/registry.ts:326`): every execution fails
//! loudly with the retired shape and nothing ever spawns. This
//! module mirrors that behavior exactly so a stale `acpx_local`
//! agent config can never degrade into a silent process spawn or a
//! fabricated success. Upstream's `errorCode`/`provider`/`summary`
//! fields have no Rust home (`ExecResult` carries no code field);
//! the code survives here as [`RETIRED_CODE`] and inside the probe
//! error text (contract section 13).

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{Adapter, AdapterError, AdapterEvent, ExecCtx, ExecResult, ProbeOk};

pub const TYPE_ID: &str = "acpx_local";
pub const RETIRED_CODE: &str = "acpx_local_retired";
/// Upstream `retiredAcpxMessage` verbatim
/// (`server/src/adapters/registry.ts:221`).
pub const RETIRED_MESSAGE: &str = "The acpx_local adapter has been retired. Existing Claude and Codex ACPX agents should be migrated to claude_local or codex_local with adapterConfig.engine=\"acp\".";
/// Upstream `testEnvironment` hint (`registry.ts:343` region).
const RETIRED_HINT: &str =
    "Set the agent adapter to claude_local or codex_local and set adapterConfig.engine to acp.";

/// Parity tombstone for the retired `acpx_local` adapter. Holds no
/// config: any config value is accepted and ignored in full so
/// resolution reaches the tombstone instead of a config error
/// (contract section 8).
#[derive(Debug, Clone, Default)]
pub struct AcpxLocalAdapter;

impl AcpxLocalAdapter {
    pub fn new(_config: Value) -> Result<Self, AdapterError> {
        Ok(Self)
    }

    pub fn from_config(config: Value) -> Result<Self, AdapterError> {
        Self::new(config)
    }
}

#[async_trait]
impl Adapter for AcpxLocalAdapter {
    fn type_id(&self) -> &str {
        TYPE_ID
    }

    async fn probe(&self, _ctx: &ExecCtx) -> Result<ProbeOk, AdapterError> {
        Err(AdapterError::Probe(format!(
            "{RETIRED_CODE}: {RETIRED_MESSAGE} {RETIRED_HINT}"
        )))
    }

    async fn execute(
        &self,
        _ctx: &ExecCtx,
        events: mpsc::Sender<AdapterEvent>,
    ) -> Result<ExecResult, AdapterError> {
        let _ = events
            .send(AdapterEvent::Log {
                stream: "stderr",
                chunk: format!("{RETIRED_MESSAGE}\n"),
            })
            .await;
        let _ = events
            .send(AdapterEvent::Meta(json!({
                "adapterType": TYPE_ID,
                "command": "acpx_local-retired",
                "commandNotes": [RETIRED_MESSAGE],
            })))
            .await;
        Ok(ExecResult {
            exit_code: Some(1),
            signal: None,
            timed_out: false,
            error: Some(RETIRED_MESSAGE.to_owned()),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> ExecCtx {
        ExecCtx::new(
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            uuid::Uuid::nil(),
            json!({}),
            std::path::PathBuf::from("/tmp/work"),
        )
    }

    #[test]
    fn new_accepts_empty_and_garbage_config() {
        for config in [
            json!({}),
            json!(null),
            json!("nope"),
            json!([1, 2]),
            json!({ "command": "/definitely/not/real", "engine": "acp" }),
        ] {
            let adapter = AcpxLocalAdapter::new(config.clone()).unwrap();
            assert_eq!(adapter.type_id(), "acpx_local");
            assert_eq!(
                AcpxLocalAdapter::from_config(config).unwrap().type_id(),
                TYPE_ID
            );
        }
    }

    #[tokio::test]
    async fn execute_emits_exact_log_meta_and_result_and_spawns_nothing() {
        // Sentinel exe in a temp dir: if anything spawned it, the
        // marker file it creates would exist after execute.
        let dir = std::env::temp_dir().join(format!("acpx-tombstone-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sentinel = dir.join("sentinel");
        let marker = dir.join("spawned.marker");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::write(
                &sentinel,
                format!("#!/bin/sh\ntouch \"{}\"\n", marker.display()),
            )
            .unwrap();
            let mut perms = std::fs::metadata(&sentinel).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&sentinel, perms).unwrap();
        }
        let mut run_ctx = ctx();
        run_ctx.config = json!({ "command": sentinel.to_string_lossy() });
        let adapter = AcpxLocalAdapter::new(run_ctx.config.clone()).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        let result = adapter.execute(&run_ctx, tx).await.unwrap();
        let log = rx.recv().await.expect("log event");
        assert_eq!(
            log,
            AdapterEvent::Log {
                stream: "stderr",
                chunk: format!("{RETIRED_MESSAGE}\n"),
            }
        );
        let meta = rx.recv().await.expect("meta event");
        assert_eq!(
            meta,
            AdapterEvent::Meta(json!({
                "adapterType": "acpx_local",
                "command": "acpx_local-retired",
                "commandNotes": [RETIRED_MESSAGE],
            }))
        );
        assert!(rx.recv().await.is_none());
        assert_eq!(result.exit_code, Some(1));
        assert_eq!(result.signal, None);
        assert!(!result.timed_out);
        assert_eq!(result.error.as_deref(), Some(RETIRED_MESSAGE));
        assert!(!marker.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn probe_fails_with_code_and_hint() {
        let adapter = AcpxLocalAdapter::new(json!({})).unwrap();
        let err = adapter.probe(&ctx()).await.unwrap_err();
        let text = err.to_string();
        assert!(
            text.contains(RETIRED_CODE),
            "probe error missing code: {text}"
        );
        assert!(
            text.contains(RETIRED_MESSAGE),
            "probe error missing message: {text}"
        );
        assert!(
            text.contains(
                "Set the agent adapter to claude_local or codex_local and set \
                 adapterConfig.engine to acp."
            ),
            "probe error missing hint: {text}"
        );
        assert!(matches!(err, AdapterError::Probe(_)));
    }
}
