//! Phase 32 DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase32-contract.md` sections
//! 5 + 12 E32-1/E32-1a/E32-1b/E32-4a..E32-4d; migration
//! 0052): K1 0052 round-trip; apply syncs declarations
//! (resolvable only) + company bindings atomically;
//! failure ⇒ rollback both arms; company isolation;
//! replace-all netting on re-apply. S3: pending bind →
//! source created + bound + skills stamped; re-run
//! no-op; company isolation; non-GitHub binding stays
//! pending byte-identical (E32-4a inverted fixture);
//! capacity-wait admit + company-cap block; lease /
//! future / NULL-next selection edges. Phase 33 W
//! hardening (contract E33-4..E33-9): projects-only
//! stamp guard, per-binding tx isolation with error
//! rows, budget + authorize callback, admit GitHub
//! filter; Phase 33 C store reads (E33-10):
//! list/get_by_id/count over 0052.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! Phase 42 migration: the deleted Phase 33
//! `process_pending...` op's tests now drive
//! claim \u2192 publish-fixture \u2192 link / error-stamp
//! (contract E42-6..E42-8), assertion intent kept.
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{
    AdoptProjectAuth, AuthorizationInputs, ClaimedSkillSourceBinding, NewSecret,
    NewSkillSourceForPublish, NewUserSecretDefinition, ProjectSkillSourceSetup, PublishActor,
    PublishSkillSourceScanInput, PublishSourceStamp, PublishSourceTarget, SecretRef, Store,
    StoreError,
};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const PAST: &str = "2000-01-01T00:00:00.000Z";
const FUTURE: &str = "2999-01-01T00:00:00.000Z";
const WAIT: &str = "Waiting for earlier repository imports to finish.";
/// Phase 42 claim stamps (E42-6): fixed `now` +
/// 10-minute lease expiry + 5-minute retry next_sync.
const NOW42: &str = "2026-12-09T00:00:00.000Z";
const LEASE_EXP42: &str = "2026-12-09T00:10:00.000Z";
const NEXT42: &str = "2026-12-09T00:05:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_secret(
    store: &Store,
    company_id: Uuid,
    name: &str,
    scope: &str,
    definition_id: Option<Uuid>,
) -> Uuid {
    let (owner_user_id, definition) = match scope {
        "user" => (
            Some("user-1".to_owned()),
            definition_id.map(|id| id.to_string()),
        ),
        _ => (None, None),
    };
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
            owner_user_id,
            user_secret_definition_id: definition,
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

async fn make_definition(store: &Store, company_id: Uuid, key: &str) -> Uuid {
    store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id,
            key: key.to_owned(),
            name: key.to_owned(),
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

/// Seed the 0054 parent application row for one
/// seeded connection (application_id = connection id,
/// mirroring the 0054 backfill shape).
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

async fn seed_connection(
    store: &Store,
    company_id: Uuid,
    credential_refs: &Value,
    credential_secret_refs: &Value,
) -> Uuid {
    let id = Uuid::new_v4();
    seed_application(store, company_id, id).await;
    let prefix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, \
         uid, transport, credential_refs, \
         credential_secret_refs, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'rest_api', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(id.to_string())
    .bind(format!("Tool connection {prefix}"))
    .bind(format!("legacy/tool-connection-{prefix}"))
    .bind(credential_refs.to_string())
    .bind(credential_secret_refs.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

async fn update_connection_refs(
    store: &Store,
    connection_id: Uuid,
    credential_refs: &Value,
    credential_secret_refs: &Value,
) {
    sqlx::query(
        "UPDATE tool_connections SET credential_refs = ?, \
         credential_secret_refs = ? WHERE id = ?",
    )
    .bind(credential_refs.to_string())
    .bind(credential_secret_refs.to_string())
    .bind(connection_id.to_string())
    .execute(store.pool())
    .await
    .expect("update connection refs");
}

async fn company_binding_count(store: &Store, company_id: Uuid, connection_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_secret_bindings \
         WHERE company_id = ? AND target_type = 'tool_connection' AND target_id = ?",
    )
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("company binding count")
}

async fn declaration_count(store: &Store, company_id: Uuid, connection_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM user_secret_declarations \
         WHERE company_id = ? AND target_type = 'tool_connection' AND target_id = ?",
    )
    .bind(company_id.to_string())
    .bind(connection_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("declaration count")
}

fn grant_ref(secret_id: Uuid, config_path: &str) -> SecretRef {
    SecretRef {
        secret_id,
        config_path: config_path.to_owned(),
        version_selector: Some("9".to_owned()),
        required: Some(false),
        label: None,
        projection_class: None,
        projection_allowlist_key: None,
    }
}

#[test]
fn migration_0052_roundtrip_defaults_and_ledger() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest");
        // Phase 42: 0056 is now the latest ledger row
        // (0052 round-trip below unchanged).
        assert_eq!(latest, "0056_skill_import_budgets");

        let company_id = make_company(&store, "P32M").await;
        let id = Uuid::new_v4();
        seed_application(&store, company_id, id).await;
        let prefix = &id.to_string()[..8];
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, \
             name, uid, transport, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'rest_api', ?, ?)",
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
        .expect("insert with defaults");
        let (refs, secret_refs): (String, String) = sqlx::query_as(
            "SELECT credential_refs, credential_secret_refs \
             FROM tool_connections WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("read defaults");
        assert_eq!(refs, "[]");
        assert_eq!(secret_refs, "[]");

        // Round-trip explicit JSON.
        update_connection_refs(
            &store,
            id,
            &json!([{"name": "api_key", "secretId": Uuid::new_v4().to_string()}]),
            &json!([{"secretId": Uuid::new_v4().to_string(), "configPath": "env.X"}]),
        )
        .await;
        let (refs, secret_refs): (String, String) = sqlx::query_as(
            "SELECT credential_refs, credential_secret_refs \
             FROM tool_connections WHERE id = ?",
        )
        .bind(id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("read explicit");
        assert!(refs.contains("api_key"), "{refs}");
        assert!(secret_refs.contains("env.X"), "{secret_refs}");
    });
}

#[test]
fn apply_happy_both_arms_normalization_and_dedup() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32A").await;
        let secret_a = make_secret(&store, company_id, "api_key", "company", None).await;
        let secret_b = make_secret(&store, company_id, "grant_key", "company", None).await;
        let definition_id = make_definition(&store, company_id, "token").await;
        let user_secret =
            make_secret(&store, company_id, "token", "user", Some(definition_id)).await;

        let connection_id = seed_connection(
            &store,
            company_id,
            &json!([
                {"name": "api_key", "secretId": secret_a.to_string()},
                {"name": "headers.X-Api-Key", "secretId": secret_a.to_string()},
            ]),
            &json!([
                {"secretId": user_secret.to_string(), "configPath": "credentials.token",
                 "required": false, "label": "Token", "versionSelector": "3",
                 "keyScope": "ignored", "expiresAt": "ignored"},
                {"secretId": user_secret.to_string(), "configPath": "credentials.token",
                 "label": "Last"},
            ]),
        )
        .await;

        let normalized = store
            .apply_connection_credential_bindings(
                company_id,
                connection_id,
                &[grant_ref(secret_b, "env.GRANT_KEY")],
            )
            .await
            .expect("apply");
        // 2 credential refs + 1 deduped user ref + 1 grant.
        assert_eq!(normalized.as_array().expect("array").len(), 4);

        // Company bindings: credential-ref config paths
        // (bare name prefixed, headers.* kept), grant
        // ref with versionSelector dropped ⇒ 'latest'.
        let rows: Vec<(String, String, i64, String)> = sqlx::query_as(
            "SELECT secret_id, config_path, required, version_selector \
             FROM company_secret_bindings \
             WHERE company_id = ? AND target_type = 'tool_connection' \
             AND target_id = ? ORDER BY config_path ASC",
        )
        .bind(company_id.to_string())
        .bind(connection_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("company bindings");
        assert_eq!(
            rows,
            vec![
                (
                    secret_a.to_string(),
                    "credentials.api_key".to_owned(),
                    1,
                    "latest".to_owned()
                ),
                (
                    secret_b.to_string(),
                    "env.GRANT_KEY".to_owned(),
                    0,
                    "latest".to_owned()
                ),
                (
                    secret_a.to_string(),
                    "headers.X-Api-Key".to_owned(),
                    1,
                    "latest".to_owned()
                ),
            ]
        );

        // Declaration: last-wins label, required back
        // to ?? true, envKey == configPath.
        let decls: Vec<(String, String, String, i64, Option<String>, String)> = sqlx::query_as(
            "SELECT user_secret_definition_id, config_path, env_key, \
                 required, label, version_selector \
                 FROM user_secret_declarations \
                 WHERE company_id = ? AND target_type = 'tool_connection' \
                 AND target_id = ?",
        )
        .bind(company_id.to_string())
        .bind(connection_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("declarations");
        assert_eq!(
            decls,
            vec![(
                definition_id.to_string(),
                "credentials.token".to_owned(),
                "credentials.token".to_owned(),
                1,
                Some("Last".to_owned()),
                "latest".to_owned(),
            )]
        );
    });
}

