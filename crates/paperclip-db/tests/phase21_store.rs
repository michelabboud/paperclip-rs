//! Phase 21 C1 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase21-contract.md` section 5.1
//! pins 1-2 + pin 5 store matrix, as amended by section 12:
//! widened `apply_secret_binding_approval`, proposer-keyed
//! find op, serialized begins; migration 0045
//! `user_secret_declarations`).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. Route-level mediation coverage is
//! the server lane's inline tests in `routes_secrets.rs`.

use std::future::Future;

use paperclip_db::{
    NewSecret, NewSecretProposal, NewUserSecretDefinition, Store, StoreError,
    UserSecretDeclarationRef,
};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company};
use serde_json::{Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn ts(value: &str) -> OffsetDateTime {
    OffsetDateTime::parse(value, &time::format_description::well_known::Rfc3339)
        .expect("rfc3339 stamp")
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
}

async fn set_reports_to(store: &Store, agent_id: Uuid, reports_to: Option<Uuid>) {
    sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
        .bind(reports_to.map(|id| id.to_string()))
        .bind(agent_id.to_string())
        .execute(store.pool())
        .await
        .expect("set reports_to");
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
         status, finished_at, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', 'running', NULL, NULL, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn make_definition(store: &Store, company_id: Uuid, key: &str, status: Option<&str>) -> Uuid {
    store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id,
            key: key.to_owned(),
            name: format!("Definition {key}"),
            description: None,
            status: status.map(str::to_owned),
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

async fn make_user_secret(
    store: &Store,
    company_id: Uuid,
    name: &str,
    owner_user_id: &str,
    definition_id: Option<Uuid>,
) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: None,
            scope: "user".to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: Some(owner_user_id.to_owned()),
            user_secret_definition_id: definition_id.map(|id| id.to_string()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: "fake-value-sha256".to_owned(),
            fingerprint_sha256: "fake-fingerprint".to_owned(),
        })
        .await
        .expect("create user secret")
        .id
}

fn decl_ref(
    definition_id: Uuid,
    config_path: &str,
    env_key: &str,
    version_selector: Option<&str>,
    required: Option<bool>,
    allow_missing_override: Option<bool>,
    label: Option<&str>,
) -> UserSecretDeclarationRef {
    UserSecretDeclarationRef {
        definition_id,
        config_path: config_path.to_owned(),
        env_key: env_key.to_owned(),
        version_selector: version_selector.map(str::to_owned),
        required,
        allow_missing_override,
        label: label.map(str::to_owned),
    }
}

fn bare_ref(definition_id: Uuid, config_path: &str, env_key: &str) -> UserSecretDeclarationRef {
    decl_ref(definition_id, config_path, env_key, None, None, None, None)
}

#[allow(clippy::too_many_arguments)]
fn new_binding_proposal(
    company_id: Uuid,
    proposer: Uuid,
    target: Uuid,
    run_id: Uuid,
    secret_id: Uuid,
    config_path: &str,
    target_ancestors: Vec<Uuid>,
) -> NewSecretProposal {
    let created = ts("2026-06-01T10:00:00.000Z");
    let ancestor_text =
        |ids: &[Uuid]| json!(ids.iter().map(|id| id.to_string()).collect::<Vec<_>>()).to_string();
    NewSecretProposal {
        company_id,
        kind: "binding".to_owned(),
        status: "pending".to_owned(),
        proposed_name: None,
        proposed_key: None,
        proposed_description: None,
        justification: "bind it".to_owned(),
        value_ciphertext: None,
        value_fingerprint_sha256: None,
        value_length: None,
        secret_id: Some(secret_id),
        secret_proposal_id: None,
        target_type: Some("agent".to_owned()),
        target_id: Some(target),
        config_path: Some(config_path.to_owned()),
        projection_class: "unclassified".to_owned(),
        binding_target_policy_snapshot: Some("self_and_reports".to_owned()),
        proposer_ancestor_ids_snapshot: Some(ancestor_text(&[])),
        target_ancestor_ids_snapshot: Some(ancestor_text(&target_ancestors)),
        proposed_by_agent_id: proposer,
        origin_issue_id: None,
        origin_run_id: run_id,
        interaction_id: None,
        resolved_by_user_id: None,
        resolved_at: None,
        resolution_reason: None,
        created_secret_id: None,
        applied_binding_config_path: None,
        ciphertext_scrubbed_at: None,
        expires_at: ts("2999-01-01T00:00:00.000Z"),
        created_at: created,
        updated_at: created,
    }
}

