//! W3-16 store tests: composio bounded/single error stamps and
//! setup-audit history (no migration; 0095 substrate). In-memory
//! SQLite only. Harness copied from tool_arcade_store.rs.

use std::future::Future;

use paperclip_db::{NewToolAccessAuditEvent, NewToolApplicationFull, Store};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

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
fn composio_store_bounded_stamp_respects_cutoff() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "CA").await;
        store
            .upsert_app_snapshot(
                cid,
                conn,
                "user-1",
                "key",
                "oldtk",
                "connected",
                r#"[{"id":"a1"}]"#,
                "2026-06-01T11:00:00.000Z",
            )
            .await
            .expect("upsert old");
        store
            .upsert_app_snapshot(
                cid,
                conn,
                "user-1",
                "key",
                "newtk",
                "connected",
                r#"[{"id":"a2"}]"#,
                "2026-06-01T13:00:00.000Z",
            )
            .await
            .expect("upsert new");
        let stamped = store
            .stamp_app_snapshot_errors_bounded(
                cid,
                conn,
                "user-1",
                "key",
                "2026-06-01T14:00:00.000Z",
                "2026-06-01T12:00:00.000Z",
            )
            .await
            .expect("bounded stamp");
        assert_eq!(stamped, 1);
        let rows = store
            .list_app_snapshots(cid, conn, "user-1", "key")
            .await
            .expect("list");
        let old = rows.iter().find(|r| r.toolkit == "oldtk").expect("old");
        let new = rows.iter().find(|r| r.toolkit == "newtk").expect("new");
        assert_eq!(old.error_at.as_deref(), Some("2026-06-01T14:00:00.000Z"));
        assert_eq!(old.accounts, r#"[{"id":"a1"}]"#, "accounts preserved");
        assert_eq!(new.error_at, None, "row after cutoff untouched");
    });
}

#[test]
fn composio_store_stamp_single_preserves_accounts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "CB").await;
        store
            .upsert_app_snapshot(
                cid,
                conn,
                "user-1",
                "key",
                "notion",
                "connected",
                r#"[{"id":"a1"}]"#,
                AT,
            )
            .await
            .expect("upsert");
        assert_eq!(
            store
                .stamp_app_snapshot_error(
                    cid,
                    conn,
                    "user-1",
                    "key",
                    "notion",
                    "2026-06-01T13:00:00.000Z",
                    "2026-06-01T13:00:00.000Z"
                )
                .await
                .expect("stamp single"),
            1
        );
        assert_eq!(
            store
                .stamp_app_snapshot_error(
                    cid,
                    conn,
                    "user-1",
                    "key",
                    "absent",
                    "2026-06-01T13:00:00.000Z",
                    "2026-06-01T13:00:00.000Z"
                )
                .await
                .expect("stamp absent"),
            0,
            "missing toolkit is a no-op"
        );
        let rows = store
            .list_app_snapshots(cid, conn, "user-1", "key")
            .await
            .expect("list");
        assert_eq!(
            rows[0].error_at.as_deref(),
            Some("2026-06-01T13:00:00.000Z")
        );
        assert_eq!(rows[0].accounts, r#"[{"id":"a1"}]"#);
        assert_eq!(
            rows[0].checked_at, AT,
            "checked_at untouched by single stamp"
        );
    });
}

#[test]
fn composio_store_audit_history_filters_company_connection_actor_action_limit128() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "CC").await;
        let (cid2, conn2) = setup(&store, "CD").await;
        let ev = |_company_id: Uuid,
                  connection_id: Uuid,
                  actor_id: &str,
                  action: &str,
                  toolkit: &str| NewToolAccessAuditEvent {
            gateway_id: None,
            gateway_token_id: None,
            gateway_public_id: None,
            client_name: None,
            correlation_id: None,
            connection_id: Some(connection_id),
            catalog_entry_id: None,
            actor_type: "user".to_string(),
            actor_id: Some(actor_id.to_string()),
            action: action.to_string(),
            outcome: "succeeded".to_string(),
            reason_code: None,
            details: json!({ "toolkit": toolkit, "action": "start", "status": "connected" }),
        };
        // NOTE: insert_audit_event stamps created_at with real now;
        // insertion order + v7 ids give deterministic DESC order.
        for (actor, toolkit) in [
            ("user-1", "notion"),
            ("user-1", "slack"),
            ("user-1", "notion"),
        ] {
            store
                .insert_audit_event(
                    cid,
                    &ev(
                        cid,
                        conn,
                        actor,
                        "tool_connection.upstream_app_setup",
                        toolkit,
                    ),
                )
                .await
                .expect("insert audit");
        }
        // Noise: other actor, other action, other connection, other company.
        store
            .insert_audit_event(
                cid,
                &ev(
                    cid,
                    conn,
                    "user-2",
                    "tool_connection.upstream_app_setup",
                    "github",
                ),
            )
            .await
            .expect("insert other actor");
        store
            .insert_audit_event(
                cid,
                &ev(cid, conn, "user-1", "tool_connection.other", "linear"),
            )
            .await
            .expect("insert other action");
        store
            .insert_audit_event(
                cid,
                &ev(
                    cid,
                    conn2,
                    "user-1",
                    "tool_connection.upstream_app_setup",
                    "airtable",
                ),
            )
            .await
            .expect("insert other connection");
        store
            .insert_audit_event(
                cid2,
                &ev(
                    cid2,
                    conn2,
                    "user-1",
                    "tool_connection.upstream_app_setup",
                    "figma",
                ),
            )
            .await
            .expect("insert other company");

        let history = store
            .list_app_setup_audit_toolkits(cid, conn, "user-1", 128)
            .await
            .expect("history");
        assert_eq!(history, vec!["notion".to_string(), "slack".to_string()]);
    });
}

#[test]
fn composio_store_cross_company_fk_rejects() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid_a, _conn_a) = setup(&store, "CE").await;
        let (_cid_b, conn_b) = setup(&store, "CF").await;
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

#[test]
fn composio_store_progress_updates_only_for_current_lease() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "CG").await;
        let lease = Uuid::now_v7();
        let row = store
            .acquire_app_sync_lease(cid, conn, "user-1", "key", lease, AT, false)
            .await
            .expect("acquire")
            .expect("lease");
        assert!(
            store
                .update_app_sync_progress(row.id, lease, 32, 100, 1, AT)
                .await
                .expect("progress")
        );
        assert!(
            !store
                .update_app_sync_progress(row.id, Uuid::now_v7(), 32, 100, 1, AT)
                .await
                .expect("progress wrong lease")
        );
        let current = store
            .get_app_sync(cid, conn, "user-1", "key")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(current.checked, 32);
        assert_eq!(current.total, 100);
        assert_eq!(current.failed, 1);
    });
}
