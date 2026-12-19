//! W3-09 Phase A store tests: connection health columns and
//! tool catalog entries (migration 0077).
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from tool_applications_store.rs.

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, Store, ToolCatalogEntryRow, ToolConnectionRow};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_connection(store: &Store, cid: Uuid) -> (Uuid, ToolConnectionRow) {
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
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{id}"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed connection");
    let row = store
        .list_tool_connections(cid)
        .await
        .expect("list")
        .into_iter()
        .find(|row| row.id == id)
        .expect("seeded connection via list");
    (app.id, row)
}

fn entry(cid: Uuid, connection_id: Uuid, name: &str, updated_at: &str) -> ToolCatalogEntryRow {
    ToolCatalogEntryRow {
        id: Uuid::now_v7(),
        company_id: cid,
        application_id: None,
        connection_id,
        entry_kind: "tool".to_owned(),
        name: name.to_owned(),
        tool_name: name.to_owned(),
        title: None,
        description: None,
        input_schema: "{}".to_owned(),
        output_schema: None,
        annotations: "{}".to_owned(),
        ui_meta: None,
        icons: None,
        risk_level: "read".to_owned(),
        is_read_only: true,
        is_write: false,
        is_destructive: false,
        status: "active".to_owned(),
        version: None,
        version_hash: format!("vh-{name}"),
        schema_hash: None,
        first_seen_at: STAMP.to_owned(),
        last_seen_at: STAMP.to_owned(),
        reviewed_at: None,
        reviewed_by_agent_id: None,
        reviewed_by_user_id: None,
        quarantined_at: None,
        quarantine_reason: None,
        created_at: STAMP.to_owned(),
        updated_at: updated_at.to_owned(),
    }
}

#[test]
fn health_defaults_to_unchecked() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CA").await;
        let (_, conn) = make_connection(&store, cid).await;
        assert_eq!(conn.health_status, "unchecked");
        assert_eq!(conn.health_message, None);
        assert_eq!(conn.health_checked_at, None);
        assert_eq!(conn.last_health_at, None);
        assert_eq!(conn.last_catalog_refresh_at, None);
        assert_eq!(conn.last_error, None);
    });
}

#[test]
fn record_health_stamps_and_last_error() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CB").await;
        let other = make_company(&store, "CC").await;
        let (_, conn) = make_connection(&store, cid).await;

        let saved = store
            .record_connection_health(cid, conn.id, "error", "Boom", STAMP)
            .await
            .expect("record")
            .expect("row");
        assert_eq!(saved.health_status, "error");
        assert_eq!(saved.health_message.as_deref(), Some("Boom"));
        assert_eq!(saved.health_checked_at.as_deref(), Some(STAMP));
        assert_eq!(saved.last_health_at.as_deref(), Some(STAMP));
        assert_eq!(saved.last_error.as_deref(), Some("Boom"));
        assert_eq!(saved.last_catalog_refresh_at, None);

        let saved = store
            .record_connection_health(cid, conn.id, "ok", "Fine", STAMP)
            .await
            .expect("record ok")
            .expect("row");
        assert_eq!(saved.last_error, None);

        assert!(
            store
                .record_connection_health(other, conn.id, "error", "Boom", STAMP)
                .await
                .expect("cross")
                .is_none()
        );
        assert!(
            store
                .record_connection_health(cid, Uuid::new_v4(), "error", "Boom", STAMP)
                .await
                .expect("missing")
                .is_none()
        );
    });
}

#[test]
fn record_refresh_success_stamps_all() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CD").await;
        let (_, conn) = make_connection(&store, cid).await;
        let saved = store
            .record_connection_health(cid, conn.id, "error", "Boom", STAMP)
            .await
            .expect("record")
            .expect("row");
        assert_eq!(saved.last_error.as_deref(), Some("Boom"));

        let saved = store
            .record_catalog_refresh_success(cid, conn.id, STAMP)
            .await
            .expect("refresh")
            .expect("row");
        assert_eq!(saved.health_status, "ok");
        assert_eq!(
            saved.health_message.as_deref(),
            Some("Tool catalog refreshed.")
        );
        assert_eq!(saved.health_checked_at.as_deref(), Some(STAMP));
        assert_eq!(saved.last_health_at.as_deref(), Some(STAMP));
        assert_eq!(saved.last_catalog_refresh_at.as_deref(), Some(STAMP));
        assert_eq!(saved.last_error, None);
    });
}

