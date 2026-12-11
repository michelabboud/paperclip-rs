//! Phase 25 G2 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase25-contract.md` section 5 +
//! section 12 E25-8): `sync_secret_refs_for_target` against
//! migration 0026 `company_secret_bindings` — defaults,
//! replace-all / prefix / empty delete branches, Conflict
//! rollback, company isolation, and the in-tx secret
//! asserts (missing/deleted ⇒ NotFound, cross-company /
//! wrong scope ⇒ InvalidData, inactive passes).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. Route-level collector/validation
//! coverage is the server lane's.

use std::future::Future;

use paperclip_db::{NewSecret, SecretRef, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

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

async fn make_secret(store: &Store, company_id: Uuid, name: &str, scope: &str) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: None,
            scope: scope.to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: (scope == "user").then(|| "user-1".to_owned()),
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

#[allow(clippy::too_many_arguments)]
fn secret_ref(
    secret_id: Uuid,
    config_path: &str,
    version_selector: Option<&str>,
    required: Option<bool>,
    label: Option<&str>,
    projection_class: Option<&str>,
    projection_allowlist_key: Option<&str>,
) -> SecretRef {
    SecretRef {
        secret_id,
        config_path: config_path.to_owned(),
        version_selector: version_selector.map(str::to_owned),
        required,
        label: label.map(str::to_owned),
        projection_class: projection_class.map(str::to_owned),
        projection_allowlist_key: projection_allowlist_key.map(str::to_owned),
    }
}

fn bare_ref(secret_id: Uuid, config_path: &str) -> SecretRef {
    secret_ref(secret_id, config_path, None, None, None, None, None)
}

async fn binding_rows(store: &Store, company_id: Uuid, agent_id: Uuid) -> Vec<Value> {
    store
        .list_agent_secret_bindings(company_id, agent_id)
        .await
        .expect("list agent secret bindings")
}

async fn binding_paths(store: &Store, company_id: Uuid, agent_id: Uuid) -> Vec<String> {
    binding_rows(store, company_id, agent_id)
        .await
        .iter()
        .map(|row| row["configPath"].as_str().expect("configPath").to_owned())
        .collect()
}

async fn binding_row(store: &Store, company_id: Uuid, agent_id: Uuid, path: &str) -> Option<Value> {
    binding_rows(store, company_id, agent_id)
        .await
        .into_iter()
        .find(|row| row["configPath"].as_str() == Some(path))
}

// -- S1: sync roundtrip + defaults ------------------------------------

#[test]
fn sync_roundtrip_applies_defaults() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25A").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let secret = make_secret(&store, company.id, "api_key", "company").await;
        let full = secret_ref(
            secret,
            "env.FULL_KEY",
            Some("v3"),
            Some(false),
            Some("labelled"),
            Some("custom-class"),
            Some("allow-key-1"),
        );
        let bare = bare_ref(secret, "env.BARE_KEY");
        // Blank version is stored verbatim: upstream applies
        // `?? "latest"` only, unlike the declarations twin.
        let blank_version = secret_ref(secret, "env.BLANK_KEY", Some(""), None, None, None, None);
        let normalized = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &agent.id.to_string(),
                &[full, bare, blank_version],
                true,
            )
            .await
            .expect("sync");
        assert_eq!(normalized[0]["secretId"], json!(secret.to_string()));
        assert_eq!(normalized[0]["configPath"], json!("env.FULL_KEY"));
        assert_eq!(normalized[0]["versionSelector"], json!("v3"));
        assert_eq!(normalized[0]["required"], json!(false));
        assert_eq!(normalized[0]["label"], json!("labelled"));
        assert_eq!(normalized[0]["projectionClass"], json!("custom-class"));
        assert_eq!(
            normalized[0]["projectionAllowlistKey"],
            json!("allow-key-1")
        );
        assert_eq!(normalized[1]["versionSelector"], json!("latest"));
        assert_eq!(normalized[1]["required"], json!(true));
        assert_eq!(normalized[1]["label"], Value::Null);
        assert_eq!(normalized[1]["projectionClass"], json!("unclassified"));
        assert_eq!(normalized[1]["projectionAllowlistKey"], Value::Null);
        assert_eq!(normalized[2]["versionSelector"], json!(""));

        let full_row = binding_row(&store, company.id, agent.id, "env.FULL_KEY")
            .await
            .expect("full binding");
        assert_eq!(full_row["companyId"], json!(company.id.to_string()));
        assert_eq!(full_row["secretId"], json!(secret.to_string()));
        assert_eq!(full_row["targetType"], json!("agent"));
        assert_eq!(full_row["targetId"], json!(agent.id.to_string()));
        assert_eq!(full_row["versionSelector"], json!("v3"));
        assert_eq!(full_row["required"], json!(false));
        assert_eq!(full_row["label"], json!("labelled"));
        assert_eq!(full_row["projectionClass"], json!("custom-class"));
        assert_eq!(full_row["projectionAllowlistKey"], json!("allow-key-1"));

        let bare_row = binding_row(&store, company.id, agent.id, "env.BARE_KEY")
            .await
            .expect("bare binding");
        assert_eq!(bare_row["versionSelector"], json!("latest"));
        assert_eq!(bare_row["required"], json!(true));
        assert_eq!(bare_row["label"], Value::Null);
        assert_eq!(bare_row["projectionClass"], json!("unclassified"));
        assert_eq!(bare_row["projectionAllowlistKey"], Value::Null);
    });
}

