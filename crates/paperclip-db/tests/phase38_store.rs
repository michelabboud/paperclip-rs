//! Phase 38 DL-B DB-lane store tests (contract
//! `docs/plans/2026-12-09-phase38-contract.md` section 7
//! DB38 cases 1-10): `publish_skill_source_scan` round-trip
//! create, no-change replay, changed mint + ref retention,
//! state/trust patch, selection outcomes, removal
//! reconcile, rollback (key clash / selected-not-found /
//! guards), insert clash + cross-company, entry overwrite
//! retaining a dangling `skill_id` (upstream
//! `skill-sources.ts:158`), trust-arm patch, pre-write
//! size caps, and stamp details. Literal inputs
//! with fake hash strings; in-memory SQLite only.

use std::future::Future;

use paperclip_db::{
    NewSkillSourceForPublish, PublishActor, PublishCandidateInput, PublishCandidateKind,
    PublishSkillSourceScanInput, PublishSkillSourceScanOutcome, PublishSourceStamp,
    PublishSourceTarget, Store, StoreError,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

fn stamp() -> PublishSourceStamp {
    PublishSourceStamp {
        repository_id: "repo-1".to_owned(),
        repository_url: "https://github.com/owner/repo".to_owned(),
        full_name: "owner/repo".to_owned(),
        package_mode: "skills".to_owned(),
        repository_package_json: None,
        tracking_ref: "main".to_owned(),
        excluded_folders_json: "[]".to_owned(),
        commit_sha: COMMIT.to_owned(),
        tree_sha: Some("tree-sha-1".to_owned()),
        repository_package_invalid: None,
        connection_id: None,
        refresh_grant_id: None,
    }
}

fn cand(source_id: Uuid, path: &str, name: &str, hash: &str) -> PublishCandidateInput {
    PublishCandidateInput {
        path: path.to_owned(),
        name: name.to_owned(),
        description: Some(format!("{name} description")),
        error: None,
        selection: "selected".to_owned(),
        inspection_json: Some(r#"{"warnings":[]}"#.to_owned()),
        hash: Some(hash.to_owned()),
        new_skill_key: Some(format!("github/repo-1/{}", name.to_lowercase())),
        slug: Some(name.to_lowercase()),
        markdown: Some("# Md\n".to_owned()),
        file_inventory: Some(json!([
            {"path": "SKILL.md", "kind": "skill", "content": "# Md\n"}
        ])),
        metadata_overlay: Some(json!({
            "sourceKind": "github",
            "hostname": "github.com",
            "owner": "owner",
            "repo": "repo",
            "trackingRef": "main",
            "repoSkillDir": "",
            "skillSourceId": source_id.to_string(),
            "skillSourcePath": path,
            "skillSourceState": "synced",
            "snapshotHash": hash,
            "packageMode": "skills",
            "trustLevel": "markdown_only",
        })),
        trust_level: Some("markdown_only".to_owned()),
        access_from_source: false,
    }
}

fn insert_target(id: Uuid) -> PublishSourceTarget {
    PublishSourceTarget::Insert(NewSkillSourceForPublish {
        id,
        repository_id: Some("repo-1".to_owned()),
        repository_url: "https://github.com/owner/repo".to_owned(),
        full_name: "owner/repo".to_owned(),
        package_mode: "skills".to_owned(),
        tracking_ref: "main".to_owned(),
        connection_id: None,
        access_scope: "company".to_owned(),
        import_new_skills: false,
        refresh_user_id: None,
        refresh_agent_id: None,
        refresh_local_trusted: false,
        refresh_grant_id: None,
    })
}

fn existing(source_id: Uuid, revision: i64) -> PublishSourceTarget {
    PublishSourceTarget::Existing {
        source_id,
        expected_revision: revision,
        expected_lease_token: None,
    }
}

fn input(
    target: PublishSourceTarget,
    candidates: Vec<PublishCandidateInput>,
) -> PublishSkillSourceScanInput {
    let selected_paths = candidates
        .iter()
        .filter(|c| c.selection == "selected")
        .map(|c| c.path.clone())
        .collect();
    PublishSkillSourceScanInput {
        authorized_skill_ids: None,
        target,
        stamp: stamp(),
        candidates,
        selected_paths,
        actor: PublishActor::System,
        audit_actor_type: "user".to_owned(),
        audit_actor_id: "user-1".to_owned(),
        warning_count_pre_dedup: 0,
    }
}

async fn publish(
    store: &Store,
    company_id: Uuid,
    inp: PublishSkillSourceScanInput,
) -> Result<PublishSkillSourceScanOutcome, StoreError> {
    store.publish_skill_source_scan(company_id, inp).await
}

async fn seed_source_full(
    store: &Store,
    company_id: Uuid,
    revision: i64,
    tracking_ref: &str,
    lease_token: Option<&str>,
    lease_expires_at: Option<&str>,
    failure_count: i64,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO company_skill_sources \
         (id, company_id, access_scope, repository_id, repository_url, \
          full_name, tracking_ref, revision, failure_count, lease_token, \
          lease_expires_at, created_at) \
         VALUES (?, ?, 'company', 'repo-1', \
          'https://github.com/owner/repo', 'owner/repo', ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(tracking_ref)
    .bind(revision)
    .bind(failure_count)
    .bind(lease_token)
    .bind(lease_expires_at)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed source");
    id
}

async fn src_text(store: &Store, source_id: Uuid, column: &str) -> Option<String> {
    // Column names are test-side literals only.
    let row: Option<Option<String>> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {column} FROM company_skill_sources WHERE id = ?"
    )))
    .bind(source_id.to_string())
    .fetch_optional(store.pool())
    .await
    .expect("source text");
    row.flatten()
}

