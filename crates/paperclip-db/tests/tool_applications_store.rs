//! W3-06 store tests: standalone tool application lifecycle
//! (migration 0076 columns + create/update/delete).
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from recovery_actions_store.rs.

use std::future::Future;

use paperclip_db::{
    DeleteToolApplicationOutcome, NewToolApplicationFull, Store, StoreError, ToolApplicationPatch,
};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";
const NAME_CONFLICT: &str = "A tool access record with that name already exists";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_agent(store: &Store, company_id: Uuid) -> Uuid {
    store
        .create_agent(
            company_id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
        .id
}

fn full_input(name: &str) -> NewToolApplicationFull {
    NewToolApplicationFull {
        application_key: Some("key-1".to_owned()),
        name: name.to_owned(),
        type_: "rest_api".to_owned(),
        status: "active".to_owned(),
        description: Some("Desc".to_owned()),
        plugin_id: Some("plugin-1".to_owned()),
        owner_agent_id: None,
        owner_user_id: Some("user-9".to_owned()),
        metadata: "{\"a\":1}".to_owned(),
    }
}

async fn seed_connection(
    store: &Store,
    company_id: Uuid,
    application_id: Uuid,
    status: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         transport, status, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'rest_api', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(application_id.to_string())
    .bind(format!("Conn {id}"))
    .bind(format!("conn/{id}"))
    .bind(status)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

#[test]
fn create_round_trips_all_fields() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TA").await;
        let agent = make_agent(&store, cid).await;
        let mut input = full_input("My App");
        input.owner_agent_id = Some(agent);
        let saved = store
            .create_tool_application(cid, &input)
            .await
            .expect("create");
        assert_eq!(saved.company_id, cid);
        assert_eq!(saved.application_key.as_deref(), Some("key-1"));
        assert_eq!(saved.name, "My App");
        assert_eq!(saved.description.as_deref(), Some("Desc"));
        assert_eq!(saved.type_, "rest_api");
        assert_eq!(saved.status, "active");
        assert_eq!(saved.plugin_id.as_deref(), Some("plugin-1"));
        assert_eq!(saved.owner_agent_id, Some(agent));
        assert_eq!(saved.owner_user_id.as_deref(), Some("user-9"));
        assert_eq!(saved.metadata, "{\"a\":1}");
        assert_eq!(saved.archived_at, None);
    });
}

#[test]
fn create_duplicate_name_and_key_conflict() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TB").await;
        store
            .create_tool_application(cid, &full_input("App One"))
            .await
            .expect("create");

        let mut same_name = full_input("App One");
        same_name.application_key = Some("other-key".to_owned());
        let err = store
            .create_tool_application(cid, &same_name)
            .await
            .expect_err("duplicate name");
        assert!(matches!(err, StoreError::Conflict(ref m) if m == NAME_CONFLICT));

        let mut same_key = full_input("App Two");
        let err = store
            .create_tool_application(cid, &same_key)
            .await
            .expect_err("duplicate key");
        assert!(matches!(err, StoreError::Conflict(ref m) if m == NAME_CONFLICT));
        same_key.application_key = None;
        store
            .create_tool_application(cid, &same_key)
            .await
            .expect("null keys do not collide");
    });
}

#[test]
fn update_keeps_none_and_applies_some() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TC").await;
        let saved = store
            .create_tool_application(cid, &full_input("App"))
            .await
            .expect("create");

        let patch = ToolApplicationPatch {
            description: Some(String::new()),
            status: Some("disabled".to_owned()),
            metadata: Some("{\"b\":2}".to_owned()),
            ..ToolApplicationPatch::default()
        };
        let updated = store
            .update_tool_application(cid, saved.id, &patch)
            .await
            .expect("update")
            .expect("row");
        assert_eq!(updated.name, "App");
        assert_eq!(updated.description.as_deref(), Some(""));
        assert_eq!(updated.status, "disabled");
        assert_eq!(updated.metadata, "{\"b\":2}");
        assert_eq!(updated.plugin_id.as_deref(), Some("plugin-1"));
        assert_eq!(updated.type_, "rest_api");
        assert_eq!(updated.application_key.as_deref(), Some("key-1"));
    });
}

