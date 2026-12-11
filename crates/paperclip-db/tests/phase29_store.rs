//! Phase 29 X1 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase29-contract.md` §5 + §12
//! E29-9/E29-10): `create_agent_with_bindings` — composed
//! create happy (row + both binding sets in one tx),
//! user-sync conflict rollback (no agent row, no plain
//! bindings), plain-sync failure rollback, and company
//! isolation.
//!
//! Phase 30 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase30-contract.md` §5 + §12
//! E30-5/E30-7/E30-8): `update_agent_with_bindings` —
//! composed update happy (row + both sets replaced
//! atomically), plain-sync failure rollback (old row +
//! old bindings intact), second-sync conflict rollback
//! (old row + both sets intact); and the H2 pending
//! composed create with approval-insert abort trigger ⇒
//! zero residue.
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{
    AgentUpdate, NewSecret, NewUserSecretDefinition, SecretRef, Store, StoreError,
    UserSecretDeclarationRef,
};
use paperclip_domain::{AdapterType, AgentRole, AgentStatus};
use serde_json::json;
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

async fn make_secret(store: &Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: None,
            scope: "company".to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: "fake-value-sha256".to_owned(),
            fingerprint_sha256: "fake-fingerprint".to_owned(),
        })
        .await
        .expect("create secret")
        .id
}

async fn make_definition(store: &Store, company_id: Uuid) -> Uuid {
    store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id,
            key: "greeting".to_owned(),
            name: "Greeting".to_owned(),
            description: None,
            status: None,
            provider: None,
            managed_mode: None,
            provider_config_id: None,
            provider_metadata: None,
            usage_guidance: None,
            created_by_agent_id: None,
            created_by_user_id: Some("user-1".to_owned()),
        })
        .await
        .expect("create definition")
        .id
}

fn plain_ref(secret_id: Uuid, config_path: &str) -> SecretRef {
    SecretRef {
        secret_id,
        config_path: config_path.to_owned(),
        version_selector: None,
        required: None,
        label: None,
        projection_class: None,
        projection_allowlist_key: None,
    }
}

fn user_ref(definition_id: Uuid, config_path: &str, env_key: &str) -> UserSecretDeclarationRef {
    UserSecretDeclarationRef {
        definition_id,
        config_path: config_path.to_owned(),
        env_key: env_key.to_owned(),
        version_selector: None,
        required: None,
        allow_missing_override: None,
        label: None,
    }
}

async fn plain_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM company_secret_bindings WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count plain bindings")
}

async fn user_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM user_secret_declarations WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count user declarations")
}

async fn approval_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM approvals WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count approvals")
}

/// Create the baseline agent the Phase-30 composed-update
/// tests patch: one plain binding + one user declaration,
/// adapter_config `{"cfg": 1}`.
async fn make_baseline_agent(store: &Store, company_id: Uuid) -> (Uuid, Uuid, Uuid) {
    let secret_id = make_secret(store, company_id, "api_key").await;
    let definition_id = make_definition(store, company_id).await;
    let agent = store
        .create_agent_with_bindings(
            company_id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({"cfg": 1}),
            Some("user-1"),
            false,
            None,
            None,
            &[plain_ref(secret_id, "env.API_KEY")],
            &[user_ref(definition_id, "env.GREETING", "GREETING")],
        )
        .await
        .expect("baseline composed create");
    (agent.id, secret_id, definition_id)
}

