//! Phase 43 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase43-contract.md` E43-1
//! DDL, E43-3 ops; migration 0057): ledger + defaults,
//! composite FKs (cross-company connection/grant
//! rejected), connection-delete CASCADE to
//! grants+members, subject-XOR + is-default CHECKs,
//! partial default-org unique, UNIQUE subjects with
//! NULL coexistence, member uniques/CHECKs, op fences
//! (company/status/kind-subject filters), batched
//! member reads, legacy connections unaffected.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{ConnectionGrantRow, Store};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const STAMP2: &str = "2026-12-09T00:01:00.000Z";
const STAMP3: &str = "2026-12-09T00:02:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent")
        .id
}

/// Seed the 0054 parent application row for one seeded
/// connection (application_id = connection id,
/// mirroring the phase32_store shape).
async fn seed_application(store: &Store, company_id: Uuid, id: Uuid) {
    let prefix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_applications \
         (id, company_id, application_key, name, type, status, metadata, \
          created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'rest_api', 'active', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(format!("legacy-{prefix}"))
    .bind(format!("Tool connection {prefix}"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed application");
}

async fn seed_connection(store: &Store, company_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    seed_application(store, company_id, id).await;
    let prefix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, \
         uid, transport, credential_refs, credential_secret_refs, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'rest_api', '[]', '[]', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(id.to_string())
    .bind(format!("Tool connection {prefix}"))
    .bind(format!("legacy/tool-connection-{prefix}"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

struct GrantSeed<'a> {
    kind: &'a str,
    subject_user_id: Option<&'a str>,
    subject_agent_id: Option<String>,
    is_default: i64,
    created_at: &'a str,
}

fn org_grant(created_at: &'static str) -> GrantSeed<'static> {
    GrantSeed {
        kind: "organization",
        subject_user_id: None,
        subject_agent_id: None,
        is_default: 0,
        created_at,
    }
}

async fn try_seed_grant(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    seed: &GrantSeed<'_>,
) -> Result<String, sqlx::Error> {
    let id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
         subject_user_id, subject_agent_id, is_default, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .bind(seed.kind)
    .bind(seed.subject_user_id)
    .bind(seed.subject_agent_id.as_deref())
    .bind(seed.is_default)
    .bind(seed.created_at)
    .bind(seed.created_at)
    .execute(store.pool())
    .await?;
    Ok(id)
}

async fn seed_grant(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    seed: &GrantSeed<'_>,
) -> String {
    try_seed_grant(store, company_id, connection_id, seed)
        .await
        .expect("seed grant")
}

async fn try_seed_member(
    store: &Store,
    company_id: Uuid,
    grant_id: &str,
    subject_type: &str,
    subject_id: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO connection_grant_members \
         (id, company_id, grant_id, subject_type, subject_id, created_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(grant_id)
    .bind(subject_type)
    .bind(subject_id)
    .bind(STAMP)
    .execute(store.pool())
    .await?;
    Ok(())
}

async fn grant_count(store: &Store, connection_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM connection_grants WHERE connection_id = ?")
        .bind(connection_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("grant count")
}

#[test]
fn migration_0057_ledger_and_grant_defaults() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let applied: Option<String> =
            sqlx::query_scalar("SELECT version FROM schema_migrations WHERE version = ?")
                .bind("0057_connection_grants")
                .fetch_optional(store.pool())
                .await
                .expect("ledger");
        assert_eq!(applied.as_deref(), Some("0057_connection_grants"));

        let company_id = make_company(&store, "P43A").await;
        let conn_id = seed_connection(&store, company_id).await;
        let grant_id = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;

        let row = store
            .get_tool_connection_grant_in_company(company_id, conn_id, &grant_id)
            .await
            .expect("get grant")
            .expect("grant row");
        assert_eq!(row.id, grant_id);
        assert_eq!(row.company_id, company_id.to_string());
        assert_eq!(row.connection_id, conn_id.to_string());
        assert_eq!(row.kind, "organization");
        assert_eq!(row.subject_user_id, None);
        assert_eq!(row.subject_agent_id, None);
        assert_eq!(row.status, "active");
        assert!(!row.is_default);
        assert_eq!(row.provider_tenant, "{}");
        assert_eq!(row.credential_secret_refs, "[]");
        assert_eq!(row.created_at, STAMP);
        assert_eq!(row.updated_at, STAMP);
    });
}

#[test]
fn migration_0057_requires_grant_and_member_ids() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43IDS").await;
        let conn_id = seed_connection(&store, company_id).await;
        let grant_id = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;

        let grant = sqlx::query(
            "INSERT INTO connection_grants
             (company_id, connection_id, kind, created_at, updated_at)
             VALUES (?, ?, 'organization', ?, ?)",
        )
        .bind(company_id.to_string())
        .bind(conn_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await;
        let member = sqlx::query(
            "INSERT INTO connection_grant_members
             (company_id, grant_id, subject_type, subject_id, created_at)
             VALUES (?, ?, 'user', 'user-1', ?)",
        )
        .bind(company_id.to_string())
        .bind(grant_id)
        .bind(STAMP)
        .execute(store.pool())
        .await;

        for (table, result) in [
            ("connection_grants", &grant),
            ("connection_grant_members", &member),
        ] {
            assert!(
                matches!(result, Err(sqlx::Error::Database(error))
                    if error.message() == format!("NOT NULL constraint failed: {table}.id")),
                "omitting either id must fail its NOT NULL constraint: grant={grant:?}, member={member:?}"
            );
        }
    });
}

#[test]
fn composite_fk_rejects_cross_company_connection() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P43B").await;
        let company_b = make_company(&store, "P43C").await;
        let conn_id = seed_connection(&store, company_a).await;

        // company B cannot reference company A's connection.
        let err = try_seed_grant(&store, company_b, conn_id, &org_grant(STAMP)).await;
        assert!(err.is_err(), "cross-company connection_id must reject");
        // Unknown connection id rejects too (composite FK).
        let err = try_seed_grant(&store, company_a, Uuid::new_v4(), &org_grant(STAMP)).await;
        assert!(err.is_err(), "unknown connection_id must reject");
        assert_eq!(grant_count(&store, conn_id).await, 0);
    });
}

