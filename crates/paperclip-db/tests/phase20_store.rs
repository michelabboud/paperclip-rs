//! Phase 20 B2 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase20-contract.md` section 5.2
//! pin 6, store cases S1-S10): `rename_company_skill`
//! happy path with committed version (frontmatter rewrite
//! in column + version append per amendment B20-A:
//! identical content reuses the current version, changed
//! content appends revision max+1 and flips
//! `current_version_id`, prior revisions preserved), slug
//! derivation/normalization, slug+key collisions (one exact
//! message), cross-company allowance, OCC (incl.
//! NULL-current), no-op short-circuit, agent
//! `desiredSkills` reassignments across matcher arms
//! (string/object/slug/last-segment/terminated), NULL-
//! current mint-rev1 rename, collision rollback,
//! absent/cross-company `NotFound`, and serialized-tx
//! concurrency (S10, gap-fix).
//!
//! All stores are in-memory this file creates itself; no
//! ports, no `DATABASE_URL`, no existing DB is touched.

use std::future::Future;

use paperclip_db::{Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, Company};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

fn uuid_of(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("uuid")
}

fn skill_id_of(skill: &Value) -> Uuid {
    uuid_of(skill["id"].as_str().expect("skill id"))
}

fn version_id_of(skill: &Value) -> Uuid {
    uuid_of(skill["currentVersionId"].as_str().expect("version id"))
}

async fn managed_skill(
    store: &Store,
    company_id: Uuid,
    slug: &str,
    name: &str,
    markdown: &str,
) -> Value {
    let key = format!("company/{company_id}/{slug}");
    store
        .create_company_skill_managed(
            company_id,
            &json!({
                "key": key, "slug": slug, "name": name, "markdown": markdown,
            }),
        )
        .await
        .expect("create managed skill")
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str, config: Value) -> Uuid {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter"),
            &config,
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
        .id
}

async fn agent_config(store: &Store, agent_id: Uuid) -> Value {
    store
        .get_agent(agent_id)
        .await
        .expect("get agent")
        .adapter_config
}

