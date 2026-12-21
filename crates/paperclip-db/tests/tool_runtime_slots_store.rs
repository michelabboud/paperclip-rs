//! W3-26 store tests: `tool_runtime_slots` +
//! `tool_runtime_metric_counters` ops and the
//! `tool_call_events.runtime_slot_id` FK (migration 0097).
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{NewToolApplicationFull, NewToolRuntimeSlot, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-02T12:00:00.000Z";

fn sample(slot_key: &str) -> NewToolRuntimeSlot {
    NewToolRuntimeSlot {
        application_id: None,
        connection_id: None,
        project_workspace_id: None,
        execution_workspace_id: None,
        issue_id: None,
        owner_scope_type: "connection".to_owned(),
        owner_scope_id: None,
        runtime_kind: "local_stdio".to_owned(),
        slot_key: slot_key.to_owned(),
        status: "stopped".to_owned(),
        reuse_key: None,
        workspace_scope: None,
        credential_scope_hash: None,
        provider: Some("paperclip".to_owned()),
        provider_ref: Some("template:paperclip.echo-calculator-time".to_owned()),
        process_id: None,
        command_template_key: Some("paperclip.echo-calculator-time".to_owned()),
        health_status: "unchecked".to_owned(),
        health_message: None,
        last_health_check_at: None,
        last_started_at: None,
        started_at: None,
        stopped_at: None,
        last_used_at: None,
        idle_expires_at: None,
        idle_deadline_at: None,
        last_error: None,
        metadata: "{\"templateId\":\"paperclip.echo-calculator-time\"}".to_owned(),
    }
}

async fn make_connection(store: &Store, cid: Uuid) -> Uuid {
    let app = store
        .create_tool_application(
            cid,
            &NewToolApplicationFull {
                application_key: Some("app-1".to_owned()),
                name: "App".to_owned(),
                type_: "mcp_stdio".to_owned(),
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
         VALUES (?, ?, ?, 'Conn', ?, 'local_stdio', 'active', ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(app.id.to_string())
    .bind(format!("conn/{id}"))
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

#[test]
fn create_list_order_and_get_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS1").await.expect("company").id;
        let other = store
            .create_company("Other", "RS2")
            .await
            .expect("company2")
            .id;
        let first = store
            .create_runtime_slot(cid, &sample("mcp:one"))
            .await
            .expect("create one");
        let second = store
            .create_runtime_slot(cid, &sample("mcp:two"))
            .await
            .expect("create two");
        // Touch `second` with a later stamp so list order is
        // deterministic: updated_at DESC puts it first.
        // (Far-future stamp: create stamps real now().)
        let mut touched = second.clone();
        touched.updated_at = "2999-01-01T00:00:00.000Z".to_owned();
        store
            .update_runtime_slot(cid, &touched)
            .await
            .expect("touch second");
        let all = store.list_runtime_slots(cid).await.expect("list");
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, second.id);
        assert_eq!(all[1].id, first.id);
        assert_eq!(all[0].status, "stopped");
        assert_eq!(all[0].health_status, "unchecked");
        assert_eq!(all[0].runtime_kind, "local_stdio");
        let got = store
            .get_runtime_slot(cid, first.id)
            .await
            .expect("get")
            .expect("present");
        assert_eq!(got.slot_key, "mcp:one");
        assert_eq!(
            got.provider_ref.as_deref(),
            Some("template:paperclip.echo-calculator-time")
        );
        let by_key = store
            .get_runtime_slot_by_key(cid, "mcp:two")
            .await
            .expect("get by key")
            .expect("present");
        assert_eq!(by_key.id, second.id);
        // Cross-company fence.
        assert!(
            store
                .get_runtime_slot(other, first.id)
                .await
                .expect("cross get")
                .is_none()
        );
        assert!(
            store
                .get_runtime_slot_by_key(other, "mcp:one")
                .await
                .expect("cross key")
                .is_none()
        );
        assert!(
            store
                .list_runtime_slots(other)
                .await
                .expect("cross list")
                .is_empty()
        );
    });
}

#[test]
fn duplicate_slot_key_surfaces_store_error() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS3").await.expect("company").id;
        store
            .create_runtime_slot(cid, &sample("mcp:dup"))
            .await
            .expect("first");
        let err = store
            .create_runtime_slot(cid, &sample("mcp:dup"))
            .await
            .expect_err("duplicate must fail");
        assert!(err.to_string().contains("UNIQUE"), "{err}");
    });
}

#[test]
fn ensure_returns_existing_unchanged() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS4").await.expect("company").id;
        let created = store
            .ensure_runtime_slot(cid, &sample("mcp:conn"))
            .await
            .expect("ensure create");
        let mut variant = sample("mcp:conn");
        variant.status = "running".to_owned();
        variant.provider_ref = Some("local-stdio:host:xyz".to_owned());
        let again = store
            .ensure_runtime_slot(cid, &variant)
            .await
            .expect("ensure existing");
        assert_eq!(again.id, created.id);
        assert_eq!(again.status, "stopped");
        assert_eq!(
            again.provider_ref.as_deref(),
            Some("template:paperclip.echo-calculator-time")
        );
        assert_eq!(store.list_runtime_slots(cid).await.expect("list").len(), 1);
    });
}