#[test]
fn apply_replace_all_netting_on_reapply() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32B").await;
        let secret_a = make_secret(&store, company_id, "api_key", "company", None).await;
        let secret_b = make_secret(&store, company_id, "other_key", "company", None).await;
        let definition_id = make_definition(&store, company_id, "token").await;
        let user_secret =
            make_secret(&store, company_id, "token", "user", Some(definition_id)).await;
        let connection_id = seed_connection(
            &store,
            company_id,
            &json!([{"name": "api_key", "secretId": secret_a.to_string()}]),
            &json!([{"secretId": user_secret.to_string(), "configPath": "credentials.token"}]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("first apply");
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            1
        );

        // Re-apply with a swapped row: old rows netted out.
        update_connection_refs(
            &store,
            connection_id,
            &json!([{"name": "other", "secretId": secret_b.to_string()}]),
            &json!([]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("second apply");
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            0
        );
        let path: String = sqlx::query_scalar(
            "SELECT config_path FROM company_secret_bindings \
             WHERE company_id = ? AND target_id = ?",
        )
        .bind(company_id.to_string())
        .bind(connection_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("surviving path");
        assert_eq!(path, "credentials.other");

        // Empty row clears both arms.
        update_connection_refs(&store, connection_id, &json!([]), &json!([])).await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("clearing apply");
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            0
        );
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            0
        );
    });
}

#[test]
fn apply_deleted_definition_rolls_back_both_arms() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32C").await;
        let secret_a = make_secret(&store, company_id, "api_key", "company", None).await;
        let definition_id = make_definition(&store, company_id, "token").await;
        let user_secret =
            make_secret(&store, company_id, "token", "user", Some(definition_id)).await;
        let connection_id = seed_connection(
            &store,
            company_id,
            &json!([{"name": "api_key", "secretId": secret_a.to_string()}]),
            &json!([{"secretId": user_secret.to_string(), "configPath": "credentials.token"}]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("good apply");
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            1
        );

        // Soft-delete the definition: it still resolves
        // in the map (no deleted filter), enters the
        // declaration list, and the declarations sync
        // raises NotFound ⇒ whole-tx rollback.
        sqlx::query("UPDATE user_secret_definitions SET deleted_at = ? WHERE id = ?")
            .bind(STAMP)
            .bind(definition_id.to_string())
            .execute(store.pool())
            .await
            .expect("soft-delete definition");
        let err = store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect_err("deleted definition must abort apply");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
        // Both arms rolled back: prior rows intact.
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            1
        );
    });
}

#[test]
fn apply_company_isolation_and_cross_company_secret_rollback() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P32D").await;
        let company_b = make_company(&store, "P32E").await;
        let secret_a = make_secret(&store, company_a, "api_key", "company", None).await;
        let secret_b = make_secret(&store, company_b, "api_key", "company", None).await;
        let connection_id = seed_connection(
            &store,
            company_a,
            &json!([{"name": "api_key", "secretId": secret_a.to_string()}]),
            &json!([]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_a, connection_id, &[])
            .await
            .expect("apply in A");
        assert_eq!(
            company_binding_count(&store, company_a, connection_id).await,
            1
        );

        // Unknown / cross-company connection id ⇒ NotFound.
        let err = store
            .apply_connection_credential_bindings(company_b, connection_id, &[])
            .await
            .expect_err("cross-company connection refused");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
        let err = store
            .apply_connection_credential_bindings(company_a, Uuid::new_v4(), &[])
            .await
            .expect_err("unknown connection refused");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );

        // Cross-company secret in the row ⇒ company arm
        // NotFound ⇒ rollback; A's prior binding intact.
        update_connection_refs(
            &store,
            connection_id,
            &json!([]),
            &json!([{"secretId": secret_b.to_string(), "configPath": "credentials.api_key"}]),
        )
        .await;
        let err = store
            .apply_connection_credential_bindings(company_a, connection_id, &[])
            .await
            .expect_err("cross-company secret refused");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_a, connection_id).await,
            1
        );
        assert_eq!(
            company_binding_count(&store, company_b, connection_id).await,
            0
        );
    });
}

