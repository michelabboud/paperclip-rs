//! W3-36 store tests: plugin registry (migration 0082).
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself.

use std::future::Future;

use paperclip_db::{NewPlugin, Store, StoreError};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

fn plugin(key: &str, version: &str) -> NewPlugin {
    NewPlugin {
        plugin_key: key.to_owned(),
        package_name: format!("@paperclipai/plugin-{key}"),
        version: version.to_owned(),
        api_version: 1,
        categories_json: "[]".to_owned(),
        manifest_json: "{}".to_owned(),
        package_path: None,
    }
}

#[test]
fn install_conflict_and_install_order() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let a = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install a");
        let b = store
            .install_plugin(&plugin("b-key", "2.0.0"))
            .await
            .expect("install b");
        assert_eq!(a.status, "installed");
        assert_eq!(a.install_order, Some(1));
        assert_eq!(b.install_order, Some(2));
        let err = store.install_plugin(&plugin("a-key", "1.0.1")).await;
        match err {
            Err(StoreError::Conflict(msg)) => {
                assert_eq!(msg, "Plugin already installed: a-key");
            }
            other => panic!("expected conflict, got {other:?}"),
        }
        let list = store.list_plugins(None).await.expect("list");
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].plugin_key, "a-key", "install_order ASC");
        let ready = store.list_plugins(Some("ready")).await.expect("ready list");
        assert!(ready.is_empty());
        let installed = store
            .list_plugins(Some("installed"))
            .await
            .expect("installed list");
        assert_eq!(installed.len(), 2);
    });
}

#[test]
fn soft_uninstall_reactivates_same_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let first = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install");
        let removed = store
            .uninstall_plugin(first.id, false)
            .await
            .expect("soft uninstall")
            .expect("row");
        assert_eq!(removed.status, "uninstalled");
        assert_eq!(removed.id, first.id);
        let reinstalled = store
            .install_plugin(&plugin("a-key", "1.1.0"))
            .await
            .expect("reactivate");
        assert_eq!(reinstalled.id, first.id, "same row reactivated");
        assert_eq!(reinstalled.status, "installed");
        assert_eq!(reinstalled.version, "1.1.0");
        assert_eq!(reinstalled.install_order, first.install_order);
        assert_eq!(reinstalled.last_error, None);
    });
}

#[test]
fn purge_hard_deletes_and_cascades_settings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Company PA", "PA")
            .await
            .expect("company")
            .id;
        let row = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install");
        let settings = store
            .upsert_plugin_company_settings(cid, row.id, false, "{}", None)
            .await
            .expect("settings");
        assert!(!settings.enabled);
        let purged = store
            .uninstall_plugin(row.id, true)
            .await
            .expect("purge")
            .expect("pre-delete row");
        assert_eq!(purged.plugin_key, "a-key");
        assert!(store.get_plugin_by_id(row.id).await.expect("get").is_none());
        assert!(
            store
                .get_plugin_company_settings(cid, row.id)
                .await
                .expect("settings after purge")
                .is_none(),
            "company settings cascade with plugin row"
        );
        // Purge of missing row -> None.
        assert!(
            store
                .uninstall_plugin(Uuid::now_v7(), true)
                .await
                .expect("purge missing")
                .is_none()
        );
    });
}

#[test]
fn resolve_uuid_then_key() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let a = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install a");
        let by_id = store
            .resolve_plugin(&a.id.to_string())
            .await
            .expect("resolve id")
            .expect("row");
        assert_eq!(by_id.plugin_key, "a-key");
        let by_key = store
            .resolve_plugin("a-key")
            .await
            .expect("resolve key")
            .expect("row");
        assert_eq!(by_key.id, a.id);
        assert!(
            store
                .resolve_plugin("nope")
                .await
                .expect("unknown")
                .is_none()
        );
        assert!(
            store
                .resolve_plugin(&Uuid::now_v7().to_string())
                .await
                .expect("unknown uuid")
                .is_none(),
            "unknown UUID falls through to key lookup, still none"
        );
    });
}

