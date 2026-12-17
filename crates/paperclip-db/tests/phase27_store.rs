//! Phase 27 P1 store tests (contract
//! `docs/plans/2026-12-09-phase27-contract.md` sections
//! 3.2/5 + section 12 E27-5/E27-6; migration 0050):
//! `company_skills.access_source_id` +
//! `company_skill_sources` + `project_skill_sources`,
//! the two read ops (`list_restricted_company_skills`,
//! `list_company_skill_sources`), company isolation, and
//! the `accessSourceId` projection (null-on-legacy,
//! populated once seeded). No producers ship (E27-3):
//! rows are seeded with raw SQL on `store.pool()`.
//!
//! In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself.

use std::future::Future;

use paperclip_db::Store;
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

const STAMP: &str = "2026-12-09T00:00:00.000Z";

async fn seed_source(store: &Store, company_id: Uuid, access_scope: Option<&str>) -> Uuid {
    let id = Uuid::new_v4();
    match access_scope {
        Some(scope) => {
            sqlx::query(
                "INSERT INTO company_skill_sources (id, company_id, access_scope, created_at) \
                 VALUES (?, ?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(scope)
            .bind(STAMP)
            .execute(store.pool())
            .await
            .expect("seed company skill source");
        }
        None => {
            // Omit `access_scope` entirely: exercises the
            // DDL DEFAULT 'company'.
            sqlx::query(
                "INSERT INTO company_skill_sources (id, company_id, created_at) \
                 VALUES (?, ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(STAMP)
            .execute(store.pool())
            .await
            .expect("seed company skill source (default scope)");
        }
    }
    id
}

async fn seed_restricted(
    store: &Store,
    company_id: Uuid,
    key: &str,
    access_source_id: Uuid,
    source_type: Option<&str>,
    source_locator: Option<&str>,
) -> Uuid {
    let skill_id = store
        .insert_company_skill(company_id, key, "Seeded", "# Seeded")
        .await
        .expect("seed skill");
    sqlx::query(
        "UPDATE company_skills \
         SET access_source_id = ?, source_type = ?, source_locator = ? WHERE id = ?",
    )
    .bind(access_source_id.to_string())
    .bind(source_type)
    .bind(source_locator)
    .bind(skill_id.to_string())
    .execute(store.pool())
    .await
    .expect("stamp provenance on seeded skill");
    skill_id
}

#[test]
fn migration_0050_ledger_and_tables_roundtrip() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(store.pool())
            .await
            .expect("migration count");
        assert_eq!(count, 60);
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store.pool())
        .await
        .expect("latest migration");
        assert_eq!(latest, "0060_repair_skill_source_labels");

        let company_id = make_company(&store, "P27A").await;
        let project = store
            .create_project(company_id, None, "Proj", None)
            .await
            .expect("project");

        // Source row with the DDL-default scope.
        let source_id = seed_source(&store, company_id, None).await;
        let scope: String =
            sqlx::query_scalar("SELECT access_scope FROM company_skill_sources WHERE id = ?")
                .bind(source_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("source scope");
        assert_eq!(scope, "company");

        // project_skill_sources round-trip (FK targets are
        // real rows; FK enforcement is on).
        let link_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources \
             (id, company_id, project_id, source_id, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(link_id.to_string())
        .bind(company_id.to_string())
        .bind(project.id.to_string())
        .bind(source_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed project skill source");
        let read_back: String =
            sqlx::query_scalar("SELECT source_id FROM project_skill_sources WHERE id = ?")
                .bind(link_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("project skill source row");
        assert_eq!(read_back, source_id.to_string());
    });
}

#[test]
fn restricted_scan_filters_null_rows_and_orders_by_id() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P27B").await;
        let source_id = seed_source(&store, company_id, Some("company")).await;

        let first = seed_restricted(
            &store,
            company_id,
            "restricted/one",
            source_id,
            Some("local_path"),
            Some("/tmp/one"),
        )
        .await;
        let second =
            seed_restricted(&store, company_id, "restricted/two", source_id, None, None).await;
        // Legacy row: access_source_id stays NULL, so the
        // scan must exclude it.
        store
            .insert_company_skill(company_id, "legacy/key", "Legacy", "# Legacy")
            .await
            .expect("legacy skill");

        let rows = store
            .list_restricted_company_skills(company_id)
            .await
            .expect("restricted scan");
        let mut expected_ids = vec![first, second];
        expected_ids.sort();
        let got_ids: Vec<Uuid> = rows.iter().map(|row| row.id).collect();
        assert_eq!(got_ids, expected_ids, "only restricted rows, id order");

        let one = rows
            .iter()
            .find(|row| row.id == first)
            .expect("first restricted row");
        assert_eq!(one.key, "restricted/one");
        assert_eq!(one.slug, "restricted/one");
        assert_eq!(one.source_type.as_deref(), Some("local_path"));
        assert_eq!(one.source_locator.as_deref(), Some("/tmp/one"));
        assert_eq!(one.access_source_id, source_id.to_string());

        let two = rows
            .iter()
            .find(|row| row.id == second)
            .expect("second restricted row");
        assert_eq!(two.source_type, None);
        assert_eq!(two.source_locator, None);
        assert_eq!(two.access_source_id, source_id.to_string());
    });
}