async fn src_int(store: &Store, source_id: Uuid, column: &str) -> Option<i64> {
    // Column names are test-side literals only.
    sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT {column} FROM company_skill_sources WHERE id = ?"
    )))
    .bind(source_id.to_string())
    .fetch_optional(store.pool())
    .await
    .expect("source int")
}

async fn skill_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM company_skills WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("skill count")
}

async fn activity_details(store: &Store, company_id: Uuid) -> Vec<Value> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT details FROM activity_log WHERE company_id = ? \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(company_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("activity details");
    rows.iter()
        .map(|raw| serde_json::from_str(raw).expect("details json"))
        .collect()
}

async fn patch_metadata(store: &Store, company_id: Uuid, skill_id: Uuid, patch: Value) {
    let skill = store
        .get_company_skill(company_id, skill_id)
        .await
        .expect("skill");
    let mut meta = skill["metadata"].as_object().cloned().unwrap_or_default();
    for (key, value) in patch.as_object().expect("patch object") {
        meta.insert(key.clone(), value.clone());
    }
    sqlx::query(
        "UPDATE company_skills SET source_metadata_json = ? \
         WHERE company_id = ? AND id = ?",
    )
    .bind(serde_json::to_string(&Value::Object(meta)).expect("metadata json"))
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .execute(store.pool())
    .await
    .expect("patch metadata");
}

async fn create_one() -> (Store, Uuid, Uuid, Uuid) {
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "P38").await;
    let source_id = Uuid::new_v4();
    let outcome = publish(
        &store,
        company_id,
        input(
            insert_target(source_id),
            vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
        ),
    )
    .await
    .expect("create publish");
    let skill_id = outcome.imported[0];
    (store, company_id, source_id, skill_id)
}

async fn create_two() -> (Store, Uuid, Uuid, Vec<Uuid>) {
    let store = Store::connect_memory().await.expect("memory store");
    let company_id = make_company(&store, "P38").await;
    let source_id = Uuid::new_v4();
    let outcome = publish(
        &store,
        company_id,
        input(
            insert_target(source_id),
            vec![
                cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha"),
                cand(source_id, "beta/SKILL.md", "Beta", "hash-beta"),
            ],
        ),
    )
    .await
    .expect("create publish");
    (store, company_id, source_id, outcome.imported)
}

fn two_candidates(source_id: Uuid) -> Vec<PublishCandidateInput> {
    vec![
        cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha"),
        cand(source_id, "beta/SKILL.md", "Beta", "hash-beta"),
    ]
}

#[test]
fn update_authorization_cannot_recreate_a_deleted_skill() {
    run(async {
        let (store, company_id, source_id, skill_id) = create_one().await;
        let path = "alpha/SKILL.md";
        store
            .delete_company_skill(company_id, skill_id)
            .await
            .expect("delete after update authorization");
        let audit_before = activity_details(&store, company_id).await;
        let mut publish_input = input(
            existing(source_id, 1),
            vec![cand(source_id, path, "Alpha", "changed")],
        );
        publish_input.authorized_skill_ids = Some([(path.to_owned(), skill_id)].into());

        let error = publish(&store, company_id, publish_input)
            .await
            .expect_err("update authorization cannot create a replacement");
        assert!(matches!(
            error,
            StoreError::SkillPublicationAuthorizationChanged
        ));
        assert_eq!(skill_count(&store, company_id).await, 0);
        assert_eq!(src_int(&store, source_id, "revision").await, Some(1));
        assert_eq!(activity_details(&store, company_id).await, audit_before);
    });
}

#[test]
fn import_authorization_cannot_update_an_installed_skill() {
    run(async {
        let (store, company_id, source_id, skill_id) = create_one().await;
        let path = "alpha/SKILL.md";
        let before = store.get_company_skill(company_id, skill_id).await.unwrap();
        let audit_before = activity_details(&store, company_id).await;
        let mut publish_input = input(
            existing(source_id, 1),
            vec![cand(source_id, path, "Alpha Revised", "changed")],
        );
        publish_input.authorized_skill_ids = Some(Default::default());

        let error = publish(&store, company_id, publish_input)
            .await
            .expect_err("import authorization cannot update an installed skill");
        assert!(matches!(
            error,
            StoreError::SkillPublicationAuthorizationChanged
        ));
        assert_eq!(
            store.get_company_skill(company_id, skill_id).await.unwrap(),
            before
        );
        assert_eq!(src_int(&store, source_id, "revision").await, Some(1));
        assert_eq!(activity_details(&store, company_id).await, audit_before);
    });
}

