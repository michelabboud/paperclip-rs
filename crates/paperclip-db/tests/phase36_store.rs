//! Phase 36 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase36-contract.md`
//! E36-1..E36-5, migration 0054): fresh DB reaches
//! 0054 + PRAGMA shape + CHECK rejects; create
//! round-trip (auto-application and supplied-
//! application paths); duplicate application name/key
//! ⇒ verbatim `Conflict` with tx rollback (zero
//! connection rows committed); cross-company same
//! name OK; update patch round-trip incl.
//! `agent_instructions` tri-state, cross-company /
//! unknown ⇒ `None`, `updated_at` bump; archive
//! (refs cleared, sibling-alive keeps application
//! `active`, last connection archives the
//! application, re-archive idempotent, cross-company
//! ⇒ `None`).
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{NewToolApplication, NewToolConnection, Store, StoreError, ToolConnectionPatch};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const PAST: &str = "2000-01-01T00:00:00.000Z";
const CONFLICT: &str = "A tool access record with that name already exists";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

/// A connection param set with house defaults; the
/// caller supplies identity/uid/name and, for the
/// supplied-application path, the application id with
/// `application_to_create: None`.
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
        status: "draft".to_owned(),
        enabled: false,
        agent_instructions: None,
        config: "{}".to_owned(),
        transport_config: "{}".to_owned(),
        credential_refs: "[]".to_owned(),
        credential_secret_refs: "[]".to_owned(),
        created_by_agent_id: None,
        created_by_user_id: Some("user-1".to_owned()),
    }
}

fn auto_app(id: Uuid, key: Option<&str>, name: &str) -> NewToolApplication {
    NewToolApplication {
        id,
        application_key: key.map(str::to_owned),
        name: name.to_owned(),
        type_: "rest_api".to_owned(),
    }
}

#[test]
fn migration_0054_reaches_latest_and_check_constraints() {
    // Fresh migration applies the latest ledger row; the
    // latest-row assertion below tracks it (0054 shape
    // checks unchanged).
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest");
        assert_eq!(latest, "0060_repair_skill_source_labels");

        for table in ["tool_applications", "tool_connections"] {
            let columns: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info(?)")
                .bind(table)
                .fetch_all(store.pool())
                .await
                .expect("pragma");
            assert!(!columns.is_empty(), "{table} columns");
        }
        let conn_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('tool_connections')")
                .fetch_all(store.pool())
                .await
                .expect("pragma connections");
        for expected in [
            "application_id",
            "name",
            "uid",
            "transport",
            "auth_kind",
            "credential_policy",
            "agent_instructions",
            "config",
            "transport_config",
            "created_by_agent_id",
            "created_by_user_id",
        ] {
            assert!(conn_columns.contains(&expected.to_owned()), "{expected}");
        }

        // CHECKs reject bogus transport / ownership at
        // the SQL level.
        let company_id = make_company(&store, "P36M").await;
        let app_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO tool_applications \
             (id, company_id, application_key, name, type, created_at, updated_at) \
             VALUES (?, ?, 'k1', 'App One', 'rest_api', ?, ?)",
        )
        .bind(app_id.to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed app");
        for column in ["transport", "ownership", "connection_purpose"] {
            let bad = if column == "transport" {
                "bogus_transport"
            } else if column == "ownership" {
                "bogus_owner"
            } else {
                "bogus_purpose"
            };
            let sql = if column == "transport" {
                format!(
                    "INSERT INTO tool_connections \
                     (id, company_id, application_id, name, uid, transport, \
                      created_at, updated_at) \
                     VALUES (?, ?, ?, 'C', ?, '{bad}', ?, ?)"
                )
            } else {
                format!(
                    "INSERT INTO tool_connections \
                     (id, company_id, application_id, name, uid, transport, {column}, \
                      created_at, updated_at) \
                     VALUES (?, ?, ?, 'C', ?, 'rest_api', '{bad}', ?, ?)"
                )
            };
            let result = sqlx::query(sqlx::AssertSqlSafe(sql))
                .bind(Uuid::new_v4().to_string())
                .bind(company_id.to_string())
                .bind(app_id.to_string())
                .bind(format!("ns/c-{column}"))
                .bind(STAMP)
                .bind(STAMP)
                .execute(store.pool())
                .await;
            assert!(result.is_err(), "{column} CHECK must reject {bad}");
        }
    });
}