#[test]
fn apply_missing_definition_dropped_missing_secret_notfound() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32F").await;
        let secret_a = make_secret(&store, company_id, "api_key", "company", None).await;
        // User secret pointing at a definition that
        // does not exist: dropped entirely (parity).
        let orphan_user =
            make_secret(&store, company_id, "orphan", "user", Some(Uuid::new_v4())).await;
        let connection_id = seed_connection(
            &store,
            company_id,
            &json!([]),
            &json!([
                {"secretId": orphan_user.to_string(), "configPath": "credentials.x"},
                {"secretId": secret_a.to_string(), "configPath": "credentials.api_key"},
            ]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("apply with dropped user ref");
        assert_eq!(
            declaration_count(&store, company_id, connection_id).await,
            0
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );

        // A secret id with no company_secrets row at
        // all classifies company-side, then NotFound
        // ⇒ rollback; prior binding intact.
        update_connection_refs(
            &store,
            connection_id,
            &json!([]),
            &json!([{"secretId": Uuid::new_v4().to_string(), "configPath": "credentials.y"}]),
        )
        .await;
        let err = store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect_err("missing secret refused");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
    });
}

#[test]
fn apply_malformed_and_blank_refs_rollback() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32G").await;
        let secret_a = make_secret(&store, company_id, "api_key", "company", None).await;
        let connection_id = seed_connection(
            &store,
            company_id,
            &json!([{"name": "api_key", "secretId": secret_a.to_string()}]),
            &json!([]),
        )
        .await;
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect("good apply");
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );

        // Malformed JSON in credential_refs.
        sqlx::query("UPDATE tool_connections SET credential_refs = 'not-json{' WHERE id = ?")
            .bind(connection_id.to_string())
            .execute(store.pool())
            .await
            .expect("break json");
        let err = store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect_err("malformed JSON refused");
        assert!(
            matches!(err, StoreError::InvalidJson(_, _)),
            "expected InvalidJson, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );

        // Credential ref missing `name`.
        update_connection_refs(
            &store,
            connection_id,
            &json!([{"secretId": secret_a.to_string()}]),
            &json!([]),
        )
        .await;
        let err = store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect_err("missing name refused");
        assert!(
            matches!(err, StoreError::InvalidData(_, _)),
            "expected InvalidData, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );

        // Secret ref missing `configPath`.
        update_connection_refs(
            &store,
            connection_id,
            &json!([]),
            &json!([{"secretId": secret_a.to_string()}]),
        )
        .await;
        let err = store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .expect_err("missing configPath refused");
        assert!(
            matches!(err, StoreError::InvalidData(_, _)),
            "expected InvalidData, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );

        // Blank grant config_path ⇒ pre-tx InvalidData.
        let err = store
            .apply_connection_credential_bindings(
                company_id,
                connection_id,
                &[grant_ref(secret_a, "  ")],
            )
            .await
            .expect_err("blank grant path refused");
        assert!(
            matches!(err, StoreError::InvalidData(_, _)),
            "expected InvalidData, got {err:?}"
        );
        assert_eq!(
            company_binding_count(&store, company_id, connection_id).await,
            1
        );
    });
}

// -- S3 helpers ---------------------------------------------------------

/// Publish-fixture source via the DL-B Insert op
/// (Phase 42 migration note: link-only reuse-or-create
/// assertions become claim \u2192 publish fixture \u2192 link).
/// Empty candidates: the source row + stamp land with
/// no skill entries.
async fn publish_source_fixture(
    store: &Store,
    company_id: Uuid,
    repository_url: &str,
    tracking_ref: &str,
    access_scope: &str,
) -> Uuid {
    let source_id = Uuid::new_v4();
    let full_name = repository_url
        .strip_prefix("https://github.com/")
        .unwrap_or("owner/repo")
        .to_owned();
    store
        .publish_skill_source_scan(
            company_id,
            PublishSkillSourceScanInput {
                target: PublishSourceTarget::Insert(NewSkillSourceForPublish {
                    id: source_id,
                    // Per-repo id: the identity partial unique
                    // (company, repository_id, tracking_ref)
                    // must not collide across fixture sources.
                    repository_id: Some(format!("id-{full_name}")),
                    repository_url: repository_url.to_owned(),
                    full_name: full_name.clone(),
                    package_mode: "repository".to_owned(),
                    tracking_ref: tracking_ref.to_owned(),
                    connection_id: Some("fake-connection-1".to_owned()),
                    access_scope: access_scope.to_owned(),
                    import_new_skills: true,
                    refresh_user_id: Some("board-user-1".to_owned()),
                    refresh_agent_id: None,
                    refresh_local_trusted: true,
                    refresh_grant_id: Some("fake-grant-1".to_owned()),
                }),
                stamp: PublishSourceStamp {
                    repository_id: format!("id-{full_name}"),
                    repository_url: repository_url.to_owned(),
                    full_name,
                    package_mode: "repository".to_owned(),
                    repository_package_json: None,
                    tracking_ref: tracking_ref.to_owned(),
                    excluded_folders_json: "[]".to_owned(),
                    commit_sha: "0123456789abcdef0123456789abcdef01234567".to_owned(),
                    tree_sha: Some("fedcba9876543210fedcba9876543210fedcba98".to_owned()),
                    repository_package_invalid: None,
                    connection_id: None,
                    refresh_grant_id: None,
                },
                candidates: Vec::new(),
                selected_paths: Vec::new(),
                actor: PublishActor::System,
                audit_actor_type: "user".to_owned(),
                audit_actor_id: "board-user-1".to_owned(),
                warning_count_pre_dedup: 0,
            },
        )
        .await
        .expect("publish fixture source");
    source_id
}

/// Claim pending bindings at the fixed Phase 42 stamps.
async fn claim_pending(
    store: &Store,
    company_id: Uuid,
    budget: usize,
) -> Vec<ClaimedSkillSourceBinding> {
    store
        .claim_pending_skill_source_bindings(company_id, budget, NOW42, LEASE_EXP42)
        .await
        .expect("claim pending")
}