#[test]
fn round_trip_create_insert_target() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38A").await;
        let source_id = Uuid::new_v4();
        let mut inp = input(insert_target(source_id), two_candidates(source_id));
        inp.warning_count_pre_dedup = 3;
        let outcome = publish(&store, company_id, inp).await.expect("publish");
        assert_eq!(outcome.imported.len(), 2);
        assert!(outcome.updated.is_empty());
        assert_eq!(outcome.unchanged, 0);
        assert_eq!(outcome.per_candidate.len(), 2);
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Imported
        );
        assert_eq!(
            outcome.per_candidate[1].outcome,
            PublishCandidateKind::Imported
        );

        for (idx, skill_id) in outcome.imported.iter().enumerate() {
            let skill = store
                .get_company_skill(company_id, *skill_id)
                .await
                .expect("skill");
            assert_eq!(
                skill["key"],
                json!(format!("github/repo-1/{}", ["alpha", "beta"][idx]))
            );
            let current_version_id = skill["currentVersionId"].as_str().expect("current version");
            let versions = store
                .list_skill_versions(company_id, *skill_id)
                .await
                .expect("versions");
            assert_eq!(versions.len(), 1);
            assert_eq!(versions[0]["id"], json!(current_version_id));
            assert_eq!(versions[0]["revisionNumber"], json!(1));
            assert_eq!(versions[0]["label"], json!("GitHub 01234567"));
            assert!(!versions[0]["migrationAt"].is_null(), "migration_at set");
            assert!(versions[0]["repositorySnapshotId"].is_null());
            assert!(versions[0]["repositorySkillPath"].is_null());
            assert!(versions[0]["packageSnapshotId"].is_null());
            assert!(versions[0]["packageFileMap"].is_null());
            assert_eq!(
                versions[0]["fileInventory"],
                json!([{"path": "SKILL.md", "kind": "skill", "content": "# Md\n"}])
            );
            let hash = ["hash-alpha", "hash-beta"][idx];
            assert_eq!(skill["metadata"]["snapshotHash"], json!(hash));
            assert_eq!(skill["metadata"]["sourceRef"], json!(COMMIT));
            assert_eq!(skill["metadata"]["ref"], json!(COMMIT));
            assert_eq!(skill["metadata"]["skillSourceState"], json!("synced"));
            assert_eq!(skill["metadata"]["trustLevel"], json!("markdown_only"));
        }

        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0]["path"], json!("alpha/SKILL.md"));
        assert_eq!(entries[1]["path"], json!("beta/SKILL.md"));
        for entry in &entries {
            assert_eq!(entry["present"], json!(true));
            assert_eq!(entry["selection"], json!("selected"));
            assert!(entry["error"].is_null());
        }

        assert_eq!(src_int(&store, source_id, "revision").await, Some(1));
        assert_eq!(
            src_text(&store, source_id, "last_scan_commit")
                .await
                .as_deref(),
            Some(COMMIT)
        );
        assert_eq!(
            src_text(&store, source_id, "tracking_ref").await.as_deref(),
            Some("main")
        );
        assert_eq!(
            src_text(&store, source_id, "last_scan_tree_sha")
                .await
                .as_deref(),
            Some("tree-sha-1")
        );

        let details = activity_details(&store, company_id).await;
        assert_eq!(details.len(), 1);
        assert_eq!(details[0]["commit"], json!(COMMIT));
        assert_eq!(details[0]["importedCount"], json!(2));
        assert_eq!(details[0]["updatedCount"], json!(0));
        assert_eq!(details[0]["unchanged"], json!(0));
        assert_eq!(details[0]["warningCount"], json!(3));
        let action: String =
            sqlx::query_scalar("SELECT action FROM activity_log WHERE company_id = ?")
                .bind(company_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("action");
        assert_eq!(action, "company.skill_source_refreshed");
    });
}

#[test]
fn republish_no_change() {
    run(async {
        let (store, company_id, source_id, skill_ids) = create_two().await;
        let before: Vec<Value> = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries before");
        let current_before: Vec<String> = {
            let mut ids = Vec::new();
            for skill_id in &skill_ids {
                let skill = store
                    .get_company_skill(company_id, *skill_id)
                    .await
                    .expect("skill");
                ids.push(skill["currentVersionId"].as_str().expect("v").to_owned());
            }
            ids
        };
        let outcome = publish(
            &store,
            company_id,
            input(existing(source_id, 1), two_candidates(source_id)),
        )
        .await
        .expect("republish");
        assert!(outcome.imported.is_empty());
        assert!(outcome.updated.is_empty());
        assert_eq!(outcome.unchanged, 2);
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Unchanged
        );
        assert_eq!(
            outcome.per_candidate[1].outcome,
            PublishCandidateKind::Unchanged
        );
        for (idx, skill_id) in skill_ids.iter().enumerate() {
            let versions = store
                .list_skill_versions(company_id, *skill_id)
                .await
                .expect("versions");
            assert_eq!(versions.len(), 1, "no new version for skill {idx}");
            let skill = store
                .get_company_skill(company_id, *skill_id)
                .await
                .expect("skill");
            assert_eq!(skill["currentVersionId"], json!(current_before[idx]));
        }
        let after = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries after");
        assert_eq!(after.len(), 2);
        assert_eq!(after[0]["id"], before[0]["id"], "entry row re-upserted");
        assert_eq!(after[1]["id"], before[1]["id"], "entry row re-upserted");
        assert_eq!(src_int(&store, source_id, "revision").await, Some(2));
        assert_eq!(activity_details(&store, company_id).await.len(), 2);
    });
}

