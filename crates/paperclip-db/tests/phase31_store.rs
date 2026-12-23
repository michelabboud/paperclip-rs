//! Phase 31 S2+H3 store tests (contract
//! `docs/plans/2026-12-09-phase31-contract.md` sections
//! 12 E31-5..E31-12; migration 0051): 0051 defaults on a
//! 0050-upgraded DB + CHECK/unique-index rejections +
//! nullable-url round-trip; settings CAS (happy, stale
//! 409, live-lease 409, expired-lease ok) + audit row;
//! adopt binding-only (pending, source NULL, no source
//! row, no skill stamp), idempotent re-adopt, other-
//! binding deactivation, capacity-wait, removed-source
//! detach, activity row; list visibility (company shown,
//! projects-scope + removed hidden, full_name order,
//! gate op unchanged); project-repositories derivation
//! at store-row level; H3 direct (pending input ⇒ in-tx
//! approval, requester from input / NULL when absent,
//! non-pending/skipped ⇒ none).
//!
//! In-memory SQLite only, plus one uuid temp-file DB
//! this file creates itself (the 0050-upgrade harness).

use std::collections::BTreeMap;
use std::future::Future;

use paperclip_db::{
    AdoptProjectAuth, AuthorizationInputs, ProjectSkillSourceSetup, Store, StoreError,
    parse_github_skill_repository_url, project_skill_repository,
};
use serde_json::json;
use sqlx::Executor as _;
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

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const WAIT: &str = "Waiting for earlier repository imports to finish.";

fn board_setup() -> ProjectSkillSourceSetup {
    ProjectSkillSourceSetup {
        refresh_user_id: Some("board-user-1".to_owned()),
        refresh_agent_id: None,
        refresh_local_trusted: true,
        connection_id: None,
        refresh_grant_id: None,
    }
}

/// Allow-all adopt authorize closure (Phase 34 E34-18
/// mechanical signature update): every adopt authorized.
fn allow_adopt() -> impl FnMut(&AdoptProjectAuth) -> Result<(), String> {
    |_| Ok(())
}