#[test]
fn create_round_trip_auto_and_supplied_application() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P36A").await;

        // Auto-application path.
        let app_id = Uuid::new_v4();
        let conn_id = Uuid::new_v4();
        let mut params = new_connection(
            conn_id,
            app_id,
            Some(auto_app(app_id, Some("my-app"), "My App")),
            "My Conn",
            "my-app/my-conn-ab12cd34",
        );
        params.enabled = true;
        params.status = "active".to_owned();
        params.agent_instructions = Some(r#"{"enabled":true,"text":"hi"}"#.to_owned());
        params.config = r#"{"baseUrl":"https://example.invalid"}"#.to_owned();
        params.transport_config = r#"{"baseUrl":"https://example.invalid"}"#.to_owned();
        params.credential_refs = r#"[{"name":"api_key","secretId":"fake-secret-1"}]"#.to_owned();
        let row = store
            .create_tool_connection(company_id, &params)
            .await
            .expect("create auto");
        assert_eq!(row.id, conn_id);
        assert_eq!(row.company_id, company_id);
        assert_eq!(row.application_id, app_id);
        assert_eq!(row.name, "My Conn");
        assert_eq!(row.uid, "my-app/my-conn-ab12cd34");
        assert_eq!(row.connection_kind, "managed");
        assert_eq!(row.connection_purpose, "tool");
        assert_eq!(row.ownership, "customer");
        assert_eq!(row.transport, "rest_api");
        assert_eq!(row.auth_kind, "none");
        assert_eq!(row.credential_policy, "shared");
        assert_eq!(row.status, "active");
        assert!(row.enabled);
        assert_eq!(
            row.agent_instructions.as_deref(),
            Some(r#"{"enabled":true,"text":"hi"}"#)
        );
        assert!(row.config.contains("example.invalid"));
        assert!(row.credential_refs.contains("api_key"));
        assert_eq!(row.created_by_user_id.as_deref(), Some("user-1"));
        assert_eq!(row.created_by_agent_id, None);
        assert!(!row.created_at.is_empty());

        let app = store
            .get_tool_application(company_id, app_id)
            .await
            .expect("get app")
            .expect("app row");
        assert_eq!(app.name, "My App");
        assert_eq!(app.application_key.as_deref(), Some("my-app"));
        assert_eq!(app.type_, "rest_api");
        assert_eq!(app.status, "active");
        assert_eq!(app.metadata, "{}");
        // Cross-company / unknown reads are None.
        let other = make_company(&store, "P36B").await;
        assert!(
            store
                .get_tool_application(other, app_id)
                .await
                .expect("cross get")
                .is_none()
        );

        // Supplied-application path: no new app row.
        let conn2_id = Uuid::new_v4();
        let params2 = new_connection(
            conn2_id,
            app_id,
            None,
            "Second Conn",
            "my-app/second-conn-ef56ab78",
        );
        let row2 = store
            .create_tool_connection(company_id, &params2)
            .await
            .expect("create supplied");
        assert_eq!(row2.application_id, app_id);
        let app_count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_applications WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("app count");
        assert_eq!(app_count, 1);
    });
}