#[test]
fn changed_hash_mints_and_ref_retention() {
    run(async {
        let (store, company_id, source_id, skill_ids) = create_two().await;
        let (alpha, beta) = (skill_ids[0], skill_ids[1]);
        patch_metadata(
            &store,
            company_id,
            beta,
            json!({
                "sourceRef": "retained-ref",
                "customKey": "keep-me",
                "skillSourceState": "not_syncing",
            }),
        )
        .await;
        let mut changed_alpha = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha-v2");
        changed_alpha.file_inventory = Some(json!([
            {"path": "SKILL.md", "kind": "skill", "content": "# Md v2\n"}
        ]));
        changed_alpha.markdown = Some("# Md v2\n".to_owned());
        let outcome = publish(
            &store,
            company_id,
            input(
                existing(source_id, 1),
                vec![
                    changed_alpha,
                    cand(source_id, "beta/SKILL.md", "Beta", "hash-beta"),
                ],
            ),
        )
        .await
        .expect("republish");
        assert_eq!(outcome.updated, vec![alpha]);
        assert_eq!(outcome.unchanged, 1);
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Updated
        );
        assert_eq!(
            outcome.per_candidate[1].outcome,
            PublishCandidateKind::Unchanged
        );

        let alpha_versions = store
            .list_skill_versions(company_id, alpha)
            .await
            .expect("alpha versions");
        assert_eq!(alpha_versions.len(), 2);
        assert_eq!(alpha_versions[0]["revisionNumber"], json!(2), "rev2 minted");
        let beta_versions = store
            .list_skill_versions(company_id, beta)
            .await
            .expect("beta versions");
        assert_eq!(beta_versions.len(), 1, "beta unchanged");

        let alpha_skill = store
            .get_company_skill(company_id, alpha)
            .await
            .expect("alpha");
        assert_eq!(alpha_skill["currentVersionId"], alpha_versions[0]["id"]);
        assert_eq!(
            alpha_skill["metadata"]["snapshotHash"],
            json!("hash-alpha-v2")
        );
        // Changed arm: ref falls back to the scan commit.
        assert_eq!(alpha_skill["metadata"]["sourceRef"], json!(COMMIT));

        let beta_skill = store
            .get_company_skill(company_id, beta)
            .await
            .expect("beta");
        // Retained arm: hash equal + live version keeps the
        // stored ref; unknown keys survive the merge.
        assert_eq!(beta_skill["metadata"]["sourceRef"], json!("retained-ref"));
        assert_eq!(beta_skill["metadata"]["ref"], json!("retained-ref"));
        assert_eq!(beta_skill["metadata"]["customKey"], json!("keep-me"));
        assert_eq!(beta_skill["metadata"]["skillSourceState"], json!("synced"));
    });
}

