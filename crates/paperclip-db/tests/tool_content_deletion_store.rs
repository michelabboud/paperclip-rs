//! W3-14 store tests: stored-content deletion jobs
//! (migration 0078): dedupe/restart semantics, CAS writes,
//! claim ordering.
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from tool_catalog_store.rs.

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, Store};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-02T12:00:00.000Z";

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
fn first_request_creates_and_second_requested_is_idempotent() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DA").await;
        let (row, created) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(created);
        assert_eq!(row.status, "pending");
        assert_eq!(row.reason, "requested");
        assert_eq!(row.requested_at, AT);
        assert_eq!(row.attempts, 0);
        let progress: serde_json::Value =
            serde_json::from_str(&row.progress).expect("progress json");
        assert_eq!(progress["phase"], "invocations");
        assert_eq!(progress["waiting"], false);
        assert_eq!(progress["counts"]["toolCalls"], 0);

        let (again, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "user",
                Some("user-1"),
                "requested",
                AT2,
            )
            .await
            .expect("second request");
        assert!(!created);
        assert_eq!(again.id, row.id);
        assert_eq!(again.requested_at, AT);
    });
}

#[test]
fn system_reason_upgrades_and_restart_preserves_counts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DB").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        // Seed progress counts, then restart with a system reason.
        let progress = json!({
            "phase": "runs", "waiting": false, "cursor": null, "runCursor": null,
            "currentRun": null, "pendingRuns": [],
            "counts": { "toolCalls": 7, "approvals": 0, "auditEvents": 0,
                        "appViews": 0, "runs": 3, "runsInProgress": 2,
                        "itemsInProgress": 5 },
        })
        .to_string();
        assert!(
            store
                .save_content_deletion_progress(row.id, AT, &progress, AT)
                .await
                .expect("save progress")
        );

        let (restarted, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "system",
                None,
                "connection_removed",
                AT2,
            )
            .await
            .expect("restart");
        assert!(!created);
        assert_eq!(restarted.id, row.id);
        assert_eq!(restarted.reason, "connection_removed");
        assert_eq!(restarted.requested_at, AT2);
        let progress: serde_json::Value =
            serde_json::from_str(&restarted.progress).expect("progress json");
        assert_eq!(progress["phase"], "invocations");
        assert_eq!(progress["counts"]["toolCalls"], 7);
        assert_eq!(progress["counts"]["runs"], 3);
        assert_eq!(progress["counts"]["itemsInProgress"], 0);
        assert_eq!(progress["counts"]["runsInProgress"], 0);

        // A later requested re-request restarts in place but
        // keeps the system reason, refreshing requested_at.
        let (again, created) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("requested over system");
        assert!(!created);
        assert_eq!(again.reason, "connection_removed");
        assert_eq!(again.requested_at, AT);
    });
}

#[test]
fn partial_unique_blocks_second_pending_until_completed() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DC").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        let dup = sqlx::query(
            "INSERT INTO tool_connection_content_deletions \
             (id, company_id, connection_id, requested_by_actor_type, requested_at, \
              created_at, updated_at) VALUES (?, ?, ?, 'user', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await;
        assert!(
            dup.is_err(),
            "second pending must violate the partial unique"
        );

        assert!(
            store
                .complete_content_deletion(row.id, AT, AT)
                .await
                .expect("complete")
        );
        let (next, created) = store
            .request_connection_content_deletion(
                cid,
                conn,
                "user",
                Some("user-1"),
                "requested",
                AT2,
            )
            .await
            .expect("request after completion");
        assert!(created);
        assert_ne!(next.id, row.id);
    });
}

#[test]
fn claim_due_respects_not_before_and_latest_orders() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DD").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(
            store
                .fail_content_deletion(row.id, AT, "boom", AT)
                .await
                .expect("fail")
        );
        // not_before = AT + 30s: not due at AT, due at AT2.
        assert!(
            store
                .claim_due_content_deletions(10, AT)
                .await
                .expect("claim early")
                .is_empty()
        );
        let due = store
            .claim_due_content_deletions(10, AT2)
            .await
            .expect("claim due");
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempts, 1);
        assert_eq!(due[0].last_error.as_deref(), Some("boom"));
        assert_eq!(
            due[0].not_before.as_deref(),
            Some("2026-06-01T12:00:30.000Z")
        );

        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.id, row.id);
        assert!(
            store
                .latest_connection_content_deletion(cid, Uuid::new_v4())
                .await
                .expect("latest foreign")
                .is_none()
        );
    });
}

#[test]
fn cas_writes_reject_stale_expected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DE").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        assert!(
            !store
                .save_content_deletion_progress(row.id, AT2, "{}", AT2)
                .await
                .expect("save stale")
        );
        assert!(
            !store
                .complete_content_deletion(row.id, AT2, AT2)
                .await
                .expect("complete stale")
        );
        assert!(
            store
                .complete_content_deletion(row.id, AT, AT2)
                .await
                .expect("complete fresh")
        );
        assert!(
            !store
                .complete_content_deletion(row.id, AT2, AT2)
                .await
                .expect("complete again")
        );
        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.status, "completed");
        assert_eq!(latest.completed_at.as_deref(), Some(AT2));
        assert_eq!(latest.last_error, None);
    });
}

#[test]
fn fail_truncates_error_to_500() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, conn) = setup(&store, "DF").await;
        let (row, _) = store
            .request_connection_content_deletion(cid, conn, "user", Some("user-1"), "requested", AT)
            .await
            .expect("request");
        let long = "x".repeat(600);
        assert!(
            store
                .fail_content_deletion(row.id, AT, &long, AT)
                .await
                .expect("fail")
        );
        let latest = store
            .latest_connection_content_deletion(cid, conn)
            .await
            .expect("latest")
            .expect("row");
        assert_eq!(latest.last_error.expect("error").chars().count(), 500);
        assert_eq!(latest.attempts, 1);
    });
}
