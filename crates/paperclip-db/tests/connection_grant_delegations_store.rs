//! W3-02 store tests: `connection_grant_delegations` (migration
//! 0091) delegation create/delete outcomes, shared-agents
//! replace, and installation insert. In-memory only.

use std::future::Future;

use paperclip_db::{
    AddInstallationOutcome, CreateGrantDelegationOutcome, NewToolApplicationFull,
    NewToolConnection, ReplaceSharedAgentsOutcome, Store,
};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

async fn seed_membership(store: &Store, company_id: Uuid, user_id: &str, status: &str, role: &str) {
    sqlx::query(
        "INSERT INTO company_memberships \
         (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
         VALUES (?, ?, 'user', ?, ?, ?, ?, ?)",
    )
    .bind(Uuid::now_v7().to_string())
    .bind(company_id.to_string())
    .bind(user_id)
    .bind(status)
    .bind(role)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("membership");
}

#[allow(clippy::too_many_arguments)]
async fn seed_grant(
    store: &Store,
    company_id: Uuid,
    connection_id: Uuid,
    kind: &str,
    subject_user: Option<&str>,
    subject_agent: Option<Uuid>,
    status: &str,
    created_by_user: Option<&str>,
    is_default: bool,
) -> String {
    let id = Uuid::now_v7().to_string();
    sqlx::query(
        "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
         subject_user_id, subject_agent_id, provider_tenant, credential_secret_refs, \
         status, is_default, created_by_user_id, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, '{}', '[]', ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .bind(kind)
    .bind(subject_user)
    .bind(subject_agent.map(|a| a.to_string()))
    .bind(status)
    .bind(i64::from(is_default))
    .bind(created_by_user)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("grant");
    id
}

async fn seed_agent(store: &Store, company_id: Uuid, name: &str, status: Option<&str>) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            name,
            paperclip_domain::AgentRole::Engineer,
            &paperclip_domain::AdapterType::new("process").expect("adapter"),
            &serde_json::json!({}),
            None,
            false,
        )
        .await
        .expect("agent");
    if let Some(status) = status {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status)
            .bind(agent.id.to_string())
            .execute(store.pool())
            .await
            .expect("agent status");
    }
    agent.id
}

struct Fixture {
    store: Store,
    company_id: Uuid,
    connection_id: Uuid,
}

async fn fixture() -> Fixture {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store
        .create_company("Deleg Co", "DELEG1")
        .await
        .expect("company");
    let app = store
        .create_tool_application(
            company.id,
            &NewToolApplicationFull {
                application_key: Some("github".to_owned()),
                name: "GitHub".to_owned(),
                type_: "paperclip_plugin".to_owned(),
                status: "active".to_owned(),
                description: None,
                plugin_id: None,
                owner_agent_id: None,
                owner_user_id: None,
                metadata: "{}".to_owned(),
            },
        )
        .await
        .expect("application");
    let conn = store
        .create_tool_connection(
            company.id,
            &NewToolConnection {
                id: Uuid::now_v7(),
                application_id: app.id,
                application_to_create: None,
                name: "GitHub".to_owned(),
                uid: "conn/github".to_owned(),
                connection_kind: "managed".to_owned(),
                connection_purpose: "tool".to_owned(),
                ownership: "customer".to_owned(),
                transport: "plugin".to_owned(),
                auth_kind: "oauth".to_owned(),
                credential_policy: "per_user".to_owned(),
                status: "active".to_owned(),
                enabled: true,
                agent_instructions: None,
                config: "{}".to_owned(),
                transport_config: "{}".to_owned(),
                credential_refs: "[]".to_owned(),
                credential_secret_refs: "[]".to_owned(),
                created_by_agent_id: None,
                created_by_user_id: Some("owner".to_owned()),
            },
        )
        .await
        .expect("connection");
    Fixture {
        store,
        company_id: company.id,
        connection_id: conn.id,
    }
}

#[test]
fn delegation_table_shape_unique_and_cascade() {
    run(async {
        let fx = fixture().await;
        let agent = seed_agent(&fx.store, fx.company_id, "Target", None).await;
        let grant_id = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "user",
            Some("owner"),
            None,
            "active",
            Some("owner"),
            false,
        )
        .await;
        sqlx::query(
            "INSERT INTO connection_grant_delegations \
             (id, company_id, grant_id, agent_id, created_by_user_id, created_at) \
             VALUES ('del-1', ?, ?, ?, 'owner', ?)",
        )
        .bind(fx.company_id.to_string())
        .bind(&grant_id)
        .bind(agent.to_string())
        .bind(STAMP)
        .execute(fx.store.pool())
        .await
        .expect("delegation insert");
        let dupe = sqlx::query(
            "INSERT INTO connection_grant_delegations \
             (id, company_id, grant_id, agent_id, created_by_user_id, created_at) \
             VALUES ('del-2', ?, ?, ?, 'owner', ?)",
        )
        .bind(fx.company_id.to_string())
        .bind(&grant_id)
        .bind(agent.to_string())
        .bind(STAMP)
        .execute(fx.store.pool())
        .await;
        assert!(dupe.is_err(), "UNIQUE(grant_id, agent_id) must reject");
        sqlx::query("DELETE FROM connection_grants WHERE id = ?")
            .bind(&grant_id)
            .execute(fx.store.pool())
            .await
            .expect("delete grant");
        let left = fx
            .store
            .list_connection_grant_delegations(fx.company_id, &[grant_id])
            .await
            .expect("list after cascade");
        assert!(left.is_empty(), "grant delete cascades delegations");
    });
}