#[test]
fn update_rename_conflict_and_same_name_ok() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TD").await;
        let mut first = full_input("First");
        first.application_key = Some("k1".to_owned());
        store
            .create_tool_application(cid, &first)
            .await
            .expect("first");
        let mut second = full_input("Second");
        second.application_key = Some("k2".to_owned());
        let second = store
            .create_tool_application(cid, &second)
            .await
            .expect("second");

        let rename = ToolApplicationPatch {
            name: Some("First".to_owned()),
            ..ToolApplicationPatch::default()
        };
        let err = store
            .update_tool_application(cid, second.id, &rename)
            .await
            .expect_err("rename onto taken");
        assert!(matches!(err, StoreError::Conflict(ref m) if m == NAME_CONFLICT));

        let same = ToolApplicationPatch {
            name: Some("Second".to_owned()),
            ..ToolApplicationPatch::default()
        };
        let ok = store
            .update_tool_application(cid, second.id, &same)
            .await
            .expect("same name update")
            .expect("row");
        assert_eq!(ok.name, "Second");
    });
}

#[test]
fn update_missing_and_cross_company_are_none() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TE").await;
        let other = make_company(&store, "TF").await;
        let saved = store
            .create_tool_application(cid, &full_input("App"))
            .await
            .expect("create");
        let patch = ToolApplicationPatch {
            status: Some("disabled".to_owned()),
            ..ToolApplicationPatch::default()
        };
        assert!(
            store
                .update_tool_application(cid, Uuid::new_v4(), &patch)
                .await
                .expect("missing")
                .is_none()
        );
        assert!(
            store
                .update_tool_application(other, saved.id, &patch)
                .await
                .expect("cross-company")
                .is_none()
        );
        let reread = store
            .get_tool_application(cid, saved.id)
            .await
            .expect("reread")
            .expect("row");
        assert_eq!(reread.status, "active");
    });
}

#[test]
fn delete_blocked_counts_all_statuses() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TG").await;
        let saved = store
            .create_tool_application(cid, &full_input("App"))
            .await
            .expect("create");
        seed_connection(&store, cid, saved.id, "active").await;
        seed_connection(&store, cid, saved.id, "archived").await;
        match store
            .delete_tool_application(cid, saved.id)
            .await
            .expect("delete")
        {
            DeleteToolApplicationOutcome::Blocked(Some(2)) => {}
            DeleteToolApplicationOutcome::Blocked(Some(other)) => {
                panic!("expected count 2, got {other}")
            }
            DeleteToolApplicationOutcome::Blocked(None) => panic!("expected counted block"),
            DeleteToolApplicationOutcome::Deleted(_) => panic!("expected block"),
            DeleteToolApplicationOutcome::NotFound => panic!("expected block"),
        }
        assert!(
            store
                .get_tool_application(cid, saved.id)
                .await
                .expect("reread")
                .is_some()
        );
    });
}

#[test]
fn delete_happy_and_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TH").await;
        let other = make_company(&store, "TI").await;
        let saved = store
            .create_tool_application(cid, &full_input("App"))
            .await
            .expect("create");

        match store
            .delete_tool_application(other, saved.id)
            .await
            .expect("cross delete")
        {
            DeleteToolApplicationOutcome::NotFound => {}
            _ => panic!("cross-company must be NotFound"),
        }
        match store
            .delete_tool_application(cid, saved.id)
            .await
            .expect("delete")
        {
            DeleteToolApplicationOutcome::Deleted(row) => {
                assert_eq!(row.id, saved.id);
                assert_eq!(row.name, "App");
            }
            _ => panic!("expected Deleted"),
        }
        assert!(
            store
                .get_tool_application(cid, saved.id)
                .await
                .expect("reread")
                .is_none()
        );
        match store
            .delete_tool_application(cid, saved.id)
            .await
            .expect("delete again")
        {
            DeleteToolApplicationOutcome::NotFound => {}
            _ => panic!("second delete must be NotFound"),
        }
    });
}

#[test]
fn archive_last_connection_stamps_archived_at() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = make_company(&store, "TJ").await;
        let saved = store
            .create_tool_application(cid, &full_input("App"))
            .await
            .expect("create");
        let conn_a = seed_connection(&store, cid, saved.id, "active").await;
        let conn_b = seed_connection(&store, cid, saved.id, "active").await;

        store
            .archive_tool_connection(cid, conn_a)
            .await
            .expect("archive a");
        let reread = store
            .get_tool_application(cid, saved.id)
            .await
            .expect("reread")
            .expect("row");
        assert_eq!(reread.status, "active");
        assert_eq!(reread.archived_at, None);

        store
            .archive_tool_connection(cid, conn_b)
            .await
            .expect("archive b");
        let reread = store
            .get_tool_application(cid, saved.id)
            .await
            .expect("reread")
            .expect("row");
        assert_eq!(reread.status, "archived");
        assert!(reread.archived_at.is_some());
    });
}
