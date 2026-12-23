//! Phase 37 DL-A DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase37-contract.md` section 7
//! SCHEMA cases 1-4, migration 0055 E37-13/E37-14/E37-15):
//! fresh DB reaches 0055 + PRAGMA shape (entries cols,
//! 5 new version cols, 3 entries FKs, indexes, old
//! created-idx gone); CHECK + UNIQUE + partial-unique
//! rejects (removed/NULL exemptions); entries ops
//! (upsert insert -> conflict-update with
//! skill_id/selection preserved when None and
//! overwritten when Some, list path order +
//! cross-company/source isolation, source cascade,
//! skill-delete SET NULL); versions widening (legacy
//! insert paths round-trip the 5 new keys as null,
//! `set_skill_version_package` stamps + reads back,
//! wrong company => `NotFound`); parser `full_name`
//! (E37-12).
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Fake fixtures only.

use std::future::Future;

use paperclip_db::{NewSkillSourceEntry, Store, StoreError, parse_github_skill_repository_url};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

/// Raw `company_skill_sources` seed with the 0055
/// partial-unique columns explicit.
async fn try_seed_source(
    store: &Store,
    company_id: Uuid,
    repository_id: Option<&str>,
    repository_url: Option<&str>,
    tracking_ref: Option<&str>,
    removed_at: Option<&str>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources \
         (id, company_id, access_scope, repository_id, repository_url, \
          tracking_ref, removed_at, created_at) \
         VALUES (?, ?, 'company', ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(repository_id)
    .bind(repository_url)
    .bind(tracking_ref)
    .bind(removed_at)
    .bind(STAMP)
    .execute(store.pool())
    .await?;
    Ok(id)
}

async fn seed_source(store: &Store, company_id: Uuid) -> Uuid {
    try_seed_source(store, company_id, None, None, None, None)
        .await
        .expect("seed source")
}

/// Managed skill via the legacy 12-col version INSERT
/// path; returns `(skill_id, current_version_id)`.
async fn managed_skill(store: &Store, company_id: Uuid, slug: &str) -> (Uuid, Uuid) {
    let key = format!("company/{company_id}/{slug}");
    let skill = store
        .create_company_skill_managed(
            company_id,
            &json!({
                "key": key, "slug": slug, "name": slug, "markdown": "# Skill\n",
            }),
        )
        .await
        .expect("create managed skill");
    let skill_id = Uuid::parse_str(skill["id"].as_str().expect("skill id")).expect("uuid");
    let version_id =
        Uuid::parse_str(skill["currentVersionId"].as_str().expect("version id")).expect("uuid");
    (skill_id, version_id)
}

fn new_entry(path: &str, name: &str) -> NewSkillSourceEntry {
    NewSkillSourceEntry {
        path: path.to_owned(),
        name: name.to_owned(),
        description: None,
        inspection_json: None,
        skill_id: None,
        selection: None,
        present: true,
        error: None,
    }
}

async fn index_names(store: &Store, table: &str) -> Vec<String> {
    sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = ?")
        .bind(table)
        .fetch_all(store.pool())
        .await
        .expect("index names")
}

fn uuid_str(value: &Value, key: &str) -> Uuid {
    Uuid::parse_str(value[key].as_str().expect("uuid string")).expect("uuid")
}

#[test]
fn migration_0055_reaches_latest_and_shape() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest");
        assert_eq!(latest, "0074_remote_agent_profiles");

        // Entries columns, in creation order.
        let entry_columns: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM pragma_table_info('company_skill_source_entries')",
        )
        .fetch_all(store.pool())
        .await
        .expect("pragma entries");
        assert_eq!(
            entry_columns,
            vec![
                "id",
                "company_id",
                "source_id",
                "path",
                "name",
                "description",
                "inspection_json",
                "skill_id",
                "selection",
                "present",
                "error",
            ]
        );
        for (column, expected_type) in [
            ("inspection_json", "TEXT"),
            ("present", "INTEGER"),
            ("selection", "TEXT"),
        ] {
            let column_type: String = sqlx::query_scalar(
                "SELECT type FROM pragma_table_info('company_skill_source_entries') WHERE name = ?",
            )
            .bind(column)
            .fetch_one(store.pool())
            .await
            .expect("pragma type");
            assert_eq!(column_type, expected_type, "{column} type");
        }

        // Versions carry the 5 new columns.
        let version_columns: Vec<String> =
            sqlx::query_scalar("SELECT name FROM pragma_table_info('company_skill_versions')")
                .fetch_all(store.pool())
                .await
                .expect("pragma versions");
        for expected in [
            "repository_snapshot_id",
            "repository_skill_path",
            "package_snapshot_id",
            "package_file_map",
            "migration_at",
        ] {
            assert!(version_columns.contains(&expected.to_owned()), "{expected}");
        }

        // Entries FKs: company + source CASCADE, skill SET NULL.
        for (from, on_delete) in [
            ("company_id", "CASCADE"),
            ("source_id", "CASCADE"),
            ("skill_id", "SET NULL"),
        ] {
            let fk_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM pragma_foreign_key_list('company_skill_source_entries') \
                 WHERE \"from\" = ? AND on_delete = ?",
            )
            .bind(from)
            .bind(on_delete)
            .fetch_one(store.pool())
            .await
            .expect("fk count");
            assert_eq!(fk_count, 1, "{from} FK {on_delete}");
        }

        // Indexes: entries company+skill, the 3 new
        // version indexes, both source partial uniques;
        // the old skill-created index is gone.
        let entry_indexes = index_names(&store, "company_skill_source_entries").await;
        assert!(
            entry_indexes.contains(&"company_skill_source_entries_company_skill_idx".to_owned()),
            "{entry_indexes:?}"
        );
        let version_indexes = index_names(&store, "company_skill_versions").await;
        for expected in [
            "company_skill_versions_repository_snapshot_idx",
            "company_skill_versions_package_snapshot_idx",
            "company_skill_versions_migration_idx",
            "company_skill_versions_company_skill_created_idx",
        ] {
            assert!(
                version_indexes.contains(&expected.to_owned()),
                "{expected} in {version_indexes:?}"
            );
        }
        assert!(
            !version_indexes.contains(&"company_skill_versions_skill_created_idx".to_owned()),
            "old skill_created idx must be gone: {version_indexes:?}"
        );
        let source_indexes = index_names(&store, "company_skill_sources").await;
        for expected in [
            "company_skill_sources_repository_ref_idx",
            "company_skill_sources_identity_ref_idx",
        ] {
            assert!(
                source_indexes.contains(&expected.to_owned()),
                "{expected} in {source_indexes:?}"
            );
        }

        // Parser full_name (E37-12): case-preserved
        // owner/repo post-.git-strip; repository_url
        // stays lowercased.
        let parsed =
            parse_github_skill_repository_url("https://github.com/Owner/Repo.git/tree/Main-Branch")
                .expect("parse");
        assert_eq!(parsed.full_name, "Owner/Repo");
        assert_eq!(parsed.repository_url, "https://github.com/owner/repo");
        assert_eq!(parsed.tracking_ref.as_deref(), Some("Main-Branch"));
    });
}