// -- S2: delete branches (replace-all / prefix / empty) ----------------

#[test]
fn sync_delete_branches_prefix_exact_and_empty() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25B").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let other_agent = make_agent(&store, company.id, "Other").await;
        let secret = make_secret(&store, company.id, "api_key", "company").await;
        let target = agent.id.to_string();
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[
                    bare_ref(secret, "env.A"),
                    bare_ref(secret, "env.B"),
                    bare_ref(secret, "env"),
                    bare_ref(secret, "ENV.UP"),
                    bare_ref(secret, "access.C"),
                ],
                true,
            )
            .await
            .expect("seed sync");
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &other_agent.id.to_string(),
                &[bare_ref(secret, "env.A")],
                true,
            )
            .await
            .expect("seed other target");
        // Prefix mode (derived from the refs): clears the
        // `env` segment — `env.*` rows and the exact `env`
        // row — keeps other prefixes, the case-variant
        // `ENV.*` row (substr equality, not LIKE), and the
        // other target's rows.
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(secret, "env.A2")],
                false,
            )
            .await
            .expect("prefix sync");
        assert_eq!(
            binding_paths(&store, company.id, agent.id).await,
            vec![
                "ENV.UP".to_owned(),
                "access.C".to_owned(),
                "env.A2".to_owned()
            ]
        );
        assert_eq!(
            binding_paths(&store, company.id, other_agent.id).await,
            vec!["env.A".to_owned()]
        );
        // Empty refs without replace_all deletes ALL target
        // rows (upstream third branch, unlike the
        // declarations twin's env-only prefix delete).
        let cleared = store
            .sync_secret_refs_for_target(company.id, "agent", &target, &[], false)
            .await
            .expect("empty delete-only");
        assert_eq!(cleared, json!([]));
        assert!(binding_paths(&store, company.id, agent.id).await.is_empty());
        assert_eq!(
            binding_paths(&store, company.id, other_agent.id).await,
            vec!["env.A".to_owned()]
        );
    });
}

#[test]
fn sync_replace_all_clears_every_prefix() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25C").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let secret = make_secret(&store, company.id, "api_key", "company").await;
        let target = agent.id.to_string();
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(secret, "env.A"), bare_ref(secret, "access.C")],
                true,
            )
            .await
            .expect("seed sync");
        let normalized = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(secret, "access.D")],
                true,
            )
            .await
            .expect("replace-all sync");
        assert_eq!(normalized[0]["configPath"], json!("access.D"));
        assert_eq!(
            binding_paths(&store, company.id, agent.id).await,
            vec!["access.D".to_owned()]
        );
    });
}

// -- S3: unique collision rolls back -----------------------------------

#[test]
fn sync_unique_collision_rolls_back() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25D").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let secret = make_secret(&store, company.id, "api_key", "company").await;
        let target = agent.id.to_string();
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(secret, "env.KEEP")],
                true,
            )
            .await
            .expect("seed sync");
        let err = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(secret, "env.DUP"), bare_ref(secret, "env.DUP")],
                false,
            )
            .await
            .expect_err("duplicate config path in one sync");
        assert!(
            matches!(err, StoreError::Conflict(ref message) if message.contains("env.DUP")),
            "{err:?}"
        );
        // Prior rows intact: the prefix delete rolled back too.
        assert_eq!(
            binding_paths(&store, company.id, agent.id).await,
            vec!["env.KEEP".to_owned()]
        );
    });
}

// -- S4: company isolation ---------------------------------------------