async fn seed_workspace(
    store: &Store,
    company_id: Uuid,
    project_id: Uuid,
    name: &str,
    repo_url: Option<&str>,
    repo_ref: Option<&str>,
    default_ref: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO project_workspaces (id, company_id, project_id, name, \
         source_type, repo_url, repo_ref, default_ref, created_at, \
         updated_at) VALUES (?, ?, ?, ?, 'local_path', ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(project_id.to_string())
    .bind(name)
    .bind(repo_url)
    .bind(repo_ref)
    .bind(default_ref)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed workspace");
    id
}

async fn seed_source_row(
    store: &Store,
    company_id: Uuid,
    access_scope: &str,
    full_name: Option<&str>,
    removed_at: Option<&str>,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources (id, company_id, access_scope, \
         full_name, removed_at, created_at) VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(access_scope)
    .bind(full_name)
    .bind(removed_at)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed company skill source");
    id
}

#[test]
fn migration_0051_defaults_on_0050_upgraded_db_and_constraints() {
    run(async {
        sqlx::any::install_default_drivers();
        let db_path = std::env::temp_dir().join(format!(
            "paperclip-phase31-0050-upgrade-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        ));
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let pool = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("pool A");
        pool.execute("PRAGMA foreign_keys=ON").await.expect("fk on");
        let mut files: Vec<String> = std::fs::read_dir("migrations")
            .expect("migrations dir")
            .filter_map(|entry| {
                entry
                    .ok()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
            })
            .filter(|name| name.as_str() <= "0050_skill_provenance.sql")
            .collect();
        files.sort();
        assert_eq!(files.len(), 50, "{files:?}");
        pool.execute(
            "CREATE TABLE IF NOT EXISTS schema_migrations \
             (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
        )
        .await
        .expect("ledger");
        for name in &files {
            let sql = std::fs::read_to_string(format!("migrations/{name}")).expect("read");
            pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str())))
                .await
                .expect("apply migration");
            let version = name.strip_suffix(".sql").expect("stem");
            sqlx::query(
                "INSERT INTO schema_migrations (version, applied_at) \
                 VALUES (?, ?)",
            )
            .bind(version)
            .bind(STAMP)
            .execute(&pool)
            .await
            .expect("ledger row");
        }
        // 0050-shaped seeds (pre-0051 columns only).
        let company_id = Uuid::new_v4();
        let project_id = Uuid::new_v4();
        let source_id = Uuid::new_v4();
        let binding_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, created_at, \
             updated_at) VALUES (?, 'Upgrade Co', 'UC', ?, ?)",
        )
        .bind(company_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(&pool)
        .await
        .expect("seed company");
        sqlx::query(
            "INSERT INTO projects (id, company_id, name, created_at, \
             updated_at) VALUES (?, ?, 'Upgrade Proj', ?, ?)",
        )
        .bind(project_id.to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(&pool)
        .await
        .expect("seed project");
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, \
             access_scope, created_at) VALUES (?, ?, 'company', ?)",
        )
        .bind(source_id.to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .execute(&pool)
        .await
        .expect("seed 0050 source");
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, source_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(binding_id.to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(source_id.to_string())
        .bind(STAMP)
        .execute(&pool)
        .await
        .expect("seed 0050 binding");
        drop(pool);

        // Second connect applies 0051 on the 0050 DB.
        let store = Store::connect(&url).await.expect("connect upgraded");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(store.pool())
            .await
            .expect("ledger count");
        assert_eq!(count, 74);
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest");
        assert_eq!(latest, "0074_remote_agent_profiles");

        // 0051 defaults materialize on the 0050 rows.
        let detail = store
            .get_visible_company_skill_source(company_id, source_id)
            .await
            .expect("upgraded source visible");
        assert_eq!(detail.package_mode, "skills");
        assert_eq!(detail.excluded_folders, "[]");
        assert!(detail.enabled);
        assert!(detail.automatic_updates);
        assert!(!detail.import_new_skills);
        assert_eq!(detail.revision, 0);
        assert_eq!(detail.repository_url, None);
        assert_eq!(detail.full_name, None);
        assert_eq!(detail.tracking_ref, None);
        assert_eq!(detail.last_error, None);
        assert_eq!(detail.lease_token, None);
        let budget: i64 = sqlx::query_scalar(
            "SELECT automatic_budget_bytes FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("budget default");
        assert_eq!(budget, 536_870_912);

        let bindings = store
            .list_project_skill_sources(company_id)
            .await
            .expect("upgraded bindings");
        assert_eq!(bindings.len(), 1);
        let binding = &bindings[0];
        assert_eq!(binding.id, binding_id);
        assert_eq!(binding.workspace_id, None);
        assert_eq!(binding.source_id, Some(source_id));
        assert!(!binding.source_removed);
        assert!(binding.active);
        assert_eq!(binding.status, "pending");
        assert_eq!(binding.repository_url, None);
        assert_eq!(binding.last_error, None);

        // CHECK rejections (house hardening, E31-6d).
        let bad_mode = sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, \
             access_scope, package_mode, created_at) \
             VALUES (?, ?, 'company', 'bogus', ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await;
        assert!(bad_mode.is_err(), "package_mode CHECK must reject");
        let bad_status = sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, status, created_at) VALUES (?, ?, ?, 'bogus', ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await;
        assert!(bad_status.is_err(), "status CHECK must reject");

        // Unique-index rejection on (workspace, url, ref);
        // nullable-url rows coexist (NULLs distinct).
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project_id,
            "WS",
            Some("https://github.com/owner/repo"),
            None,
            None,
        )
        .await;
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, workspace_id, repository_url, tracking_ref, \
             created_at) VALUES (?, ?, ?, ?, \
             'https://github.com/owner/repo', 'main', ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(workspace_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("first triple insert");
        let duplicate = sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, workspace_id, repository_url, tracking_ref, \
             created_at) VALUES (?, ?, ?, ?, \
             'https://github.com/owner/repo', 'main', ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(workspace_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await;
        assert!(
            duplicate.is_err(),
            "workspace triple unique index must reject"
        );

        // Nullable url round-trip: set then read back.
        sqlx::query(
            "UPDATE project_skill_sources SET repository_url = ? \
             WHERE id = ?",
        )
        .bind("https://github.com/owner/renamed")
        .bind(binding_id.to_string())
        .execute(store.pool())
        .await
        .expect("set url");
        let url_back: Option<String> =
            sqlx::query_scalar("SELECT repository_url FROM project_skill_sources WHERE id = ?")
                .bind(binding_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("url read back");
        assert_eq!(
            url_back.as_deref(),
            Some("https://github.com/owner/renamed")
        );

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("db-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("db-shm"));
    });
}

#[test]
fn settings_cas_happy_stale_lease_and_audit() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31S").await;
        let source_id =
            seed_source_row(&store, company_id, "company", Some("owner/repo"), None).await;

        // Happy patch: both bools land, revision bumps.
        let updated = store
            .update_company_skill_source_settings(
                company_id,
                source_id,
                0,
                Some(false),
                Some(true),
                "user",
                "board-user-1",
            )
            .await
            .expect("settings happy");
        assert_eq!(updated.revision, 1);
        assert!(!updated.automatic_updates);
        assert!(updated.import_new_skills);

        // Neither-bool patch still CAS-bumps (upstream).
        let bumped = store
            .update_company_skill_source_settings(
                company_id,
                source_id,
                1,
                None,
                None,
                "user",
                "board-user-1",
            )
            .await
            .expect("settings neither-bool bump");
        assert_eq!(bumped.revision, 2);
        assert!(!bumped.automatic_updates);
        assert!(bumped.import_new_skills);

        // Stale revision ⇒ Conflict, message verbatim.
        let stale = store
            .update_company_skill_source_settings(
                company_id,
                source_id,
                1,
                Some(true),
                None,
                "user",
                "board-user-1",
            )
            .await;
        match stale {
            Err(StoreError::Conflict(message)) => assert_eq!(
                message,
                "This source is refreshing or changed. Reload before saving."
            ),
            other => panic!("expected Conflict, got {other:?}"),
        }

        // Live lease blocks; expired lease passes.
        sqlx::query(
            "UPDATE company_skill_sources SET lease_token = 'tok', \
             lease_expires_at = '2999-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("set live lease");
        let leased = store
            .update_company_skill_source_settings(
                company_id,
                source_id,
                2,
                Some(true),
                None,
                "user",
                "board-user-1",
            )
            .await;
        match leased {
            Err(StoreError::Conflict(message)) => assert_eq!(
                message,
                "This source is refreshing or changed. Reload before saving."
            ),
            other => panic!("expected lease Conflict, got {other:?}"),
        }
        sqlx::query(
            "UPDATE company_skill_sources \
             SET lease_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("expire lease");
        let after_lease = store
            .update_company_skill_source_settings(
                company_id,
                source_id,
                2,
                Some(true),
                None,
                "user",
                "board-user-1",
            )
            .await
            .expect("expired lease settings ok");
        assert_eq!(after_lease.revision, 3);
        assert!(after_lease.automatic_updates);

        // Audit rows: one per successful patch (3), none
        // for the two Conflicts; latest details verbatim.
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE action = 'company.skill_source_settings_updated' \
             AND entity_id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("audit count");
        assert_eq!(audit_count, 3);
        let details_text: String = sqlx::query_scalar(
            "SELECT details FROM activity_log \
             WHERE action = 'company.skill_source_settings_updated' \
             AND entity_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("audit details");
        let details: serde_json::Value =
            serde_json::from_str(&details_text).expect("audit details json");
        assert_eq!(details["connectionChanged"], json!(false));
        assert_eq!(details["automaticUpdates"], json!(true));
        assert_eq!(details["importNewSkills"], json!(true));
        let actor: (String, String) = sqlx::query_as(
            "SELECT actor_type, actor_id FROM activity_log \
             WHERE action = 'company.skill_source_settings_updated' \
             AND entity_id = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("audit actor");
        assert_eq!(actor, ("user".to_owned(), "board-user-1".to_owned()));
    });
}

#[test]
fn adopt_binding_only_idempotent_deactivates_others_and_activity() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31A").await;
        let other_company = make_company(&store, "P31B").await;
        let project = store
            .create_project(company_id, None, "Adopt Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "Main WS",
            Some("git@github.com:Owner/Repo.git"),
            Some("dev"),
            None,
        )
        .await;
        // A skill in the company: adopt must NOT stamp it.
        let skill_id = store
            .insert_company_skill(company_id, "adopt/key", "Adopt", "# Adopt")
            .await
            .expect("seed skill");
        // Stale other binding for the same workspace.
        let stale_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, workspace_id, repository_url, tracking_ref, \
             active, status, last_error, created_at) VALUES (?, ?, ?, \
             ?, 'https://github.com/owner/old', 'main', 1, 'error', \
             'boom', ?)",
        )
        .bind(stale_id.to_string())
        .bind(company_id.to_string())
        .bind(project.id.to_string())
        .bind(workspace_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed stale binding");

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
        let bindings = store
            .list_project_skill_sources(company_id)
            .await
            .expect("bindings");
        assert_eq!(bindings.len(), 2);
        let adopted = bindings
            .iter()
            .find(|row| row.id == binding_id)
            .expect("adopted binding");
        assert_eq!(adopted.project_id, project.id);
        assert_eq!(adopted.workspace_id, Some(workspace_id));
        assert_eq!(adopted.source_id, None);
        assert!(!adopted.source_removed);
        assert!(adopted.active);
        assert_eq!(adopted.status, "pending");
        assert_eq!(
            adopted.repository_url.as_deref(),
            Some("https://github.com/owner/repo")
        );
        assert_eq!(adopted.tracking_ref.as_deref(), Some("dev"));
        assert_eq!(adopted.last_error, None);
        // Setup stamped on the binding.
        let setup_row: (Option<String>, i64) = sqlx::query_as(
            "SELECT refresh_user_id, refresh_local_trusted \
             FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("setup row");
        assert_eq!(setup_row, (Some("board-user-1".to_owned()), 1));
        // Stale binding deactivated, error cleared.
        let stale = bindings
            .iter()
            .find(|row| row.id == stale_id)
            .expect("stale binding");
        assert!(!stale.active);
        assert_eq!(stale.last_error, None);
        // Binding-only: NO source row, NO skill stamp.
        let source_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_sources")
            .fetch_one(store.pool())
            .await
            .expect("source count");
        assert_eq!(source_count, 0);
        let stamp: Option<String> =
            sqlx::query_scalar("SELECT access_source_id FROM company_skills WHERE id = ?")
                .bind(skill_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("skill stamp");
        assert_eq!(stamp, None);
        // Activity row in-tx.
        let activity: (String, String, String, String) = sqlx::query_as(
            "SELECT actor_type, actor_id, entity_type, entity_id \
             FROM activity_log \
             WHERE action = 'project.skills_import_requested'",
        )
        .fetch_one(store.pool())
        .await
        .expect("adopt activity");
        assert_eq!(activity.0, "user");
        assert_eq!(activity.1, "board-user-1");
        assert_eq!(activity.2, "project");
        assert_eq!(activity.3, project.id.to_string());
        let details_text: String = sqlx::query_scalar(
            "SELECT details FROM activity_log \
             WHERE action = 'project.skills_import_requested'",
        )
        .fetch_one(store.pool())
        .await
        .expect("adopt activity details");
        let details: serde_json::Value = serde_json::from_str(&details_text).expect("details json");
        assert_eq!(details["workspaceId"], json!(workspace_id.to_string()));
        assert_eq!(details["bindingId"], json!(binding_id.to_string()));

        // Idempotent re-adopt: same binding id, still one
        // binding for the exact triple.
        let again = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("re-adopt");
        assert_eq!(again, binding_id);
        let triple_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_skill_sources \
             WHERE workspace_id = ? AND repository_url = ? \
             AND tracking_ref = ?",
        )
        .bind(workspace_id.to_string())
        .bind("https://github.com/owner/repo")
        .bind("dev")
        .fetch_one(store.pool())
        .await
        .expect("triple count");
        assert_eq!(triple_count, 1);

        // Cross-company + unparseable workspaces ⇒ 404
        // verbatim (no trailing period).
        let cross = store
            .adopt_project_skill_source(
                other_company,
                workspace_id,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await;
        match cross {
            Err(StoreError::NotFound(message)) => {
                assert_eq!(message, "Project repository not found")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
        let bad_ws = seed_workspace(
            &store,
            company_id,
            project.id,
            "Bad WS",
            Some("https://gitlab.com/owner/repo"),
            None,
            None,
        )
        .await;
        let bad = store
            .adopt_project_skill_source(
                company_id,
                bad_ws,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await;
        match bad {
            Err(StoreError::NotFound(message)) => {
                assert_eq!(message, "Project repository not found")
            }
            other => panic!("expected NotFound, got {other:?}"),
        }
    });
}

#[test]
fn adopt_capacity_wait_and_removed_source_detach() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31C").await;
        let project = store
            .create_project(company_id, None, "Cap Proj", None)
            .await
            .expect("project");
        let other_project = store
            .create_project(company_id, None, "Filler Proj", None)
            .await
            .expect("filler project");
        // 100 active source-less bindings in another
        // project: company capacity full.
        for index in 0..100 {
            sqlx::query(
                "INSERT INTO project_skill_sources (id, company_id, \
                 project_id, workspace_id, source_id, \
                 repository_url, tracking_ref, active, status, \
                 created_at) VALUES (?, ?, ?, NULL, NULL, ?, 'main', \
                 1, 'pending', ?)",
            )
            .bind(Uuid::new_v4().to_string())
            .bind(company_id.to_string())
            .bind(other_project.id.to_string())
            .bind(format!("https://github.com/filler/repo-{index}"))
            .bind(STAMP)
            .execute(store.pool())
            .await
            .expect("seed filler binding");
        }
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "Cap WS",
            Some("https://github.com/owner/repo"),
            None,
            None,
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
            .expect("adopt at capacity");
        let waiting: (i64, Option<String>, String) = sqlx::query_as(
            "SELECT active, last_error, status \
             FROM project_skill_sources WHERE id = ?",
        )
        .bind(binding_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("waiting binding");
        assert_eq!(waiting.0, 0);
        assert_eq!(waiting.1.as_deref(), Some(WAIT));
        assert_eq!(waiting.2, "pending");
    });
}

#[test]
fn adopt_removed_source_detaches_previous_binding() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31D").await;
        let project = store
            .create_project(company_id, None, "Detach Proj", None)
            .await
            .expect("project");
        let workspace_id = seed_workspace(
            &store,
            company_id,
            project.id,
            "Detach WS",
            Some("https://github.com/owner/repo"),
            Some("main"),
            None,
        )
        .await;
        let removed_source = seed_source_row(
            &store,
            company_id,
            "projects",
            Some("owner/repo"),
            Some(STAMP),
        )
        .await;
        let previous_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, \
             project_id, workspace_id, source_id, repository_url, \
             tracking_ref, active, status, created_at) VALUES (?, ?, \
             ?, ?, ?, 'https://github.com/owner/repo', 'main', 1, \
             'ready', ?)",
        )
        .bind(previous_id.to_string())
        .bind(company_id.to_string())
        .bind(project.id.to_string())
        .bind(workspace_id.to_string())
        .bind(removed_source.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed previous binding");

        let binding_id = store
            .adopt_project_skill_source(
                company_id,
                workspace_id,
                &board_setup(),
                &AuthorizationInputs::default(),
                &mut allow_adopt(),
            )
            .await
            .expect("adopt after removal");
        assert_ne!(binding_id, previous_id);
        let bindings = store
            .list_project_skill_sources(company_id)
            .await
            .expect("bindings");
        assert_eq!(bindings.len(), 2);
        let previous = bindings
            .iter()
            .find(|row| row.id == previous_id)
            .expect("detached previous");
        assert_eq!(previous.workspace_id, None);
        assert!(!previous.active);
        assert!(previous.source_removed);
        assert_eq!(previous.source_id, Some(removed_source));
        let fresh = bindings
            .iter()
            .find(|row| row.id == binding_id)
            .expect("fresh binding");
        assert_eq!(fresh.workspace_id, Some(workspace_id));
        assert_eq!(fresh.source_id, None);
        assert!(!fresh.source_removed);
        assert!(fresh.active);
        assert_eq!(fresh.status, "pending");
    });
}