#[test]
fn checks_unique_and_partial_uniques_reject() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P37B").await;

        // Partial uniques (company, url, ref) and
        // (company, repository_id, ref), removed_at
        // IS NULL only.
        try_seed_source(
            &store,
            company_id,
            Some("repo-1"),
            Some("https://github.com/owner/repo"),
            Some("main"),
            None,
        )
        .await
        .expect("first row");
        let dup_url_ref = try_seed_source(
            &store,
            company_id,
            Some("repo-2"),
            Some("https://github.com/owner/repo"),
            Some("main"),
            None,
        )
        .await;
        assert!(
            dup_url_ref.is_err(),
            "duplicate (company,url,ref) must reject"
        );
        // Removed rows are exempt from both partials.
        try_seed_source(
            &store,
            company_id,
            Some("repo-1"),
            Some("https://github.com/owner/repo"),
            Some("main"),
            Some(STAMP),
        )
        .await
        .expect("removed row exempt");
        let dup_identity = try_seed_source(
            &store,
            company_id,
            Some("repo-1"),
            Some("https://github.com/other/repo"),
            Some("main"),
            None,
        )
        .await;
        assert!(
            dup_identity.is_err(),
            "duplicate (company,repo_id,ref) must reject"
        );
        // NULL repository_id is exempt from the identity
        // partial (urls differ, so the url partial is
        // not tripped either).
        try_seed_source(
            &store,
            company_id,
            None,
            Some("https://github.com/a/one"),
            Some("dev"),
            None,
        )
        .await
        .expect("first NULL repo id");
        try_seed_source(
            &store,
            company_id,
            None,
            Some("https://github.com/a/two"),
            Some("dev"),
            None,
        )
        .await
        .expect("second NULL repo id exempt");

        // Entries CHECK + UNIQUE(source_id, path) at
        // the SQL level.
        let source_id = seed_source(&store, company_id).await;
        let raw_entry = |id: Uuid, path: &str, selection: &str| {
            sqlx::query(
                "INSERT INTO company_skill_source_entries \
                 (id, company_id, source_id, path, name, selection) \
                 VALUES (?, ?, ?, ?, 'Entry', ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(source_id.to_string())
            .bind(path.to_owned())
            .bind(selection.to_owned())
            .execute(store.pool())
        };
        raw_entry(Uuid::new_v4(), "alpha/SKILL.md", "new")
            .await
            .expect("valid entry");
        let dup_path = raw_entry(Uuid::new_v4(), "alpha/SKILL.md", "new").await;
        assert!(dup_path.is_err(), "duplicate (source_id,path) must reject");
        let bogus_selection = raw_entry(Uuid::new_v4(), "beta/SKILL.md", "bogus").await;
        assert!(
            bogus_selection.is_err(),
            "bogus selection CHECK must reject"
        );
    });
}