#[test]
fn source_scope_lookup_orders_by_id_and_handles_empty_company() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P27C").await;
        let empty_id = make_company(&store, "P27D").await;

        let company_scope = seed_source(&store, company_id, Some("company")).await;
        let project_scope = seed_source(&store, company_id, Some("projects")).await;

        let rows = store
            .list_company_skill_sources(company_id)
            .await
            .expect("source lookup");
        let mut expected = vec![(company_scope, "company"), (project_scope, "projects")];
        expected.sort_by_key(|(id, _)| *id);
        let got: Vec<(Uuid, &str)> = rows
            .iter()
            .map(|row| (row.id, row.access_scope.as_str()))
            .collect();
        assert_eq!(got, expected);

        let empty = store
            .list_company_skill_sources(empty_id)
            .await
            .expect("empty source lookup");
        assert!(empty.is_empty(), "company without sources reads empty");
        let empty_restricted = store
            .list_restricted_company_skills(empty_id)
            .await
            .expect("empty restricted scan");
        assert!(
            empty_restricted.is_empty(),
            "company without restricted skills scans empty"
        );
    });
}

#[test]
fn provenance_reads_are_company_isolated() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P27E").await;
        let company_b = make_company(&store, "P27F").await;

        let source_a = seed_source(&store, company_a, Some("company")).await;
        let source_b = seed_source(&store, company_b, Some("projects")).await;
        let skill_a = seed_restricted(
            &store,
            company_a,
            "shared/key",
            source_a,
            Some("catalog"),
            Some("/tmp/a"),
        )
        .await;
        let skill_b = seed_restricted(
            &store,
            company_b,
            "shared/key",
            source_b,
            Some("local_path"),
            Some("/tmp/b"),
        )
        .await;

        let restricted_a = store
            .list_restricted_company_skills(company_a)
            .await
            .expect("restricted a");
        assert_eq!(restricted_a.len(), 1);
        assert_eq!(restricted_a[0].id, skill_a);
        assert_eq!(restricted_a[0].access_source_id, source_a.to_string());

        let restricted_b = store
            .list_restricted_company_skills(company_b)
            .await
            .expect("restricted b");
        assert_eq!(restricted_b.len(), 1);
        assert_eq!(restricted_b[0].id, skill_b);
        assert_eq!(restricted_b[0].access_source_id, source_b.to_string());

        let sources_a = store
            .list_company_skill_sources(company_a)
            .await
            .expect("sources a");
        assert_eq!(sources_a.len(), 1);
        assert_eq!(sources_a[0].id, source_a);
        assert_eq!(sources_a[0].access_scope, "company");

        let sources_b = store
            .list_company_skill_sources(company_b)
            .await
            .expect("sources b");
        assert_eq!(sources_b.len(), 1);
        assert_eq!(sources_b[0].id, source_b);
        assert_eq!(sources_b[0].access_scope, "projects");
    });
}