#[test]
fn delegation_create_outcomes_and_delete() {
    run(async {
        let fx = fixture().await;
        // Owner (active member) + suspended non-owner subject.
        seed_membership(&fx.store, fx.company_id, "owner", "active", "member").await;
        seed_membership(&fx.store, fx.company_id, "mallory", "active", "member").await;
        seed_membership(&fx.store, fx.company_id, "suspended", "suspended", "member").await;
        let target = seed_agent(&fx.store, fx.company_id, "Target", None).await;
        let terminated = seed_agent(&fx.store, fx.company_id, "Dead", Some("terminated")).await;
        let owner_grant = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "user",
            Some("owner"),
            None,
            "active",
            Some("owner"),
            false,
        )
        .await;
        let suspended_grant = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "user",
            Some("suspended"),
            None,
            "active",
            Some("suspended"),
            false,
        )
        .await;

        let created = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                target,
                "owner",
                STAMP,
            )
            .await
            .expect("create");
        let CreateGrantDelegationOutcome::Row(first) = &created else {
            panic!("expected row, got {created:?}");
        };
        assert_eq!(first.grant_id, owner_grant);
        assert_eq!(first.agent_id, target.to_string());
        assert_eq!(first.created_by_user_id, "owner");

        // Idempotent: same (grant, agent) returns the same row.
        let again = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                target,
                "owner",
                STAMP,
            )
            .await
            .expect("create again");
        assert_eq!(again, created);

        // Terminated agents are accepted (existence only).
        let dead = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                terminated,
                "owner",
                STAMP,
            )
            .await
            .expect("create terminated");
        assert!(matches!(dead, CreateGrantDelegationOutcome::Row(_)));

        // Non-owner (active member, not the subject) → NotOwner.
        let not_owner = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                target,
                "mallory",
                STAMP,
            )
            .await
            .expect("not owner");
        assert_eq!(not_owner, CreateGrantDelegationOutcome::NotOwner);

        // Suspended membership → NotActiveMember (checked first).
        let suspended = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &suspended_grant,
                target,
                "suspended",
                STAMP,
            )
            .await
            .expect("suspended");
        assert_eq!(suspended, CreateGrantDelegationOutcome::NotActiveMember);

        // Unknown agent → AgentNotFound.
        let unknown = fx
            .store
            .create_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                Uuid::now_v7(),
                "owner",
                STAMP,
            )
            .await
            .expect("unknown agent");
        assert_eq!(unknown, CreateGrantDelegationOutcome::AgentNotFound);

        // Delete returns the row; repeat and wrong pairing answer None.
        let deleted = fx
            .store
            .delete_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                &first.id,
                "owner",
            )
            .await
            .expect("delete");
        assert_eq!(deleted.as_ref(), Some(first));
        let repeat = fx
            .store
            .delete_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &owner_grant,
                &first.id,
                "owner",
            )
            .await
            .expect("delete repeat");
        assert!(repeat.is_none());
        let wrong_grant = fx
            .store
            .delete_connection_grant_delegation(
                fx.company_id,
                fx.connection_id,
                &suspended_grant,
                &first.id,
                "owner",
            )
            .await
            .expect("delete wrong grant");
        assert!(wrong_grant.is_none());
    });
}