#[test]
fn entries_upsert_list_and_cascades() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P37C").await;
        let other_company = make_company(&store, "P37D").await;
        let source_a = seed_source(&store, company_id).await;
        let source_b = seed_source(&store, company_id).await;
        let other_source = seed_source(&store, other_company).await;
        let (skill_one, _) = managed_skill(&store, company_id, "skill-one").await;
        let (skill_two, _) = managed_skill(&store, company_id, "skill-two").await;

        // Insert with defaults: selection 'new',
        // skillId null, inspection parsed on read.
        let mut zeta = new_entry("zeta/SKILL.md", "Zeta");
        zeta.description = Some("Zeta desc".to_owned());
        zeta.inspection_json = Some(r#"{"warnings":[],"references":[]}"#.to_owned());
        let zeta_row = store
            .upsert_skill_source_entry(company_id, source_a, &zeta)
            .await
            .expect("insert zeta");
        assert_eq!(zeta_row["path"], json!("zeta/SKILL.md"));
        assert_eq!(zeta_row["name"], json!("Zeta"));
        assert_eq!(zeta_row["description"], json!("Zeta desc"));
        assert_eq!(
            zeta_row["inspection"],
            json!({"warnings": [], "references": []})
        );
        assert_eq!(zeta_row["companyId"], json!(company_id.to_string()));
        assert_eq!(zeta_row["sourceId"], json!(source_a.to_string()));
        assert!(zeta_row["skillId"].is_null());
        assert_eq!(zeta_row["selection"], json!("new"));
        assert_eq!(zeta_row["present"], json!(true));
        assert!(zeta_row["error"].is_null());

        // Insert with skill + selection.
        let mut alpha = new_entry("alpha/SKILL.md", "Alpha");
        alpha.skill_id = Some(skill_one);
        alpha.selection = Some("selected".to_owned());
        let alpha_row = store
            .upsert_skill_source_entry(company_id, source_a, &alpha)
            .await
            .expect("insert alpha");
        assert_eq!(alpha_row["skillId"], json!(skill_one.to_string()));
        assert_eq!(alpha_row["selection"], json!("selected"));

        // Same path under a sibling source is a
        // distinct row (unique key is per-source).
        store
            .upsert_skill_source_entry(company_id, source_b, &alpha)
            .await
            .expect("insert alpha under source_b");

        // List: path order, source-scoped,
        // cross-company reads empty.
        let listed = store
            .list_skill_source_entries(company_id, source_a)
            .await
            .expect("list");
        let paths: Vec<&str> = listed
            .iter()
            .map(|row| row["path"].as_str().expect("path"))
            .collect();
        assert_eq!(paths, vec!["alpha/SKILL.md", "zeta/SKILL.md"]);
        assert!(
            store
                .list_skill_source_entries(other_company, source_a)
                .await
                .expect("cross-company list")
                .is_empty()
        );
        assert!(
            store
                .list_skill_source_entries(company_id, other_source)
                .await
                .expect("other company source list")
                .is_empty()
        );

        // Conflict-update: always-fields overwrite,
        // None skill_id/selection preserve.
        let mut alpha_update = new_entry("alpha/SKILL.md", "Alpha Two");
        alpha_update.present = false;
        alpha_update.error = Some("boom".to_owned());
        let updated = store
            .upsert_skill_source_entry(company_id, source_a, &alpha_update)
            .await
            .expect("conflict update");
        assert_eq!(updated["id"], alpha_row["id"], "same row id");
        assert_eq!(updated["name"], json!("Alpha Two"));
        assert_eq!(updated["present"], json!(false));
        assert_eq!(updated["error"], json!("boom"));
        assert!(updated["description"].is_null(), "always overwrite");
        assert!(updated["inspection"].is_null(), "always overwrite");
        assert_eq!(
            updated["skillId"],
            json!(skill_one.to_string()),
            "preserved"
        );
        assert_eq!(updated["selection"], json!("selected"), "preserved");

        // Some skill_id/selection overwrite.
        let mut alpha_over = new_entry("alpha/SKILL.md", "Alpha Two");
        alpha_over.skill_id = Some(skill_two);
        alpha_over.selection = Some("excluded".to_owned());
        let overwritten = store
            .upsert_skill_source_entry(company_id, source_a, &alpha_over)
            .await
            .expect("overwrite some fields");
        assert_eq!(overwritten["skillId"], json!(skill_two.to_string()));
        assert_eq!(overwritten["selection"], json!("excluded"));

        // Bogus selection surfaces the DDL CHECK as an
        // error; cross-company source is NotFound.
        let mut bogus = new_entry("gamma/SKILL.md", "Gamma");
        bogus.selection = Some("bogus".to_owned());
        assert!(
            store
                .upsert_skill_source_entry(company_id, source_a, &bogus)
                .await
                .is_err(),
            "bogus selection must reject"
        );
        let cross = store
            .upsert_skill_source_entry(other_company, source_a, &alpha)
            .await
            .expect_err("cross-company upsert must fail");
        assert!(
            matches!(&cross, StoreError::NotFound(msg) if msg == "Skill source not found."),
            "expected verbatim NotFound, got {cross:?}"
        );

        // Source delete cascades its entries.
        let source_c = seed_source(&store, company_id).await;
        store
            .upsert_skill_source_entry(company_id, source_c, &alpha)
            .await
            .expect("insert under source_c");
        sqlx::query("DELETE FROM company_skill_sources WHERE id = ?")
            .bind(source_c.to_string())
            .execute(store.pool())
            .await
            .expect("delete source_c");
        assert!(
            store
                .list_skill_source_entries(company_id, source_c)
                .await
                .expect("list deleted source")
                .is_empty()
        );

        // Skill delete SET NULLs the entry skill_id
        // (selection untouched).
        sqlx::query("DELETE FROM company_skills WHERE id = ?")
            .bind(skill_two.to_string())
            .execute(store.pool())
            .await
            .expect("delete skill_two");
        let after_delete = store
            .list_skill_source_entries(company_id, source_a)
            .await
            .expect("list after skill delete");
        let alpha_after = &after_delete[0];
        assert_eq!(alpha_after["path"], json!("alpha/SKILL.md"));
        assert!(alpha_after["skillId"].is_null(), "SET NULL on skill delete");
        assert_eq!(alpha_after["selection"], json!("excluded"));
    });
}