#[test]
fn unchanged_state_patch_keeps_updated_at() {
    run(async {
        let (store, company_id, source_id, skill_id) = create_one().await;
        sqlx::query(
            "UPDATE company_skills SET updated_at = '2000-01-01T00:00:00.000Z' \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .execute(store.pool())
        .await
        .expect("sentinel updated_at");
        patch_metadata(
            &store,
            company_id,
            skill_id,
            json!({"skillSourceState": "not_syncing"}),
        )
        .await;
        let outcome = publish(
            &store,
            company_id,
            input(
                existing(source_id, 1),
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect("republish");
        assert_eq!(outcome.unchanged, 1);
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Unchanged
        );
        let versions = store
            .list_skill_versions(company_id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1, "patch path mints nothing");
        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        assert_eq!(skill["metadata"]["skillSourceState"], json!("synced"));
        assert_eq!(
            skill["updatedAt"],
            json!("2000-01-01T00:00:00.000Z"),
            "state patch must not bump updated_at"
        );
    });
}

#[test]
fn unchanged_trust_patch_only_and_no_patch_when_synced() {
    // GAP-FIX: the unchanged branch patches iff stored
    // state != synced OR stored trust != new trust
    // (lib.rs trust arm). `unchanged_state_patch_keeps_updated_at`
    // seeds only the state arm (trust equal), so deleting
    // the trust arm survived it. Here state stays `synced`
    // and ONLY trust differs: the patch must still run
    // (proved by the overlay `owner` overwriting the seeded
    // sentinel), without minting or bumping `updated_at`.
    // A follow-up publish with state synced + trust equal
    // must NOT patch (sentinel owner survives).
    run(async {
        let (store, company_id, source_id, skill_id) = create_one().await;
        sqlx::query(
            "UPDATE company_skills SET updated_at = '2000-01-01T00:00:00.000Z' \
             WHERE company_id = ? AND id = ?",
        )
        .bind(company_id.to_string())
        .bind(skill_id.to_string())
        .execute(store.pool())
        .await
        .expect("sentinel updated_at");
        patch_metadata(
            &store,
            company_id,
            skill_id,
            json!({"trustLevel": "assets", "owner": "old-owner"}),
        )
        .await;
        let outcome = publish(
            &store,
            company_id,
            input(
                existing(source_id, 1),
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect("trust-arm republish");
        assert_eq!(outcome.unchanged, 1);
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Unchanged
        );
        let versions = store
            .list_skill_versions(company_id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1, "trust patch mints nothing");
        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        assert_eq!(skill["metadata"]["skillSourceState"], json!("synced"));
        assert_eq!(
            skill["metadata"]["trustLevel"],
            json!("markdown_only"),
            "trust arm must patch stored trust to the new trust"
        );
        assert_eq!(
            skill["metadata"]["owner"],
            json!("owner"),
            "trust arm patch writes the merged overlay metadata"
        );
        assert_eq!(
            skill["updatedAt"],
            json!("2000-01-01T00:00:00.000Z"),
            "trust patch must not bump updated_at"
        );

        // Negative arm: state synced + trust equal -> no
        // patch write at all (sentinel owner survives).
        patch_metadata(
            &store,
            company_id,
            skill_id,
            json!({"owner": "old-owner-2"}),
        )
        .await;
        let outcome = publish(
            &store,
            company_id,
            input(
                existing(source_id, 2),
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect("no-patch republish");
        assert_eq!(outcome.unchanged, 1);
        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        assert_eq!(
            skill["metadata"]["owner"],
            json!("old-owner-2"),
            "synced + trust-equal must not patch metadata"
        );
        assert_eq!(skill["updatedAt"], json!("2000-01-01T00:00:00.000Z"));
        let versions = store
            .list_skill_versions(company_id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1);
    });
}

#[test]
fn selection_outcomes_via_entries() {
    run(async {
        let (store, company_id, source_id, skill_ids) = create_two().await;
        let (alpha, beta) = (skill_ids[0], skill_ids[1]);
        let mut deselected = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        deselected.selection = "excluded".to_owned();
        let mut errored = cand(source_id, "beta/SKILL.md", "Beta", "hash-beta");
        errored.error = Some("boom".to_owned());
        errored.hash = None;
        errored.markdown = None;
        errored.file_inventory = None;
        errored.metadata_overlay = None;
        let mut fresh = cand(source_id, "gamma/SKILL.md", "Gamma", "hash-gamma");
        fresh.selection = "new".to_owned();
        let outcome = publish(
            &store,
            company_id,
            input(existing(source_id, 1), vec![deselected, errored, fresh]),
        )
        .await
        .expect("republish");
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::NotSyncing
        );
        assert_eq!(
            outcome.per_candidate[1].outcome,
            PublishCandidateKind::UpdateFailed
        );
        assert_eq!(
            outcome.per_candidate[2].outcome,
            PublishCandidateKind::NoSkill
        );
        assert_eq!(outcome.per_candidate[0].skill_id, Some(alpha));
        assert_eq!(outcome.per_candidate[1].skill_id, Some(beta));
        assert_eq!(outcome.per_candidate[2].skill_id, None);
        assert_eq!(
            skill_count(&store, company_id).await,
            2,
            "no gamma skill row"
        );

        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 3);
        // Path order: alpha, beta, gamma.
        assert_eq!(entries[0]["selection"], json!("excluded"));
        assert_eq!(entries[0]["skillId"], json!(alpha.to_string()));
        assert_eq!(entries[1]["selection"], json!("selected"));
        assert_eq!(entries[1]["error"], json!("boom"));
        assert_eq!(entries[1]["skillId"], json!(beta.to_string()));
        assert_eq!(entries[2]["selection"], json!("new"));
        assert!(entries[2]["skillId"].is_null());

        let alpha_skill = store
            .get_company_skill(company_id, alpha)
            .await
            .expect("alpha");
        assert_eq!(
            alpha_skill["metadata"]["skillSourceState"],
            json!("not_syncing")
        );
        let beta_skill = store
            .get_company_skill(company_id, beta)
            .await
            .expect("beta");
        assert_eq!(
            beta_skill["metadata"]["skillSourceState"],
            json!("update_failed")
        );
    });
}

#[test]
fn removal_reconcile() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = Uuid::new_v4();
        let created = publish(
            &store,
            company_id,
            input(
                insert_target(source_id),
                vec![
                    cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha"),
                    cand(source_id, "beta/SKILL.md", "Beta", "hash-beta"),
                    cand(source_id, "gamma/SKILL.md", "Gamma", "hash-gamma"),
                ],
            ),
        )
        .await
        .expect("create");
        let beta = created.imported[1];
        let gamma = created.imported[2];
        let mut inp = input(
            existing(source_id, 1),
            vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
        );
        inp.selected_paths.push("beta/SKILL.md".to_owned());
        let outcome = publish(&store, company_id, inp).await.expect("republish");
        assert_eq!(outcome.unchanged, 1);
        assert_eq!(outcome.per_candidate.len(), 1);

        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 3, "removed entries retained");
        assert_eq!(entries[0]["present"], json!(true));
        assert_eq!(entries[1]["path"], json!("beta/SKILL.md"));
        assert_eq!(entries[1]["present"], json!(false));
        assert_eq!(entries[1]["selection"], json!("selected"));
        assert!(entries[1]["error"].is_null());
        assert_eq!(entries[2]["path"], json!("gamma/SKILL.md"));
        assert_eq!(entries[2]["present"], json!(false));
        assert_eq!(entries[2]["selection"], json!("excluded"));
        assert!(entries[2]["error"].is_null());

        let beta_skill = store
            .get_company_skill(company_id, beta)
            .await
            .expect("beta");
        assert_eq!(beta_skill["metadata"]["skillSourceState"], json!("removed"));
        let gamma_skill = store
            .get_company_skill(company_id, gamma)
            .await
            .expect("gamma");
        assert_eq!(
            gamma_skill["metadata"]["skillSourceState"],
            json!("removed")
        );
    });
}