#[test]
fn connection_delete_cascades_grants_and_members() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43D").await;
        let conn_id = seed_connection(&store, company_id).await;
        let other_conn = seed_connection(&store, company_id).await;
        let grant_id = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;
        let keep_id = seed_grant(&store, company_id, other_conn, &org_grant(STAMP)).await;
        try_seed_member(&store, company_id, &grant_id, "user", "user-1")
            .await
            .expect("seed member");

        sqlx::query("DELETE FROM tool_connections WHERE id = ?")
            .bind(conn_id.to_string())
            .execute(store.pool())
            .await
            .expect("delete connection");

        assert_eq!(grant_count(&store, conn_id).await, 0);
        let member_rows: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM connection_grant_members WHERE grant_id = ?")
                .bind(&grant_id)
                .fetch_one(store.pool())
                .await
                .expect("member count");
        assert_eq!(member_rows, 0);
        // The sibling connection's grant is untouched.
        assert_eq!(grant_count(&store, other_conn).await, 1);
        assert!(
            store
                .get_tool_connection_grant_in_company(company_id, other_conn, &keep_id)
                .await
                .expect("sibling get")
                .is_some()
        );
    });
}

#[test]
fn subject_xor_check_rejects_mismatched_subjects() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43E").await;
        let conn_id = seed_connection(&store, company_id).await;
        let agent_id = make_agent(&store, company_id, "Echo").await;

        // user kind without a subject.
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "user",
                subject_user_id: None,
                subject_agent_id: None,
                is_default: 0,
                created_at: STAMP,
            },
        )
        .await;
        assert!(err.is_err(), "user grant without subject must reject");
        // agent kind carrying a USER subject (and no agent subject).
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "agent",
                subject_user_id: Some("user-1"),
                subject_agent_id: None,
                is_default: 0,
                created_at: STAMP,
            },
        )
        .await;
        assert!(err.is_err(), "agent grant with user subject must reject");
        // agent kind carrying BOTH subjects.
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "agent",
                subject_user_id: Some("user-1"),
                subject_agent_id: Some(agent_id.to_string()),
                is_default: 0,
                created_at: STAMP,
            },
        )
        .await;
        assert!(err.is_err(), "agent grant with both subjects must reject");
        // organization kind carrying any subject.
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "organization",
                subject_user_id: Some("user-1"),
                subject_agent_id: None,
                is_default: 0,
                created_at: STAMP,
            },
        )
        .await;
        assert!(err.is_err(), "organization grant with subject must reject");
        // Valid controls: user grant and agent grant land.
        seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "user",
                subject_user_id: Some("user-1"),
                subject_agent_id: None,
                is_default: 0,
                created_at: STAMP,
            },
        )
        .await;
        seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "agent",
                subject_user_id: None,
                subject_agent_id: Some(agent_id.to_string()),
                is_default: 0,
                created_at: STAMP2,
            },
        )
        .await;
        assert_eq!(grant_count(&store, conn_id).await, 2);
    });
}