#[test]
fn visible_list_hides_projects_scope_and_removed_gate_op_unchanged() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31V").await;
        let other_company = make_company(&store, "P31W").await;
        let shown_b = seed_source_row(&store, company_id, "company", Some("b/repo"), None).await;
        let shown_a = seed_source_row(&store, company_id, "company", Some("a/repo"), None).await;
        let projects_scope =
            seed_source_row(&store, company_id, "projects", Some("c/repo"), None).await;
        let removed =
            seed_source_row(&store, company_id, "company", Some("d/repo"), Some(STAMP)).await;

        let visible = store
            .list_visible_company_skill_sources(company_id)
            .await
            .expect("visible list");
        let got: Vec<Uuid> = visible.iter().map(|row| row.id).collect();
        assert_eq!(
            got,
            vec![shown_a, shown_b],
            "full_name order, hidden excluded"
        );

        for hidden in [projects_scope, removed] {
            let result = store
                .get_visible_company_skill_source(company_id, hidden)
                .await;
            match result {
                Err(StoreError::NotFound(message)) => {
                    assert_eq!(message, "Skill source not found.")
                }
                other => panic!("expected NotFound for hidden source, got {other:?}"),
            }
        }
        let cross = store
            .get_visible_company_skill_source(other_company, shown_a)
            .await;
        match cross {
            Err(StoreError::NotFound(message)) => {
                assert_eq!(message, "Skill source not found.")
            }
            other => panic!("expected cross-company NotFound, got {other:?}"),
        }

        // Phase 27 gate op unchanged: every row, id order.
        let gate = store
            .list_company_skill_sources(company_id)
            .await
            .expect("gate op");
        assert_eq!(gate.len(), 4);
        let mut expected = vec![shown_b, shown_a, projects_scope, removed];
        expected.sort();
        let gate_ids: Vec<Uuid> = gate.iter().map(|row| row.id).collect();
        assert_eq!(gate_ids, expected);
    });
}