async fn inventory_raw(store: &Store, version_id: Uuid) -> String {
    sqlx::query_scalar("SELECT file_inventory_json FROM company_skill_versions WHERE id = ?")
        .bind(version_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("inventory raw")
}

async fn agent_config_raw(store: &Store, agent_id: Uuid) -> String {
    sqlx::query_scalar("SELECT adapter_config FROM agents WHERE id = ?")
        .bind(agent_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("agent config raw")
}

fn expect_conflict(err: StoreError, message: &str) {
    match err {
        StoreError::Conflict(found) => assert_eq!(found, message),
        other => panic!("expected Conflict({message:?}), got {other:?}"),
    }
}

const OCC_MESSAGE: &str = "Skill version changed. Read the current version before retrying.";

// S1: happy rename with committed version.
#[test]
fn rename_happy_with_version_rewrites_column_and_inventory() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20A").await;
        let markdown = "---\nname: Old Name\ndescription: keep me\n---\n# Body\n";
        let skill = managed_skill(&store, company.id, "old-skill", "Old Name", markdown).await;
        let skill_id = skill_id_of(&skill);
        let version_id = version_id_of(&skill);
        let inventory = json!([
            { "path": "SKILL.md", "kind": "skill", "content": markdown },
            { "path": "notes.txt", "kind": "file", "content": "keep-bytes" },
        ]);
        sqlx::query("UPDATE company_skill_versions SET file_inventory_json = ? WHERE id = ?")
            .bind(inventory.to_string())
            .bind(version_id.to_string())
            .execute(store.pool())
            .await
            .expect("seed inventory");
        let new_key = format!("company/{}/new-skill", company.id);
        let result = store
            .rename_company_skill(
                company.id,
                skill_id,
                "New Name",
                Some("new-skill"),
                Some(version_id),
            )
            .await
            .expect("rename");
        let rewritten = "---\nname: New Name\ndescription: keep me\n---\n# Body\n";
        assert_eq!(result["previousName"], json!("Old Name"));
        assert_eq!(result["previousSlug"], json!("old-skill"));
        assert_eq!(
            result["previousKey"],
            json!(format!("company/{}/old-skill", company.id))
        );
        assert_eq!(result["reassignments"], json!([]));
        assert_eq!(result["skill"]["name"], json!("New Name"));
        assert_eq!(result["skill"]["slug"], json!("new-skill"));
        assert_eq!(result["skill"]["key"], json!(new_key));
        assert_eq!(result["skill"]["markdown"], json!(rewritten));
        // B20-A amendment: changed SKILL.md content appends a
        // new revision and flips current_version_id (upstream
        // managed publish); the prior revision is preserved
        // byte-untouched.
        assert_ne!(
            result["skill"]["currentVersionId"],
            json!(version_id.to_string())
        );
        let listed = store
            .list_skill_versions(company.id, skill_id)
            .await
            .expect("versions");
        assert_eq!(listed.len(), 2, "rename appends a new revision");
        let mut revisions: Vec<i64> = listed
            .iter()
            .map(|v| v["revisionNumber"].as_i64().expect("revision"))
            .collect();
        revisions.sort_unstable();
        assert_eq!(revisions, vec![1, 2]);
        for version in &listed {
            if version["revisionNumber"] == json!(1) {
                assert_eq!(version["id"], json!(version_id.to_string()));
                assert_eq!(
                    version["fileInventory"][0]["content"],
                    json!(markdown),
                    "prior revision inventory untouched"
                );
            } else {
                assert_eq!(version["id"], result["skill"]["currentVersionId"]);
                assert_eq!(version["fileInventory"][0]["content"], json!(rewritten));
                assert_eq!(
                    version["fileInventory"][1],
                    json!({ "path": "notes.txt", "kind": "file", "content": "keep-bytes" })
                );
            }
        }
        let fetched = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("fetch");
        assert_eq!(fetched, result["skill"]);
    });
}

// S2: slug derivation from name, supplied-slug normalization,
// upstream empty-slug fallback chain, un-derivable name error.
#[test]
fn rename_slug_derivation_and_normalization() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20B").await;
        let skill = managed_skill(
            &store,
            company.id,
            "a-skill",
            "A Skill",
            "---\nname: A Skill\n---\nbody\n",
        )
        .await;
        let skill_id = skill_id_of(&skill);
        // slug None derives from the trimmed name.
        let derived = store
            .rename_company_skill(company.id, skill_id, "Ship PR", None, None)
            .await
            .expect("derive from name");
        assert_eq!(derived["skill"]["slug"], json!("ship-pr"));
        assert_eq!(
            derived["skill"]["key"],
            json!(format!("company/{}/ship-pr", company.id))
        );
        // Supplied slug normalizes like the name would.
        let normalized = store
            .rename_company_skill(company.id, skill_id, "Other", Some("Ship  PR!"), None)
            .await
            .expect("normalize supplied slug");
        assert_eq!(normalized["skill"]["slug"], json!("ship-pr"));
        assert_eq!(normalized["skill"]["name"], json!("Other"));
        // A supplied slug normalizing empty falls back to the
        // name-derived slug (upstream ?? chain).
        let fallback = store
            .rename_company_skill(company.id, skill_id, "Good Name", Some("!!!"), None)
            .await
            .expect("fallback to name slug");
        assert_eq!(fallback["skill"]["slug"], json!("good-name"));
        // Un-derivable name (and no usable slug) is InvalidData
        // carrying the exact upstream string; row untouched.
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("before");
        let err = store
            .rename_company_skill(company.id, skill_id, "!!!", None, None)
            .await
            .expect_err("un-derivable slug must fail");
        match err {
            StoreError::InvalidData(field, message) => {
                assert_eq!(field, "name");
                assert_eq!(
                    message,
                    "Skill name must contain at least one letter or number."
                );
            }
            other => panic!("expected InvalidData, got {other:?}"),
        }
        let after = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("after");
        assert_eq!(after, before);
    });
}