/// Publish a fixture for this claim and link it.
async fn publish_and_link(
    store: &Store,
    company_id: Uuid,
    claimed: &ClaimedSkillSourceBinding,
    access_scope: &str,
) -> Uuid {
    let source_id = publish_source_fixture(
        store,
        company_id,
        &claimed.auth.repository_url,
        claimed.auth.tracking_ref.as_deref().unwrap_or("HEAD"),
        access_scope,
    )
    .await;
    let linked = store
        .link_claimed_skill_source_binding(
            company_id,
            claimed.auth.binding_id,
            &claimed.lease_token,
            source_id,
        )
        .await
        .expect("link claimed");
    assert!(linked, "fixture link must land");
    source_id
}

/// Allow-all adopt authorize closure (Phase 34 E34-18
/// mechanical signature update): every adopt authorized.
fn allow_adopt() -> impl FnMut(&AdoptProjectAuth) -> Result<(), String> {
    |_| Ok(())
}

fn board_setup() -> ProjectSkillSourceSetup {
    ProjectSkillSourceSetup {
        refresh_user_id: Some("board-user-1".to_owned()),
        refresh_agent_id: None,
        refresh_local_trusted: true,
        connection_id: Some("fake-connection-1".to_owned()),
        refresh_grant_id: Some("fake-grant-1".to_owned()),
    }
}

async fn seed_workspace(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    name: &str,
    repo_url: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, repo_url, repo_ref, default_ref, created_at, \
         updated_at) VALUES (?, ?, ?, ?, 'local_path', ?, NULL, NULL, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(name)
    .bind(repo_url)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

async fn seed_skill(
    store: &Store,
    company_id: Uuid,
    key: &str,
    source_type: &str,
    source_locator: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skills (id, company_id, key, slug, name, \
         source_type, source_locator, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(key)
    .bind(key)
    .bind(key)
    .bind(source_type)
    .bind(source_locator)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed skill");
    id
}

type BindingSnapshot = (
    Option<String>,
    String,
    i64,
    Option<String>,
    Option<String>,
    i64,
    Option<String>,
    Option<String>,
);

async fn binding_snapshot(store: &Store, binding_id: Uuid) -> BindingSnapshot {
    sqlx::query_as(
        "SELECT source_id, status, active, last_error, next_sync_at, \
         failure_count, lease_token, repository_url \
         FROM project_skill_sources WHERE id = ?",
    )
    .bind(binding_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("binding snapshot")
}

async fn source_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_sources WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("source count")
}

async fn skill_stamp(store: &Store, skill_id: Uuid) -> (Option<String>, String) {
    sqlx::query_as("SELECT access_source_id, updated_at FROM company_skills WHERE id = ?")
        .bind(skill_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("skill stamp")
}

#[allow(clippy::too_many_arguments)]
async fn seed_binding_raw(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    workspace_id: Option<Uuid>,
    repository_url: Option<&str>,
    tracking_ref: Option<&str>,
    active: i64,
    last_error: Option<&str>,
    next_sync_at: Option<&str>,
    lease_expires_at: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    let lease_token: Option<&str> = lease_expires_at.map(|_| "fake-lease");
    sqlx::query(
        "INSERT INTO project_skill_sources (id, company_id, project_id, \
         workspace_id, source_id, repository_url, tracking_ref, active, \
         status, next_sync_at, lease_token, lease_expires_at, last_error, \
         created_at) VALUES (?, ?, ?, ?, NULL, ?, ?, ?, 'pending', \
         ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(workspace_id.map(|w| w.to_string()))
    .bind(repository_url)
    .bind(tracking_ref)
    .bind(active)
    .bind(next_sync_at)
    .bind(lease_token)
    .bind(lease_expires_at)
    .bind(last_error)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed binding");
    id
}

/// Adopted GitHub binding plus a matching github skill;
/// returns (company, project, binding, skill).
async fn setup_adopted(
    store: &Store,
    prefix: &str,
    repo_url: &str,
    locator: &str,
) -> (Uuid, Uuid, Uuid, Uuid) {
    let company_id = make_company(store, prefix).await;
    let project = store
        .create_project(company_id, None, "Proj", None)
        .await
        .expect("project");
    let workspace_id = seed_workspace(store, company_id, project.id, "WS", Some(repo_url)).await;
    let binding_id = store
        .adopt_project_skill_source(
            company_id,
            workspace_id,
            &board_setup(),
            &AuthorizationInputs::default(),
            &mut allow_adopt(),
        )
        .await
        .expect("adopt");
    // Adopt stamps next_sync_at with the wall clock; the
    // Phase 42 claim helper uses fixed stamps, so make
    // the adopted row due at PAST (landed op used the
    // wall clock for its own selection stamp).
    sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
        .bind(PAST)
        .bind(binding_id.to_string())
        .execute(store.pool())
        .await
        .expect("mark adopted binding due");
    let skill_id = seed_skill(store, company_id, "repo-skill", "github", locator).await;
    (company_id, project.id, binding_id, skill_id)
}

#[test]
fn claim_link_happy_publishes_source_and_stamps() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (company_id, _project_id, binding_id, skill_id) = setup_adopted(
            &store,
            "P32H",
            "https://github.com/Owner/Repo",
            "https://github.com/owner/repo",
        )
        .await;
        // Neighbours the stamp must NOT touch: other
        // locator, and right locator but wrong type.
        let other_locator = seed_skill(
            &store,
            company_id,
            "other-skill",
            "github",
            "https://github.com/owner/x",
        )
        .await;
        let local_skill = seed_skill(
            &store,
            company_id,
            "local-skill",
            "local_path",
            "https://github.com/owner/repo",
        )
        .await;

        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;

        let snap = binding_snapshot(&store, binding_id).await;
        let source_id_raw = snap.0.clone().expect("linked source");
        assert_eq!(snap.1, "ready");
        assert_eq!(snap.2, 1);
        assert_eq!(snap.3, None);
        assert_eq!(snap.5, 0);
        assert_eq!(snap.6, None);

        // Published fixture source carries the DL-B pin
        // (revision 1 stamp; budget stamp stays NULL —
        // publish does not stamp the automatic bucket).
        type SourceRow = (
            String,
            String,
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            i64,
            i64,
            i64,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        );
        let source: SourceRow = sqlx::query_as(
            "SELECT access_scope, package_mode, full_name, tracking_ref, \
             repository_url, connection_id, refresh_user_id, \
             refresh_local_trusted, import_new_skills, revision, \
             created_at, automatic_budget_at, repository_id, \
             last_scan_commit, last_error, next_sync_at \
             FROM company_skill_sources WHERE id = ?",
        )
        .bind(&source_id_raw)
        .fetch_one(store.pool())
        .await
        .expect("source row");
        assert_eq!(source.0, "projects");
        assert_eq!(source.1, "repository");
        assert_eq!(source.2, "owner/repo");
        assert_eq!(source.3, "HEAD");
        assert_eq!(source.4, "https://github.com/owner/repo");
        assert_eq!(source.5.as_deref(), Some("fake-connection-1"));
        assert_eq!(source.6.as_deref(), Some("board-user-1"));
        assert_eq!(source.7, 1);
        assert_eq!(source.8, 1);
        assert_eq!(source.9, 1);
        assert_eq!(source.11, None);
        assert_eq!(source.12.as_deref(), Some("id-owner/repo"));
        assert_eq!(
            source.13.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(source.14, None);
        assert!(
            source.15 > source.10,
            "next_sync_at {} must be after created_at {}",
            source.15,
            source.10
        );

        // Exact-match stamp only.
        assert_eq!(
            skill_stamp(&store, skill_id).await.0.as_deref(),
            Some(source_id_raw.as_str())
        );
        assert_eq!(skill_stamp(&store, other_locator).await.0, None);
        assert_eq!(skill_stamp(&store, local_skill).await.0, None);
        assert_eq!(source_count(&store, company_id).await, 1);
    });
}

#[test]
fn claim_link_rerun_claims_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (company_id, _project_id, _binding_id, skill_id) = setup_adopted(
            &store,
            "P32I",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo",
        )
        .await;
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        let before = skill_stamp(&store, skill_id).await;
        assert_eq!(claim_pending(&store, company_id, 10).await.len(), 0);
        assert_eq!(skill_stamp(&store, skill_id).await, before);
        assert_eq!(source_count(&store, company_id).await, 1);
    });
}

