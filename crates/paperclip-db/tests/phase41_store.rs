//! Phase 41 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase41-contract.md`
//! E41-5 ops 1-2, no migration): op 1 returns the row
//! in-company and `None` cross-company / unknown; op 2
//! returns only `target_type = 'tool_connection'` rows
//! for that connection + company (other-company and
//! other-target bindings invisible), newest-first;
//! empty connection ⇒ empty vec.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{NewToolApplication, NewToolConnection, Store};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

fn new_connection(
    id: Uuid,
    application_id: Uuid,
    application_to_create: Option<NewToolApplication>,
    name: &str,
    uid: &str,
) -> NewToolConnection {
    NewToolConnection {
        id,
        application_id,
        application_to_create,
        name: name.to_owned(),
        uid: uid.to_owned(),
        connection_kind: "managed".to_owned(),
        connection_purpose: "tool".to_owned(),
        ownership: "customer".to_owned(),
        transport: "rest_api".to_owned(),
        auth_kind: "none".to_owned(),
        credential_policy: "shared".to_owned(),
        status: "active".to_owned(),
        enabled: true,
        agent_instructions: None,
        config: "{}".to_owned(),
        transport_config: "{}".to_owned(),
        credential_refs: "[]".to_owned(),
        credential_secret_refs: "[]".to_owned(),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    }
}

fn auto_app(id: Uuid, key: &str, name: &str) -> NewToolApplication {
    NewToolApplication {
        id,
        application_key: Some(key.to_owned()),
        name: name.to_owned(),
        type_: "rest_api".to_owned(),
    }
}

async fn make_connection(store: &Store, company_id: Uuid, tag: &str) -> Uuid {
    let app_id = Uuid::new_v4();
    let conn_id = Uuid::new_v4();
    let params = new_connection(
        conn_id,
        app_id,
        Some(auto_app(
            app_id,
            &format!("app-{tag}"),
            &format!("App {tag}"),
        )),
        &format!("Conn {tag}"),
        &format!("app-{tag}/conn-{tag}"),
    );
    store
        .create_tool_connection(company_id, &params)
        .await
        .expect("create connection");
    conn_id
}

async fn make_secret(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_secret(
            company_id,
            name,
            "company",
            "fake-ciphertext",
            Some("user-1"),
        )
        .await
        .expect("create secret")
}

async fn insert_binding(
    store: &Store,
    company_id: Uuid,
    secret_id: Uuid,
    target_type: &str,
    target_id: Uuid,
    config_path: &str,
    created_at: &str,
) {
    sqlx::query(
        "INSERT INTO company_secret_bindings \
         (id, company_id, secret_id, target_type, target_id, config_path, \
          version_selector, required, label, projection_class, \
          projection_allowlist_key, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, 'latest', 1, NULL, 'unclassified', NULL, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(secret_id.to_string())
    .bind(target_type)
    .bind(target_id.to_string())
    .bind(config_path)
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("insert binding");
}

#[test]
fn get_tool_connection_in_company_scopes_by_company() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P41A").await;
        let other_company = make_company(&store, "P41B").await;
        let conn_id = make_connection(&store, company_id, "a").await;

        let row = store
            .get_tool_connection_in_company(company_id, conn_id)
            .await
            .expect("get in company")
            .expect("row in company");
        assert_eq!(row.id, conn_id);
        assert_eq!(row.company_id, company_id);

        // Cross-company and unknown ids never resolve.
        assert!(
            store
                .get_tool_connection_in_company(other_company, conn_id)
                .await
                .expect("cross get")
                .is_none()
        );
        assert!(
            store
                .get_tool_connection_in_company(company_id, Uuid::new_v4())
                .await
                .expect("unknown get")
                .is_none()
        );
        // The id-only read still resolves (untouched op).
        assert!(
            store
                .get_tool_connection_by_id(conn_id)
                .await
                .expect("by id")
                .is_some()
        );
    });
}

#[test]
fn list_tool_connection_secret_bindings_scoped_and_newest_first() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P41C").await;
        let other_company = make_company(&store, "P41D").await;
        let conn_id = make_connection(&store, company_id, "c").await;
        let other_conn_id = make_connection(&store, company_id, "d").await;
        let secret_id = make_secret(&store, company_id, "gh_token").await;
        let other_secret_id = make_secret(&store, other_company, "gh_token").await;

        insert_binding(
            &store,
            company_id,
            secret_id,
            "tool_connection",
            conn_id,
            "oauth.access_token",
            "2026-12-01T00:00:00.000Z",
        )
        .await;
        insert_binding(
            &store,
            company_id,
            secret_id,
            "tool_connection",
            conn_id,
            "headers.authorization",
            "2026-12-02T00:00:00.000Z",
        )
        .await;
        // Decoys: other target_type, other connection, other company.
        insert_binding(
            &store,
            company_id,
            secret_id,
            "agent",
            conn_id,
            "decoy.agent",
            "2026-12-03T00:00:00.000Z",
        )
        .await;
        insert_binding(
            &store,
            company_id,
            secret_id,
            "tool_connection",
            other_conn_id,
            "decoy.other_conn",
            "2026-12-03T00:00:00.000Z",
        )
        .await;
        insert_binding(
            &store,
            other_company,
            other_secret_id,
            "tool_connection",
            conn_id,
            "decoy.other_company",
            "2026-12-03T00:00:00.000Z",
        )
        .await;

        let bindings = store
            .list_tool_connection_secret_bindings(company_id, conn_id)
            .await
            .expect("list bindings");
        assert_eq!(bindings.len(), 2);
        // Newest first (created_at DESC): the 12-02 row leads.
        assert_eq!(bindings[0]["configPath"], "headers.authorization");
        assert_eq!(bindings[0]["targetType"], "tool_connection");
        assert_eq!(bindings[0]["targetId"], conn_id.to_string());
        assert_eq!(bindings[0]["secretId"], secret_id.to_string());
        assert_eq!(bindings[0]["companyId"], company_id.to_string());
        assert_eq!(bindings[1]["configPath"], "oauth.access_token");

        // Other company sees none of this company's rows.
        let other = store
            .list_tool_connection_secret_bindings(other_company, conn_id)
            .await
            .expect("list other company");
        assert_eq!(other.len(), 1);
        assert_eq!(other[0]["configPath"], "decoy.other_company");

        // A connection with no bindings lists empty.
        let bare_id = make_connection(&store, company_id, "e").await;
        let empty = store
            .list_tool_connection_secret_bindings(company_id, bare_id)
            .await
            .expect("list empty");
        assert!(empty.is_empty());
    });
}
