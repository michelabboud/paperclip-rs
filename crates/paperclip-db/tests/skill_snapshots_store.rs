//! W3-31 store tests: skill repository snapshots (migration 0102)
//! + company_skill_versions FK rebuild.
//!
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{NewSkillRepositorySnapshot, Store};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-01T12:05:00.000Z";

fn sample(company: Uuid, hash: &str) -> NewSkillRepositorySnapshot {
    NewSkillRepositorySnapshot {
        company_id: company,
        content_hash: hash.to_owned(),
        file_inventory_json: "[{\"path\":\"SKILL.md\"}]".to_owned(),
        storage_json: None,
        upload_json: None,
        restore_json: None,
        migration_at: Some(AT.to_owned()),
        maintenance_at: Some(AT.to_owned()),
        restore_retry_at: None,
        created_at: AT.to_owned(),
    }
}

#[test]
fn snapshot_record_get_and_maintenance_due() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Snap Co", "SN31")
            .await
            .expect("company")
            .id;

        let (row, inserted) = store
            .record_skill_repository_snapshot(&sample(company, "sha256:aaa"))
            .await
            .expect("record");
        assert!(inserted);
        assert_eq!(row.content_hash, "sha256:aaa");
        assert_eq!(row.migration_at.as_deref(), Some(AT));

        // Same (company, hash) is a no-op returning the first row.
        let (again, inserted_again) = store
            .record_skill_repository_snapshot(&sample(company, "sha256:aaa"))
            .await
            .expect("record again");
        assert!(!inserted_again);
        assert_eq!(again.id, row.id);

        let got = store
            .get_skill_repository_snapshot(company, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.id, row.id);
        let by_hash = store
            .get_skill_repository_snapshot_by_hash(company, "sha256:aaa")
            .await
            .expect("by hash")
            .expect("row");
        assert_eq!(by_hash.id, row.id);
        assert!(
            store
                .get_skill_repository_snapshot(Uuid::new_v4(), row.id)
                .await
                .expect("cross-company")
                .is_none()
        );

        // Maintenance due lists stamped rows oldest-first only.
        let (later, _) = store
            .record_skill_repository_snapshot(&NewSkillRepositorySnapshot {
                maintenance_at: Some(AT2.to_owned()),
                ..sample(company, "sha256:bbb")
            })
            .await
            .expect("record later");
        let (unstamped, _) = store
            .record_skill_repository_snapshot(&NewSkillRepositorySnapshot {
                maintenance_at: None,
                migration_at: None,
                ..sample(company, "sha256:ccc")
            })
            .await
            .expect("record unstamped");
        let due = store
            .list_skill_repository_snapshots_maintenance_due(10)
            .await
            .expect("due");
        assert_eq!(due.len(), 2);
        assert_eq!(due[0].id, row.id);
        assert_eq!(due[1].id, later.id);
        assert!(!due.iter().any(|due| due.id == unstamped.id));
    });
}

#[test]
fn snapshot_fk_restrict_and_company_cascade() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Snap Co", "SN32")
            .await
            .expect("company")
            .id;
        let skill = store
            .create_company_skill_managed(
                company,
                &json!({
                    "key": "snap-skill",
                    "slug": "snap-skill",
                    "name": "Snap Skill",
                    "markdown": "# Snap\n",
                }),
            )
            .await
            .expect("skill");
        let skill_id = skill["id"].as_str().expect("skill id");
        let version_row: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT id, repository_snapshot_id FROM company_skill_versions \
             WHERE company_skill_id = ? ORDER BY revision_number DESC LIMIT 1",
        )
        .bind(skill_id)
        .fetch_optional(store.pool())
        .await
        .expect("version row query");
        let (version_id, _) = version_row.expect("current version");

        let (snapshot, _) = store
            .record_skill_repository_snapshot(&sample(company, "sha256:ddd"))
            .await
            .expect("record snapshot");
        // Stamp both snapshot columns through the existing op shape (raw
        // SQL mirrors set_skill_version_package's writes).
        sqlx::query(
            "UPDATE company_skill_versions SET repository_snapshot_id = ?, \
             package_snapshot_id = ?, migration_at = ? WHERE id = ?",
        )
        .bind(snapshot.id.to_string())
        .bind(snapshot.id.to_string())
        .bind(AT)
        .bind(&version_id)
        .execute(store.pool())
        .await
        .expect("stamp snapshot cols");

        // RESTRICT: referenced snapshot cannot be deleted.
        let delete = sqlx::query("DELETE FROM company_skill_repository_snapshots WHERE id = ?")
            .bind(snapshot.id.to_string())
            .execute(store.pool())
            .await;
        assert!(delete.is_err(), "restrict must block delete: {delete:?}");

        // Unreferenced snapshot deletes fine.
        let (free, _) = store
            .record_skill_repository_snapshot(&sample(company, "sha256:eee"))
            .await
            .expect("record free");
        sqlx::query("DELETE FROM company_skill_repository_snapshots WHERE id = ?")
            .bind(free.id.to_string())
            .execute(store.pool())
            .await
            .expect("delete free snapshot");

        // Unknown snapshot id on a version row violates the FK.
        let bad = sqlx::query(
            "UPDATE company_skill_versions SET repository_snapshot_id = ? WHERE id = ?",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(&version_id)
        .execute(store.pool())
        .await;
        assert!(bad.is_err(), "dangling snapshot id must fail FK: {bad:?}");

        // Company delete cascades snapshots (and versions/skills).
        sqlx::query("DELETE FROM companies WHERE id = ?")
            .bind(company.to_string())
            .execute(store.pool())
            .await
            .expect("delete company");
        assert!(
            store
                .get_skill_repository_snapshot(company, snapshot.id)
                .await
                .expect("get after cascade")
                .is_none()
        );
    });
}