#[test]
fn claim_link_reuses_company_source_without_stamp() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32J").await;
        let existing_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, access_scope, \
             repository_url, tracking_ref, created_at) \
             VALUES (?, ?, 'company', 'https://github.com/owner/repo', 'HEAD', ?)",
        )
        .bind(existing_id.to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed existing source");
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS",
            Some("https://github.com/owner/repo"),
        )
        .await;
        let binding_id = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("adopt");
        // Adopt stamps wall-clock next_sync_at; make due
        // at PAST for the fixed-stamp claim helper.
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("mark adopted binding due");
        let skill_id = seed_skill(
            &store,
            company_id,
            "repo-skill",
            "github",
            "https://github.com/owner/repo",
        )
        .await;
        // A skill carrying a pre-existing stamp (to
        // some other projects source): the E33-5 guard
        // must preserve it untouched on company reuse.
        let preserved_id = seed_skill(
            &store,
            company_id,
            "preserved-skill",
            "github",
            "https://github.com/owner/repo",
        )
        .await;
        let preset_stamp = Uuid::new_v4();
        sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
            .bind(preset_stamp.to_string())
            .bind(preserved_id.to_string())
            .execute(store.pool())
            .await
            .expect("preset stamp");
        let preserved_before = skill_stamp(&store, preserved_id).await;

        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].auth.binding_id, binding_id);
        assert!(
            store
                .link_claimed_skill_source_binding(
                    company_id,
                    binding_id,
                    &claimed[0].lease_token,
                    existing_id,
                )
                .await
                .expect("link reused source")
        );
        let snap = binding_snapshot(&store, binding_id).await;
        assert_eq!(snap.0.as_deref(), Some(existing_id.to_string().as_str()));
        assert_eq!(snap.1, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
        // Reuse path stamps nothing on the source row
        // itself (package_mode stays the 0051 default).
        let mode: String =
            sqlx::query_scalar("SELECT package_mode FROM company_skill_sources WHERE id = ?")
                .bind(existing_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("mode");
        assert_eq!(mode, "skills");
        // E33-5 (LOW-1): a reused company-scope source
        // links WITHOUT stamping — the unstamped skill
        // stays NULL and the pre-stamped skill keeps
        // its prior stamp byte-identical.
        assert_eq!(skill_stamp(&store, skill_id).await.0, None);
        assert_eq!(skill_stamp(&store, preserved_id).await, preserved_before);
        assert_eq!(
            preserved_before.0.as_deref(),
            Some(preset_stamp.to_string().as_str())
        );
    });
}

#[test]
fn claim_company_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (company_a, _p, binding_id, _s) = setup_adopted(
            &store,
            "P32K",
            "https://github.com/owner/repo",
            "https://github.com/owner/repo",
        )
        .await;
        let company_b = make_company(&store, "P32L").await;
        assert_eq!(claim_pending(&store, company_b, 10).await.len(), 0);
        let snap = binding_snapshot(&store, binding_id).await;
        assert_eq!(snap.0, None);
        assert_eq!(snap.1, "pending");
        assert_eq!(source_count(&store, company_a).await, 0);
        let claimed = claim_pending(&store, company_a, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_a, &claimed[0], "projects").await;
    });
}

#[test]
fn claim_non_github_stays_pending_byte_identical() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32M").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let gitlab_ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "GL",
            Some("https://gitlab.com/owner/repo"),
        )
        .await;
        let gitlab_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            Some(gitlab_ws),
            Some("https://gitlab.com/owner/repo"),
            Some("main"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let null_url_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            None,
            None,
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let gitlab_before = binding_snapshot(&store, gitlab_id).await;
        let null_before = binding_snapshot(&store, null_url_id).await;

        // A GitHub binding in the same company still
        // processes (E32-4a inverted fixture).
        let ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "GH",
            Some("https://github.com/owner/repo"),
        )
        .await;
        store
            .adopt_project_skill_source(
                company_id,
                ws,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("adopt github");
        // Adopt stamps wall-clock next_sync_at; make the
        // adopted row due at PAST for the claim helper
        // (seeded neighbours already sit at PAST: no-op).
        sqlx::query(
            "UPDATE project_skill_sources SET next_sync_at = ? \
             WHERE company_id = ? AND source_id IS NULL",
        )
        .bind(PAST)
        .bind(company_id.to_string())
        .execute(store.pool())
        .await
        .expect("mark adopted binding due");
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1, "only the GitHub binding claimed");
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        assert_eq!(binding_snapshot(&store, gitlab_id).await, gitlab_before);
        assert_eq!(binding_snapshot(&store, null_url_id).await, null_before);
        assert_eq!(gitlab_before.0, None);
        assert_eq!(gitlab_before.1, "pending");
    });
}