#[test]
fn health_update_by_connection_only() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS5").await.expect("company").id;
        let other = store
            .create_company("Other", "RS6")
            .await
            .expect("company2")
            .id;
        let conn = make_connection(&store, cid).await;
        let mut new = sample("mcp:health");
        new.connection_id = Some(conn);
        new.owner_scope_id = Some(conn.to_string());
        let slot = store
            .create_runtime_slot(cid, &new)
            .await
            .expect("create slot");
        // A slot in another company must not be touched even
        // if it (incorrectly) shared the connection id —
        // connection ids are unique, but the company fence
        // still applies.
        let mut foreign = sample("mcp:foreign");
        foreign.connection_id = Some(conn);
        let foreign_slot = store
            .create_runtime_slot(other, &foreign)
            .await
            .expect("create foreign");
        store
            .update_runtime_slot_health_by_connection(
                cid,
                conn,
                "ok",
                Some("Approved stdio template is ready."),
                AT2,
            )
            .await
            .expect("health update");
        let got = store
            .get_runtime_slot(cid, slot.id)
            .await
            .expect("get")
            .expect("present");
        assert_eq!(got.health_status, "ok");
        assert_eq!(
            got.health_message.as_deref(),
            Some("Approved stdio template is ready.")
        );
        assert_eq!(got.last_health_check_at.as_deref(), Some(AT2));
        assert_eq!(got.updated_at, AT2);
        assert_eq!(got.status, "stopped");
        let untouched = store
            .get_runtime_slot(other, foreign_slot.id)
            .await
            .expect("get foreign")
            .expect("present");
        assert_eq!(untouched.health_status, "unchecked");
    });
}

#[test]
fn expiring_list_filters_status_and_deadline() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS7").await.expect("company").id;
        let mut past = sample("mcp:past");
        past.status = "running".to_owned();
        past.idle_deadline_at = Some(AT.to_owned());
        let past_row = store
            .create_runtime_slot(cid, &past)
            .await
            .expect("past slot");
        let mut future = sample("mcp:future");
        future.status = "idle".to_owned();
        future.idle_expires_at = Some(AT2.to_owned());
        store
            .create_runtime_slot(cid, &future)
            .await
            .expect("future slot");
        let mut stopped = sample("mcp:stopped");
        stopped.idle_deadline_at = Some(AT.to_owned());
        store
            .create_runtime_slot(cid, &stopped)
            .await
            .expect("stopped slot");
        let mut no_deadline = sample("mcp:open");
        no_deadline.status = "running".to_owned();
        store
            .create_runtime_slot(cid, &no_deadline)
            .await
            .expect("open slot");
        let expiring = store
            .list_runtime_slots_expiring(cid, AT)
            .await
            .expect("expiring");
        assert_eq!(expiring.len(), 1);
        assert_eq!(expiring[0].id, past_row.id);
    });
}

#[test]
fn metric_counters_increment_and_sum() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "RS8").await.expect("company").id;
        let other = store
            .create_company("Other", "RS9")
            .await
            .expect("company2")
            .id;
        store
            .increment_runtime_metric(cid, "audit_write_failure", AT, AT)
            .await
            .expect("inc 1");
        store
            .increment_runtime_metric(cid, "audit_write_failure", AT, AT)
            .await
            .expect("inc 2");
        store
            .increment_runtime_metric(cid, "audit_write_failure", AT2, AT2)
            .await
            .expect("inc later bucket");
        assert_eq!(
            store
                .sum_runtime_metric(cid, "audit_write_failure", AT)
                .await
                .expect("sum all"),
            3
        );
        assert_eq!(
            store
                .sum_runtime_metric(cid, "audit_write_failure", AT2)
                .await
                .expect("sum since later"),
            1
        );
        assert_eq!(
            store
                .sum_runtime_metric(other, "audit_write_failure", AT)
                .await
                .expect("sum cross"),
            0
        );
        assert_eq!(
            store
                .sum_runtime_metric(cid, "other_metric", AT)
                .await
                .expect("sum unknown metric"),
            0
        );
    });
}

#[test]
fn call_event_runtime_slot_fk_set_null_on_delete() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Co", "RS10")
            .await
            .expect("company")
            .id;
        let slot = store
            .create_runtime_slot(cid, &sample("mcp:fk"))
            .await
            .expect("slot");
        let event_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_call_events \
             (id, company_id, event_type, runtime_slot_id, created_at) \
             VALUES (?, ?, 'call_completed', ?, ?)",
        )
        .bind(event_id.to_string())
        .bind(cid.to_string())
        .bind(slot.id.to_string())
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed call event");
        // FK rejects a bogus slot id.
        let bogus = sqlx::query(
            "INSERT INTO tool_call_events \
             (id, company_id, event_type, runtime_slot_id, created_at) \
             VALUES (?, ?, 'call_completed', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(Uuid::now_v7().to_string())
        .bind(AT)
        .execute(store.pool())
        .await;
        assert!(bogus.is_err(), "bogus runtime_slot_id must violate FK");
        // Deleting the slot nulls the event column (SET NULL).
        sqlx::query("DELETE FROM tool_runtime_slots WHERE id = ?")
            .bind(slot.id.to_string())
            .execute(store.pool())
            .await
            .expect("delete slot");
        let after: Option<String> =
            sqlx::query_scalar("SELECT runtime_slot_id FROM tool_call_events WHERE id = ?")
                .bind(event_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("read event");
        assert_eq!(after, None);
    });
}