#[test]
fn composed_create_happy_row_and_both_binding_sets() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P29A").await;
        let secret_id = make_secret(&store, company_id, "api_key").await;
        let definition_id = make_definition(&store, company_id).await;

        let agent = store
            .create_agent_with_bindings(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
                None,
                None,
                &[plain_ref(secret_id, "env.API_KEY")],
                &[user_ref(definition_id, "env.GREETING", "GREETING")],
            )
            .await
            .expect("composed create");

        assert_eq!(agent.company_id, company_id);
        assert_eq!(agent.name, "Worker");
        assert_eq!(agent.status, AgentStatus::Idle);

        let agents = store.list_agents(company_id).await.expect("list agents");
        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].id, agent.id);

        let bindings = store
            .list_agent_secret_bindings(company_id, agent.id)
            .await
            .expect("list plain bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["configPath"], json!("env.API_KEY"));
        assert_eq!(bindings[0]["secretId"], json!(secret_id.to_string()));

        let declarations = store
            .list_agent_user_secret_declarations(company_id, agent.id)
            .await
            .expect("list user declarations");
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].config_path, "env.GREETING");
        assert_eq!(declarations[0].env_key, "GREETING");
        assert_eq!(declarations[0].user_secret_definition_id, definition_id);

        assert_eq!(plain_count(&store, company_id).await, 1);
        assert_eq!(user_count(&store, company_id).await, 1);
    });
}

#[test]
fn user_sync_conflict_rolls_back_agent_and_plain_bindings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P29B").await;
        let secret_id = make_secret(&store, company_id, "api_key").await;
        let definition_id = make_definition(&store, company_id).await;

        let err = store
            .create_agent_with_bindings(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
                None,
                None,
                &[plain_ref(secret_id, "env.API_KEY")],
                &[
                    user_ref(definition_id, "env.DUP", "DUP"),
                    user_ref(definition_id, "env.DUP", "DUP"),
                ],
            )
            .await
            .expect_err("duplicate user config path conflicts");
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );

        let agents = store.list_agents(company_id).await.expect("list agents");
        assert!(agents.is_empty(), "rollback leaves no agent row");
        assert_eq!(plain_count(&store, company_id).await, 0);
        assert_eq!(user_count(&store, company_id).await, 0);
    });
}

#[test]
fn plain_sync_failure_rolls_back_agent_and_user_declarations() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P29C").await;
        let secret_id = make_secret(&store, company_id, "api_key").await;
        let definition_id = make_definition(&store, company_id).await;

        let err = store
            .create_agent_with_bindings(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
                None,
                None,
                &[
                    plain_ref(secret_id, "env.DUP"),
                    plain_ref(secret_id, "env.DUP"),
                ],
                &[user_ref(definition_id, "env.GREETING", "GREETING")],
            )
            .await
            .expect_err("duplicate plain config path conflicts");
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );

        let agents = store.list_agents(company_id).await.expect("list agents");
        assert!(agents.is_empty(), "rollback leaves no agent row");
        assert_eq!(plain_count(&store, company_id).await, 0);
        assert_eq!(user_count(&store, company_id).await, 0);
    });
}

#[test]
fn composed_create_company_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P29D").await;
        let company_b = make_company(&store, "P29E").await;
        let secret_a = make_secret(&store, company_a, "api_key").await;
        let definition_a = make_definition(&store, company_a).await;

        let agent = store
            .create_agent_with_bindings(
                company_a,
                "Worker A",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
                None,
                None,
                &[plain_ref(secret_a, "env.API_KEY")],
                &[user_ref(definition_a, "env.GREETING", "GREETING")],
            )
            .await
            .expect("composed create in company A");

        // Company B sees nothing of company A's agent or bindings.
        assert!(
            store
                .list_agents(company_b)
                .await
                .expect("list B agents")
                .is_empty()
        );
        assert_eq!(plain_count(&store, company_b).await, 0);
        assert_eq!(user_count(&store, company_b).await, 0);
        assert!(
            store
                .list_agent_secret_bindings(company_b, agent.id)
                .await
                .expect("list B bindings")
                .is_empty()
        );
        assert!(
            store
                .list_agent_user_secret_declarations(company_b, agent.id)
                .await
                .expect("list B declarations")
                .is_empty()
        );

        // A composed create in B naming A's secret is refused
        // in-tx (same-company assert) and rolls back wholly.
        let err = store
            .create_agent_with_bindings(
                company_b,
                "Worker B",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
                None,
                None,
                &[plain_ref(secret_a, "env.API_KEY")],
                &[],
            )
            .await
            .expect_err("cross-company secret refused");
        assert!(
            matches!(
                err,
                StoreError::InvalidData(ref what, ref msg)
                    if what == "secretId" && msg == "Secret must belong to same company"
            ),
            "expected same-company InvalidData, got {err:?}"
        );
        assert!(
            store
                .list_agents(company_b)
                .await
                .expect("list B agents after refusal")
                .is_empty()
        );
        assert_eq!(plain_count(&store, company_b).await, 0);
        assert_eq!(user_count(&store, company_b).await, 0);

        // Company A is untouched by the refused B attempt.
        assert_eq!(
            store
                .list_agents(company_a)
                .await
                .expect("list A agents")
                .len(),
            1
        );
        assert_eq!(plain_count(&store, company_a).await, 1);
        assert_eq!(user_count(&store, company_a).await, 1);
    });
}