#[test]
fn rollback_on_key_clash() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = Uuid::new_v4();
        let beta = cand(source_id, "beta/SKILL.md", "Beta", "hash-beta");
        let clash_key = beta.new_skill_key.clone().expect("key");
        store
            .create_company_skill_managed(
                company_id,
                &json!({
                    "key": clash_key, "slug": "clash-skill",
                    "name": "Clash", "markdown": "# Clash\n",
                }),
            )
            .await
            .expect("pre-seeded clash skill");
        let err = publish(
            &store,
            company_id,
            input(
                insert_target(source_id),
                vec![
                    cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha"),
                    beta,
                ],
            ),
        )
        .await
        .expect_err("key clash must fail");
        assert!(
            matches!(&err, StoreError::Conflict(_)),
            "expected Conflict, got {err:?}"
        );
        assert_eq!(
            src_text(&store, source_id, "id").await,
            None,
            "inserted source rolled back"
        );
        assert_eq!(
            skill_count(&store, company_id).await,
            1,
            "only pre-seeded skill"
        );
        assert!(
            store
                .list_skill_source_entries(company_id, source_id)
                .await
                .expect("entries")
                .is_empty(),
            "candidate 1 entry rolled back"
        );
        assert!(activity_details(&store, company_id).await.is_empty());
    });
}

#[test]
fn rollback_on_selected_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = Uuid::new_v4();
        let mut inp = input(
            insert_target(source_id),
            vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
        );
        inp.selected_paths.push("ghost/SKILL.md".to_owned());
        let err = publish(&store, company_id, inp)
            .await
            .expect_err("selected-not-found must fail");
        assert!(
            matches!(&err, StoreError::InvalidData(field, msg)
                if field == "selectedPaths"
                    && msg == "A selected skill was not found in this repository scan."),
            "expected verbatim InvalidData, got {err:?}"
        );
        assert_eq!(src_text(&store, source_id, "id").await, None);
        assert_eq!(skill_count(&store, company_id).await, 0);
        assert!(activity_details(&store, company_id).await.is_empty());
    });
}