// S3 (slug arm): collision with another skill's slug.
#[test]
fn rename_slug_collision_conflict_unchanged() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20C").await;
        managed_skill(&store, company.id, "alpha", "Alpha", "alpha body").await;
        let target = managed_skill(
            &store,
            company.id,
            "target",
            "Target",
            "---\nname: Target\n---\nbody\n",
        )
        .await;
        let target_id = skill_id_of(&target);
        let version_id = version_id_of(&target);
        let old_key = format!("company/{}/target", company.id);
        let agent_id = make_agent(
            &store,
            company.id,
            "Holder",
            json!({"paperclipSkillSync": {"desiredSkills": [old_key]}}),
        )
        .await;
        let before = store
            .get_company_skill(company.id, target_id)
            .await
            .expect("before");
        let inventory_before = inventory_raw(&store, version_id).await;
        let agent_before = agent_config_raw(&store, agent_id).await;
        let err = store
            .rename_company_skill(company.id, target_id, "Renamed", Some("alpha"), None)
            .await
            .expect_err("slug collision must fail");
        expect_conflict(err, "A company skill with slug \"alpha\" already exists.");
        let after = store
            .get_company_skill(company.id, target_id)
            .await
            .expect("after");
        assert_eq!(after, before);
        assert_eq!(inventory_raw(&store, version_id).await, inventory_before);
        assert_eq!(agent_config_raw(&store, agent_id).await, agent_before);
    });
}

// S3 (key arm): new key collides while slug differs; the same
// slug-named message is pinned byte-exact for both arms.
#[test]
fn rename_key_collision_same_message() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20D").await;
        let holder_key = format!("company/{}/gamma", company.id);
        store
            .create_company_skill_managed(
                company.id,
                &json!({
                    "key": holder_key, "slug": "other-slug",
                    "name": "Holder", "markdown": "holder body",
                }),
            )
            .await
            .expect("holder skill");
        let target = managed_skill(&store, company.id, "target2", "Target2", "body").await;
        let target_id = skill_id_of(&target);
        let before = store
            .get_company_skill(company.id, target_id)
            .await
            .expect("before");
        let err = store
            .rename_company_skill(company.id, target_id, "T", Some("gamma"), None)
            .await
            .expect_err("key collision must fail");
        expect_conflict(err, "A company skill with slug \"gamma\" already exists.");
        let after = store
            .get_company_skill(company.id, target_id)
            .await
            .expect("after");
        assert_eq!(after, before);
    });
}

// S3 (cross-company): the same slug in another company is fine.
#[test]
fn rename_cross_company_same_slug_allowed() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let first = make_company(&store, "P20E").await;
        let second = make_company(&store, "P20F").await;
        managed_skill(&store, second.id, "beta", "Foreign Beta", "body").await;
        let target = managed_skill(&store, first.id, "target", "Target", "body").await;
        let result = store
            .rename_company_skill(first.id, skill_id_of(&target), "Target", Some("beta"), None)
            .await
            .expect("cross-company slug must not collide");
        assert_eq!(result["skill"]["slug"], json!("beta"));
        assert_eq!(
            result["skill"]["key"],
            json!(format!("company/{}/beta", first.id))
        );
    });
}

// S4: OCC match passes, mismatch conflicts with zero writes.
#[test]
fn rename_occ_match_ok_mismatch_conflict() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20G").await;
        let skill = managed_skill(&store, company.id, "occ-skill", "Occ", "body").await;
        let skill_id = skill_id_of(&skill);
        let version_id = version_id_of(&skill);
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("before");
        let err = store
            .rename_company_skill(
                company.id,
                skill_id,
                "Occ Renamed",
                Some("occ-renamed"),
                Some(Uuid::now_v7()),
            )
            .await
            .expect_err("OCC mismatch must fail");
        expect_conflict(err, OCC_MESSAGE);
        let after = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("after");
        assert_eq!(after, before);
        let ok = store
            .rename_company_skill(
                company.id,
                skill_id,
                "Occ Renamed",
                Some("occ-renamed"),
                Some(version_id),
            )
            .await
            .expect("OCC match must pass");
        assert_eq!(ok["skill"]["name"], json!("Occ Renamed"));
        assert_eq!(
            ok["skill"]["currentVersionId"],
            json!(version_id.to_string())
        );
    });
}

