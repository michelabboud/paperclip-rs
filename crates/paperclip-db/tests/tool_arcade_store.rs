//! W3-15 store tests: aggregator app snapshots + sync leases
//! (migration 0095). In-memory SQLite only
//! (`Store::connect_memory`), created by each test itself.
//! Harness copied from tool_content_deletion_store.rs.

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT_PLUS_3M: &str = "2026-06-01T12:03:00.000Z";
const AT_PLUS_5M: &str = "2026-06-01T12:05:00.000Z";
const AT_PLUS_6M: &str = "2026-06-01T12:06:00.000Z";
const AT_PLUS_11M: &str = "2026-06-01T12:11:00.000Z";

async fn setup(store: &Store, prefix: &str) -> (Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let app = store
        .create_tool_application(
            cid,
            &NewToolApplicationFull {
                application_key: Some("app-1".to_owned()),
                name: "App".to_owned(),
                type_: "rest_api".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("create app");
    let conn_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
    )
    .bind(conn_id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{conn_id}"))
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed connection");
    (cid, conn_id)
}

#[test]
fn arcade_store_roundtrip_upsert_prune_stamp() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "AA").await;
        let row = store
            .upsert_app_snapshot(
                cid,
                conn,
                "user-1",
                "key-v1",
                "notion",
                "connected",
                r#"[{"id":"a1"}]"#,
                AT,
            )
            .await
            .expect("upsert");
        assert_eq!(row.status, "connected");
        assert_eq!(row.credential_key, "key-v1");
        assert_eq!(row.error_at, None);

        // Upsert rotates credential_key in place (same row id).
        let rotated = store
            .upsert_app_snapshot(
                cid,
                conn,
                "user-1",
                "key-v2",
                "notion",
                "connected",
                r#"[{"id":"a2"}]"#,
                AT,
            )
            .await
            .expect("upsert rotate");
        assert_eq!(rotated.id, row.id);
        assert_eq!(rotated.credential_key, "key-v2");

        let listed = store
            .list_app_snapshots(cid, conn, "user-1", "key-v2")
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].toolkit, "notion");
        // Old key reads empty (filtered reads hide rotated rows).
        assert!(
            store
                .list_app_snapshots(cid, conn, "user-1", "key-v1")
                .await
                .expect("list old key")
                .is_empty()
        );

        // Stamp preserves accounts/status, sets error_at.
        assert_eq!(
            store
                .stamp_app_snapshot_errors(cid, conn, "user-1", "key-v2", AT_PLUS_3M)
                .await
                .expect("stamp"),
            1
        );
        let stamped = store
            .list_app_snapshots(cid, conn, "user-1", "key-v2")
            .await
            .expect("list stamped");
        assert_eq!(stamped[0].error_at.as_deref(), Some(AT_PLUS_3M));
        assert_eq!(stamped[0].accounts, r#"[{"id":"a2"}]"#);
        assert_eq!(stamped[0].status, "connected");

        // Prune-by-update: row persists, emptied.
        assert_eq!(
            store
                .prune_app_snapshots(cid, conn, "user-1", "key-v2", AT_PLUS_5M)
                .await
                .expect("prune"),
            1
        );
        let pruned = store
            .list_app_snapshots(cid, conn, "user-1", "key-v2")
            .await
            .expect("list pruned");
        assert_eq!(pruned.len(), 1, "row retained after prune");
        assert_eq!(pruned[0].accounts, "[]");
        assert_eq!(pruned[0].status, "not_connected");
        assert_eq!(pruned[0].error_at, None);
    });
}

#[test]
fn arcade_store_lease_guards() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "AB").await;
        let lease1 = Uuid::now_v7();
        let first = store
            .acquire_app_sync_lease(cid, conn, "user-1", "key", lease1, AT, false)
            .await
            .expect("acquire")
            .expect("first lease");
        assert_eq!(first.status, "syncing");
        assert_eq!(first.lease_id, lease1);

        // Fresh syncing lease blocks re-acquire (both force legs blocked by lease).
        assert!(
            store
                .acquire_app_sync_lease(cid, conn, "user-1", "key", Uuid::now_v7(), AT, true)
                .await
                .expect("acquire during lease")
                .is_none()
        );
        assert!(
            store
                .acquire_app_sync_lease(
                    cid,
                    conn,
                    "user-1",
                    "key",
                    Uuid::now_v7(),
                    AT_PLUS_3M,
                    false
                )
                .await
                .expect("acquire at +3m")
                .is_none()
        );

        // Lease expired (>4m): reclaim succeeds.
        let lease2 = Uuid::now_v7();
        let second = store
            .acquire_app_sync_lease(cid, conn, "user-1", "key", lease2, AT_PLUS_5M, false)
            .await
            .expect("reclaim")
            .expect("reclaimed lease");
        assert_eq!(second.lease_id, lease2);
        assert_eq!(second.id, first.id);

        // Stale lease cannot finish.
        assert!(
            !store
                .finish_app_sync(
                    first.id,
                    lease1,
                    "ready",
                    1,
                    1,
                    0,
                    Some(AT_PLUS_5M),
                    AT_PLUS_5M
                )
                .await
                .expect("finish stale")
        );
        assert!(
            store
                .finish_app_sync(
                    second.id,
                    lease2,
                    "ready",
                    3,
                    3,
                    0,
                    Some(AT_PLUS_5M),
                    AT_PLUS_5M
                )
                .await
                .expect("finish fresh")
        );

        // Fresh ready within TTL: non-force no-op, force re-acquires.
        assert!(
            store
                .acquire_app_sync_lease(
                    cid,
                    conn,
                    "user-1",
                    "key",
                    Uuid::now_v7(),
                    AT_PLUS_6M,
                    false
                )
                .await
                .expect("acquire fresh ready")
                .is_none()
        );
        let forced = store
            .acquire_app_sync_lease(cid, conn, "user-1", "key", Uuid::now_v7(), AT_PLUS_6M, true)
            .await
            .expect("forced acquire")
            .expect("forced lease");
        assert_eq!(forced.checked, 0, "acquire zeroes counters");

        // Error finish keeps last_completed_at.
        assert!(
            store
                .finish_app_sync(
                    forced.id,
                    forced.lease_id,
                    "error",
                    0,
                    0,
                    1,
                    None,
                    AT_PLUS_6M
                )
                .await
                .expect("finish error")
        );
        let row = store
            .get_app_sync(cid, conn, "user-1", "key")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.status, "error");
        assert_eq!(row.failed, 1);
        assert_eq!(row.last_completed_at.as_deref(), Some(AT_PLUS_5M));

        // TTL expiry: error state re-acquirable non-force at +11m.
        assert!(
            store
                .acquire_app_sync_lease(
                    cid,
                    conn,
                    "user-1",
                    "key",
                    Uuid::now_v7(),
                    AT_PLUS_11M,
                    false
                )
                .await
                .expect("acquire after error")
                .is_some()
        );
    });
}

#[test]
fn arcade_store_cross_company_fk_rejects() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid_a, _conn_a) = setup(&store, "AC").await;
        let (_cid_b, conn_b) = setup(&store, "AD").await;
        let err = store
            .upsert_app_snapshot(
                cid_a,
                conn_b,
                "user-1",
                "key",
                "notion",
                "connected",
                "[]",
                AT,
            )
            .await;
        assert!(err.is_err(), "cross-company composite FK must reject");
    });
}
