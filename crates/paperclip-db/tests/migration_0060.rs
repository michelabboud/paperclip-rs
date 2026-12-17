use std::path::Path;

use paperclip_db::Store;
use serde_json::{Value, json};
use sqlx::{Executor, Row, any::AnyPoolOptions};

const REPO: &str = "https://github.com/owner/repo";
const STAMP: &str = "2026-12-09T00:00:00.000Z";

async fn store_at_0059() -> Store {
    sqlx::any::install_default_drivers();
    let pool = AnyPoolOptions::new()
        .max_connections(1)
        .connect("sqlite::memory:")
        .await
        .unwrap();
    pool.execute("PRAGMA foreign_keys = ON").await.unwrap();
    pool.execute(
        "CREATE TABLE schema_migrations (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
    )
    .await
    .unwrap();
    let mut paths: Vec<_> = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("migrations")
        .read_dir()
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_str().unwrap() <= "0059_issue_tree_control.sql")
        .collect();
    paths.sort();
    assert_eq!(paths.len(), 59);
    let store = Store::from_pool(pool, true);
    for path in paths {
        let mut tx = store.begin_write().await.unwrap();
        let sql = std::fs::read_to_string(&path).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str()))
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)")
            .bind(path.file_stem().unwrap().to_str().unwrap())
            .bind(STAMP)
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    store
}

fn provenance(source: &str, path: &str) -> Value {
    json!({ "sourceKind": "github", "skillSourceId": source, "skillSourcePath": path })
}

#[test]
fn migration_0060_repairs_only_proven_skill_source_labels() {
    sqlx::test_block_on(async {
        let store = store_at_0059().await;
        let company_id = store
            .create_company("Skill Company", "SC")
            .await
            .unwrap()
            .id
            .to_string();
        for (id, scope) in [
            ("old", "projects"),
            ("private", "projects"),
            ("wide", "company"),
            ("unbound", "projects"),
        ] {
            sqlx::query(
                "INSERT INTO company_skill_sources (id, company_id, access_scope, repository_url, tracking_ref, created_at)
                 VALUES (?, ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(&company_id)
            .bind(scope)
            .bind(REPO)
            .bind(id)
            .bind(STAMP)
            .execute(store.pool())
            .await
            .unwrap();
        }
        for source in ["old", "private"] {
            sqlx::query(
                "INSERT INTO projects (id, company_id, name, created_at, updated_at) VALUES (?, ?, ?, ?, ?)",
            )
            .bind(source)
            .bind(&company_id)
            .bind(source)
            .bind(STAMP)
            .bind(STAMP)
            .execute(store.pool())
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO project_skill_sources
                 (id, company_id, project_id, source_id, created_at, repository_url, tracking_ref, status)
                 VALUES (?, ?, ?, ?, ?, ?, ?, 'ready')",
            )
            .bind(source)
            .bind(&company_id)
            .bind(source)
            .bind(source)
            .bind(STAMP)
            .bind(REPO)
            .bind(source)
            .execute(store.pool())
            .await
            .unwrap();
        }

        // (skill, entry source, original label, expected label after repair)
        let skills = [
            (
                "damaged-private",
                Some("private"),
                Some("private"),
                Some("private"),
            ),
            ("damaged-wide", Some("wide"), None, None),
            ("correct", Some("old"), Some("old"), Some("old")),
            ("hand", Some("private"), Some("old"), Some("old")),
            ("unlinked", None, Some("old"), Some("old")),
            ("wrong-path", Some("private"), Some("old"), Some("old")),
            ("other-locator", Some("private"), Some("old"), Some("old")),
            ("ambiguous", Some("private"), Some("old"), Some("old")),
            ("malformed", Some("private"), Some("old"), Some("old")),
            ("legacy", Some("wide"), Some("old"), Some("old")),
            (
                "no-binding",
                Some("private"),
                Some("unbound"),
                Some("unbound"),
            ),
            ("already-wide", Some("wide"), None, None),
        ];
        let mut expected = Vec::new();
        for (id, source, label, expected_label) in skills {
            let locator = if id == "other-locator" {
                "https://github.com/owner/other"
            } else {
                REPO
            };
            let mut metadata = provenance(source.unwrap_or("private"), id);
            match id {
                "hand" => metadata["accessSourceId"] = json!("old"),
                "legacy" => metadata["skillKey"] = json!("github/legacy"),
                "wrong-path" => metadata["skillSourcePath"] = json!("elsewhere"),
                _ => {}
            }
            let metadata = if id == "malformed" {
                "{".to_owned()
            } else {
                metadata.to_string()
            };
            sqlx::query(
                "INSERT INTO company_skills
                 (id, company_id, key, name, source_type, source_locator, source_metadata_json,
                  access_source_id, created_at, updated_at)
                 VALUES (?, ?, ?, ?, 'github', ?, ?, ?, ?, ?)",
            )
            .bind(id)
            .bind(&company_id)
            .bind(id)
            .bind(id)
            .bind(locator)
            .bind(&metadata)
            .bind(label)
            .bind(STAMP)
            .bind(STAMP)
            .execute(store.pool())
            .await
            .unwrap();
            if let Some(source) = source {
                sqlx::query(
                    "INSERT INTO company_skill_source_entries (id, company_id, source_id, path, name, skill_id)
                     VALUES (?, ?, ?, ?, ?, ?)",
                )
                .bind(id)
                .bind(&company_id)
                .bind(source)
                .bind(id)
                .bind(id)
                .bind(id)
                .execute(store.pool())
                .await
                .unwrap();
            }
            expected.push((id, locator, metadata, expected_label));
        }
        sqlx::query(
            "INSERT INTO company_skill_source_entries (id, company_id, source_id, path, name, skill_id)
             VALUES (NULL, ?, 'old', 'ambiguous', 'ambiguous', 'ambiguous')",
        )
        .bind(&company_id)
        .execute(store.pool())
        .await
        .unwrap();

        // Replay the 0.1.44 link write, limited here to rows present when it ran.
        let old_update = "2026-12-10T00:00:00.000Z";
        let overwritten = sqlx::query(
            "UPDATE company_skills SET access_source_id = ?, updated_at = ?
             WHERE company_id = ? AND source_type = 'github' AND source_locator = ?
             AND id NOT IN ('no-binding', 'already-wide')",
        )
        .bind("old")
        .bind(old_update)
        .bind(&company_id)
        .bind(REPO)
        .execute(store.pool())
        .await
        .unwrap();
        assert_eq!(overwritten.rows_affected(), 9);

        // Clear the fixture's ledger entry after the first run to exercise the repair twice.
        for _ in 0..2 {
            store.migrate().await.unwrap();
            for (id, locator, metadata, expected_label) in &expected {
                let row = sqlx::query(
                    "SELECT access_source_id, updated_at, source_metadata_json
                     FROM company_skills WHERE id = ?",
                )
                .bind(id)
                .fetch_one(store.pool())
                .await
                .unwrap();
                assert_eq!(
                    row.get::<Option<String>, _>("access_source_id").as_deref(),
                    *expected_label,
                    "{id}"
                );
                let expected_update =
                    if *locator == REPO && !["no-binding", "already-wide"].contains(id) {
                        old_update
                    } else {
                        STAMP
                    };
                assert_eq!(row.get::<String, _>("updated_at"), expected_update, "{id}");
                assert_eq!(
                    row.get::<String, _>("source_metadata_json"),
                    *metadata,
                    "{id}"
                );
            }
            sqlx::query("DELETE FROM schema_migrations WHERE version LIKE '0060_%'")
                .execute(store.pool())
                .await
                .unwrap();
        }
    });
}