#[test]
fn create_duplicate_application_name_and_key_conflict_rollback() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P36C").await;
        let app_id = Uuid::new_v4();
        let first = new_connection(
            Uuid::new_v4(),
            app_id,
            Some(auto_app(app_id, Some("dup-key"), "Dup App")),
            "First",
            "dup-app/first-11111111",
        );
        store
            .create_tool_connection(company_id, &first)
            .await
            .expect("first create");

        // Duplicate (company, name) via auto-create.
        let dup_name_app = Uuid::new_v4();
        let dup_name = new_connection(
            Uuid::new_v4(),
            dup_name_app,
            Some(auto_app(dup_name_app, Some("other-key"), "Dup App")),
            "Second",
            "dup-app/second-22222222",
        );
        let err = store
            .create_tool_connection(company_id, &dup_name)
            .await
            .expect_err("duplicate name must conflict");
        assert!(
            matches!(&err, StoreError::Conflict(msg) if msg == CONFLICT),
            "expected verbatim Conflict, got {err:?}"
        );

        // Duplicate (company, application_key).
        let dup_key_app = Uuid::new_v4();
        let dup_key = new_connection(
            Uuid::new_v4(),
            dup_key_app,
            Some(auto_app(dup_key_app, Some("dup-key"), "Other App")),
            "Third",
            "other-app/third-33333333",
        );
        let err = store
            .create_tool_connection(company_id, &dup_key)
            .await
            .expect_err("duplicate key must conflict");
        assert!(
            matches!(&err, StoreError::Conflict(msg) if msg == CONFLICT),
            "expected verbatim Conflict, got {err:?}"
        );

        // Rollback: zero connection rows committed by
        // either failed create (tx atomicity).
        assert_eq!(
            store
                .count_tool_connections(company_id)
                .await
                .expect("count"),
            1
        );

        // Cross-company same name/key is fine.
        let other_company = make_company(&store, "P36D").await;
        let other_app = Uuid::new_v4();
        let other_params = new_connection(
            Uuid::new_v4(),
            other_app,
            Some(auto_app(other_app, Some("dup-key"), "Dup App")),
            "First",
            "dup-app/first-11111111",
        );
        store
            .create_tool_connection(other_company, &other_params)
            .await
            .expect("cross-company same name ok");
    });
}