#[test]
fn is_default_check_and_partial_unique_default_org() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43F").await;
        let conn_id = seed_connection(&store, company_id).await;
        let other_conn = seed_connection(&store, company_id).await;

        // is_default=1 on a user grant violates the CHECK.
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                kind: "user",
                subject_user_id: Some("user-1"),
                subject_agent_id: None,
                is_default: 1,
                created_at: STAMP,
            },
        )
        .await;
        assert!(err.is_err(), "default user grant must reject");

        // One default org grant per connection (partial unique).
        seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                is_default: 1,
                ..org_grant(STAMP)
            },
        )
        .await;
        let err = try_seed_grant(
            &store,
            company_id,
            conn_id,
            &GrantSeed {
                is_default: 1,
                ..org_grant(STAMP2)
            },
        )
        .await;
        assert!(err.is_err(), "second default org grant must reject");
        // A default org grant on a DIFFERENT connection is fine.
        seed_grant(
            &store,
            company_id,
            other_conn,
            &GrantSeed {
                is_default: 1,
                ..org_grant(STAMP)
            },
        )
        .await;
        // And a non-default org grant on the first connection is fine.
        seed_grant(&store, company_id, conn_id, &org_grant(STAMP3)).await;
        assert_eq!(grant_count(&store, conn_id).await, 2);
        assert_eq!(grant_count(&store, other_conn).await, 1);
    });
}

#[test]
fn subject_uniques_reject_dups_and_coexist_on_null() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43G").await;
        let conn_id = seed_connection(&store, company_id).await;
        let agent_id = make_agent(&store, company_id, "Echo").await;

        // UNIQUE(connection, subject_user): duplicate rejects.
        let user_seed = GrantSeed {
            kind: "user",
            subject_user_id: Some("user-1"),
            subject_agent_id: None,
            is_default: 0,
            created_at: STAMP,
        };
        seed_grant(&store, company_id, conn_id, &user_seed).await;
        let err = try_seed_grant(&store, company_id, conn_id, &user_seed).await;
        assert!(
            err.is_err(),
            "duplicate (connection, subject_user) must reject"
        );

        // UNIQUE(connection, subject_agent): duplicate rejects.
        let agent_seed = GrantSeed {
            kind: "agent",
            subject_user_id: None,
            subject_agent_id: Some(agent_id.to_string()),
            is_default: 0,
            created_at: STAMP2,
        };
        seed_grant(&store, company_id, conn_id, &agent_seed).await;
        let err = try_seed_grant(&store, company_id, conn_id, &agent_seed).await;
        assert!(
            err.is_err(),
            "duplicate (connection, subject_agent) must reject"
        );

        // NULL subjects coexist (SQLite NULL-distinct): two
        // organization grants on one connection both land.
        seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;
        seed_grant(&store, company_id, conn_id, &org_grant(STAMP3)).await;
        assert_eq!(grant_count(&store, conn_id).await, 4);
    });
}

#[test]
fn member_unique_check_and_subject_type_check() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43H").await;
        let conn_id = seed_connection(&store, company_id).await;
        let grant_id = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;

        try_seed_member(&store, company_id, &grant_id, "user", "user-1")
            .await
            .expect("seed member");
        let err = try_seed_member(&store, company_id, &grant_id, "user", "user-1").await;
        assert!(err.is_err(), "duplicate (grant, type, subject) must reject");
        let err = try_seed_member(&store, company_id, &grant_id, "agent", "user-2").await;
        assert!(err.is_err(), "subject_type 'agent' must reject (CHECK)");
        // A different member on the same grant lands.
        try_seed_member(&store, company_id, &grant_id, "user", "user-2")
            .await
            .expect("seed second member");
    });
}

#[test]
fn member_composite_fk_rejects_cross_company_grant() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P43I").await;
        let company_b = make_company(&store, "P43J").await;
        let conn_id = seed_connection(&store, company_a).await;
        let grant_id = seed_grant(&store, company_a, conn_id, &org_grant(STAMP)).await;

        let err = try_seed_member(&store, company_b, &grant_id, "user", "user-1").await;
        assert!(err.is_err(), "cross-company grant_id must reject");
        let err = try_seed_member(&store, company_a, "no-such-grant", "user", "user-1").await;
        assert!(err.is_err(), "unknown grant_id must reject");
    });
}