#[test]
fn composed_update_happy_row_and_both_sets_replaced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P30A").await;
        let (agent_id, _old_secret_id, _old_definition_id) =
            make_baseline_agent(&store, company_id).await;
        let new_secret_id = make_secret(&store, company_id, "new_key").await;
        // Second definition with a distinct key for the new declaration.
        let new_definition_id = store
            .create_user_secret_definition(NewUserSecretDefinition {
                company_id,
                key: "farewell".to_owned(),
                name: "Farewell".to_owned(),
                description: None,
                status: None,
                provider: None,
                managed_mode: None,
                provider_config_id: None,
                provider_metadata: None,
                usage_guidance: None,
                created_by_agent_id: None,
                created_by_user_id: Some("user-1".to_owned()),
            })
            .await
            .expect("create second definition")
            .id;

        let updated = store
            .update_agent_with_bindings(
                company_id,
                agent_id,
                AgentUpdate {
                    title: Some(Some("New Title".to_owned())),
                    adapter_config: Some(json!({"cfg": 2})),
                    ..Default::default()
                },
                &[plain_ref(new_secret_id, "env.NEW_KEY")],
                &[user_ref(new_definition_id, "env.FAREWELL", "FAREWELL")],
            )
            .await
            .expect("composed update");

        assert_eq!(updated.id, agent_id);
        assert_eq!(updated.title.as_deref(), Some("New Title"));
        assert_eq!(updated.adapter_config, json!({"cfg": 2}));

        // Both sets fully replaced — no old rows survive.
        let bindings = store
            .list_agent_secret_bindings(company_id, agent_id)
            .await
            .expect("list plain bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["configPath"], json!("env.NEW_KEY"));
        assert_eq!(bindings[0]["secretId"], json!(new_secret_id.to_string()));

        let declarations = store
            .list_agent_user_secret_declarations(company_id, agent_id)
            .await
            .expect("list user declarations");
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].config_path, "env.FAREWELL");
        assert_eq!(declarations[0].user_secret_definition_id, new_definition_id);

        assert_eq!(plain_count(&store, company_id).await, 1);
        assert_eq!(user_count(&store, company_id).await, 1);
    });
}

#[test]
fn composed_update_plain_sync_failure_keeps_old_row_and_bindings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P30B").await;
        let (agent_id, secret_id, _definition_id) = make_baseline_agent(&store, company_id).await;

        let err = store
            .update_agent_with_bindings(
                company_id,
                agent_id,
                AgentUpdate {
                    title: Some(Some("New Title".to_owned())),
                    adapter_config: Some(json!({"cfg": 2})),
                    ..Default::default()
                },
                &[
                    plain_ref(secret_id, "env.DUP"),
                    plain_ref(secret_id, "env.DUP"),
                ],
                &[],
            )
            .await
            .expect_err("duplicate plain config path conflicts");
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );

        // Rollback: OLD row config/title and OLD bindings intact.
        let agent = store.get_agent(agent_id).await.expect("re-read agent");
        assert_eq!(agent.adapter_config, json!({"cfg": 1}));
        assert_eq!(agent.title, None);

        let bindings = store
            .list_agent_secret_bindings(company_id, agent_id)
            .await
            .expect("list plain bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["configPath"], json!("env.API_KEY"));

        let declarations = store
            .list_agent_user_secret_declarations(company_id, agent_id)
            .await
            .expect("list user declarations");
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].config_path, "env.GREETING");

        assert_eq!(plain_count(&store, company_id).await, 1);
        assert_eq!(user_count(&store, company_id).await, 1);
    });
}