// S4 (NULL current): any supplied expectation mismatches a
// NULL `current_version_id` and conflicts with zero writes.
#[test]
fn rename_occ_null_current_with_expected_conflicts() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20H").await;
        let seeded_key = format!("company/{}/seeded", company.id);
        let skill_id = store
            .insert_company_skill(
                company.id,
                &seeded_key,
                "Seeded",
                "---\nname: Seeded\n---\nbody\n",
            )
            .await
            .expect("seed skill");
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("before");
        assert_eq!(before["currentVersionId"], Value::Null);
        let err = store
            .rename_company_skill(
                company.id,
                skill_id,
                "Seeded New",
                Some("seeded-new"),
                Some(Uuid::now_v7()),
            )
            .await
            .expect_err("NULL-current OCC must fail");
        expect_conflict(err, OCC_MESSAGE);
        let after = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("after");
        assert_eq!(after, before);
    });
}

// S5: normalized-identical rename short-circuits with zero
// writes (row, inventory, and agent configs byte-unchanged).
#[test]
fn rename_noop_short_circuits() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20I").await;
        let markdown = "---\nname:   Padded Name\n---\nbody\n";
        let skill = managed_skill(&store, company.id, "padded", "Padded Name", markdown).await;
        let skill_id = skill_id_of(&skill);
        let version_id = version_id_of(&skill);
        let old_key = format!("company/{}/padded", company.id);
        let agent_id = make_agent(
            &store,
            company.id,
            "Holder",
            json!({"paperclipSkillSync": {"desiredSkills": [old_key]}}),
        )
        .await;
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("before");
        let inventory_before = inventory_raw(&store, version_id).await;
        let agent_before = agent_config_raw(&store, agent_id).await;
        let result = store
            .rename_company_skill(
                company.id,
                skill_id,
                "Padded Name",
                Some("  Padded!! "),
                None,
            )
            .await
            .expect("no-op rename");
        assert_eq!(result["previousName"], result["skill"]["name"]);
        assert_eq!(result["previousSlug"], result["skill"]["slug"]);
        assert_eq!(result["previousKey"], result["skill"]["key"]);
        assert_eq!(result["reassignments"], json!([]));
        assert_eq!(result["skill"], before, "no-op writes nothing");
        assert_eq!(result["skill"]["markdown"], json!(markdown));
        assert_eq!(inventory_raw(&store, version_id).await, inventory_before);
        assert_eq!(agent_config_raw(&store, agent_id).await, agent_before);
    });
}