// -- S1: sync roundtrip + defaults ------------------------------------

#[test]
fn sync_roundtrip_applies_defaults() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21A").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let full = decl_ref(
            definition,
            "env.FULL_KEY",
            "FULL_KEY",
            Some("v3"),
            Some(false),
            Some(true),
            Some("labelled"),
        );
        let bare = bare_ref(definition, "env.BARE_KEY", "BARE_KEY");
        let normalized = store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &agent.id.to_string(),
                &[full, bare],
                true,
                None,
            )
            .await
            .expect("sync");
        assert_eq!(normalized[0]["configPath"], json!("env.FULL_KEY"));
        assert_eq!(normalized[0]["versionSelector"], json!("v3"));
        assert_eq!(normalized[0]["required"], json!(false));
        assert_eq!(normalized[0]["allowMissingOverride"], json!(true));
        assert_eq!(normalized[0]["label"], json!("labelled"));
        assert_eq!(normalized[1]["versionSelector"], json!("latest"));
        assert_eq!(normalized[1]["required"], json!(true));
        assert_eq!(normalized[1]["allowMissingOverride"], json!(false));
        assert_eq!(normalized[1]["label"], Value::Null);

        let full_row = store
            .get_user_secret_declaration(
                company.id,
                definition,
                "agent",
                &agent.id.to_string(),
                "env.FULL_KEY",
            )
            .await
            .expect("get full")
            .expect("full declaration");
        assert_eq!(full_row.user_secret_definition_id, definition);
        assert_eq!(full_row.env_key, "FULL_KEY");
        assert_eq!(full_row.version_selector, "v3");
        assert!(!full_row.required);
        assert!(full_row.allow_missing_override);
        assert_eq!(full_row.label.as_deref(), Some("labelled"));

        let bare_row = store
            .get_user_secret_declaration(
                company.id,
                definition,
                "agent",
                &agent.id.to_string(),
                "env.BARE_KEY",
            )
            .await
            .expect("get bare")
            .expect("bare declaration");
        assert_eq!(bare_row.version_selector, "latest");
        assert!(bare_row.required);
        assert!(!bare_row.allow_missing_override);
        assert_eq!(bare_row.label, None);
    });
}

// -- S2: replace modes -------------------------------------------------

#[test]
fn sync_replace_modes_prefix_and_all() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21B").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let target = agent.id.to_string();
        let get = |config_path: &'static str| {
            let store = store.clone();
            let target = target.clone();
            async move {
                store
                    .get_user_secret_declaration(
                        company.id,
                        definition,
                        "agent",
                        &target,
                        config_path,
                    )
                    .await
                    .expect("get declaration")
            }
        };
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[
                    bare_ref(definition, "env.A", "A"),
                    bare_ref(definition, "env.B", "B"),
                    bare_ref(definition, "access.C", "C"),
                ],
                true,
                None,
            )
            .await
            .expect("seed sync");
        // Prefix mode (env): clears env.* only, keeps access.*.
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(definition, "env.A2", "A2")],
                false,
                Some("env"),
            )
            .await
            .expect("prefix sync");
        assert!(get("env.A").await.is_none());
        assert!(get("env.B").await.is_none());
        assert!(get("env.A2").await.is_some());
        assert!(get("access.C").await.is_some());
        // Empty refs in prefix mode = env delete-only.
        let cleared = store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[],
                false,
                None,
            )
            .await
            .expect("prefix delete-only");
        assert_eq!(cleared, json!([]));
        assert!(get("env.A2").await.is_none());
        assert!(get("access.C").await.is_some());
        // replace_all clears the remaining prefix too.
        store
            .sync_user_secret_declarations_for_target(company.id, "agent", &target, &[], true, None)
            .await
            .expect("replace-all delete-only");
        assert!(get("access.C").await.is_none());
    });
}

// -- S3: unique collision rolls back -----------------------------------