#[test]
fn ops_company_fence_status_filter_and_list_order() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43K").await;
        let other_company = make_company(&store, "P43L").await;
        let conn_id = seed_connection(&store, company_id).await;
        let other_conn = seed_connection(&store, company_id).await;

        let active = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;
        let mut revoked_seed = org_grant(STAMP2);
        revoked_seed.kind = "user";
        revoked_seed.subject_user_id = Some("user-1");
        let revoked = seed_grant(&store, company_id, conn_id, &revoked_seed).await;
        let mut expired_seed = org_grant(STAMP3);
        expired_seed.kind = "user";
        expired_seed.subject_user_id = Some("user-2");
        let expired = seed_grant(&store, company_id, conn_id, &expired_seed).await;
        sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE id = ?")
            .bind(&revoked)
            .execute(store.pool())
            .await
            .expect("revoke");
        sqlx::query("UPDATE connection_grants SET status = 'expired' WHERE id = ?")
            .bind(&expired)
            .execute(store.pool())
            .await
            .expect("expire");

        // Op 1: active fenced row resolves; every fence miss is None.
        let row = store
            .get_tool_connection_grant_in_company(company_id, conn_id, &active)
            .await
            .expect("get active")
            .expect("active row");
        assert_eq!(row.kind, "organization");
        for (label, company, conn, grant) in [
            ("revoked", company_id, conn_id, revoked.as_str()),
            ("expired", company_id, conn_id, expired.as_str()),
            ("cross-company", other_company, conn_id, active.as_str()),
            ("cross-connection", company_id, other_conn, active.as_str()),
            ("unknown", company_id, conn_id, "no-such-grant"),
        ] {
            let got = store
                .get_tool_connection_grant_in_company(company, conn, grant)
                .await
                .expect("fenced get");
            assert!(got.is_none(), "{label} must be None");
        }
        // needs_reauthorization is fenced out the same way.
        sqlx::query("UPDATE connection_grants SET status = 'needs_reauthorization' WHERE id = ?")
            .bind(&active)
            .execute(store.pool())
            .await
            .expect("mark needs reauth");
        assert!(
            store
                .get_tool_connection_grant_in_company(company_id, conn_id, &active)
                .await
                .expect("get needs-reauth")
                .is_none()
        );

        // Op 2: all statuses, insertion order (created_at ASC).
        let listed = store
            .list_tool_connection_grants(company_id, conn_id)
            .await
            .expect("list grants");
        let ids: Vec<&str> = listed.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![active.as_str(), revoked.as_str(), expired.as_str()]
        );
        let statuses: Vec<&str> = listed.iter().map(|r| r.status.as_str()).collect();
        assert_eq!(
            statuses,
            vec!["needs_reauthorization", "revoked", "expired"]
        );
        // Cross-company and grant-less connections list empty.
        assert!(
            store
                .list_tool_connection_grants(other_company, conn_id)
                .await
                .expect("list other company")
                .is_empty()
        );
        assert!(
            store
                .list_tool_connection_grants(company_id, other_conn)
                .await
                .expect("list bare connection")
                .is_empty()
        );
        assert!(
            store
                .list_tool_connection_grants(company_id, Uuid::new_v4())
                .await
                .expect("list unknown connection")
                .is_empty()
        );
    });
}