// S6: reassignments across matcher arms. The skill slug
// ("display-old") differs from the key last segment
// ("key-old") so the slug-arm and last-segment-arm agents
// are distinguishable fixtures.
#[test]
fn rename_reassignments_matcher_arms() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20J").await;
        let old_key = format!("company/{}/key-old", company.id);
        let skill = store
            .create_company_skill_managed(
                company.id,
                &json!({
                    "key": old_key.clone(), "slug": "display-old",
                    "name": "Old", "markdown": "---\nname: Old\n---\nbody\n",
                }),
            )
            .await
            .expect("managed skill");
        let skill_id = skill_id_of(&skill);
        let version_id = version_id_of(&skill);
        let new_key = format!("company/{}/new-skill", company.id);

        let string_agent = make_agent(
            &store,
            company.id,
            "String Entry",
            json!({
                "custom": 1,
                "paperclipSkillSync": {"desiredSkills": [old_key.clone()]},
            }),
        )
        .await;
        let object_agent = make_agent(
            &store,
            company.id,
            "Object Entry",
            json!({
                "paperclipSkillSync": {"desiredSkills": [
                    {"key": old_key.clone(), "versionId": version_id.to_string(), "extra": "keep"},
                ]},
            }),
        )
        .await;
        let other_key = format!("company/{}/other", company.id);
        let non_matching = make_agent(
            &store,
            company.id,
            "Non Matching",
            json!({
                "note": "x",
                "paperclipSkillSync": {"desiredSkills": [other_key]},
            }),
        )
        .await;
        let non_matching_before = agent_config_raw(&store, non_matching).await;
        let terminated_agent = make_agent(
            &store,
            company.id,
            "Terminated",
            json!({"paperclipSkillSync": {"desiredSkills": [old_key.clone()]}}),
        )
        .await;
        sqlx::query("UPDATE agents SET status = 'terminated' WHERE id = ?")
            .bind(terminated_agent.to_string())
            .execute(store.pool())
            .await
            .expect("terminate agent");
        let slug_agent = make_agent(
            &store,
            company.id,
            "Slug Entry",
            json!({"paperclipSkillSync": {"desiredSkills": ["display-old"]}}),
        )
        .await;
        let last_segment_agent = make_agent(
            &store,
            company.id,
            "Last Segment Entry",
            json!({"paperclipSkillSync": {"desiredSkills": ["key-old"]}}),
        )
        .await;

        let result = store
            .rename_company_skill(company.id, skill_id, "New", Some("new-skill"), None)
            .await
            .expect("rename");
        assert_eq!(result["previousSlug"], json!("display-old"));
        assert_eq!(result["previousKey"], json!(old_key));

        let string_config = agent_config(&store, string_agent).await;
        assert_eq!(
            string_config["paperclipSkillSync"]["desiredSkills"],
            json!([new_key.clone()]),
            "string entry stays a string"
        );
        assert_eq!(string_config["custom"], json!(1));

        let object_config = agent_config(&store, object_agent).await;
        let entry = &object_config["paperclipSkillSync"]["desiredSkills"][0];
        assert_eq!(entry["key"], json!(new_key));
        assert_eq!(entry["versionId"], json!(version_id.to_string()));
        assert_eq!(entry["extra"], json!("keep"));

        assert_eq!(
            agent_config_raw(&store, non_matching).await,
            non_matching_before,
            "non-matching agent byte-identical"
        );

        for agent_id in [terminated_agent, slug_agent, last_segment_agent] {
            let config = agent_config(&store, agent_id).await;
            assert_eq!(
                config["paperclipSkillSync"]["desiredSkills"],
                json!([new_key.clone()]),
                "agent {agent_id} rewritten"
            );
        }

        let expected_ids: Vec<Uuid> = {
            let mut ids = vec![
                string_agent,
                object_agent,
                terminated_agent,
                slug_agent,
                last_segment_agent,
            ];
            ids.sort_by_key(|id| id.to_string());
            ids
        };
        let reassignments = result["reassignments"].as_array().expect("array");
        assert_eq!(reassignments.len(), expected_ids.len());
        for (reassignment, expected_id) in reassignments.iter().zip(expected_ids.iter()) {
            assert_eq!(
                reassignment["agentId"],
                json!(expected_id.to_string()),
                "reassignments in id order"
            );
            assert_eq!(reassignment["previousSkillKey"], json!(old_key));
            assert_eq!(reassignment["nextSkillKey"], json!(new_key));
        }
    });
}