#[test]
fn claim_admits_capacity_waiting_binding() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32N").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS",
            Some("https://github.com/owner/waitrepo"),
        )
        .await;
        let waiting_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            Some(ws),
            Some("https://github.com/owner/waitrepo"),
            Some("HEAD"),
            0,
            Some(WAIT),
            None,
            None,
        )
        .await;
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        let snap = binding_snapshot(&store, waiting_id).await;
        assert_eq!(snap.1, "ready");
        assert_eq!(snap.2, 1);
        assert_eq!(snap.3, None);
        assert!(snap.0.is_some(), "admitted binding linked a source");
        let full_name: String =
            sqlx::query_scalar("SELECT full_name FROM company_skill_sources WHERE id = ?")
                .bind(snap.0.clone().expect("source id"))
                .fetch_one(store.pool())
                .await
                .expect("full_name");
        assert_eq!(full_name, "owner/waitrepo");
    });
}

#[test]
fn claim_company_cap_blocks_admit() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32O").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        // 100 active source-less rows (not due) fill
        // the company cap, so the waiting row is NOT
        // admitted.
        for _ in 0..100 {
            seed_binding_raw(
                &store,
                company_id,
                project.id,
                None,
                None,
                None,
                1,
                None,
                Some(FUTURE),
                None,
            )
            .await;
        }
        let ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS",
            Some("https://github.com/owner/waitrepo"),
        )
        .await;
        let waiting_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            Some(ws),
            Some("https://github.com/owner/waitrepo"),
            Some("HEAD"),
            0,
            Some(WAIT),
            None,
            None,
        )
        .await;
        let before = binding_snapshot(&store, waiting_id).await;
        assert_eq!(claim_pending(&store, company_id, 10).await.len(), 0);
        assert_eq!(binding_snapshot(&store, waiting_id).await, before);
        assert_eq!(before.2, 0);
        assert_eq!(before.3.as_deref(), Some(WAIT));
        assert_eq!(source_count(&store, company_id).await, 0);
    });
}

#[test]
fn claim_skips_leased_and_future_claims_null_and_expired() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P32P").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let leased_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/leased"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            Some(FUTURE),
        )
        .await;
        let future_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/future"),
            Some("HEAD"),
            1,
            None,
            Some(FUTURE),
            None,
        )
        .await;
        let null_next_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/nullnext"),
            Some("HEAD"),
            1,
            None,
            None,
            None,
        )
        .await;
        let expired_lease_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/expired"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            Some(PAST),
        )
        .await;

        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 2);
        for claim in &claimed {
            publish_and_link(&store, company_id, claim, "projects").await;
        }
        assert_eq!(binding_snapshot(&store, leased_id).await.0, None);
        assert_eq!(binding_snapshot(&store, leased_id).await.1, "pending");
        assert_eq!(binding_snapshot(&store, future_id).await.0, None);
        let null_snap = binding_snapshot(&store, null_next_id).await;
        assert!(null_snap.0.is_some(), "NULL next_sync_at admitted");
        assert_eq!(null_snap.1, "ready");
        let expired_snap = binding_snapshot(&store, expired_lease_id).await;
        assert!(expired_snap.0.is_some(), "expired lease processed");
        assert_eq!(expired_snap.6, None, "lease cleared on link");
        assert_eq!(source_count(&store, company_id).await, 2);
    });
}

// -- Phase 33 W hardening -------------------------------------------------

#[test]
fn claim_link_reuses_projects_source_and_stamps() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33A").await;
        let existing_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, access_scope, \
             repository_url, tracking_ref, created_at) \
             VALUES (?, ?, 'projects', 'https://github.com/owner/repo', 'HEAD', ?)",
        )
        .bind(existing_id.to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed existing source");
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS",
            Some("https://github.com/owner/repo"),
        )
        .await;
        let binding_id = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("adopt");
        // Adopt stamps wall-clock next_sync_at; make due
        // at PAST for the fixed-stamp claim helper.
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("mark adopted binding due");
        let skill_id = seed_skill(
            &store,
            company_id,
            "repo-skill",
            "github",
            "https://github.com/owner/repo",
        )
        .await;

        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].auth.binding_id, binding_id);
        assert!(
            store
                .link_claimed_skill_source_binding(
                    company_id,
                    binding_id,
                    &claimed[0].lease_token,
                    existing_id,
                )
                .await
                .expect("link reused source")
        );
        let snap = binding_snapshot(&store, binding_id).await;
        assert_eq!(snap.0.as_deref(), Some(existing_id.to_string().as_str()));
        assert_eq!(snap.1, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
        // E33-5: a reused projects-scope source DOES
        // stamp (exact-match locator).
        assert_eq!(
            skill_stamp(&store, skill_id).await.0.as_deref(),
            Some(existing_id.to_string().as_str())
        );
    });
}

#[test]
fn claim_poison_binding_isolated_from_good_binding() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33B").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let denied_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/denied"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let good_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/good"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let good_skill = seed_skill(
            &store,
            company_id,
            "good-skill",
            "github",
            "https://github.com/owner/good",
        )
        .await;

        // Phase 42 isolation: claim both rows, stamp the
        // denied row's error, link the good row — the
        // poison binding stalls nothing in the sweep.
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 2);
        let denied_claim = claimed
            .iter()
            .find(|c| c.auth.binding_id == denied_id)
            .expect("denied claimed");
        assert!(
            store
                .write_claimed_skill_source_binding_error(
                    company_id,
                    denied_id,
                    &denied_claim.lease_token,
                    "fake denial",
                    NEXT42,
                )
                .await
                .expect("stamp denied")
        );
        let good_claim = claimed
            .iter()
            .find(|c| c.auth.binding_id == good_id)
            .expect("good claimed");
        publish_and_link(&store, company_id, good_claim, "projects").await;
        let denied = binding_snapshot(&store, denied_id).await;
        assert_eq!(denied.0, None);
        assert_eq!(denied.1, "error");
        assert_eq!(denied.3.as_deref(), Some("fake denial"));
        assert_eq!(denied.5, 1);
        assert!(
            denied.4.as_deref().is_some_and(|next| next > PAST),
            "denied row parked in the future, got {:?}",
            denied.4
        );
        let good = binding_snapshot(&store, good_id).await;
        assert_eq!(good.1, "ready");
        assert_eq!(good.3, None);
        assert_eq!(good.5, 0);
        let good_source = good.0.clone().expect("good source linked");
        assert_eq!(
            skill_stamp(&store, good_skill).await.0.as_deref(),
            Some(good_source.as_str())
        );
        assert_eq!(source_count(&store, company_id).await, 1);

        // Second sweep (allow-all): the good binding is
        // done, the denied row is parked (not due) —
        // later bindings are not stalled by the poison.
        assert_eq!(claim_pending(&store, company_id, 10).await.len(), 0);
        assert_eq!(binding_snapshot(&store, denied_id).await, denied);
        assert_eq!(source_count(&store, company_id).await, 1);
    });
}