#[test]
fn catalog_upsert_preserves_identity() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CE").await;
        let (_, conn) = make_connection(&store, cid).await;

        let mut first = entry(cid, conn.id, "tool-a", STAMP);
        first.title = Some("Title A".to_owned());
        store
            .apply_catalog_chunk(&[first.clone()])
            .await
            .expect("apply first");

        let mut second = entry(cid, conn.id, "tool-a", "2026-06-02T12:00:00.000Z");
        second.title = Some("Title B".to_owned());
        second.status = "quarantined".to_owned();
        second.quarantine_reason = Some("pending_review".to_owned());
        store
            .apply_catalog_chunk(&[second])
            .await
            .expect("apply second");

        let rows = store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, first.id);
        assert_eq!(rows[0].first_seen_at, STAMP);
        assert_eq!(rows[0].created_at, STAMP);
        assert_eq!(rows[0].title.as_deref(), Some("Title B"));
        assert_eq!(rows[0].status, "quarantined");
        assert_eq!(rows[0].updated_at, "2026-06-02T12:00:00.000Z");
    });
}

#[test]
fn catalog_list_orders_updated_desc_id_desc() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CF").await;
        let (_, conn) = make_connection(&store, cid).await;
        let tie_low = Uuid::parse_str("00000000-0000-7000-8000-000000000001").expect("uuid");
        let tie_high = Uuid::parse_str("00000000-0000-7000-8000-000000000002").expect("uuid");
        let a = entry(cid, conn.id, "old", "2026-06-01T12:00:00.000Z");
        let mut b = entry(cid, conn.id, "tie", "2026-06-02T12:00:00.000Z");
        b.id = tie_high;
        b.status = "quarantined".to_owned();
        let mut c = entry(cid, conn.id, "tie2", "2026-06-02T12:00:00.000Z");
        c.id = tie_low;
        store
            .apply_catalog_chunk(&[a, b, c])
            .await
            .expect("apply");
        let rows = store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].updated_at, "2026-06-02T12:00:00.000Z");
        assert_eq!(rows[0].id, tie_high);
        assert_eq!(rows[2].name, "old");
        assert!(rows.iter().any(|row| row.status == "quarantined"));
    });
}

#[test]
fn catalog_removal_sweep_marks_only_given() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CG").await;
        let (_, conn) = make_connection(&store, cid).await;
        let gone = entry(cid, conn.id, "gone", STAMP);
        let kept = entry(cid, conn.id, "kept", STAMP);
        store
            .apply_catalog_chunk(&[gone.clone(), kept.clone()])
            .await
            .expect("apply");

        store
            .mark_catalog_entries_removed(
                cid,
                conn.id,
                &[gone.id],
                "removed",
                "provider_tool_removed",
                "2026-06-03T12:00:00.000Z",
            )
            .await
            .expect("sweep");
        let rows = store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        let gone_row = rows.iter().find(|row| row.id == gone.id).expect("gone row");
        assert_eq!(gone_row.status, "removed");
        assert_eq!(
            gone_row.quarantine_reason.as_deref(),
            Some("provider_tool_removed")
        );
        let kept_row = rows.iter().find(|row| row.id == kept.id).expect("kept row");
        assert_eq!(kept_row.status, "active");
    });
}

#[test]
fn catalog_chunk_failure_leaves_earlier_chunk_committed() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CH").await;
        let (_, conn) = make_connection(&store, cid).await;
        let good = entry(cid, conn.id, "good", STAMP);
        store
            .apply_catalog_chunk(&[good])
            .await
            .expect("apply good chunk");

        let mut bad = entry(cid, conn.id, "bad", STAMP);
        bad.connection_id = Uuid::new_v4();
        assert!(store.apply_catalog_chunk(&[bad]).await.is_err());
        let rows = store
            .list_tool_catalog_entries(cid, conn.id)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "good");
    });
}

#[test]
fn catalog_list_is_company_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "CI").await;
        let other = make_company(&store, "CJ").await;
        let (_, conn) = make_connection(&store, cid).await;
        store
            .apply_catalog_chunk(&[entry(cid, conn.id, "tool", STAMP)])
            .await
            .expect("apply");
        let foreign = store
            .list_tool_catalog_entries(other, conn.id)
            .await
            .expect("foreign list");
        assert!(foreign.is_empty());
        let _ = json!(null);
    });
}