#[test]
fn update_round_trip_tri_state_and_scoping() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P36E").await;
        let other_company = make_company(&store, "P36F").await;
        let app_id = Uuid::new_v4();
        let conn_id = Uuid::new_v4();
        let mut params = new_connection(
            conn_id,
            app_id,
            Some(auto_app(app_id, Some("upd-app"), "Upd App")),
            "Before",
            "upd-app/before-44444444",
        );
        params.agent_instructions = Some(r#"{"enabled":true,"text":"v1"}"#.to_owned());
        params.config = r#"{"a":1}"#.to_owned();
        params.transport_config = r#"{"b":2}"#.to_owned();
        store
            .create_tool_connection(company_id, &params)
            .await
            .expect("create");
        // Pin updated_at in the past so the bump is
        // observable regardless of clock resolution.
        sqlx::query("UPDATE tool_connections SET updated_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(conn_id.to_string())
            .execute(store.pool())
            .await
            .expect("pin updated_at");

        // Field patch round-trip; omitted fields keep.
        let patched = store
            .update_tool_connection(
                company_id,
                conn_id,
                &ToolConnectionPatch {
                    name: Some("After".to_owned()),
                    status: Some("active".to_owned()),
                    enabled: Some(true),
                    credential_policy: Some("per_agent".to_owned()),
                    credential_refs: Some(
                        r#"[{"name":"k","secretId":"fake-secret-2"}]"#.to_owned(),
                    ),
                    ..Default::default()
                },
            )
            .await
            .expect("update")
            .expect("row");
        assert_eq!(patched.name, "After");
        assert_eq!(patched.status, "active");
        assert!(patched.enabled);
        assert_eq!(patched.credential_policy, "per_agent");
        assert!(patched.credential_refs.contains("fake-secret-2"));
        // Omitted agent_instructions/config keep.
        assert_eq!(
            patched.agent_instructions.as_deref(),
            Some(r#"{"enabled":true,"text":"v1"}"#)
        );
        assert_eq!(patched.config, r#"{"a":1}"#);
        assert_eq!(patched.transport_config, r#"{"b":2}"#);
        assert_ne!(patched.updated_at, PAST);

        // Tri-state: Some(None) clears, Some(Some) sets.
        let cleared = store
            .update_tool_connection(
                company_id,
                conn_id,
                &ToolConnectionPatch {
                    agent_instructions: Some(None),
                    ..Default::default()
                },
            )
            .await
            .expect("clear")
            .expect("row");
        assert_eq!(cleared.agent_instructions, None);
        let set = store
            .update_tool_connection(
                company_id,
                conn_id,
                &ToolConnectionPatch {
                    agent_instructions: Some(Some(r#"{"enabled":false,"text":"v2"}"#.to_owned())),
                    ..Default::default()
                },
            )
            .await
            .expect("set")
            .expect("row");
        assert_eq!(
            set.agent_instructions.as_deref(),
            Some(r#"{"enabled":false,"text":"v2"}"#)
        );

        // Cross-company update ⇒ None, row unchanged.
        let before = store
            .get_tool_connection_by_id(conn_id)
            .await
            .expect("get before")
            .expect("row");
        let cross = store
            .update_tool_connection(
                other_company,
                conn_id,
                &ToolConnectionPatch {
                    name: Some("Hijack".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("cross update");
        assert!(cross.is_none());
        let after = store
            .get_tool_connection_by_id(conn_id)
            .await
            .expect("get after")
            .expect("row");
        assert_eq!(after.name, before.name);
        assert_eq!(after.updated_at, before.updated_at);

        // Unknown id ⇒ None.
        let missing = store
            .update_tool_connection(
                company_id,
                Uuid::new_v4(),
                &ToolConnectionPatch {
                    name: Some("Nope".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("missing update");
        assert!(missing.is_none());
    });
}

#[test]
fn archive_soft_archive_application_cascade_and_scoping() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P36G").await;
        let other_company = make_company(&store, "P36H").await;
        let app_id = Uuid::new_v4();
        let conn_a = Uuid::new_v4();
        let conn_b = Uuid::new_v4();
        let mut params_a = new_connection(
            conn_a,
            app_id,
            Some(auto_app(app_id, Some("arc-app"), "Arc App")),
            "Arc A",
            "arc-app/arc-a-55555555",
        );
        params_a.enabled = true;
        params_a.status = "active".to_owned();
        params_a.credential_refs = r#"[{"name":"k"}]"#.to_owned();
        params_a.credential_secret_refs = r#"[{"secretId":"fake"}]"#.to_owned();
        store
            .create_tool_connection(company_id, &params_a)
            .await
            .expect("create a");
        let params_b = new_connection(conn_b, app_id, None, "Arc B", "arc-app/arc-b-66666666");
        store
            .create_tool_connection(company_id, &params_b)
            .await
            .expect("create b");

        // Cross-company archive ⇒ None, row untouched.
        let cross = store
            .archive_tool_connection(other_company, conn_a)
            .await
            .expect("cross archive");
        assert!(cross.is_none());
        let untouched = store
            .get_tool_connection_by_id(conn_a)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(untouched.status, "active");
        assert!(untouched.enabled);

        // Archive A: refs cleared, disabled; sibling B
        // alive ⇒ application stays active.
        let archived_a = store
            .archive_tool_connection(company_id, conn_a)
            .await
            .expect("archive a")
            .expect("row");
        assert_eq!(archived_a.status, "archived");
        assert!(!archived_a.enabled);
        assert_eq!(archived_a.credential_refs, "[]");
        assert_eq!(archived_a.credential_secret_refs, "[]");
        let app = store
            .get_tool_application(company_id, app_id)
            .await
            .expect("get app")
            .expect("app");
        assert_eq!(app.status, "active");

        // Archive B (last alive): application archives.
        store
            .archive_tool_connection(company_id, conn_b)
            .await
            .expect("archive b")
            .expect("row");
        let app = store
            .get_tool_application(company_id, app_id)
            .await
            .expect("get app")
            .expect("app");
        assert_eq!(app.status, "archived");

        // Re-archive is idempotent: row returned again.
        let again = store
            .archive_tool_connection(company_id, conn_a)
            .await
            .expect("re-archive")
            .expect("row");
        assert_eq!(again.status, "archived");
        assert_eq!(again.id, conn_a);

        // Unknown id ⇒ None.
        assert!(
            store
                .archive_tool_connection(company_id, Uuid::new_v4())
                .await
                .expect("missing archive")
                .is_none()
        );
    });
}