// S7: NULL-current seeded row renames and mints revision 1
// from the single-file markdown fallback (B20-A amendment;
// upstream managed 422 not carried — recorded divergence).
#[test]
fn rename_null_current_mints_rev1() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20K").await;
        let seeded_key = format!("company/{}/seeded", company.id);
        let markdown = "---\nname: Seeded Old\n---\nbody\n";
        let skill_id = store
            .insert_company_skill(company.id, &seeded_key, "Seeded Old", markdown)
            .await
            .expect("seed skill");
        let result = store
            .rename_company_skill(company.id, skill_id, "Seeded New", Some("seeded-new"), None)
            .await
            .expect("rename");
        assert_eq!(result["previousName"], json!("Seeded Old"));
        assert_eq!(result["previousSlug"], json!(seeded_key));
        assert_eq!(result["previousKey"], json!(seeded_key));
        assert_eq!(result["skill"]["name"], json!("Seeded New"));
        assert_eq!(result["skill"]["slug"], json!("seeded-new"));
        assert_eq!(
            result["skill"]["key"],
            json!(format!("company/{}/seeded-new", company.id))
        );
        assert_eq!(
            result["skill"]["markdown"],
            json!("---\nname: Seeded New\n---\nbody\n")
        );
        assert_ne!(result["skill"]["currentVersionId"], Value::Null);
        let versions = store
            .list_skill_versions(company.id, skill_id)
            .await
            .expect("versions");
        assert_eq!(versions.len(), 1, "revision 1 minted (B20-A)");
        assert_eq!(versions[0]["revisionNumber"], json!(1));
        assert_eq!(versions[0]["id"], result["skill"]["currentVersionId"]);
        assert_eq!(versions[0]["fileInventory"][0]["path"], json!("SKILL.md"));
        assert_eq!(
            versions[0]["fileInventory"][0]["content"],
            json!("---\nname: Seeded New\n---\nbody\n")
        );
    });
}

// S8: a colliding rename rolls back skill, version, and
// agent writes together (poison via collision).
#[test]
fn rename_collision_rolls_back_agents_and_version() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20L").await;
        managed_skill(&store, company.id, "taken", "Taken", "body").await;
        let target = managed_skill(
            &store,
            company.id,
            "rollback-target",
            "Rollback Target",
            "---\nname: Rollback Target\n---\nbody\n",
        )
        .await;
        let target_id = skill_id_of(&target);
        let version_id = version_id_of(&target);
        let old_key = format!("company/{}/rollback-target", company.id);
        let agent_id = make_agent(
            &store,
            company.id,
            "Holder",
            json!({
                "paperclipSkillSync": {"desiredSkills": [
                    {"key": old_key, "versionId": version_id.to_string()},
                ]},
            }),
        )
        .await;
        let row_before = store
            .get_company_skill(company.id, target_id)
            .await
            .expect("before");
        let inventory_before = inventory_raw(&store, version_id).await;
        let agent_before = agent_config_raw(&store, agent_id).await;
        let err = store
            .rename_company_skill(company.id, target_id, "New", Some("taken"), None)
            .await
            .expect_err("collision must fail");
        expect_conflict(err, "A company skill with slug \"taken\" already exists.");
        assert_eq!(
            store
                .get_company_skill(company.id, target_id)
                .await
                .expect("after"),
            row_before
        );
        assert_eq!(inventory_raw(&store, version_id).await, inventory_before);
        assert_eq!(agent_config_raw(&store, agent_id).await, agent_before);
    });
}

// S9: absent and cross-company skills are NotFound.
#[test]
fn rename_absent_and_cross_company_not_found() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P20M").await;
        let other = make_company(&store, "P20N").await;
        let absent = Uuid::now_v7();
        let err = store
            .rename_company_skill(company.id, absent, "X", Some("x"), None)
            .await
            .expect_err("absent skill must fail");
        match err {
            StoreError::NotFound(message) => {
                assert_eq!(message, format!("company skill {absent}"))
            }
            other_err => panic!("expected NotFound, got {other_err:?}"),
        }
        let skill = managed_skill(&store, company.id, "mine", "Mine", "body").await;
        let skill_id = skill_id_of(&skill);
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("before");
        let err = store
            .rename_company_skill(other.id, skill_id, "X", Some("x"), None)
            .await
            .expect_err("cross-company skill must fail");
        match err {
            StoreError::NotFound(message) => {
                assert_eq!(message, format!("company skill {skill_id}"))
            }
            other_err => panic!("expected NotFound, got {other_err:?}"),
        }
        assert_eq!(
            store
                .get_company_skill(company.id, skill_id)
                .await
                .expect("after"),
            before
        );
    });
}