#[test]
fn entries_upsert_rejects_cross_company_skill_id() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P37G").await;
        let other_company = make_company(&store, "P37H").await;
        let source_a = seed_source(&store, company_id).await;
        let (own_skill, _) = managed_skill(&store, company_id, "own-skill").await;
        let (foreign_skill, _) = managed_skill(&store, other_company, "foreign-skill").await;

        // Cross-company skill_id must reject: the FK only
        // proves the skill exists somewhere.
        let mut foreign = new_entry("alpha/SKILL.md", "Alpha");
        foreign.skill_id = Some(foreign_skill);
        let err = store
            .upsert_skill_source_entry(company_id, source_a, &foreign)
            .await
            .expect_err("cross-company skill_id must fail");
        assert!(
            matches!(&err, StoreError::NotFound(msg) if msg == "Skill not found."),
            "expected verbatim NotFound, got {err:?}"
        );
        assert!(
            store
                .list_skill_source_entries(company_id, source_a)
                .await
                .expect("list")
                .is_empty(),
            "rejected upsert writes nothing"
        );

        // Nonexistent skill_id likewise NotFound (not a raw
        // FK violation error).
        let mut bogus = new_entry("beta/SKILL.md", "Beta");
        bogus.skill_id = Some(Uuid::new_v4());
        let err = store
            .upsert_skill_source_entry(company_id, source_a, &bogus)
            .await
            .expect_err("bogus skill_id must fail");
        assert!(
            matches!(&err, StoreError::NotFound(msg) if msg == "Skill not found."),
            "expected verbatim NotFound, got {err:?}"
        );

        // Same-company skill_id still links on insert, and a
        // cross-company conflict-update rejects atomically.
        let mut own = new_entry("alpha/SKILL.md", "Alpha");
        own.skill_id = Some(own_skill);
        let row = store
            .upsert_skill_source_entry(company_id, source_a, &own)
            .await
            .expect("own skill insert");
        assert_eq!(row["skillId"], json!(own_skill.to_string()));
        let mut hijack = new_entry("alpha/SKILL.md", "Alpha Hijack");
        hijack.skill_id = Some(foreign_skill);
        let err = store
            .upsert_skill_source_entry(company_id, source_a, &hijack)
            .await
            .expect_err("cross-company update must fail");
        assert!(
            matches!(&err, StoreError::NotFound(msg) if msg == "Skill not found."),
            "expected verbatim NotFound, got {err:?}"
        );
        let listed = store
            .list_skill_source_entries(company_id, source_a)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(
            listed[0]["name"],
            json!("Alpha"),
            "rejected update writes nothing"
        );
        assert_eq!(listed[0]["skillId"], json!(own_skill.to_string()));
    });
}

