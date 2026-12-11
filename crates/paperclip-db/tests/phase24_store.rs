//! Phase 24 S1 store tests (contract
//! `docs/plans/2026-12-09-phase24-contract.md` §5/§12-S;
//! migration 0048): `import_legacy_company_skill` upsert
//! insert + update-by-key (id/created_at preserved), company
//! isolation, 0048 columns round-trip through the widened
//! `company_skill_from` projection, and legacy NULL rows
//! projecting the three source keys as null.
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself.

use std::future::Future;

use paperclip_db::{Store, StoreError};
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

#[test]
fn upsert_insert_then_update_preserves_id_and_created_at() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P24A").await;

        let inserted = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha",
                "Alpha",
                Some("first"),
                "local_path",
                Some("/tmp/alpha"),
                Some(r#"{"skillKey":"local/deadbeef00/alpha","sourceKind":"local_path"}"#),
                "# Alpha v1",
                None,
            )
            .await
            .expect("insert");
        assert_eq!(inserted["key"], json!("local/deadbeef00/alpha"));
        assert_eq!(inserted["slug"], json!("alpha"));
        assert_eq!(inserted["name"], json!("Alpha"));
        assert_eq!(inserted["description"], json!("first"));
        assert_eq!(inserted["markdown"], json!("# Alpha v1"));
        assert_eq!(inserted["sourceType"], json!("local_path"));
        assert_eq!(inserted["sourceLocator"], json!("/tmp/alpha"));
        assert_eq!(
            inserted["metadata"],
            json!({"skillKey": "local/deadbeef00/alpha", "sourceKind": "local_path"})
        );
        let id = inserted["id"].as_str().expect("id").to_owned();
        let created_at = inserted["createdAt"]
            .as_str()
            .expect("createdAt")
            .to_owned();

        let updated = store
            .import_legacy_company_skill(
                company_id,
                "local/deadbeef00/alpha",
                "alpha-two",
                "Alpha Two",
                None,
                "local_path",
                Some("/tmp/alpha-two"),
                Some(r#"{"skillKey":"local/deadbeef00/alpha","sourceKind":"local_path"}"#),
                "# Alpha v2",
                None,
            )
            .await
            .expect("update");
        assert_eq!(updated["id"], json!(id), "id preserved on conflict");
        assert_eq!(
            updated["createdAt"],
            json!(created_at),
            "created_at preserved on conflict"
        );
        assert_eq!(updated["slug"], json!("alpha-two"));
        assert_eq!(updated["name"], json!("Alpha Two"));
        assert_eq!(updated["description"], json!(null));
        assert_eq!(updated["markdown"], json!("# Alpha v2"));
        assert_eq!(updated["sourceLocator"], json!("/tmp/alpha-two"));

        let rows = store
            .list_company_skills(company_id, None)
            .await
            .expect("list");
        assert_eq!(rows.len(), 1, "upsert keeps one row per (company, key)");
    });
}

#[test]
fn upsert_company_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "P24B").await;
        let company_b = make_company(&store, "P24C").await;

        let row_a = store
            .import_legacy_company_skill(
                company_a,
                "shared/key",
                "shared",
                "In A",
                None,
                "local_path",
                Some("/tmp/a"),
                None,
                "# A",
                None,
            )
            .await
            .expect("insert a");
        let row_b = store
            .import_legacy_company_skill(
                company_b,
                "shared/key",
                "shared",
                "In B",
                None,
                "local_path",
                Some("/tmp/b"),
                None,
                "# B",
                None,
            )
            .await
            .expect("insert b");
        assert_ne!(row_a["id"], row_b["id"], "same key, distinct companies");

        let row_a2 = store
            .import_legacy_company_skill(
                company_a,
                "shared/key",
                "shared",
                "In A2",
                None,
                "local_path",
                Some("/tmp/a2"),
                None,
                "# A2",
                None,
            )
            .await
            .expect("update a");
        assert_eq!(row_a2["id"], row_a["id"]);
        let row_b_after = store
            .get_company_skill_by_ref(company_b, "shared/key")
            .await
            .expect("read b")
            .expect("row b");
        assert_eq!(row_b_after["name"], json!("In B"), "company B untouched");
        assert_eq!(row_b_after["id"], row_b["id"]);
    });
}

#[test]
fn legacy_rows_project_source_fields_as_null() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P24D").await;
        let skill_id = store
            .insert_company_skill(company_id, "legacy/key", "Legacy", "# Legacy")
            .await
            .expect("legacy insert");
        let row = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("legacy row");
        assert_eq!(row["sourceType"], json!(null), "NULL = legacy-unset");
        assert_eq!(row["sourceLocator"], json!(null));
        assert_eq!(row["metadata"], json!(null));
    });
}

#[test]
fn upsert_bogus_company_is_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let err = store
            .import_legacy_company_skill(
                Uuid::now_v7(),
                "x/y",
                "y",
                "Y",
                None,
                "local_path",
                None,
                None,
                "# Y",
                None,
            )
            .await
            .expect_err("bogus company must fail");
        assert!(
            matches!(err, StoreError::NotFound(_)),
            "expected NotFound, got {err:?}"
        );
    });
}