#[test]
fn project_repositories_derivation_at_store_row_level() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P31R").await;
        let beta = store
            .create_project(company_id, None, "Beta", None)
            .await
            .expect("beta project");
        let alpha = store
            .create_project(company_id, None, "Alpha", None)
            .await
            .expect("alpha project");
        // Alpha rows sort before Beta rows (project name).
        let parsed_ref = seed_workspace(
            &store,
            company_id,
            alpha.id,
            "A parsed",
            Some("https://github.com/Owner/Repo/tree/release-1"),
            None,
            None,
        )
        .await;
        let git_at = seed_workspace(
            &store,
            company_id,
            alpha.id,
            "B git-at",
            Some("git@github.com:Owner/Repo.git"),
            Some("dev"),
            None,
        )
        .await;
        let default_wins = seed_workspace(
            &store,
            company_id,
            beta.id,
            "C default",
            Some("https://github.com/Owner/Repo/tree/parsed-ref"),
            Some("repo-ref"),
            Some("default-ref"),
        )
        .await;
        let repo_ref_wins = seed_workspace(
            &store,
            company_id,
            beta.id,
            "D repo-ref",
            Some("https://github.com/Owner/Repo/tree/parsed-ref"),
            Some("repo-ref"),
            None,
        )
        .await;
        let head_fallback = seed_workspace(
            &store,
            company_id,
            beta.id,
            "E head",
            Some("HTTPS://GITHUB.COM/Owner/Repo"),
            None,
            None,
        )
        .await;
        let invalid = seed_workspace(
            &store,
            company_id,
            beta.id,
            "F invalid",
            Some("https://gitlab.com/owner/repo"),
            None,
            None,
        )
        .await;
        let no_url = seed_workspace(&store, company_id, beta.id, "G none", None, None, None).await;

        let rows = store
            .list_project_skill_repository_workspaces(company_id)
            .await
            .expect("repository workspaces");
        let order: Vec<Uuid> = rows.iter().map(|row| row.workspace_id).collect();
        assert_eq!(
            order,
            vec![
                parsed_ref,
                git_at,
                default_wins,
                repo_ref_wins,
                head_fallback,
                invalid,
                no_url
            ],
            "project name, then workspace name"
        );
        let by_id: std::collections::HashMap<Uuid, (String, String)> = rows
            .iter()
            .map(|row| {
                (
                    row.workspace_id,
                    (row.project_name.clone(), row.project_visibility.clone()),
                )
            })
            .collect();
        assert_eq!(by_id[&parsed_ref].0, "Alpha");
        assert_eq!(by_id[&parsed_ref].1, "open");

        let derive = |id: Uuid| {
            let row = rows.iter().find(|row| row.workspace_id == id).expect("row");
            project_skill_repository(
                row.repo_url.as_deref(),
                row.default_ref.as_deref(),
                row.repo_ref.as_deref(),
            )
        };
        assert_eq!(
            derive(parsed_ref),
            Some((
                "https://github.com/owner/repo".to_owned(),
                "release-1".to_owned()
            ))
        );
        assert_eq!(
            derive(git_at),
            Some(("https://github.com/owner/repo".to_owned(), "dev".to_owned()))
        );
        assert_eq!(
            derive(default_wins),
            Some((
                "https://github.com/owner/repo".to_owned(),
                "default-ref".to_owned()
            ))
        );
        assert_eq!(
            derive(repo_ref_wins),
            Some((
                "https://github.com/owner/repo".to_owned(),
                "repo-ref".to_owned()
            ))
        );
        assert_eq!(
            derive(head_fallback),
            Some((
                "https://github.com/owner/repo".to_owned(),
                "HEAD".to_owned()
            ))
        );
        assert_eq!(derive(invalid), None, "unparseable rows skip at the route");
        assert_eq!(derive(no_url), None);

        // Direct parser pins (upstream :2-26).
        let parsed =
            parse_github_skill_repository_url("https://github.com/Owner/Repo/tree/feature/x.git/")
                .expect("nested tree ref");
        assert_eq!(parsed.repository_url, "https://github.com/owner/repo");
        assert_eq!(parsed.tracking_ref.as_deref(), Some("feature/x.git"));
        for rejected in [
            "http://github.com/owner/repo",
            "https://github.com:8443/owner/repo",
            "https://user@github.com/owner/repo",
            "https://github.com/owner/repo?plain=1",
            "https://github.com/owner/repo#frag",
            "https://github.com/owner",
            "https://github.com/../repo",
            "https://github.com/owner/repo/tree/bad..ref",
            "https://github.com/owner/repo/tree/@",
            "https://github.com/owner/repo/extra",
            "https://gitlab.com/owner/repo",
            "git@github.com:owner/repo",
        ] {
            assert!(
                parse_github_skill_repository_url(rejected).is_none(),
                "must reject: {rejected}"
            );
        }
        let default_port = parse_github_skill_repository_url("https://github.com:443/owner/repo")
            .expect("default port elided by URL parser");
        assert_eq!(default_port.repository_url, "https://github.com/owner/repo");
    });
}