#[test]
fn sync_unique_collision_rolls_back() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21C").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let target = agent.id.to_string();
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(definition, "env.KEEP", "KEEP")],
                true,
                None,
            )
            .await
            .expect("seed sync");
        let err = store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[
                    bare_ref(definition, "env.DUP", "DUP"),
                    bare_ref(definition, "env.DUP", "DUP"),
                ],
                false,
                Some("env"),
            )
            .await
            .expect_err("duplicate config path in one sync");
        assert!(
            matches!(err, StoreError::Conflict(ref message) if message.contains("env.DUP")),
            "{err:?}"
        );
        // Prior rows byte-intact: the delete rolled back too.
        assert!(
            store
                .get_user_secret_declaration(company.id, definition, "agent", &target, "env.KEEP")
                .await
                .expect("get kept")
                .is_some()
        );
        assert!(
            store
                .get_user_secret_declaration(company.id, definition, "agent", &target, "env.DUP")
                .await
                .expect("get dup")
                .is_none()
        );
    });
}

// -- S4: company isolation + foreign definition ------------------------

#[test]
fn sync_company_isolation_and_foreign_definition() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company_a = make_company(&store, "P21D").await;
        let company_b = make_company(&store, "P21E").await;
        let agent = make_agent(&store, company_a.id, "Worker").await;
        let definition_a = make_definition(&store, company_a.id, "acme_api_key", None).await;
        let definition_b = make_definition(&store, company_b.id, "acme_api_key", None).await;
        let target = agent.id.to_string();
        store
            .sync_user_secret_declarations_for_target(
                company_a.id,
                "agent",
                &target,
                &[bare_ref(definition_a, "env.SHARED", "SHARED")],
                true,
                None,
            )
            .await
            .expect("sync a");
        // Same target/config in company B coexists.
        store
            .sync_user_secret_declarations_for_target(
                company_b.id,
                "agent",
                &target,
                &[bare_ref(definition_b, "env.SHARED", "SHARED")],
                true,
                None,
            )
            .await
            .expect("sync b");
        assert!(
            store
                .get_user_secret_declaration(
                    company_a.id,
                    definition_a,
                    "agent",
                    &target,
                    "env.SHARED"
                )
                .await
                .expect("get a")
                .is_some()
        );
        // Lookup under the wrong company (either key) reads None.
        assert!(
            store
                .get_user_secret_declaration(
                    company_b.id,
                    definition_a,
                    "agent",
                    &target,
                    "env.SHARED"
                )
                .await
                .expect("get cross")
                .is_none()
        );
        // Foreign-company definition in refs: NotFound, zero writes.
        let err = store
            .sync_user_secret_declarations_for_target(
                company_a.id,
                "agent",
                &target,
                &[bare_ref(definition_b, "env.NEW", "NEW")],
                true,
                None,
            )
            .await
            .expect_err("foreign definition");
        assert!(
            matches!(err, StoreError::NotFound(ref message) if message.contains("user secret definition")),
            "{err:?}"
        );
        assert!(
            store
                .get_user_secret_declaration(
                    company_a.id,
                    definition_a,
                    "agent",
                    &target,
                    "env.SHARED"
                )
                .await
                .expect("get a after foreign")
                .is_some()
        );
        assert!(
            store
                .get_user_secret_declaration(
                    company_a.id,
                    definition_b,
                    "agent",
                    &target,
                    "env.NEW"
                )
                .await
                .expect("get new")
                .is_none()
        );
    });
}

// -- S5: definition cascade --------------------------------------------

#[test]
fn declaration_cascade_on_definition_delete() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21F").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let target = agent.id.to_string();
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(definition, "env.CASCADE", "CASCADE")],
                true,
                None,
            )
            .await
            .expect("sync");
        assert!(
            store
                .get_user_secret_declaration(
                    company.id,
                    definition,
                    "agent",
                    &target,
                    "env.CASCADE"
                )
                .await
                .expect("get before delete")
                .is_some()
        );
        sqlx::query("DELETE FROM user_secret_definitions WHERE id = ?")
            .bind(definition.to_string())
            .execute(store.pool())
            .await
            .expect("hard-delete definition");
        assert!(
            store
                .get_user_secret_declaration(
                    company.id,
                    definition,
                    "agent",
                    &target,
                    "env.CASCADE"
                )
                .await
                .expect("get after delete")
                .is_none()
        );
    });
}