#[test]
fn versions_widening_round_trip_and_scoping() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P37E").await;
        let other_company = make_company(&store, "P37F").await;
        let (skill_id, version_id) = managed_skill(&store, company_id, "wide-skill").await;

        // Legacy INSERT path (create managed skill):
        // the 5 new keys round-trip as null.
        let legacy = store
            .get_skill_version(company_id, skill_id, version_id)
            .await
            .expect("get legacy version");
        for key in [
            "repositorySnapshotId",
            "repositorySkillPath",
            "packageSnapshotId",
            "packageFileMap",
            "migrationAt",
        ] {
            assert!(legacy[key].is_null(), "{key} must be null on legacy row");
        }

        // Snapshot-op path also lands nulls, and the
        // list projection carries the widened keys.
        let stamped = store
            .create_skill_version_snapshot(company_id, skill_id, None, "user", "user-1")
            .await
            .expect("create snapshot version");
        let snapshot_version_id = uuid_str(&stamped, "id");
        for key in [
            "repositorySnapshotId",
            "repositorySkillPath",
            "packageSnapshotId",
            "packageFileMap",
            "migrationAt",
        ] {
            assert!(stamped[key].is_null(), "{key} must be null on snapshot row");
        }
        let listed = store
            .list_skill_versions(company_id, skill_id)
            .await
            .expect("list versions");
        assert_eq!(listed.len(), 2);
        assert!(listed[0]["packageSnapshotId"].is_null());
        assert!(listed[0]["migrationAt"].is_null());

        // Stamp: writes verbatim, projection reads
        // back (packageFileMap parsed from JSON text).
        let repository_snapshot_id = Uuid::new_v4();
        let package_snapshot_id = Uuid::new_v4();
        for id in [repository_snapshot_id, package_snapshot_id] {
            sqlx::query(
                "INSERT INTO company_skill_repository_snapshots \
                 (id, company_id, content_hash, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(id.to_string())
            .bind(STAMP)
            .execute(store.pool())
            .await
            .expect("snapshot");
        }
        let stamped_row = store
            .set_skill_version_package(
                company_id,
                skill_id,
                snapshot_version_id,
                Some(repository_snapshot_id),
                Some("skills/foo".to_owned()),
                Some(package_snapshot_id),
                Some(r#"[{"path":"SKILL.md","snapshotId":"snap-1"}]"#.to_owned()),
                Some(STAMP.to_owned()),
            )
            .await
            .expect("stamp package");
        assert_eq!(
            stamped_row["repositorySnapshotId"],
            json!(repository_snapshot_id.to_string())
        );
        assert_eq!(stamped_row["repositorySkillPath"], json!("skills/foo"));
        assert_eq!(
            stamped_row["packageSnapshotId"],
            json!(package_snapshot_id.to_string())
        );
        assert_eq!(
            stamped_row["packageFileMap"],
            json!([{"path": "SKILL.md", "snapshotId": "snap-1"}])
        );
        assert_eq!(stamped_row["migrationAt"], json!(STAMP));

        let read_back = store
            .get_skill_version(company_id, skill_id, snapshot_version_id)
            .await
            .expect("read back stamped version");
        assert_eq!(
            read_back["repositorySnapshotId"],
            stamped_row["repositorySnapshotId"]
        );
        assert_eq!(read_back["packageFileMap"], stamped_row["packageFileMap"]);
        assert_eq!(read_back["migrationAt"], json!(STAMP));

        // None writes NULL (full desired state).
        let cleared = store
            .set_skill_version_package(
                company_id,
                skill_id,
                snapshot_version_id,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("clear package");
        assert!(cleared["repositorySnapshotId"].is_null());
        assert!(cleared["repositorySkillPath"].is_null());
        assert!(cleared["packageSnapshotId"].is_null());
        assert!(cleared["packageFileMap"].is_null());
        assert!(cleared["migrationAt"].is_null());

        // Wrong company / wrong skill / unknown
        // version all read NotFound.
        for (wrong_company, wrong_skill, wrong_version) in [
            (other_company, skill_id, snapshot_version_id),
            (company_id, Uuid::new_v4(), snapshot_version_id),
            (company_id, skill_id, Uuid::new_v4()),
        ] {
            let err = store
                .set_skill_version_package(
                    wrong_company,
                    wrong_skill,
                    wrong_version,
                    Some(repository_snapshot_id),
                    None,
                    None,
                    None,
                    None,
                )
                .await
                .expect_err("mis-scoped stamp must fail");
            assert!(
                matches!(err, StoreError::NotFound(_)),
                "expected NotFound, got {err:?}"
            );
        }

        // Invalid stored package_file_map JSON fails
        // loud on the projection read (last step: the
        // row stays poisoned in this throwaway DB).
        let invalid = store
            .set_skill_version_package(
                company_id,
                skill_id,
                snapshot_version_id,
                None,
                None,
                None,
                Some("not-json".to_owned()),
                None,
            )
            .await
            .expect_err("invalid package_file_map must fail loud");
        assert!(
            matches!(invalid, StoreError::InvalidJson(_, _)),
            "expected InvalidJson, got {invalid:?}"
        );
    });
}