#[test]
fn rollback_on_revision_and_lease_guards() {
    run(async {
        // Revision mismatch.
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = seed_source_full(&store, company_id, 5, "main", None, None, 0).await;
        let err = publish(
            &store,
            company_id,
            input(
                existing(source_id, 4),
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect_err("revision mismatch must fail");
        assert!(
            matches!(&err, StoreError::Conflict(msg)
                if msg == "Source refresh expired or changed. Try again."),
            "expected verbatim Conflict, got {err:?}"
        );
        assert_eq!(src_int(&store, source_id, "revision").await, Some(5));
        assert_eq!(skill_count(&store, company_id).await, 0);
        assert!(activity_details(&store, company_id).await.is_empty());

        // Expired lease with matching token.
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = seed_source_full(
            &store,
            company_id,
            5,
            "main",
            Some("tok-1"),
            Some("2000-01-01T00:00:00.000Z"),
            0,
        )
        .await;
        let err = publish(
            &store,
            company_id,
            input(
                PublishSourceTarget::Existing {
                    source_id,
                    expected_revision: 5,
                    expected_lease_token: Some("tok-1".to_owned()),
                },
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect_err("expired lease must fail");
        assert!(
            matches!(&err, StoreError::Conflict(msg)
                if msg == "Source refresh expired or changed. Try again."),
            "expected verbatim Conflict, got {err:?}"
        );
        assert_eq!(src_int(&store, source_id, "revision").await, Some(5));
        assert!(activity_details(&store, company_id).await.is_empty());
    });
}

#[test]
fn insert_clash_and_cross_company() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let other_company = make_company(&store, "P38X").await;
        let source_id = Uuid::new_v4();
        publish(
            &store,
            company_id,
            input(
                insert_target(source_id),
                vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect("first publish");

        // Second insert, same url+ref under a new id.
        let second_id = Uuid::new_v4();
        let err = publish(
            &store,
            company_id,
            input(
                insert_target(second_id),
                vec![cand(second_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect_err("insert clash must fail");
        assert!(
            matches!(&err, StoreError::Conflict(msg)
                if msg == "This repository and branch are already in Sources. \
                            Manage its skills there."),
            "expected verbatim Conflict, got {err:?}"
        );
        assert_eq!(src_text(&store, second_id, "id").await, None);
        assert_eq!(src_int(&store, source_id, "revision").await, Some(1));
        assert_eq!(
            store
                .list_skill_source_entries(company_id, source_id)
                .await
                .expect("entries")
                .len(),
            1
        );

        // Cross-company existing source reads as NotFound.
        let foreign_id = seed_source_full(&store, other_company, 0, "main", None, None, 0).await;
        let err = publish(
            &store,
            company_id,
            input(
                existing(foreign_id, 0),
                vec![cand(foreign_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
            ),
        )
        .await
        .expect_err("cross-company must fail");
        assert!(
            matches!(&err, StoreError::NotFound(msg) if msg == "Skill source not found."),
            "expected verbatim NotFound, got {err:?}"
        );
        assert_eq!(skill_count(&store, company_id).await, 1);
    });
}

#[test]
fn entry_overwrite_retains_dangling_skill_id() {
    // GAP-FIX amendment of E38-16: upstream seeds the entry
    // skillId from the prev entry (`skill-sources.ts:158`)
    // and writes that variable verbatim (`:206-208`); only
    // a newly created skill replaces it (`:180`). A
    // dangling prev id (no current resolved) is therefore
    // RETAINED on the error and not-selected arms, and
    // replaced only by a selected non-error create.
    run(async {
        let (store, company_id, source_id, skill_id) = create_one().await;
        let other_company = make_company(&store, "P38Y").await;
        let foreign = store
            .create_company_skill_managed(
                other_company,
                &json!({
                    "key": format!("company/{other_company}/foreign"),
                    "slug": "foreign", "name": "Foreign",
                    "markdown": "# Foreign\n",
                }),
            )
            .await
            .expect("foreign skill");
        let foreign_id = Uuid::parse_str(foreign["id"].as_str().expect("id")).expect("uuid");
        // Dangling-equivalent: prev entry points at a skill
        // this company cannot resolve (FK still satisfied).
        sqlx::query(
            "UPDATE company_skill_source_entries SET skill_id = ? \
             WHERE company_id = ? AND source_id = ?",
        )
        .bind(foreign_id.to_string())
        .bind(company_id.to_string())
        .bind(source_id.to_string())
        .execute(store.pool())
        .await
        .expect("retarget entry");

        // Arm 1: selected + error, no current resolved ->
        // NoSkill, dangling id retained verbatim.
        let mut errored = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        errored.error = Some("boom".to_owned());
        errored.hash = None;
        errored.markdown = None;
        errored.file_inventory = None;
        errored.metadata_overlay = None;
        let outcome = publish(
            &store,
            company_id,
            input(existing(source_id, 1), vec![errored]),
        )
        .await
        .expect("republish errored");
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::NoSkill
        );
        assert_eq!(outcome.per_candidate[0].skill_id, Some(foreign_id));
        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0]["skillId"],
            json!(foreign_id.to_string()),
            "dangling skill_id retained verbatim (upstream :158)"
        );
        assert_eq!(entries[0]["error"], json!("boom"));
        assert_eq!(entries[0]["selection"], json!("selected"));

        // Arm 2: not selected, no current resolved ->
        // NoSkill, dangling id still retained.
        let mut deselected = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        deselected.selection = "excluded".to_owned();
        let outcome = publish(
            &store,
            company_id,
            input(existing(source_id, 2), vec![deselected]),
        )
        .await
        .expect("republish deselected");
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::NoSkill
        );
        assert_eq!(outcome.per_candidate[0].skill_id, Some(foreign_id));
        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries[0]["skillId"], json!(foreign_id.to_string()));
        assert_eq!(entries[0]["selection"], json!("excluded"));

        let skill = store
            .get_company_skill(company_id, skill_id)
            .await
            .expect("skill");
        assert_eq!(
            skill["metadata"]["skillSourceState"],
            json!("synced"),
            "unresolved current skill untouched"
        );

        // Arm 3: selected non-error with no current ->
        // creates a NEW skill and the entry points at it
        // (upstream `:178-180` replacement). Fresh key so
        // the original alpha skill does not clash.
        let mut replacement = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        replacement.new_skill_key = Some("github/repo-1/alpha-replacement".to_owned());
        replacement.slug = Some("alpha-replacement".to_owned());
        let outcome = publish(
            &store,
            company_id,
            input(existing(source_id, 3), vec![replacement]),
        )
        .await
        .expect("republish replacement");
        assert_eq!(
            outcome.per_candidate[0].outcome,
            PublishCandidateKind::Imported
        );
        let new_id = outcome.imported[0];
        assert_ne!(new_id, foreign_id);
        assert_ne!(new_id, skill_id);
        assert_eq!(outcome.per_candidate[0].skill_id, Some(new_id));
        let entries = store
            .list_skill_source_entries(company_id, source_id)
            .await
            .expect("entries");
        assert_eq!(entries[0]["skillId"], json!(new_id.to_string()));
    });
}

#[test]
fn publish_rejects_oversize_before_any_write() {
    // GAP-FIX pre-write caps (mirror sibling
    // `publish_skill_file_version` 10000 files / 100 MiB):
    // oversize file count, inventory bytes, markdown, and
    // candidate count are rejected before the tx begins,
    // so NOTHING is written (no source row, skills,
    // entries, or activity) on any arm.
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = Uuid::new_v4();
        const MAX_BYTES: usize = 100 * 1024 * 1024;
        async fn assert_no_writes(store: &Store, company_id: Uuid, source_id: Uuid) {
            assert_eq!(
                src_text(store, source_id, "id").await,
                None,
                "rejected publish must not insert the source"
            );
            assert_eq!(skill_count(store, company_id).await, 0);
            assert!(
                store
                    .list_skill_source_entries(company_id, source_id)
                    .await
                    .expect("entries")
                    .is_empty()
            );
            assert!(activity_details(store, company_id).await.is_empty());
        }

        // File-count cap: 10001 inventory entries.
        let mut many_files = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        many_files.file_inventory = Some(Value::Array(
            (0..10_001)
                .map(|i| json!({"path": format!("f{i}.md"), "kind": "other", "content": "x"}))
                .collect(),
        ));
        let err = publish(
            &store,
            company_id,
            input(insert_target(source_id), vec![many_files]),
        )
        .await
        .expect_err("file-count cap must reject");
        assert!(
            matches!(&err, StoreError::InvalidData(field, _) if field == "fileInventory"),
            "expected fileInventory InvalidData, got {err:?}"
        );
        assert_no_writes(&store, company_id, source_id).await;

        // Byte cap: single-file content over 100 MiB.
        let mut big_bytes = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        big_bytes.file_inventory = Some(json!([
            {"path": "SKILL.md", "kind": "skill", "content": "x".repeat(MAX_BYTES + 1)}
        ]));
        let err = publish(
            &store,
            company_id,
            input(insert_target(source_id), vec![big_bytes]),
        )
        .await
        .expect_err("byte cap must reject");
        assert!(
            matches!(&err, StoreError::InvalidData(field, _) if field == "fileInventory"),
            "expected fileInventory InvalidData, got {err:?}"
        );
        assert_no_writes(&store, company_id, source_id).await;

        // Markdown cap: markdown over 100 MiB (inventory small).
        let mut big_markdown = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        big_markdown.markdown = Some("x".repeat(MAX_BYTES + 1));
        let err = publish(
            &store,
            company_id,
            input(insert_target(source_id), vec![big_markdown]),
        )
        .await
        .expect_err("markdown cap must reject");
        assert!(
            matches!(&err, StoreError::InvalidData(field, _) if field == "markdown"),
            "expected markdown InvalidData, got {err:?}"
        );
        assert_no_writes(&store, company_id, source_id).await;

        // Candidate-count cap: 10001 candidates.
        let many_candidates: Vec<PublishCandidateInput> = (0..10_001)
            .map(|i| {
                let mut c = cand(source_id, &format!("s{i}/SKILL.md"), "S", "hash-s");
                c.selection = "new".to_owned();
                c
            })
            .collect();
        let err = publish(
            &store,
            company_id,
            input(insert_target(source_id), many_candidates),
        )
        .await
        .expect_err("candidate-count cap must reject");
        assert!(
            matches!(&err, StoreError::InvalidData(field, _) if field == "candidates"),
            "expected candidates InvalidData, got {err:?}"
        );
        assert_no_writes(&store, company_id, source_id).await;
    });
}

#[test]
fn publish_accepts_inventory_at_file_cap() {
    // Boundary: exactly 10000 files is accepted (cap is
    // strictly-greater, mirroring the sibling op).
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = Uuid::new_v4();
        let mut at_cap = cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha");
        at_cap.file_inventory = Some(Value::Array(
            (0..10_000)
                .map(|i| json!({"path": format!("f{i}.md"), "kind": "other", "content": "x"}))
                .collect(),
        ));
        let outcome = publish(
            &store,
            company_id,
            input(insert_target(source_id), vec![at_cap]),
        )
        .await
        .expect("at-cap publish");
        assert_eq!(outcome.imported.len(), 1);
        let versions = store
            .list_skill_versions(company_id, outcome.imported[0])
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(
            versions[0]["fileInventory"]
                .as_array()
                .expect("array")
                .len(),
            10_000
        );
    });
}