#[test]
fn import_pending_approval_in_tx_requester_and_null() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "P31H").await;
        let inputs = vec![
            json!({
                "slug": "boss",
                "name": "Boss",
                "role": "ceo",
                "adapter_type": "process",
                "adapter_config": {},
            }),
            json!({
                "slug": "worker",
                "name": "Worker",
                "role": "engineer",
                "adapter_type": "process",
                "adapter_config": {},
                "pending_approval": true,
                "created_by_user_id": "board-user-9",
            }),
            json!({
                "slug": "third",
                "name": "Third",
                "role": "engineer",
                "adapter_type": "process",
                "adapter_config": {},
                "pending_approval": true,
            }),
        ];
        let out = store
            .import_apply_atomic(
                company,
                &paperclip_db::resource_visibility::ReadScope::System,
                &inputs,
                &[],
                &[],
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("import apply");
        let agents = out["agents"].as_array().expect("agents result");
        assert_eq!(agents.len(), 3);
        let worker_id = agents[1]["id"].as_str().expect("worker id").to_owned();
        let third_id = agents[2]["id"].as_str().expect("third id").to_owned();

        // In-tx approvals: pending creates only, requester
        // from input (NULL when absent), HireAgent payload.
        let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
            "SELECT type, requested_by_user_id, payload FROM approvals \
             WHERE company_id = ? ORDER BY payload ASC",
        )
        .bind(company.to_string())
        .fetch_all(store.pool())
        .await
        .expect("approvals");
        assert_eq!(rows.len(), 2, "non-pending boss gets none: {rows:?}");
        for (approval_type, _, _) in &rows {
            assert_eq!(approval_type, "hire_agent");
        }
        let by_agent: std::collections::HashMap<String, Option<String>> = rows
            .iter()
            .map(|(_, requester, payload)| {
                let value: serde_json::Value = serde_json::from_str(payload).expect("payload json");
                (
                    value["agentId"].as_str().expect("agentId").to_owned(),
                    requester.clone(),
                )
            })
            .collect();
        assert_eq!(
            by_agent.get(&worker_id).cloned().flatten(),
            Some("board-user-9".to_owned())
        );
        assert_eq!(by_agent.get(&third_id).cloned().flatten(), None);

        // Skipped agents never approve: re-import "boss"
        // with skip + pending ⇒ no new approval row.
        let skip_inputs = vec![json!({
            "slug": "boss",
            "name": "Boss",
            "role": "ceo",
            "adapter_type": "process",
            "adapter_config": {},
            "collision_strategy": "skip",
            "pending_approval": true,
            "created_by_user_id": "board-user-9",
        })];
        let skipped = store
            .import_agents_atomic(company, &skip_inputs, &BTreeMap::new())
            .await
            .expect("skip import");
        assert_eq!(skipped[0]["action"], "skipped");
        let count_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM approvals WHERE company_id = ?")
                .bind(company.to_string())
                .fetch_one(store.pool())
                .await
                .expect("approval count after skip");
        assert_eq!(count_after, 2);
    });
}
