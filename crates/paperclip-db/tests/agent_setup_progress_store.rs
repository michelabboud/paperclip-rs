//! W4-24 store tests: agent setup progress (migration 0105).
//!
//! In-memory SQLite only (`Store::connect_memory`). Expiry and
//! update-count forcing goes through the public `pool()` handle,
//! mirroring the TS tests' direct-DB forcing.

use std::future::Future;

use paperclip_db::{Store, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn force_expires_at(store: &Store, id: Uuid, expires_at: &str) {
    sqlx::query("UPDATE agent_setup_progress SET expires_at = ? WHERE id = ?")
        .bind(expires_at)
        .bind(id.to_string())
        .execute(store.pool())
        .await
        .expect("force expires_at");
}

fn items(value: Value) -> String {
    value.to_string()
}

#[test]
fn create_defaults_and_hash_only_storage() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Setup Co", "SU24")
            .await
            .expect("company")
            .id;

        let row = store
            .create_agent_setup_progress(
                cid,
                "aws_connection",
                Some("conn-1"),
                "hash-of-token",
                Some("user-1"),
                "user-1",
            )
            .await
            .expect("create");
        assert_eq!(row.company_id, cid);
        assert_eq!(row.purpose, "aws_connection");
        assert_eq!(row.subject_id.as_deref(), Some("conn-1"));
        assert_eq!(row.token_hash, "hash-of-token");
        assert_eq!(row.status, "waiting");
        assert_eq!(row.items_json, "[]");
        assert_eq!(row.summary, None);
        assert_eq!(row.update_count, 0);
        assert_eq!(row.created_by_user_id.as_deref(), Some("user-1"));
        assert!(row.expires_at > row.created_at, "expires_at is +6h ahead");
    });
}

#[test]
fn set_checklist_replaces_and_cas_guards() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Set Co", "SE24")
            .await
            .expect("company")
            .id;
        let row = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h", None, "board")
            .await
            .expect("create");

        let first = json!([
            {"key": "a", "title": "A", "status": "pending", "detail": null},
            {"key": "b", "title": "B", "status": "in_progress", "detail": "working"}
        ]);
        let saved = store
            .set_agent_setup_checklist(row.id, 0, &items(first.clone()), 2)
            .await
            .expect("set")
            .expect("saved");
        assert_eq!(saved.status, "in_progress");
        assert_eq!(saved.update_count, 1);
        assert_eq!(saved.summary, None);
        assert_eq!(
            serde_json::from_str::<Value>(&saved.items_json).expect("items"),
            first
        );

        // Stale expected count loses the CAS.
        let lost = store
            .set_agent_setup_checklist(row.id, 0, &items(json!([])), 0)
            .await
            .expect("set stale");
        assert!(lost.is_none());

        // Fresh count replaces wholesale (summary cleared too).
        let second = json!([
            {"key": "c", "title": "C", "status": "pending", "detail": null}
        ]);
        let saved2 = store
            .set_agent_setup_checklist(row.id, 1, &items(second.clone()), 1)
            .await
            .expect("set 2")
            .expect("saved 2");
        assert_eq!(saved2.update_count, 2);
        assert_eq!(
            serde_json::from_str::<Value>(&saved2.items_json).expect("items"),
            second
        );
    });
}

#[test]
fn update_item_merge_keep_clear_replace_and_errors() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Item Co", "IT24")
            .await
            .expect("company")
            .id;
        let row = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h", None, "board")
            .await
            .expect("create");
        store
            .set_agent_setup_checklist(
                row.id,
                0,
                &items(json!([
                    {"key": "a", "title": "A", "status": "pending", "detail": "keep-me"},
                    {"key": "b", "title": "B", "status": "pending", "detail": null}
                ])),
                2,
            )
            .await
            .expect("set")
            .expect("saved");

        // detail omitted = keep.
        let updated = store
            .update_agent_setup_item(row.id, 1, "a", "done", None)
            .await
            .expect("update keep");
        let arr = serde_json::from_str::<Value>(&updated.items_json).expect("items");
        assert_eq!(arr[0]["status"], "done");
        assert_eq!(arr[0]["detail"], "keep-me");
        assert_eq!(updated.update_count, 2);

        // detail Some(None) = clear.
        let cleared = store
            .update_agent_setup_item(row.id, 2, "a", "done", Some(None))
            .await
            .expect("update clear");
        let arr = serde_json::from_str::<Value>(&cleared.items_json).expect("items");
        assert_eq!(arr[0]["detail"], Value::Null);

        // detail Some(Some(s)) = replace.
        let replaced = store
            .update_agent_setup_item(row.id, 3, "b", "failed", Some(Some("oops".to_owned())))
            .await
            .expect("update replace");
        let arr = serde_json::from_str::<Value>(&replaced.items_json).expect("items");
        assert_eq!(arr[1]["detail"], "oops");
        assert_eq!(arr[1]["status"], "failed");
        // Other item untouched.
        assert_eq!(arr[0]["status"], "done");

        // Unknown key → NotFound; stale count → Conflict.
        let err = store
            .update_agent_setup_item(row.id, 4, "missing", "done", None)
            .await;
        assert!(matches!(err, Err(StoreError::NotFound(_))), "{err:?}");
        let err = store
            .update_agent_setup_item(row.id, 1, "a", "done", None)
            .await;
        assert!(matches!(err, Err(StoreError::Conflict(_))), "{err:?}");
    });
}