// S10 (Phase 20 security review MEDIUM): the rename tx is
// serialized (`BEGIN IMMEDIATE` on SQLite), so a rename in
// flight when a concurrent actor commits a version append +
// flip re-reads only after that commit and its stale
// `expectedVersionId` fails loud OCC — never a lost update
// (deferred tx) or a bare 500 on the revision UNIQUE clash.
// File-backed store (pool > 1) so the lock is cross-
// connection; the concurrent actor holds `BEGIN IMMEDIATE`
// on its own pooled connection while the rename runs on a
// thread with its own runtime.
#[test]
fn rename_serialized_against_concurrent_append() {
    run(async {
        sqlx::any::install_default_drivers();
        let db_path = std::env::temp_dir().join(format!(
            "paperclip-phase20-rename-race-{}-{}.db",
            std::process::id(),
            Uuid::now_v7()
        ));
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let store = Store::connect(&url).await.expect("connect file store");
        let company = make_company(&store, "P20R").await;
        let markdown = "---\nname: Old Name\n---\n# Body\n";
        let skill = managed_skill(&store, company.id, "race-skill", "Old Name", markdown).await;
        let skill_id = skill_id_of(&skill);
        let v1 = version_id_of(&skill);

        // Concurrent actor: rev2 append + flip under an
        // immediate write lock, held across the rename below.
        let mut ext = store.pool().acquire().await.expect("acquire ext");
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *ext)
            .await
            .expect("begin immediate");
        let v2 = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO company_skill_versions (id, company_id, company_skill_id, \
             revision_number, label, release_id, release_name, released_at, \
             file_inventory_json, author_agent_id, author_user_id, created_at) \
             SELECT ?, company_id, company_skill_id, 2, label, release_id, \
             release_name, released_at, file_inventory_json, author_agent_id, \
             author_user_id, created_at \
             FROM company_skill_versions WHERE id = ?",
        )
        .bind(v2.to_string())
        .bind(v1.to_string())
        .execute(&mut *ext)
        .await
        .expect("insert rev2");
        let concurrent_md = "---\nname: Concurrent Name\n---\n# Body\n";
        sqlx::query(
            "UPDATE company_skills SET name = ?, markdown = ?, current_version_id = ? \
             WHERE id = ? AND company_id = ?",
        )
        .bind("Concurrent Name")
        .bind(concurrent_md)
        .bind(v2.to_string())
        .bind(skill_id.to_string())
        .bind(company.id.to_string())
        .execute(&mut *ext)
        .await
        .expect("flip current");

        // Rename with the now-stale V1 expectation, in flight
        // while the concurrent actor still holds the lock.
        let store2 = store.clone();
        let rename_thread = std::thread::spawn(move || {
            sqlx::test_block_on(async move {
                store2
                    .rename_company_skill(
                        company.id,
                        skill_id,
                        "My Rename",
                        Some("my-rename"),
                        Some(v1),
                    )
                    .await
            })
        });
        std::thread::sleep(std::time::Duration::from_millis(500));
        sqlx::query("COMMIT")
            .execute(&mut *ext)
            .await
            .expect("commit concurrent actor");
        drop(ext);

        let result = rename_thread.join().expect("rename thread");
        let err = result.expect_err("stale OCC rename must fail loud");
        expect_conflict(err, OCC_MESSAGE);
        let fetched = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("fetch");
        assert_eq!(fetched["name"], json!("Concurrent Name"));
        assert_eq!(fetched["slug"], json!("race-skill"));
        assert_eq!(fetched["currentVersionId"], json!(v2.to_string()));
        let listed = store
            .list_skill_versions(company.id, skill_id)
            .await
            .expect("versions");
        assert_eq!(listed.len(), 2, "no third revision from the loser");
    });
}