#[test]
fn members_batched_read_company_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43M").await;
        let other_company = make_company(&store, "P43N").await;
        let conn_id = seed_connection(&store, company_id).await;
        let g1 = seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;
        let mut second = org_grant(STAMP2);
        second.kind = "user";
        second.subject_user_id = Some("user-9");
        let g2 = seed_grant(&store, company_id, conn_id, &second).await;

        try_seed_member(&store, company_id, &g1, "user", "user-1")
            .await
            .expect("member g1 user-1");
        try_seed_member(&store, company_id, &g1, "user", "user-2")
            .await
            .expect("member g1 user-2");
        try_seed_member(&store, company_id, &g2, "user", "user-1")
            .await
            .expect("member g2 user-1");

        // Batched: both grants' audience rows in one call,
        // insertion order; unknown ids contribute nothing.
        let members = store
            .list_connection_grant_members(
                company_id,
                &[g1.clone(), g2.clone(), "no-such-grant".to_owned()],
            )
            .await
            .expect("batched members");
        assert_eq!(members.len(), 3);
        assert!(
            members
                .iter()
                .all(|m| m.company_id == company_id.to_string() && m.subject_type == "user")
        );
        let mut g1_subjects: Vec<&str> = members
            .iter()
            .filter(|m| m.grant_id == g1)
            .map(|m| m.subject_id.as_str())
            .collect();
        // Member rows share one created_at stamp here, so the
        // id tiebreak is not insertion order; compare as a set.
        g1_subjects.sort_unstable();
        assert_eq!(g1_subjects, vec!["user-1", "user-2"]);
        assert_eq!(members.iter().filter(|m| m.grant_id == g2).count(), 1);

        // Empty input short-circuits without SQL.
        assert!(
            store
                .list_connection_grant_members(company_id, &[])
                .await
                .expect("empty members")
                .is_empty()
        );
        // Cross-company sees none of this company's rows.
        assert!(
            store
                .list_connection_grant_members(other_company, &[g1.clone(), g2.clone()])
                .await
                .expect("other company members")
                .is_empty()
        );
        // A known grant with no audience rows lists empty (open audience).
        let bare = seed_grant(&store, company_id, conn_id, &org_grant(STAMP3)).await;
        assert!(
            store
                .list_connection_grant_members(company_id, &[bare])
                .await
                .expect("bare grant members")
                .is_empty()
        );
    });
}

#[test]
fn legacy_connection_without_grants_unaffected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P43O").await;
        let conn_id = seed_connection(&store, company_id).await;

        // The pre-0057 connection row reads back unchanged.
        let conn = store
            .get_tool_connection_in_company(company_id, conn_id)
            .await
            .expect("get connection")
            .expect("connection row");
        assert_eq!(conn.id, conn_id);
        assert_eq!(conn.company_id, company_id);
        assert_eq!(conn.credential_policy, "shared");

        // No grant rows: the legacyShared pre-filter substrate
        // (op 2 empty) and members empty hold for such rows.
        assert!(
            store
                .list_tool_connection_grants(company_id, conn_id)
                .await
                .expect("list grants")
                .is_empty()
        );
        assert!(
            store
                .list_connection_grant_members(company_id, &["anything".to_owned()])
                .await
                .expect("members")
                .is_empty()
        );

        // Seeding one grant does not disturb the connection row.
        seed_grant(&store, company_id, conn_id, &org_grant(STAMP)).await;
        let conn_after = store
            .get_tool_connection_in_company(company_id, conn_id)
            .await
            .expect("get connection after")
            .expect("connection row after");
        assert_eq!(conn_after.id, conn.id);
        assert_eq!(conn_after.uid, conn.uid);
        assert_eq!(conn_after.updated_at, conn.updated_at);
    });
}

#[test]
fn connection_grant_row_debug_redacts_json_columns() {
    // GAP-FIX LOW: the manual `Debug` redacts
    // `provider_tenant` / `credential_secret_refs` (OAuth
    // metadata carriers) — a stray `{:?}` must never expose
    // them, while ids/kind/status stay visible.
    let row = ConnectionGrantRow {
        id: "grant-debug".to_owned(),
        company_id: "company-debug".to_owned(),
        connection_id: "conn-debug".to_owned(),
        kind: "organization".to_owned(),
        subject_user_id: None,
        subject_agent_id: None,
        provider_tenant: r#"{"oauth":{"refreshToken":"CANARY-TENANT-SECRET"}}"#.to_owned(),
        credential_secret_refs: r#"[{"secretId":"CANARY-REF-SECRET"}]"#.to_owned(),
        status: "active".to_owned(),
        is_default: false,
        created_by_agent_id: None,
        created_by_user_id: None,
        revoked_at: None,
        revoked_by_agent_id: None,
        revoked_by_user_id: None,
        last_used_at: None,
        access_token_expires_at: None,
        refresh_token_expires_at: None,
        refreshed_at: None,
        refresh_lease_id: None,
        refresh_lease_expires_at: None,
        created_at: STAMP.to_owned(),
        updated_at: STAMP.to_owned(),
        external_credential: None,
    };
    let rendered = format!("{row:?}");
    assert!(!rendered.contains("CANARY-TENANT-SECRET"), "{rendered}");
    assert!(!rendered.contains("CANARY-REF-SECRET"), "{rendered}");
    assert!(rendered.contains("<redacted>"), "{rendered}");
    assert!(rendered.contains("grant-debug"), "{rendered}");
    assert!(rendered.contains("organization"), "{rendered}");
    assert!(rendered.contains("active"), "{rendered}");
}