#[test]
fn stamp_details() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = make_company(&store, "P38").await;
        let source_id = seed_source_full(
            &store,
            company_id,
            7,
            "HEAD",
            Some("tok-1"),
            Some("2999-01-01T00:00:00.000Z"),
            3,
        )
        .await;
        sqlx::query("UPDATE company_skill_sources SET last_error = 'old error' WHERE id = ?")
            .bind(source_id.to_string())
            .execute(store.pool())
            .await
            .expect("seed last_error");
        let mut inp = input(
            PublishSourceTarget::Existing {
                source_id,
                expected_revision: 7,
                expected_lease_token: Some("tok-1".to_owned()),
            },
            vec![cand(source_id, "alpha/SKILL.md", "Alpha", "hash-alpha")],
        );
        inp.stamp.tree_sha = None;
        publish(&store, company_id, inp).await.expect("publish");

        assert_eq!(
            src_text(&store, source_id, "tracking_ref").await.as_deref(),
            Some("HEAD"),
            "stored HEAD preserved over stamp value"
        );
        assert_eq!(
            src_text(&store, source_id, "last_scan_tree_sha").await,
            None
        );
        assert_eq!(src_int(&store, source_id, "failure_count").await, Some(0));
        assert_eq!(src_text(&store, source_id, "lease_token").await, None);
        assert_eq!(src_text(&store, source_id, "lease_expires_at").await, None);
        assert_eq!(src_text(&store, source_id, "last_error").await, None);
        assert_eq!(src_int(&store, source_id, "revision").await, Some(8));
        assert_eq!(
            src_text(&store, source_id, "last_scan_commit")
                .await
                .as_deref(),
            Some(COMMIT)
        );
        let success = src_text(&store, source_id, "last_success_at")
            .await
            .expect("last_success_at");
        let next = src_text(&store, source_id, "next_sync_at")
            .await
            .expect("next_sync_at");
        let success_at = OffsetDateTime::parse(&success, &Rfc3339).expect("success time");
        let next_at = OffsetDateTime::parse(&next, &Rfc3339).expect("next time");
        assert_eq!(next_at - success_at, time::Duration::minutes(5));
    });
}