#[test]
fn shared_agents_replace_outcomes() {
    run(async {
        let fx = fixture().await;
        let subject = seed_agent(&fx.store, fx.company_id, "Subject", None).await;
        let shared = seed_agent(&fx.store, fx.company_id, "Shared", None).await;
        let other = seed_agent(&fx.store, fx.company_id, "Other", None).await;
        let paused = seed_agent(&fx.store, fx.company_id, "Paused", Some("paused")).await;
        let terminated = seed_agent(&fx.store, fx.company_id, "Dead", Some("terminated")).await;
        let grant_id = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "agent",
            None,
            Some(subject),
            "active",
            Some("connector"),
            false,
        )
        .await;

        // Creator replaces; subject id and duplicates are filtered.
        let outcome = fx
            .store
            .replace_shared_agents(
                fx.company_id,
                fx.connection_id,
                &grant_id,
                &[shared.to_string(), subject.to_string(), shared.to_string()],
                "connector",
                false,
                STAMP,
            )
            .await
            .expect("replace");
        assert_eq!(
            outcome,
            ReplaceSharedAgentsOutcome::Replaced(vec![shared.to_string()])
        );

        // Paused agents pass (only terminated is rejected).
        let paused_outcome = fx
            .store
            .replace_shared_agents(
                fx.company_id,
                fx.connection_id,
                &grant_id,
                &[shared.to_string(), paused.to_string()],
                "connector",
                false,
                STAMP,
            )
            .await
            .expect("replace paused");
        assert!(matches!(
            paused_outcome,
            ReplaceSharedAgentsOutcome::Replaced(ref ids) if ids.len() == 2
        ));

        // Non-creator, non-admin → CannotShare.
        let cannot = fx
            .store
            .replace_shared_agents(
                fx.company_id,
                fx.connection_id,
                &grant_id,
                &[other.to_string()],
                "operator",
                false,
                STAMP,
            )
            .await
            .expect("cannot share");
        assert_eq!(cannot, ReplaceSharedAgentsOutcome::CannotShare);

        // Terminated or unknown agents → InvalidAgents.
        for bad in [terminated.to_string(), Uuid::now_v7().to_string()] {
            let invalid = fx
                .store
                .replace_shared_agents(
                    fx.company_id,
                    fx.connection_id,
                    &grant_id,
                    &[bad],
                    "connector",
                    false,
                    STAMP,
                )
                .await
                .expect("invalid agents");
            assert_eq!(invalid, ReplaceSharedAgentsOutcome::InvalidAgents);
        }

        // Inactive grant refuses even an empty replacement.
        sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE id = ?")
            .bind(&grant_id)
            .execute(fx.store.pool())
            .await
            .expect("revoke grant");
        let inactive = fx
            .store
            .replace_shared_agents(
                fx.company_id,
                fx.connection_id,
                &grant_id,
                &[],
                "connector",
                false,
                STAMP,
            )
            .await
            .expect("inactive");
        assert_eq!(inactive, ReplaceSharedAgentsOutcome::Inactive);

        // Wrong-kind grant → GrantNotFound.
        let user_grant = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "user",
            Some("owner"),
            None,
            "active",
            Some("owner"),
            false,
        )
        .await;
        let wrong_kind = fx
            .store
            .replace_shared_agents(
                fx.company_id,
                fx.connection_id,
                &user_grant,
                &[],
                "owner",
                false,
                STAMP,
            )
            .await
            .expect("wrong kind");
        assert_eq!(wrong_kind, ReplaceSharedAgentsOutcome::GrantNotFound);
    });
}

#[test]
fn installation_insert_fence_and_default_demotion() {
    run(async {
        let fx = fixture().await;
        let prior_default = seed_grant(
            &fx.store,
            fx.company_id,
            fx.connection_id,
            "organization",
            None,
            None,
            "active",
            Some("owner"),
            true,
        )
        .await;
        let secret_id = Uuid::now_v7().to_string();
        sqlx::query(
            "INSERT INTO company_secrets (id, company_id, name, scope, ciphertext, version, \
             created_at, updated_at) VALUES (?, ?, 'api-key', 'company', 'ct', 1, ?, ?)",
        )
        .bind(&secret_id)
        .bind(fx.company_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(fx.store.pool())
        .await
        .expect("secret");

        // Foreign secret id fences before any write.
        let foreign = fx
            .store
            .add_connection_installation(
                fx.company_id,
                fx.connection_id,
                "{}",
                "[]",
                &[Uuid::now_v7().to_string()],
                false,
                Some("owner"),
                "owner",
                STAMP,
            )
            .await
            .expect("foreign secret");
        assert!(matches!(foreign, AddInstallationOutcome::ForeignSecret));

        // Own secret + isDefault: demotes the prior default.
        let refs = format!("[{{\"secretId\":\"{secret_id}\"}}]");
        let created = fx
            .store
            .add_connection_installation(
                fx.company_id,
                fx.connection_id,
                "{\"name\":\"Acme\"}",
                &refs,
                &[secret_id],
                true,
                Some("owner"),
                "owner",
                STAMP,
            )
            .await
            .expect("create installation");
        let AddInstallationOutcome::Created(row) = created else {
            panic!("expected created installation");
        };
        assert_eq!(row.kind, "organization");
        assert!(row.is_default);
        assert_eq!(row.subject_user_id, None);
        let grants = fx
            .store
            .list_tool_connection_grants(fx.company_id, fx.connection_id)
            .await
            .expect("list grants");
        let prior = grants
            .iter()
            .find(|g| g.id == prior_default)
            .expect("prior");
        assert!(!prior.is_default, "prior org default demoted");
        assert_eq!(
            grants.iter().filter(|g| g.is_default).count(),
            1,
            "exactly one default remains"
        );
    });
}