// -- S6: widened apply (user-scope arm) --------------------------------

#[test]
fn apply_user_scope_approval_upserts_declaration_no_binding_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21G").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        set_reports_to(&store, worker.id, Some(boss.id)).await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let user_secret =
            make_user_secret(&store, company.id, "acme_key", "user-1", Some(definition)).await;
        let proposal = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                user_secret,
                "env.API_KEY",
                vec![boss.id],
            ))
            .await
            .expect("binding proposal");
        let applied = store
            .apply_secret_binding_approval(company.id, proposal.id, user_secret, "user-1")
            .await
            .expect("apply user-scope binding");
        assert_eq!(applied.status, "approved");
        assert_eq!(
            applied.applied_binding_config_path.as_deref(),
            Some("env.API_KEY")
        );
        assert_eq!(applied.created_secret_id, None);
        let worker_now = store.get_agent(worker.id).await.expect("worker");
        assert_eq!(
            worker_now.adapter_config["env"]["API_KEY"],
            json!({
                "type": "user_secret_ref",
                "key": "acme_api_key",
                "version": "latest",
                "required": true,
                "allowMissingOverride": false,
            })
        );
        let bindings = store
            .list_agent_secret_bindings(company.id, worker.id)
            .await
            .expect("worker bindings");
        assert_eq!(bindings.len(), 0);
        let declaration = store
            .get_user_secret_declaration(
                company.id,
                definition,
                "agent",
                &worker.id.to_string(),
                "env.API_KEY",
            )
            .await
            .expect("get upserted declaration")
            .expect("declaration upserted in-tx");
        assert_eq!(declaration.env_key, "API_KEY");
        assert_eq!(declaration.version_selector, "latest");
        assert!(declaration.required);
        assert!(!declaration.allow_missing_override);
        // Non-pending re-apply: Conflict, row unchanged.
        let reapply = store
            .apply_secret_binding_approval(company.id, proposal.id, user_secret, "user-1")
            .await
            .expect_err("re-apply approved binding");
        assert!(
            matches!(reapply, StoreError::Conflict(ref message) if message.contains("Only pending proposals can be resolved")),
            "{reapply:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, proposal.id)
                .await
                .expect("get proposal")
                .expect("proposal present")
                .status,
            "approved"
        );
    });
}

#[test]
fn apply_user_scope_null_definition_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21H").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        set_reports_to(&store, worker.id, Some(boss.id)).await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let user_secret = make_user_secret(&store, company.id, "orphan_key", "user-1", None).await;
        let proposal = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                user_secret,
                "env.API_KEY",
                vec![boss.id],
            ))
            .await
            .expect("binding proposal");
        let err = store
            .apply_secret_binding_approval(company.id, proposal.id, user_secret, "user-1")
            .await
            .expect_err("null definition apply");
        assert!(
            matches!(err, StoreError::Conflict(ref message) if message == "Binding proposal user secret definition is not active"),
            "{err:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, proposal.id)
                .await
                .expect("get proposal")
                .expect("proposal present")
                .status,
            "pending"
        );
        assert!(
            store
                .get_agent(worker.id)
                .await
                .expect("worker")
                .adapter_config["env"]["API_KEY"]
                .is_null()
        );
    });
}

#[test]
fn apply_user_scope_inactive_definition_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21I").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        set_reports_to(&store, worker.id, Some(boss.id)).await;
        let run_id = seed_run(&store, company.id, boss.id).await;
        let definition =
            make_definition(&store, company.id, "acme_api_key", Some("disabled")).await;
        let user_secret =
            make_user_secret(&store, company.id, "acme_key", "user-1", Some(definition)).await;
        let proposal = store
            .create_secret_proposal(&new_binding_proposal(
                company.id,
                boss.id,
                worker.id,
                run_id,
                user_secret,
                "env.API_KEY",
                vec![boss.id],
            ))
            .await
            .expect("binding proposal");
        let err = store
            .apply_secret_binding_approval(company.id, proposal.id, user_secret, "user-1")
            .await
            .expect_err("inactive definition apply");
        assert!(
            matches!(err, StoreError::Conflict(ref message) if message == "Binding proposal user secret definition is not active"),
            "{err:?}"
        );
        assert_eq!(
            store
                .get_secret_proposal(company.id, proposal.id)
                .await
                .expect("get proposal")
                .expect("proposal present")
                .status,
            "pending"
        );
        assert!(
            store
                .get_user_secret_declaration(
                    company.id,
                    definition,
                    "agent",
                    &worker.id.to_string(),
                    "env.API_KEY"
                )
                .await
                .expect("get declaration")
                .is_none()
        );
    });
}