#[test]
fn finish_done_ticks_all_failed_keeps_and_empty_done_rejected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Fin Co", "FN24")
            .await
            .expect("company")
            .id;
        let row = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h", None, "board")
            .await
            .expect("create");

        // Empty + done → InvalidData.
        let err = store
            .finish_agent_setup_progress(row.id, 0, "done", None)
            .await;
        assert!(matches!(err, Err(StoreError::InvalidData(_, _))), "{err:?}");

        store
            .set_agent_setup_checklist(
                row.id,
                0,
                &items(json!([
                    {"key": "a", "title": "A", "status": "pending", "detail": "d"},
                    {"key": "b", "title": "B", "status": "failed", "detail": null}
                ])),
                2,
            )
            .await
            .expect("set")
            .expect("saved");

        let finished = store
            .finish_agent_setup_progress(row.id, 1, "done", Some("all good".to_owned()))
            .await
            .expect("finish");
        assert_eq!(finished.status, "done");
        assert_eq!(finished.summary.as_deref(), Some("all good"));
        let arr = serde_json::from_str::<Value>(&finished.items_json).expect("items");
        assert_eq!(arr[0]["status"], "done");
        assert_eq!(arr[1]["status"], "done");
        assert_eq!(arr[0]["detail"], "d");

        // Failed keeps items verbatim on a second row.
        let row2 = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h2", None, "board")
            .await
            .expect("create 2");
        store
            .set_agent_setup_checklist(
                row2.id,
                0,
                &items(json!([
                    {"key": "a", "title": "A", "status": "in_progress", "detail": null}
                ])),
                1,
            )
            .await
            .expect("set 2")
            .expect("saved 2");
        let failed = store
            .finish_agent_setup_progress(row2.id, 1, "failed", None)
            .await
            .expect("finish failed");
        assert_eq!(failed.status, "failed");
        let arr = serde_json::from_str::<Value>(&failed.items_json).expect("items");
        assert_eq!(arr[0]["status"], "in_progress");
    });
}

#[test]
fn per_create_cleanup_scoped_and_sweep_batches() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Clean Co", "CL24")
            .await
            .expect("company")
            .id;
        let other = store
            .create_company("Other Co", "OT24")
            .await
            .expect("company")
            .id;

        let stale_here = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h1", None, "board")
            .await
            .expect("create stale here");
        let fresh_here = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h2", None, "board")
            .await
            .expect("create fresh here");
        let stale_other = store
            .create_agent_setup_progress(other, "aws_connection", None, "h3", None, "board")
            .await
            .expect("create stale other");

        force_expires_at(&store, stale_here.id, "2020-01-01T00:00:00.000Z").await;
        force_expires_at(&store, stale_other.id, "2020-01-01T00:00:00.000Z").await;
        // 1h past expiry relative to the fresh row's stamp: kept by
        // cleanup (cutoff is now-24h) — force to 23h-past-ish fixed
        // past string instead: use the fresh row expires minus a
        // day via string surgery is brittle; use a 2020 date only
        // for the two stale rows and leave fresh untouched +6h.

        // Creating in cid cleans only cid's stale row.
        let _new = store
            .create_agent_setup_progress(cid, "aws_connection", None, "h4", None, "board")
            .await
            .expect("create triggers cleanup");
        assert!(
            store
                .get_agent_setup_progress(stale_here.id)
                .await
                .expect("get")
                .is_none(),
            "same-company stale row cleaned"
        );
        assert!(
            store
                .get_agent_setup_progress(fresh_here.id)
                .await
                .expect("get")
                .is_some(),
            "fresh row kept"
        );
        assert!(
            store
                .get_agent_setup_progress(stale_other.id)
                .await
                .expect("get")
                .is_some(),
            "other company's stale row untouched by per-create cleanup"
        );

        // Sweep removes the remaining stale row across companies.
        let swept = store
            .sweep_expired_agent_setup_progress()
            .await
            .expect("sweep");
        assert_eq!(swept, 1);
        assert!(
            store
                .get_agent_setup_progress(stale_other.id)
                .await
                .expect("get")
                .is_none()
        );
        assert!(
            store
                .get_agent_setup_progress(fresh_here.id)
                .await
                .expect("get")
                .is_some()
        );
    });
}