#[test]
fn claim_all_then_error_stamps_all_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33C").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let first_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/first"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let second_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/second"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 2);
        for claim in &claimed {
            assert!(
                store
                    .write_claimed_skill_source_binding_error(
                        company_id,
                        claim.auth.binding_id,
                        &claim.lease_token,
                        "fake denial",
                        NEXT42,
                    )
                    .await
                    .expect("stamp denial")
            );
        }
        assert_eq!(source_count(&store, company_id).await, 0);
        for binding_id in [first_id, second_id] {
            let snap = binding_snapshot(&store, binding_id).await;
            assert_eq!(snap.0, None);
            assert_eq!(snap.1, "error");
            assert_eq!(snap.3.as_deref(), Some("fake denial"));
            assert_eq!(snap.5, 1);
            assert!(snap.4.as_deref().is_some_and(|next| next > PAST));
        }
    });
}

#[test]
fn claim_budget_one_claims_exactly_one() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33D").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        // Distinct due times pin the selection order:
        // earliest next_sync_at first.
        let first_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/first"),
            Some("HEAD"),
            1,
            None,
            Some("2000-01-01T00:00:00.000Z"),
            None,
        )
        .await;
        let second_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/second"),
            Some("HEAD"),
            1,
            None,
            Some("2000-01-02T00:00:00.000Z"),
            None,
        )
        .await;
        let third_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/third"),
            Some("HEAD"),
            1,
            None,
            Some("2000-01-03T00:00:00.000Z"),
            None,
        )
        .await;
        let second_before = binding_snapshot(&store, second_id).await;
        let third_before = binding_snapshot(&store, third_id).await;

        let claimed = claim_pending(&store, company_id, 1).await;
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].auth.binding_id, first_id);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        let first = binding_snapshot(&store, first_id).await;
        assert_eq!(first.1, "ready");
        assert!(first.0.is_some(), "first binding linked");
        // E33-4 budget: the other two are byte-identical.
        assert_eq!(binding_snapshot(&store, second_id).await, second_before);
        assert_eq!(binding_snapshot(&store, third_id).await, third_before);
        assert_eq!(second_before.1, "pending");
        assert_eq!(source_count(&store, company_id).await, 1);
    });
}

#[test]
fn claim_budget_zero_admits_without_claiming() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33E").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "WS",
            Some("https://github.com/owner/waitrepo"),
        )
        .await;
        let waiting_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            Some(ws),
            Some("https://github.com/owner/waitrepo"),
            Some("HEAD"),
            0,
            Some(WAIT),
            None,
            None,
        )
        .await;

        // E33-4: budget == 0 runs the admit pre-step
        // only and links 0.
        assert_eq!(claim_pending(&store, company_id, 0).await.len(), 0);
        let snap = binding_snapshot(&store, waiting_id).await;
        assert_eq!(snap.0, None);
        assert_eq!(snap.1, "pending");
        assert_eq!(snap.2, 1, "admitted by the budget-0 sweep");
        assert_eq!(snap.3, None, "capacity-wait marker cleared by admit");
        assert_eq!(source_count(&store, company_id).await, 0);

        // A funded sweep then links the admitted row.
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        assert_eq!(binding_snapshot(&store, waiting_id).await.1, "ready");
    });
}

#[test]
fn claim_admit_skips_nongithub_waiting_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33F").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        // 99 active source-less rows (not due) leave
        // exactly one company-cap slot (E33-9).
        for _ in 0..99 {
            seed_binding_raw(
                &store,
                company_id,
                project.id,
                None,
                None,
                None,
                1,
                None,
                Some(FUTURE),
                None,
            )
            .await;
        }
        // The waiting rows live under a SECOND project:
        // the 99 fillers saturate the first project's
        // per-project cap (20), which must not mask the
        // company-cap accounting under test.
        let waiting_project = store
            .create_project(company_id, None, "Proj2", None)
            .await
            .expect("waiting project");
        let poison_ws = seed_workspace(
            &store,
            company_id,
            waiting_project.id,
            "GL",
            Some("https://gitlab.com/owner/repo"),
        )
        .await;
        let poison_id = seed_binding_raw(
            &store,
            company_id,
            waiting_project.id,
            Some(poison_ws),
            Some("https://gitlab.com/owner/repo"),
            Some("main"),
            0,
            Some(WAIT),
            None,
            None,
        )
        .await;
        let gh_ws = seed_workspace(
            &store,
            company_id,
            waiting_project.id,
            "GH",
            Some("https://github.com/owner/waitrepo"),
        )
        .await;
        let gh_waiting_id = seed_binding_raw(
            &store,
            company_id,
            waiting_project.id,
            Some(gh_ws),
            Some("https://github.com/owner/waitrepo"),
            Some("HEAD"),
            0,
            Some(WAIT),
            None,
            None,
        )
        .await;
        let poison_before = binding_snapshot(&store, poison_id).await;

        // E33-9 (LOW-2): the non-GitHub waiting row is
        // skipped WITHOUT consuming the cap slot, so the
        // waiting GitHub row admits (slot 100) and
        // processes; the poison row is byte-identical.
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        assert_eq!(binding_snapshot(&store, poison_id).await, poison_before);
        assert_eq!(poison_before.2, 0);
        assert_eq!(poison_before.3.as_deref(), Some(WAIT));
        let gh_snap = binding_snapshot(&store, gh_waiting_id).await;
        assert_eq!(gh_snap.1, "ready");
        assert!(gh_snap.0.is_some(), "admitted GitHub binding linked");
        assert_eq!(source_count(&store, company_id).await, 1);
    });
}