// -- S7 + proposer-keyed find op ----------------------------------------

#[test]
fn absent_declaration_lookup_and_find_misses() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21J").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        assert!(
            store
                .get_user_secret_declaration(
                    company.id,
                    definition,
                    "agent",
                    &agent.id.to_string(),
                    "env.MISSING"
                )
                .await
                .expect("absent lookup")
                .is_none()
        );
        assert_eq!(
            store
                .find_user_secret_declaration_source_secret_id(
                    company.id,
                    agent.id,
                    "user-1",
                    "env.MISSING"
                )
                .await
                .expect("find absent"),
            None
        );
    });
}

#[test]
fn find_source_secret_by_proposer_keys() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21K").await;
        let boss = make_agent(&store, company.id, "Boss").await;
        let worker = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let user_secret =
            make_user_secret(&store, company.id, "acme_key", "user-1", Some(definition)).await;
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &boss.id.to_string(),
                &[bare_ref(definition, "env.SRC", "SRC")],
                true,
                None,
            )
            .await
            .expect("sync proposer declaration");
        assert_eq!(
            store
                .find_user_secret_declaration_source_secret_id(
                    company.id, boss.id, "user-1", "env.SRC"
                )
                .await
                .expect("find hit"),
            Some(user_secret)
        );
        // Wrong owner, wrong agent, wrong config path: all miss.
        for (agent_id, owner, path) in [
            (boss.id, "user-2", "env.SRC"),
            (worker.id, "user-1", "env.SRC"),
            (boss.id, "user-1", "env.OTHER"),
        ] {
            assert_eq!(
                store
                    .find_user_secret_declaration_source_secret_id(
                        company.id, agent_id, owner, path
                    )
                    .await
                    .expect("find miss"),
                None,
                "agent={agent_id} owner={owner} path={path}"
            );
        }
    });
}

// -- Gap-fix (Phase 21 review): prefix sync is case-sensitive --------
// SQLite `LIKE` is ASCII case-insensitive, so a `LIKE 'env.%'`
// delete also clears `ENV.*` rows; Postgres `LIKE` would not.
// The store op must behave identically on both dialects: prefix
// `env` clears only lowercase `env.*` paths.

#[test]
fn sync_prefix_delete_is_case_sensitive() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P21L").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let definition = make_definition(&store, company.id, "acme_api_key", None).await;
        let target = agent.id.to_string();
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[
                    bare_ref(definition, "env.A", "A"),
                    bare_ref(definition, "ENV.B", "B"),
                    bare_ref(definition, "access.C", "C"),
                ],
                true,
                None,
            )
            .await
            .expect("seed sync");
        store
            .sync_user_secret_declarations_for_target(
                company.id,
                "agent",
                &target,
                &[],
                false,
                Some("env"),
            )
            .await
            .expect("prefix delete-only");
        let kept_case_variant = store
            .get_user_secret_declaration(company.id, definition, "agent", &target, "ENV.B")
            .await
            .expect("get ENV.B");
        assert!(
            kept_case_variant.is_some(),
            "prefix 'env' must not delete case-variant 'ENV.B'"
        );
        assert!(
            store
                .get_user_secret_declaration(company.id, definition, "agent", &target, "env.A")
                .await
                .expect("get env.A")
                .is_none(),
            "prefix 'env' must delete 'env.A'"
        );
        assert!(
            store
                .get_user_secret_declaration(company.id, definition, "agent", &target, "access.C")
                .await
                .expect("get access.C")
                .is_some(),
            "prefix 'env' must keep 'access.C'"
        );
    });
}