#[test]
fn composed_update_second_sync_conflict_keeps_old_row_and_both_sets() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P30C").await;
        let (agent_id, _secret_id, definition_id) = make_baseline_agent(&store, company_id).await;
        let new_secret_id = make_secret(&store, company_id, "new_key").await;

        // Plain sync succeeds in-tx, user sync conflicts on the
        // duplicate config path: rollback must restore the old
        // row AND both old sets (the plain replacement is undone).
        let err = store
            .update_agent_with_bindings(
                company_id,
                agent_id,
                AgentUpdate {
                    title: Some(Some("New Title".to_owned())),
                    adapter_config: Some(json!({"cfg": 2})),
                    ..Default::default()
                },
                &[plain_ref(new_secret_id, "env.NEW_KEY")],
                &[
                    user_ref(definition_id, "env.DUP", "DUP"),
                    user_ref(definition_id, "env.DUP", "DUP"),
                ],
            )
            .await
            .expect_err("duplicate user config path conflicts");
        assert!(
            matches!(err, StoreError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );

        let agent = store.get_agent(agent_id).await.expect("re-read agent");
        assert_eq!(agent.adapter_config, json!({"cfg": 1}));
        assert_eq!(agent.title, None);

        let bindings = store
            .list_agent_secret_bindings(company_id, agent_id)
            .await
            .expect("list plain bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["configPath"], json!("env.API_KEY"));
        assert_eq!(bindings[0]["secretId"], json!(_secret_id.to_string()));

        let declarations = store
            .list_agent_user_secret_declarations(company_id, agent_id)
            .await
            .expect("list user declarations");
        assert_eq!(declarations.len(), 1);
        assert_eq!(declarations[0].config_path, "env.GREETING");

        assert_eq!(plain_count(&store, company_id).await, 1);
        assert_eq!(user_count(&store, company_id).await, 1);
    });
}

#[test]
fn composed_create_approval_failure_rolls_back_everything() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P30D").await;
        let secret_id = make_secret(&store, company_id, "api_key").await;
        let definition_id = make_definition(&store, company_id).await;

        // `create_approval` is a plain INSERT with a fresh id —
        // no duplicate/conflict semantics exist — so failure is
        // injected with an abort trigger on approvals INSERT
        // inside the composed tx (E30-8 §5 amendment).
        sqlx::query(
            "CREATE TRIGGER phase30_hire_approval_abort BEFORE INSERT ON approvals \
             BEGIN SELECT RAISE(ABORT, 'phase30 hire approval abort'); END",
        )
        .execute(store.pool())
        .await
        .expect("install approval abort trigger");

        let err = store
            .create_agent_with_bindings(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                true,
                Some("user-1"),
                None,
                &[plain_ref(secret_id, "env.API_KEY")],
                &[user_ref(definition_id, "env.GREETING", "GREETING")],
            )
            .await
            .expect_err("approval insert abort fails the composed create");

        sqlx::query("DROP TRIGGER IF EXISTS phase30_hire_approval_abort")
            .execute(store.pool())
            .await
            .expect("drop approval abort trigger");

        assert!(
            !matches!(err, StoreError::Conflict(_)),
            "trigger abort is a database error, not Conflict: {err:?}"
        );

        // Zero residue: no agent, no bindings of either set,
        // no approval row.
        let agents = store.list_agents(company_id).await.expect("list agents");
        assert!(agents.is_empty(), "rollback leaves no agent row");
        assert_eq!(plain_count(&store, company_id).await, 0);
        assert_eq!(user_count(&store, company_id).await, 0);
        assert_eq!(approval_count(&store, company_id).await, 0);
    });
}