#[test]
fn claim_errored_binding_reselects_when_due() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33G").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");
        let binding_id = seed_binding_raw(
            &store,
            company_id,
            project.id,
            None,
            Some("https://github.com/owner/retry"),
            Some("HEAD"),
            1,
            None,
            Some(PAST),
            None,
        )
        .await;
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        assert!(
            store
                .write_claimed_skill_source_binding_error(
                    company_id,
                    binding_id,
                    &claimed[0].lease_token,
                    "fake denial",
                    NEXT42,
                )
                .await
                .expect("stamp denial")
        );
        let errored = binding_snapshot(&store, binding_id).await;
        assert_eq!(errored.1, "error");
        assert_eq!(errored.5, 1);

        // Immediate re-sweep: the denial parked
        // next_sync_at in the future, so the row is
        // not re-selected.
        assert_eq!(claim_pending(&store, company_id, 10).await.len(), 0);
        assert_eq!(binding_snapshot(&store, binding_id).await, errored);

        // Due again: the retry links and the link
        // resets failure_count/last_error (E32-4b).
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .expect("mark due");
        let claimed = claim_pending(&store, company_id, 10).await;
        assert_eq!(claimed.len(), 1);
        publish_and_link(&store, company_id, &claimed[0], "projects").await;
        let retried = binding_snapshot(&store, binding_id).await;
        assert_eq!(retried.1, "ready");
        assert_eq!(retried.3, None);
        assert_eq!(retried.5, 0);
        assert!(retried.0.is_some(), "retried binding linked");
    });
}

// -- Phase 33 C store reads ------------------------------------------------

/// Raw connection seed with verbatim ref TEXT and
/// explicit timestamps (E33-10 read tests; the store
/// never parses the refs, so malformed TEXT is a
/// legitimate seed here).
async fn seed_connection_raw(
    store: &Store,
    company_id: Uuid,
    credential_refs: &str,
    credential_secret_refs: &str,
    created_at: &str,
    updated_at: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    seed_application(store, company_id, id).await;
    let prefix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, \
         uid, transport, credential_refs, credential_secret_refs, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'rest_api', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(id.to_string())
    .bind(format!("Tool connection {prefix}"))
    .bind(format!("legacy/tool-connection-{prefix}"))
    .bind(credential_refs)
    .bind(credential_secret_refs)
    .bind(created_at)
    .bind(updated_at)
    .execute(store.pool())
    .await
    .expect("seed connection raw");
    id
}

#[test]
fn tool_connections_list_get_by_id_and_count() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P33H").await;
        let company_b = make_company(&store, "P33I").await;

        // Empty company reads: [] / 0 / None (E33-10).
        assert!(
            store
                .list_tool_connections(company_a)
                .await
                .expect("empty list")
                .is_empty()
        );
        assert_eq!(
            store
                .count_tool_connections(company_a)
                .await
                .expect("empty count"),
            0
        );
        assert!(
            store
                .get_tool_connection_by_id(Uuid::new_v4())
                .await
                .expect("miss")
                .is_none()
        );

        // Seeded out of chronological order: list order
        // is created_at ASC, id ASC regardless.
        let later_id = seed_connection_raw(
            &store,
            company_a,
            r#"[{"name":"apiKey","secretId":"fake-secret-2"}]"#,
            "[]",
            "2026-12-09T00:00:02.000Z",
            "2026-12-09T00:00:03.000Z",
        )
        .await;
        let earlier_id = seed_connection_raw(
            &store,
            company_a,
            r#"[{"name":"token","secretId":"fake-secret-1"}]"#,
            r#"[{"configPath":"credentials.token","secretId":"fake-secret-9"}]"#,
            "2026-12-09T00:00:01.000Z",
            "2026-12-09T00:00:01.000Z",
        )
        .await;
        let other_company_id = seed_connection_raw(
            &store,
            company_b,
            "[]",
            "[]",
            "2026-12-09T00:00:01.000Z",
            "2026-12-09T00:00:01.000Z",
        )
        .await;

        let list_a = store
            .list_tool_connections(company_a)
            .await
            .expect("list A");
        assert_eq!(list_a.len(), 2);
        assert_eq!(list_a[0].id, earlier_id);
        assert_eq!(list_a[1].id, later_id);
        assert_eq!(list_a[0].company_id, company_a);
        assert_eq!(
            list_a[0].credential_refs,
            r#"[{"name":"token","secretId":"fake-secret-1"}]"#
        );
        assert_eq!(
            list_a[0].credential_secret_refs,
            r#"[{"configPath":"credentials.token","secretId":"fake-secret-9"}]"#
        );
        assert_eq!(list_a[0].created_at, "2026-12-09T00:00:01.000Z");
        assert_eq!(list_a[0].updated_at, "2026-12-09T00:00:01.000Z");
        assert_eq!(list_a[1].created_at, "2026-12-09T00:00:02.000Z");

        // Company isolation + count matches list length.
        let list_b = store
            .list_tool_connections(company_b)
            .await
            .expect("list B");
        assert_eq!(list_b.len(), 1);
        assert_eq!(list_b[0].id, other_company_id);
        assert_eq!(
            store
                .count_tool_connections(company_a)
                .await
                .expect("count A"),
            list_a.len() as i64
        );
        assert_eq!(
            store
                .count_tool_connections(company_b)
                .await
                .expect("count B"),
            list_b.len() as i64
        );

        // get_by_id hit carries the row company (the
        // route gate resolves from it, E33-11).
        let hit = store
            .get_tool_connection_by_id(earlier_id)
            .await
            .expect("get hit")
            .expect("row present");
        assert_eq!(hit.company_id, company_a);
        assert_eq!(hit.id, earlier_id);
    });
}

#[test]
fn tool_connections_malformed_json_reads_back_raw() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P33J").await;
        let id = seed_connection_raw(&store, company_id, "not-json", "{broken", STAMP, STAMP).await;

        // E33-10: the store never parses; malformed
        // stored JSON reads back verbatim (the route
        // layer owns the [] fallback, E33-12).
        let row = store
            .get_tool_connection_by_id(id)
            .await
            .expect("get malformed")
            .expect("row present");
        assert_eq!(row.credential_refs, "not-json");
        assert_eq!(row.credential_secret_refs, "{broken");
        let list = store
            .list_tool_connections(company_id)
            .await
            .expect("list malformed");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].credential_refs, "not-json");
    });
}