#[test]
fn sync_company_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company_a = make_company(&store, "P25E").await;
        let company_b = make_company(&store, "P25F").await;
        let agent = make_agent(&store, company_a.id, "Worker").await;
        let secret_a = make_secret(&store, company_a.id, "api_key", "company").await;
        let secret_b = make_secret(&store, company_b.id, "api_key", "company").await;
        // Same target id + config path in both companies coexists.
        let target = agent.id.to_string();
        store
            .sync_secret_refs_for_target(
                company_a.id,
                "agent",
                &target,
                &[bare_ref(secret_a, "env.SHARED")],
                true,
            )
            .await
            .expect("sync a");
        store
            .sync_secret_refs_for_target(
                company_b.id,
                "agent",
                &target,
                &[bare_ref(secret_b, "env.SHARED")],
                true,
            )
            .await
            .expect("sync b");
        store
            .sync_secret_refs_for_target(
                company_a.id,
                "agent",
                &target,
                &[bare_ref(secret_a, "env.ONLY_A")],
                true,
            )
            .await
            .expect("replace-all a");
        assert_eq!(
            binding_paths(&store, company_a.id, agent.id).await,
            vec!["env.ONLY_A".to_owned()]
        );
        assert_eq!(
            binding_paths(&store, company_b.id, agent.id).await,
            vec!["env.SHARED".to_owned()]
        );
        let row_b = binding_row(&store, company_b.id, agent.id, "env.SHARED")
            .await
            .expect("company b row");
        assert_eq!(row_b["secretId"], json!(secret_b.to_string()));
    });
}

// -- S5: in-tx secret asserts refuse before any delete -----------------

#[test]
fn sync_secret_asserts_refuse_with_zero_writes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25G").await;
        let other_company = make_company(&store, "P25H").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let target = agent.id.to_string();
        let good = make_secret(&store, company.id, "good_key", "company").await;
        let foreign = make_secret(&store, other_company.id, "foreign_key", "company").await;
        let user_scoped = make_secret(&store, company.id, "user_key", "user").await;
        let deleted_status = make_secret(&store, company.id, "deleted_key", "company").await;
        let deleted_at = make_secret(&store, company.id, "deleted_at_key", "company").await;
        let inactive = make_secret(&store, company.id, "inactive_key", "company").await;
        sqlx::query("UPDATE company_secrets SET status = 'deleted' WHERE id = ?")
            .bind(deleted_status.to_string())
            .execute(store.pool())
            .await
            .expect("mark deleted status");
        sqlx::query("UPDATE company_secrets SET deleted_at = ? WHERE id = ?")
            .bind(STAMP)
            .bind(deleted_at.to_string())
            .execute(store.pool())
            .await
            .expect("mark deleted_at");
        sqlx::query("UPDATE company_secrets SET status = 'disabled' WHERE id = ?")
            .bind(inactive.to_string())
            .execute(store.pool())
            .await
            .expect("mark inactive");

        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(good, "env.KEEP")],
                true,
            )
            .await
            .expect("seed sync");
        let kept = vec!["env.KEEP".to_owned()];

        // Missing secret (UUID never created), bundled with a
        // good ref under replace_all: the assert runs before
        // any delete, so the seeded row survives.
        let missing = Uuid::now_v7();
        let err = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(good, "env.NEW"), bare_ref(missing, "env.NEW2")],
                true,
            )
            .await
            .expect_err("missing secret");
        assert!(
            matches!(err, StoreError::NotFound(ref m) if m == "Secret not found"),
            "{err:?}"
        );
        assert_eq!(binding_paths(&store, company.id, agent.id).await, kept);

        for (label, secret_id) in [
            ("status deleted", deleted_status),
            ("deleted_at set", deleted_at),
        ] {
            let err = store
                .sync_secret_refs_for_target(
                    company.id,
                    "agent",
                    &target,
                    &[bare_ref(secret_id, "env.NEW")],
                    true,
                )
                .await
                .expect_err(label);
            assert!(
                matches!(err, StoreError::NotFound(ref m) if m == "Secret not found"),
                "{label}: {err:?}"
            );
            assert_eq!(binding_paths(&store, company.id, agent.id).await, kept);
        }

        let err = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(foreign, "env.NEW")],
                true,
            )
            .await
            .expect_err("cross-company secret");
        assert!(
            matches!(err, StoreError::InvalidData(_, ref m) if m == "Secret must belong to same company"),
            "{err:?}"
        );
        assert_eq!(binding_paths(&store, company.id, agent.id).await, kept);

        let err = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(user_scoped, "env.NEW")],
                true,
            )
            .await
            .expect_err("user-scoped secret");
        assert!(
            matches!(err, StoreError::InvalidData(_, ref m) if m == "Secret references require company-scoped secrets"),
            "{err:?}"
        );
        assert_eq!(binding_paths(&store, company.id, agent.id).await, kept);

        // A non-deleted inactive secret passes the asserts.
        store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &target,
                &[bare_ref(inactive, "env.INACTIVE")],
                true,
            )
            .await
            .expect("inactive secret passes");
        assert_eq!(
            binding_paths(&store, company.id, agent.id).await,
            vec!["env.INACTIVE".to_owned()]
        );
    });
}