#[test]
fn projection_access_source_id_null_on_legacy_and_populated_when_seeded() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P27G").await;
        let source_id = seed_source(&store, company_id, Some("company")).await;

        // Legacy insert: NULL column projects as null on
        // every company_skill_from read path.
        let skill_id = store
            .insert_company_skill(company_id, "legacy/key", "Legacy", "# Legacy")
            .await
            .expect("legacy skill");
        let legacy = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("legacy row");
        assert_eq!(legacy["accessSourceId"], json!(null));
        let listed = store
            .list_company_skills(company_id, None)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["accessSourceId"], json!(null));
        let by_ref = store
            .get_company_skill_by_ref(company_id, "legacy/key")
            .await
            .expect("by ref")
            .expect("row by ref");
        assert_eq!(by_ref["accessSourceId"], json!(null));

        // Import-upsert feeder projects null too (no
        // producer writes the column).
        let imported = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha",
                "Alpha",
                None,
                "local_path",
                Some("/tmp/alpha"),
                None,
                "# Alpha",
                None,
            )
            .await
            .expect("import legacy skill");
        assert_eq!(imported["accessSourceId"], json!(null));

        // Seed provenance on the legacy row (raw SQL; no
        // producer op exists, E27-3).
        sqlx::query("UPDATE company_skills SET access_source_id = ? WHERE id = ?")
            .bind(source_id.to_string())
            .bind(skill_id.to_string())
            .execute(store.pool())
            .await
            .expect("stamp access_source_id");

        let populated = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("populated row");
        assert_eq!(populated["accessSourceId"], json!(source_id.to_string()));
        let listed = store
            .list_company_skills(company_id, None)
            .await
            .expect("list after stamp");
        let stamped = listed
            .iter()
            .find(|row| row["id"] == json!(skill_id.to_string()))
            .expect("stamped row in list");
        assert_eq!(stamped["accessSourceId"], json!(source_id.to_string()));
        let by_ref = store
            .get_company_skill_by_ref(company_id, &skill_id.to_string())
            .await
            .expect("by ref after stamp")
            .expect("row by ref after stamp");
        assert_eq!(by_ref["accessSourceId"], json!(source_id.to_string()));
    });
}

#[test]
fn rename_noop_and_delete_guarded_project_seeded_access_source_id() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P27H").await;
        let source_id = seed_source(&store, company_id, Some("company")).await;
        let skill_id = seed_restricted(
            &store,
            company_id,
            "restricted/rename",
            source_id,
            Some("local_path"),
            Some("/tmp/rename"),
        )
        .await;
        // Shape the row so a same-name/same-slug rename is
        // the documented no-op (key already in
        // `company/<id>/<slug>` form).
        sqlx::query("UPDATE company_skills SET key = ?, slug = ?, name = ? WHERE id = ?")
            .bind(format!("company/{company_id}/rename"))
            .bind("rename")
            .bind("Seeded")
            .bind(skill_id.to_string())
            .execute(store.pool())
            .await
            .expect("shape rename row");

        // Rename no-op feeder (`company_skill_from` on the
        // in-tx row) must carry the widened column.
        let renamed = store
            .rename_company_skill(company_id, skill_id, "Seeded", Some("rename"), None)
            .await
            .expect("rename no-op");
        assert_eq!(
            renamed["skill"]["accessSourceId"],
            json!(source_id.to_string())
        );
        assert_eq!(renamed["reassignments"], json!([]));

        // Guarded delete returns the widened pre-delete
        // projection, then the row is gone.
        let pre_delete = store
            .delete_company_skill_guarded(company_id, skill_id)
            .await
            .expect("guarded delete");
        assert_eq!(pre_delete["accessSourceId"], json!(source_id.to_string()));
        assert!(
            store.get_company_skill(company_id, skill_id).await.is_err(),
            "deleted skill must not read back"
        );
    });
}