#[test]
fn status_cas_and_company_settings_upsert() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Company PB", "PB")
            .await
            .expect("company")
            .id;
        let row = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install");
        // CAS with wrong expectation loses.
        let lost = store
            .update_plugin_status_if(row.id, "ready", "disabled", Some("x"))
            .await
            .expect("cas lose");
        assert!(lost.is_none());
        assert_eq!(
            store
                .get_plugin_by_id(row.id)
                .await
                .expect("get")
                .expect("row")
                .status,
            "installed"
        );
        let won = store
            .update_plugin_status_if(row.id, "installed", "ready", None)
            .await
            .expect("cas win")
            .expect("row");
        assert_eq!(won.status, "ready");
        // Plain update on missing row -> None.
        assert!(
            store
                .update_plugin_status(Uuid::now_v7(), "ready", None)
                .await
                .expect("missing update")
                .is_none()
        );
        // Settings: no row by default; upsert inserts then updates in place.
        assert!(
            store
                .get_plugin_company_settings(cid, row.id)
                .await
                .expect("no settings")
                .is_none()
        );
        let first = store
            .upsert_plugin_company_settings(cid, row.id, true, "{\"a\":1}", None)
            .await
            .expect("upsert insert");
        assert!(first.enabled);
        let second = store
            .upsert_plugin_company_settings(cid, row.id, false, "{\"a\":2}", Some("boom"))
            .await
            .expect("upsert update");
        assert_eq!(second.id, first.id, "same row updated");
        assert!(!second.enabled);
        assert_eq!(second.settings_json, "{\"a\":2}");
        assert_eq!(second.last_error.as_deref(), Some("boom"));
    });
}

#[test]
fn plugin_config_row_id_and_last_error_lifecycle() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Company PC", "PC")
            .await
            .expect("company")
            .id;
        let plugin = store
            .install_plugin(&plugin("a-key", "1.0.0"))
            .await
            .expect("install");
        // Legacy row without id (pre-0083 shape): route upsert
        // fills it via COALESCE; registry join backfill happens
        // only at migration time, so seed one directly.
        sqlx::query(
            "INSERT INTO plugin_configs \
             (plugin_id, company_id, config_json, last_error, created_at, updated_at) \
             VALUES ('a-key', ?, '{}', 'stale error', ?, ?)",
        )
        .bind(cid.to_string())
        .bind("2026-06-01T12:00:00.000Z")
        .bind("2026-06-01T12:00:00.000Z")
        .execute(store.pool())
        .await
        .expect("seed legacy row");
        let legacy = store
            .get_plugin_config_row("a-key", cid)
            .await
            .expect("get row")
            .expect("row");
        assert_eq!(legacy.id, None, "orphan legacy row has no id yet");
        assert_eq!(legacy.last_error.as_deref(), Some("stale error"));
        // Plain set fills id and clears last_error.
        store
            .set_plugin_config("a-key", cid, &serde_json::json!({ "x": 1 }))
            .await
            .expect("set config");
        let filled = store
            .get_plugin_config_row("a-key", cid)
            .await
            .expect("get row")
            .expect("row");
        let filled_id = filled.id.expect("id filled on upsert");
        assert_eq!(filled.last_error, None, "upsert clears last_error");
        assert_eq!(filled.config_json, serde_json::json!({ "x": 1 }));
        // Second upsert preserves the same id.
        store
            .set_plugin_config("a-key", cid, &serde_json::json!({ "x": 2 }))
            .await
            .expect("set again");
        let again = store
            .get_plugin_config_row("a-key", cid)
            .await
            .expect("get row")
            .expect("row");
        assert_eq!(again.id, Some(filled_id), "id stable across upserts");
        // Fresh insert gets a generated id distinct from the plugin row id.
        store
            .set_plugin_config("b-key", cid, &serde_json::json!({}))
            .await
            .expect("set b");
        let brow = store
            .get_plugin_config_row("b-key", cid)
            .await
            .expect("get b")
            .expect("row");
        assert!(brow.id.is_some());
        assert_ne!(brow.id, Some(plugin.id));
        // Missing row reads None.
        assert!(
            store
                .get_plugin_config_row("nope", cid)
                .await
                .expect("missing")
                .is_none()
        );
    });
}