// -- S6: blank config path is not rejected (upstream parity) -----------

#[test]
fn sync_blank_config_path_not_rejected() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25I").await;
        let agent = make_agent(&store, company.id, "Worker").await;
        let secret = make_secret(&store, company.id, "api_key", "company").await;
        let normalized = store
            .sync_secret_refs_for_target(
                company.id,
                "agent",
                &agent.id.to_string(),
                &[bare_ref(secret, "")],
                true,
            )
            .await
            .expect("blank config path syncs");
        assert_eq!(normalized[0]["configPath"], json!(""));
        assert_eq!(
            binding_paths(&store, company.id, agent.id).await,
            vec!["".to_owned()]
        );
    });
}

// -- S7: E25-6 workspace roots (ordering + company isolation) ----------

#[test]
fn list_project_workspace_roots_primary_first_company_scoped() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P25J").await;
        let other = make_company(&store, "P25K").await;
        let project = store
            .create_project(company.id, None, "Roots project", None)
            .await
            .expect("project");
        let other_project = store
            .create_project(other.id, None, "Other project", None)
            .await
            .expect("other project");

        async fn insert_ws(
            store: &Store,
            company_id: Uuid,
            project_id: Uuid,
            cwd: Option<&str>,
            repo_url: Option<&str>,
            is_primary: i64,
            created_at: &str,
        ) -> Uuid {
            let id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO project_workspaces (id, company_id, project_id, name, \
                 source_type, cwd, repo_url, is_primary, created_at, updated_at) \
                 VALUES (?, ?, ?, 'WS', 'local_path', ?, ?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(project_id.to_string())
            .bind(cwd)
            .bind(repo_url)
            .bind(is_primary)
            .bind(created_at)
            .bind(created_at)
            .execute(store.pool())
            .await
            .expect("workspace row");
            id
        }

        // Non-primary created EARLIER must still sort after
        // the primary (is_primary DESC beats created_at).
        let secondary_id = insert_ws(
            &store,
            company.id,
            project.id,
            Some("/tmp/secondary-ws"),
            None,
            0,
            "2026-01-01T00:00:00.000Z",
        )
        .await;
        let primary_id = insert_ws(
            &store,
            company.id,
            project.id,
            Some("/tmp/primary-ws"),
            Some("https://example.invalid/org/repo.git"),
            1,
            "2026-01-02T00:00:00.000Z",
        )
        .await;
        let _nulls_id = insert_ws(
            &store,
            company.id,
            project.id,
            None,
            None,
            0,
            "2026-01-03T00:00:00.000Z",
        )
        .await;
        insert_ws(
            &store,
            other.id,
            other_project.id,
            Some("/tmp/other-company-ws"),
            None,
            1,
            "2026-01-01T00:00:00.000Z",
        )
        .await;

        let rows = store
            .list_project_workspace_roots(company.id)
            .await
            .expect("list workspace roots");
        assert_eq!(rows.len(), 3, "only this company's rows");
        assert!(
            rows.iter().all(|row| row.project_id == project.id),
            "cross-company rows excluded"
        );
        assert_eq!(
            rows[0].cwd.as_deref(),
            Some("/tmp/primary-ws"),
            "primary first"
        );
        assert_eq!(
            rows[0].repo_url.as_deref(),
            Some("https://example.invalid/org/repo.git")
        );
        assert_eq!(rows[1].cwd.as_deref(), Some("/tmp/secondary-ws"));
        assert_eq!(rows[1].repo_url, None, "NULL repo_url preserved");
        assert_eq!(rows[2].cwd, None, "NULL cwd preserved");
        assert_eq!(rows[2].repo_url, None);
        // Row ids are not projected; sanity-pin the seeded
        // ordering keys exist (primary row is the one seeded
        // second with the later stamp).
        let _ = (secondary_id, primary_id);

        // Unknown company yields no rows (not an error).
        let empty = store
            .list_project_workspace_roots(Uuid::now_v7())
            .await
            .expect("unknown company roots");
        assert!(empty.is_empty());
    });
}
