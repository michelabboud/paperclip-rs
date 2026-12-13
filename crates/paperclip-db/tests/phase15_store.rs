//! Phase 15 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase15-contract.md` sections 5.1/5.2;
//! no migration — 0042 stays free).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. These pin the L-DB store ops:
//! `delete_company_skill_guarded` (in-tx protected recheck over
//! absent/malformed/pinning-version pin sets, in-tx usage
//! recheck with sorted names, clean cascade + pre-delete
//! equality, cross-company/second-delete `NotFound`, the
//! after-precheck TOCTOU proxy), the pure
//! `desired_entry_for_skill_config` matcher semantics,
//! `list_issue_descendant_ids` (BFS order, cycle-safe,
//! company-scoped, leaf empty), and
//! `execute_decision_cancel_tree_effect` (happy reverse-order
//! cancel with a single target comment, stale-tree skips,
//! missing/cross-company references, legacy missing scope,
//! origin deny, claim-once replay). Route-level coverage is
//! the server lanes' tests.

use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError, desired_entry_for_skill_config};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::Row as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-06-01T12:00:00.000Z";

fn stamp_of(value: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("canonical stamp")
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
}

async fn make_agent_config(store: &Store, company_id: Uuid, name: &str, config: &Value) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            config,
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent")
}

#[allow(clippy::too_many_arguments)]
async fn make_issue_opts(
    store: &Store,
    company_id: Uuid,
    title: &str,
    parent_id: Option<Uuid>,
    assignee_agent_id: Option<Uuid>,
) -> Issue {
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    make_issue_opts(store, company_id, title, None, agent).await
}

async fn seed_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    status: &str,
    finished_at: Option<&str>,
    snapshot: Option<Value>,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
         status, finished_at, context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(status)
    .bind(finished_at)
    .bind(snapshot.map(|value| value.to_string()))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn make_decision(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Uuid,
    run_id: Uuid,
    targets: &[Uuid],
) -> Uuid {
    let decision = store
        .create_decision(
            paperclip_domain::new_id(),
            company_id,
            None,
            agent_id,
            issue_id,
            run_id,
            Some("rule-1"),
            "Choose",
            "body",
            &json!([{ "id": "approve", "label": "Approve", "effects": [] }]),
            None,
            "2999-01-01T00:00:00Z",
            None,
            "decision-spec-v1.deadbeef",
            &json!({}),
            "none",
            &json!({ "source": "test" }),
            targets,
        )
        .await
        .expect("create decision");
    let decision_id = Uuid::parse_str(decision["id"].as_str().expect("id")).expect("uuid");
    let key = format!("decide-{decision_id}");
    store
        .claim_decision_decide(
            decision_id,
            "approve",
            &json!({}),
            "user-1",
            Some(&key),
            false,
            None,
            &json!({ "source": "test" }),
        )
        .await
        .expect("claim decide");
    decision_id
}

async fn fresh_stamp(store: &Store, issue_id: Uuid) -> String {
    stamp_of(store.get_issue(issue_id).await.expect("issue").updated_at)
}

async fn make_skill(store: &Store, company_id: Uuid, key: &str, slug: &str, name: &str) -> Uuid {
    let row = store
        .create_company_skill_managed(
            company_id,
            &json!({
                "key": key,
                "slug": slug,
                "name": name,
                "markdown": "# Skill",
            }),
        )
        .await
        .expect("managed skill");
    Uuid::parse_str(row["id"].as_str().expect("id")).expect("uuid")
}

async fn seed_skill_version(store: &Store, company_id: Uuid, skill_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    // Managed-skill creation already seeds revision 1, so this
    // continues the sequence instead of colliding with it.
    sqlx::query(
        "INSERT INTO company_skill_versions \
         (id, company_id, company_skill_id, revision_number, created_at) \
         VALUES (?, ?, ?, \
         (SELECT COALESCE(MAX(revision_number), 0) + 1 FROM company_skill_versions \
          WHERE company_skill_id = ?), ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .bind(skill_id.to_string())
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed skill version");
    id
}

async fn skill_children_count(
    store: &Store,
    company_id: Uuid,
    skill_id: Uuid,
) -> (i64, i64, i64, i64) {
    let versions: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_versions \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("versions count");
    let stars: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_stars \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("stars count");
    let comments: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM company_skill_comments \
         WHERE company_id = ? AND company_skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("comments count");
    let links: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM responsibility_links \
         WHERE company_id = ? AND skill_id = ?",
    )
    .bind(company_id.to_string())
    .bind(skill_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("links count");
    (versions, stars, comments, links)
}

/// One cancel-tree scenario company: origin agent + origin
/// issue + running run + root issue + a claimed decision
/// targeting the root. Returns
/// `(company_id, run_id, decision_id, root_id, agent_id)`;
/// tests add tree children under the root afterwards,
/// assigned to the origin agent (GAP-FIX: the executor now
/// requires every referenced issue to be assigned to the
/// origin agent).
async fn seed_cancel_tree(store: &Store, prefix: &str) -> (Uuid, Uuid, Uuid, Uuid, Uuid) {
    let company = make_company(store, prefix).await;
    let agent = make_agent_config(store, company.id, "Origin Agent", &json!({})).await;
    let origin = make_issue(store, company.id, "Origin", Some(agent.id)).await;
    let run_id = seed_run(
        store,
        company.id,
        agent.id,
        "running",
        None,
        Some(json!({ "origin": "test" })),
    )
    .await;
    let root = make_issue(store, company.id, "Root", Some(agent.id)).await;
    let decision_id =
        make_decision(store, company.id, agent.id, origin.id, run_id, &[root.id]).await;
    (company.id, run_id, decision_id, root.id, agent.id)
}

/// One `execute_decision_cancel_tree_effect` call at index 0
/// with the pinned executor comment/client-request shape.
async fn run_cancel(
    store: &Store,
    decision_id: Uuid,
    company_id: Uuid,
    target: Uuid,
    signed: Option<&[Uuid]>,
    run_id: Uuid,
    expected: Option<&str>,
) -> Value {
    let details = json!({ "source": "test" });
    let client_request_id = format!("decision-effect:{decision_id}:0");
    store
        .execute_decision_cancel_tree_effect(
            decision_id,
            0,
            company_id,
            target,
            signed,
            "Cancel it.",
            "user-9",
            run_id,
            expected,
            &client_request_id,
            &details,
        )
        .await
        .expect("cancel effect")
        .0
}

async fn status_and_cancelled_at(store: &Store, issue_id: Uuid) -> (String, Option<String>) {
    let row = sqlx::query("SELECT status, cancelled_at FROM issues WHERE id = ?")
        .bind(issue_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("issue row");
    (
        row.try_get::<String, _>("status").expect("status"),
        row.try_get::<Option<String>, _>("cancelled_at")
            .expect("cancelled_at"),
    )
}

async fn comment_bodies(store: &Store, issue_id: Uuid) -> Vec<String> {
    let rows = sqlx::query(
        "SELECT body FROM issue_comments WHERE issue_id = ? \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(issue_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("comments");
    rows.iter()
        .map(|row| row.try_get::<String, _>("body").expect("body"))
        .collect()
}

#[test]
fn guarded_delete_protected_variants_block_and_row_intact() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // Absent snapshot on an active run: fail-closed protected.
        let absent_company = make_company(&store, "P15A").await;
        let absent_agent = make_agent_config(&store, absent_company.id, "Runner", &json!({})).await;
        let absent_skill = make_skill(
            &store,
            absent_company.id,
            "company/p15-a",
            "p15-a",
            "Skill A",
        )
        .await;
        seed_run(
            &store,
            absent_company.id,
            absent_agent.id,
            "running",
            None,
            None,
        )
        .await;
        let absent_err = store
            .delete_company_skill_guarded(absent_company.id, absent_skill)
            .await
            .expect_err("absent snapshot blocks");
        assert!(
            matches!(absent_err, StoreError::SkillProtected),
            "{absent_err:?}"
        );
        store
            .get_company_skill(absent_company.id, absent_skill)
            .await
            .expect("skill intact");
        // Malformed pin (non-string value): protected.
        let malformed_company = make_company(&store, "P15B").await;
        let malformed_agent =
            make_agent_config(&store, malformed_company.id, "Runner", &json!({})).await;
        let malformed_skill = make_skill(
            &store,
            malformed_company.id,
            "company/p15-b",
            "p15-b",
            "Skill B",
        )
        .await;
        seed_run(
            &store,
            malformed_company.id,
            malformed_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": { "k": 7 } })),
        )
        .await;
        let malformed_err = store
            .delete_company_skill_guarded(malformed_company.id, malformed_skill)
            .await
            .expect_err("malformed pin blocks");
        assert!(
            matches!(malformed_err, StoreError::SkillProtected),
            "{malformed_err:?}"
        );
        // Non-UUID pin string: protected.
        let bad_company = make_company(&store, "P15C").await;
        let bad_agent = make_agent_config(&store, bad_company.id, "Runner", &json!({})).await;
        let bad_skill =
            make_skill(&store, bad_company.id, "company/p15-c", "p15-c", "Skill C").await;
        seed_run(
            &store,
            bad_company.id,
            bad_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": { "k": "not-a-uuid" } })),
        )
        .await;
        let bad_err = store
            .delete_company_skill_guarded(bad_company.id, bad_skill)
            .await
            .expect_err("non-uuid pin blocks");
        assert!(matches!(bad_err, StoreError::SkillProtected), "{bad_err:?}");
        store
            .get_company_skill(bad_company.id, bad_skill)
            .await
            .expect("skill intact");
        // Pin naming one of the skill's own versions: protected.
        let pinned_company = make_company(&store, "P15D").await;
        let pinned_agent = make_agent_config(&store, pinned_company.id, "Runner", &json!({})).await;
        let pinned_skill = make_skill(
            &store,
            pinned_company.id,
            "company/p15-d",
            "p15-d",
            "Skill D",
        )
        .await;
        let own_version = seed_skill_version(&store, pinned_company.id, pinned_skill).await;
        seed_run(
            &store,
            pinned_company.id,
            pinned_agent.id,
            "queued",
            None,
            Some(json!({ "skillVersions": { "k": own_version.to_string() } })),
        )
        .await;
        let pinned_err = store
            .delete_company_skill_guarded(pinned_company.id, pinned_skill)
            .await
            .expect_err("pinning version blocks");
        assert!(
            matches!(pinned_err, StoreError::SkillProtected),
            "{pinned_err:?}"
        );
        store
            .get_company_skill(pinned_company.id, pinned_skill)
            .await
            .expect("skill intact");
    });
}

#[test]
fn guarded_delete_proceeds_when_pins_do_not_intersect() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // Pin naming a DIFFERENT skill's version: no intersect,
        // the delete proceeds and returns the pre-delete row.
        let other_company = make_company(&store, "P15E").await;
        let other_agent = make_agent_config(&store, other_company.id, "Runner", &json!({})).await;
        let first_skill = make_skill(
            &store,
            other_company.id,
            "company/p15-e1",
            "p15-e1",
            "Skill E1",
        )
        .await;
        let second_skill = make_skill(
            &store,
            other_company.id,
            "company/p15-e2",
            "p15-e2",
            "Skill E2",
        )
        .await;
        let first_version = seed_skill_version(&store, other_company.id, first_skill).await;
        seed_run(
            &store,
            other_company.id,
            other_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": { "k": first_version.to_string() } })),
        )
        .await;
        let second_before = store
            .get_company_skill(other_company.id, second_skill)
            .await
            .expect("second skill before");
        let second_deleted = store
            .delete_company_skill_guarded(other_company.id, second_skill)
            .await
            .expect("non-intersecting pin proceeds");
        assert_eq!(second_deleted, second_before);
        store
            .get_company_skill(other_company.id, first_skill)
            .await
            .expect("first skill intact");
        // Active run with an empty pin object: proceeds.
        let empty_company = make_company(&store, "P15F").await;
        let empty_agent = make_agent_config(&store, empty_company.id, "Runner", &json!({})).await;
        let empty_skill = make_skill(
            &store,
            empty_company.id,
            "company/p15-f",
            "p15-f",
            "Skill F",
        )
        .await;
        seed_run(
            &store,
            empty_company.id,
            empty_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": {} })),
        )
        .await;
        store
            .delete_company_skill_guarded(empty_company.id, empty_skill)
            .await
            .expect("empty pins proceed");
        // Terminal + finished run never blocks, snapshot or not.
        let terminal_company = make_company(&store, "P15G").await;
        let terminal_agent =
            make_agent_config(&store, terminal_company.id, "Runner", &json!({})).await;
        let terminal_skill = make_skill(
            &store,
            terminal_company.id,
            "company/p15-g",
            "p15-g",
            "Skill G",
        )
        .await;
        seed_run(
            &store,
            terminal_company.id,
            terminal_agent.id,
            "succeeded",
            Some(STAMP),
            None,
        )
        .await;
        store
            .delete_company_skill_guarded(terminal_company.id, terminal_skill)
            .await
            .expect("terminal finished proceeds");
    });
}

#[test]
fn guarded_delete_in_use_sorted_names_and_detach_proceeds() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P15U").await;
        let skill_id = make_skill(
            &store,
            company.id,
            "company/p15-used",
            "p15-used-slug",
            "Used Skill",
        )
        .await;
        // Reverse name order on purpose: the error names must
        // come back sorted ascending regardless of row order.
        // Zeta matches by exact key, Alpha by slug, Mid by id;
        // the bystander references a different skill entirely.
        let zeta = make_agent_config(
            &store,
            company.id,
            "Zeta Agent",
            &json!({ "paperclipSkillSync": { "desiredSkills": ["company/p15-used"] } }),
        )
        .await;
        let alpha = make_agent_config(
            &store,
            company.id,
            "Alpha Agent",
            &json!({ "paperclipSkillSync": { "desiredSkills": ["p15-used-slug"] } }),
        )
        .await;
        let mid = make_agent_config(
            &store,
            company.id,
            "Mid Agent",
            &json!({ "paperclipSkillSync": { "desiredSkills": [skill_id.to_string()] } }),
        )
        .await;
        let _bystander = make_agent_config(
            &store,
            company.id,
            "Bystander Agent",
            &json!({ "paperclipSkillSync": { "desiredSkills": ["company/p15-other"] } }),
        )
        .await;
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill before");
        let err = store
            .delete_company_skill_guarded(company.id, skill_id)
            .await
            .expect_err("in-use skill blocks");
        match err {
            StoreError::SkillInUse(names) => {
                assert_eq!(names, vec!["Alpha Agent", "Mid Agent", "Zeta Agent"]);
            }
            other => panic!("expected SkillInUse, got {other:?}"),
        }
        store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill intact");
        // Detach all three users; the delete now proceeds.
        for agent_id in [zeta.id, alpha.id, mid.id] {
            sqlx::query("UPDATE agents SET adapter_config = '{}' WHERE id = ?")
                .bind(agent_id.to_string())
                .execute(store.pool())
                .await
                .expect("detach agent");
        }
        let deleted = store
            .delete_company_skill_guarded(company.id, skill_id)
            .await
            .expect("detached delete proceeds");
        assert_eq!(deleted, before);
    });
}

#[test]
fn guarded_delete_clean_cascade_predelete_equality_and_notfound() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P15H").await;
        let other_company = make_company(&store, "P15I").await;
        let skill_id = make_skill(
            &store,
            company.id,
            "company/p15-parent",
            "p15-parent",
            "Parent Skill",
        )
        .await;
        // Managed creation already seeded revision 1 (the
        // versions count asserted below).
        sqlx::query(
            "INSERT INTO company_skill_stars (id, company_id, company_skill_id, user_id, created_at) \
             VALUES (?, ?, ?, 'user-1', ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(skill_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed star");
        sqlx::query(
            "INSERT INTO company_skill_comments (id, company_id, company_skill_id, author_user_id, body, created_at, updated_at) \
             VALUES (?, ?, ?, 'user-1', 'Nice', ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(skill_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed comment");
        let responsibility_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO responsibilities (id, company_id, owner_user_id, title, created_at, updated_at) \
             VALUES (?, ?, 'user-1', 'Skill owner', ?, ?)",
        )
        .bind(responsibility_id.to_string())
        .bind(company.id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed responsibility");
        sqlx::query(
            "INSERT INTO responsibility_links (id, company_id, responsibility_id, skill_id, created_at) \
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.id.to_string())
        .bind(responsibility_id.to_string())
        .bind(skill_id.to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed link");
        let child = store
            .fork_skill_db_only(company.id, skill_id, "Child Skill", "p15-child")
            .await
            .expect("fork child");
        let child_id = Uuid::parse_str(child["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(
            skill_children_count(&store, company.id, skill_id).await,
            (1, 1, 1, 1)
        );
        // Cross-company guarded delete: NotFound, row intact.
        let cross = store
            .delete_company_skill_guarded(other_company.id, skill_id)
            .await
            .expect_err("cross-company delete");
        assert!(matches!(cross, StoreError::NotFound(_)), "{cross:?}");
        store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill intact");
        // Clean guarded delete returns the pre-delete row by
        // equality; cascades fire; fork child survives nulled.
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("pre-delete row");
        let deleted = store
            .delete_company_skill_guarded(company.id, skill_id)
            .await
            .expect("guarded delete");
        assert_eq!(deleted, before);
        let gone = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect_err("deleted skill gone");
        assert!(matches!(gone, StoreError::NotFound(_)), "{gone:?}");
        assert_eq!(
            skill_children_count(&store, company.id, skill_id).await,
            (0, 0, 0, 0)
        );
        let surviving_child = store
            .get_company_skill(company.id, child_id)
            .await
            .expect("child survives");
        assert_eq!(surviving_child["forkedFromSkillId"], json!(null));
        // Second guarded delete: NotFound.
        let second = store
            .delete_company_skill_guarded(company.id, skill_id)
            .await
            .expect_err("second delete");
        assert!(matches!(second, StoreError::NotFound(_)), "{second:?}");
    });
}

#[test]
fn guarded_delete_rechecks_after_precheck_style_reads() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // TOCTOU proxy (protected half): precheck-style pool
        // reads see no pins; an active run seeded AFTER those
        // reads still blocks the guarded op, because the pin
        // re-read happens inside its transaction.
        let company = make_company(&store, "P15T").await;
        let agent = make_agent_config(&store, company.id, "Runner", &json!({})).await;
        let skill_id = make_skill(&store, company.id, "company/p15-t", "p15-t", "Skill T").await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(company.id)
                .await
                .expect("precheck pins"),
            Some(vec![])
        );
        seed_run(&store, company.id, agent.id, "running", None, None).await;
        let err = store
            .delete_company_skill_guarded(company.id, skill_id)
            .await
            .expect_err("late-seeded run blocks");
        assert!(matches!(err, StoreError::SkillProtected), "{err:?}");
        // TOCTOU proxy (usage half): an agent attaching the
        // skill after precheck-style reads still blocks.
        let usage_company = make_company(&store, "P15U2").await;
        let usage_skill = make_skill(
            &store,
            usage_company.id,
            "company/p15-u2",
            "p15-u2",
            "Skill U2",
        )
        .await;
        assert_eq!(
            store
                .list_agents(usage_company.id)
                .await
                .expect("precheck agents")
                .len(),
            0
        );
        make_agent_config(
            &store,
            usage_company.id,
            "Late Attacher",
            &json!({ "paperclipSkillSync": { "desiredSkills": ["company/p15-u2"] } }),
        )
        .await;
        let usage_err = store
            .delete_company_skill_guarded(usage_company.id, usage_skill)
            .await
            .expect_err("late-attached agent blocks");
        match usage_err {
            StoreError::SkillInUse(names) => assert_eq!(names, vec!["Late Attacher"]),
            other => panic!("expected SkillInUse, got {other:?}"),
        }
    });
}

#[test]
fn desired_entry_for_skill_config_matcher_semantics() {
    // Source identity used across cases: key, a slug distinct
    // from the key's last segment (so slug matching is
    // discriminated), and an id.
    let source_key = "company/abc/demo-skill";
    let source_slug = "fancy-slug";
    let source_id = "11111111-1111-4111-8111-111111111111";
    let config = |entries: Value| json!({ "paperclipSkillSync": { "desiredSkills": entries } });
    let match_of =
        |value: &Value| desired_entry_for_skill_config(value, source_key, source_slug, source_id);
    // Exact key, case-insensitive, leading slash stripped.
    assert_eq!(
        match_of(&config(json!(["company/abc/demo-skill"]))),
        Some(None)
    );
    assert_eq!(
        match_of(&config(json!(["/COMPANY/ABC/DEMO-SKILL"]))),
        Some(None)
    );
    // Slug-only and last-segment-only and id matches.
    assert_eq!(match_of(&config(json!(["fancy-slug"]))), Some(None));
    assert_eq!(match_of(&config(json!(["demo-skill"]))), Some(None));
    assert_eq!(match_of(&config(json!([source_id]))), Some(None));
    // GAP-FIX slug normalization: non-canonical spellings
    // upstream counts now match too (empty segments dropped,
    // trailing slash, underscore separators collapse).
    assert_eq!(
        match_of(&config(json!(["company//abc/demo_skill/"]))),
        Some(None)
    );
    assert_eq!(match_of(&config(json!(["Demo_Skill"]))), Some(None));
    assert_eq!(match_of(&config(json!(["FANCY_SLUG"]))), Some(None));
    // Object entries: versionId surfaces when non-blank.
    assert_eq!(
        match_of(&config(
            json!([{ "key": "demo-skill", "versionId": "v-1" }])
        )),
        Some(Some("v-1".to_owned()))
    );
    assert_eq!(
        match_of(&config(json!([{ "key": "demo-skill", "versionId": "  " }]))),
        Some(None)
    );
    assert_eq!(
        match_of(&config(json!([{ "key": "demo-skill" }]))),
        Some(None)
    );
    // First match wins; blank keys and non-string/object
    // entries are skipped on the way.
    assert_eq!(
        match_of(&config(json!([{ "key": "other" }, "demo-skill"]))),
        Some(None)
    );
    assert_eq!(match_of(&config(json!(["", "demo-skill"]))), Some(None));
    assert_eq!(match_of(&config(json!([7, "demo-skill"]))), Some(None));
    // Non-matches and absent/misshapen desired lists.
    assert_eq!(match_of(&config(json!(["other"]))), None);
    assert_eq!(match_of(&config(json!([{ "versionId": "v-1" }]))), None);
    assert_eq!(match_of(&json!({})), None);
    assert_eq!(
        match_of(&json!({ "paperclipSkillSync": { "desiredSkills": "demo-skill" } })),
        None
    );
}

#[test]
fn list_issue_descendant_ids_bfs_order_company_scoped_and_leaf() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P15B1").await;
        let other_company = make_company(&store, "P15B2").await;
        let root = make_issue(&store, company.id, "Root", None).await;
        let child_a = make_issue_opts(&store, company.id, "A", Some(root.id), None).await;
        let child_b = make_issue_opts(&store, company.id, "B", Some(root.id), None).await;
        let grand_a = make_issue_opts(&store, company.id, "A1", Some(child_a.id), None).await;
        let grand_b1 = make_issue_opts(&store, company.id, "B1", Some(child_b.id), None).await;
        let grand_b2 = make_issue_opts(&store, company.id, "B2", Some(child_b.id), None).await;
        let great_a = make_issue_opts(&store, company.id, "A1a", Some(grand_a.id), None).await;
        // BFS: level order, per-parent insertion order.
        assert_eq!(
            store
                .list_issue_descendant_ids(company.id, root.id)
                .await
                .expect("descendants of root"),
            vec![
                child_a.id,
                child_b.id,
                grand_a.id,
                grand_b1.id,
                grand_b2.id,
                great_a.id,
            ]
        );
        assert_eq!(
            store
                .list_issue_descendant_ids(company.id, child_a.id)
                .await
                .expect("descendants of A"),
            vec![grand_a.id, great_a.id]
        );
        // Leaf collects nothing.
        assert_eq!(
            store
                .list_issue_descendant_ids(company.id, great_a.id)
                .await
                .expect("descendants of leaf"),
            Vec::<Uuid>::new()
        );
        // Company-scoped: a foreign-company issue reparented
        // under the root is invisible to the root company's
        // walk, and visible only under its own company.
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
            .bind(root.id.to_string())
            .bind(foreign.id.to_string())
            .execute(store.pool())
            .await
            .expect("reparent foreign issue");
        assert_eq!(
            store
                .list_issue_descendant_ids(company.id, root.id)
                .await
                .expect("descendants of root after foreign reparent"),
            vec![
                child_a.id,
                child_b.id,
                grand_a.id,
                grand_b1.id,
                grand_b2.id,
                great_a.id,
            ]
        );
        assert_eq!(
            store
                .list_issue_descendant_ids(other_company.id, root.id)
                .await
                .expect("foreign-company walk"),
            vec![foreign.id]
        );
    });
}

#[test]
fn list_issue_descendant_ids_cycle_safe() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P15C1").await;
        let root = make_issue(&store, company.id, "Root", None).await;
        let child_a = make_issue_opts(&store, company.id, "A", Some(root.id), None).await;
        let child_b = make_issue_opts(&store, company.id, "B", Some(child_a.id), None).await;
        // Close a cycle: the root's parent becomes its own
        // grandchild. The walk must terminate with each
        // descendant exactly once.
        sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
            .bind(child_b.id.to_string())
            .bind(root.id.to_string())
            .execute(store.pool())
            .await
            .expect("close cycle");
        assert_eq!(
            store
                .list_issue_descendant_ids(company.id, root.id)
                .await
                .expect("cycle descendants"),
            vec![child_a.id, child_b.id]
        );
    });
}

#[test]
fn cancel_tree_happy_path_reverses_and_comments_root_only() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let (company_id, run_id, decision_id, root_id, agent_id) =
            seed_cancel_tree(&store, "P15H3").await;
        let child_a =
            make_issue_opts(&store, company_id, "Child A", Some(root_id), Some(agent_id)).await;
        let child_b =
            make_issue_opts(&store, company_id, "Child B", Some(root_id), Some(agent_id)).await;
        let grand = make_issue_opts(
            &store,
            company_id,
            "Grand",
            Some(child_a.id),
            Some(agent_id),
        )
        .await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed descendants");
        assert_eq!(signed, vec![child_a.id, child_b.id, grand.id]);
        let stamp = fresh_stamp(&store, root_id).await;
        let executed = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(executed["effectType"], json!("cancel_issue_tree"));
        assert_eq!(executed["targetIssueId"], json!(root_id.to_string()));
        assert_eq!(executed["error"], json!(null));
        assert_eq!(
            executed["result"],
            json!({
                "cancelledIssueIds": [
                    grand.id.to_string(),
                    child_b.id.to_string(),
                    child_a.id.to_string(),
                    root_id.to_string(),
                ]
            })
        );
        for issue_id in [root_id, child_a.id, child_b.id, grand.id] {
            let (status, cancelled_at) = status_and_cancelled_at(&store, issue_id).await;
            assert_eq!(status, "cancelled", "issue {issue_id}");
            assert!(cancelled_at.is_some(), "issue {issue_id} cancelled_at set");
        }
        // Exactly one comment, on the root only.
        assert_eq!(comment_bodies(&store, root_id).await, vec!["Cancel it."]);
        assert_eq!(
            comment_bodies(&store, child_a.id).await,
            Vec::<String>::new()
        );
        assert_eq!(comment_bodies(&store, grand.id).await, Vec::<String>::new());
        // Claim-once replay: same terminal row/result, still
        // exactly one comment, no re-execution.
        let replay = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(replay["id"], executed["id"]);
        assert_eq!(replay["result"], executed["result"]);
        assert_eq!(comment_bodies(&store, root_id).await, vec!["Cancel it."]);
    });
}

#[test]
fn cancel_tree_stale_variants_skip_target_changed() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // Stale by addition: a new child appears after signing.
        let (company_id, run_id, decision_id, root_id, agent_id) =
            seed_cancel_tree(&store, "P15S1").await;
        let child =
            make_issue_opts(&store, company_id, "Child", Some(root_id), Some(agent_id)).await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed before add");
        let _extra = make_issue_opts(&store, company_id, "Extra", Some(root_id), None).await;
        let stamp = fresh_stamp(&store, root_id).await;
        let added = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(added["status"], json!("skipped"));
        assert_eq!(added["error"], json!("target_changed"));
        assert_eq!(added["result"], json!({ "reason": "target_changed" }));
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
        // Stale by shrink: a signed grandchild is reparented away.
        let (company_id, run_id, decision_id, root_id, agent_id) =
            seed_cancel_tree(&store, "P15S2").await;
        let child =
            make_issue_opts(&store, company_id, "Child", Some(root_id), Some(agent_id)).await;
        let grand =
            make_issue_opts(&store, company_id, "Grand", Some(child.id), Some(agent_id)).await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed before shrink");
        assert_eq!(signed, vec![child.id, grand.id]);
        sqlx::query("UPDATE issues SET parent_id = NULL WHERE id = ?")
            .bind(grand.id.to_string())
            .execute(store.pool())
            .await
            .expect("reparent grandchild away");
        let stamp = fresh_stamp(&store, root_id).await;
        let shrunk = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(shrunk["status"], json!("skipped"));
        assert_eq!(shrunk["error"], json!("target_changed"));
        assert_eq!(shrunk["result"], json!({ "reason": "target_changed" }));
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
        // Stale by root touch: the tree is unchanged but the
        // target stamp moved after signing.
        let (company_id, run_id, decision_id, root_id, agent_id) =
            seed_cancel_tree(&store, "P15S3").await;
        let child =
            make_issue_opts(&store, company_id, "Child", Some(root_id), Some(agent_id)).await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed before touch");
        let stamp = fresh_stamp(&store, root_id).await;
        sqlx::query("UPDATE issues SET updated_at = ? WHERE id = ?")
            .bind(STAMP)
            .bind(root_id.to_string())
            .execute(store.pool())
            .await
            .expect("touch root");
        let touched = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(touched["status"], json!("skipped"));
        assert_eq!(touched["error"], json!("target_changed"));
        assert_eq!(touched["result"], json!({ "reason": "target_changed" }));
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
    });
}

#[test]
fn cancel_tree_missing_and_cross_company_refs_fail_invalid_effect_reference() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // Deleted signed descendant: existence precedes strict,
        // so this is invalid_effect_reference, not target_changed.
        let (company_id, run_id, decision_id, root_id, _agent_id) =
            seed_cancel_tree(&store, "P15D1").await;
        let child = make_issue_opts(&store, company_id, "Child", Some(root_id), None).await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed before delete");
        sqlx::query("DELETE FROM issues WHERE id = ?")
            .bind(child.id.to_string())
            .execute(store.pool())
            .await
            .expect("delete descendant");
        let stamp = fresh_stamp(&store, root_id).await;
        let deleted = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(deleted["status"], json!("failed"));
        assert_eq!(deleted["error"], json!("invalid_effect_reference"));
        assert_eq!(
            deleted["result"],
            json!({ "reason": "invalid_effect_reference" })
        );
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
        // Cross-company signed descendant: the company-scoped
        // fetch misses it, same loud failure.
        let (company_id, run_id, decision_id, root_id, _agent_id) =
            seed_cancel_tree(&store, "P15D2").await;
        let other_company = make_company(&store, "P15D2X").await;
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        let stamp = fresh_stamp(&store, root_id).await;
        let cross_signed = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&[foreign.id]),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(cross_signed["status"], json!("failed"));
        assert_eq!(cross_signed["error"], json!("invalid_effect_reference"));
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        // Cross-company target: the target fetch itself misses.
        let (company_id, run_id, decision_id, _root_id, _agent_id) =
            seed_cancel_tree(&store, "P15D3").await;
        let cross_target = run_cancel(
            &store,
            decision_id,
            company_id,
            foreign.id,
            Some(&[]),
            run_id,
            None,
        )
        .await;
        assert_eq!(cross_target["status"], json!("failed"));
        assert_eq!(cross_target["error"], json!("invalid_effect_reference"));
        assert_eq!(
            cross_target["result"],
            json!({ "reason": "invalid_effect_reference" })
        );
    });
}

#[test]
fn cancel_tree_legacy_missing_scope_fails_loud() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let (company_id, run_id, decision_id, root_id, _agent_id) =
            seed_cancel_tree(&store, "P15L1").await;
        let child = make_issue_opts(&store, company_id, "Child", Some(root_id), None).await;
        let stamp = fresh_stamp(&store, root_id).await;
        // Legacy signed snapshot without descendantIds: the
        // executor receives None and fails loud; it never
        // expands scope by collecting the live tree.
        let legacy = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            None,
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(legacy["status"], json!("failed"));
        assert_eq!(legacy["error"], json!("invalid_signed_cancellation_scope"));
        assert_eq!(
            legacy["result"],
            json!({ "reason": "invalid_signed_cancellation_scope" })
        );
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
    });
}

#[test]
fn cancel_tree_origin_denied_descendant_fails_and_cancels_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P15O1").await;
        let origin_agent = make_agent_config(&store, company.id, "Origin Agent", &json!({})).await;
        let other_agent = make_agent_config(&store, company.id, "Other Agent", &json!({})).await;
        let origin = make_issue(&store, company.id, "Origin", Some(origin_agent.id)).await;
        let run_id = seed_run(
            &store,
            company.id,
            origin_agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let root = make_issue(&store, company.id, "Root", Some(origin_agent.id)).await;
        let child = make_issue_opts(
            &store,
            company.id,
            "Child",
            Some(root.id),
            Some(other_agent.id),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            origin_agent.id,
            origin.id,
            run_id,
            &[root.id],
        )
        .await;
        let signed = store
            .list_issue_descendant_ids(company.id, root.id)
            .await
            .expect("signed descendants");
        assert_eq!(signed, vec![child.id]);
        let stamp = fresh_stamp(&store, root.id).await;
        let denied = run_cancel(
            &store,
            decision_id,
            company.id,
            root.id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(denied["status"], json!("failed"));
        assert_eq!(denied["error"], json!("deny_decision_intersection"));
        assert_eq!(
            denied["result"],
            json!({
                "reason": "deny_decision_intersection",
                "userReason": null,
                "originReason": "origin_agent_not_assignee",
            })
        );
        assert_ne!(
            status_and_cancelled_at(&store, root.id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root.id).await, Vec::<String>::new());
    });
}

#[test]
fn cancel_tree_unassigned_descendant_denied_and_cancels_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // GAP-FIX regression (security review HIGH): an
        // unassigned descendant used to pass the origin deny
        // silently. Root is assigned to the origin agent, so
        // the unassigned child is the only deny trigger; the
        // assigned happy-path test is the counterfactual.
        let (company_id, run_id, decision_id, root_id, _agent_id) =
            seed_cancel_tree(&store, "P15U1").await;
        let child = make_issue_opts(&store, company_id, "Child", Some(root_id), None).await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed descendants");
        assert_eq!(signed, vec![child.id]);
        let stamp = fresh_stamp(&store, root_id).await;
        let denied = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(denied["status"], json!("failed"));
        assert_eq!(denied["error"], json!("deny_decision_intersection"));
        assert_eq!(
            denied["result"],
            json!({
                "reason": "deny_decision_intersection",
                "userReason": null,
                "originReason": "origin_agent_not_assignee",
            })
        );
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
    });
}

#[test]
fn cancel_tree_user_assigned_descendant_denied_and_cancels_nothing() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // GAP-FIX regression (security review HIGH): a
        // user-assigned descendant (no agent assignee) used
        // to pass the origin deny silently.
        let (company_id, run_id, decision_id, root_id, agent_id) =
            seed_cancel_tree(&store, "P15U2").await;
        let child =
            make_issue_opts(&store, company_id, "Child", Some(root_id), Some(agent_id)).await;
        sqlx::query(
            "UPDATE issues SET assignee_agent_id = NULL, assignee_user_id = 'user-1' \
             WHERE id = ?",
        )
        .bind(child.id.to_string())
        .execute(store.pool())
        .await
        .expect("user-assign child");
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed descendants");
        assert_eq!(signed, vec![child.id]);
        let stamp = fresh_stamp(&store, root_id).await;
        let denied = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(denied["status"], json!("failed"));
        assert_eq!(denied["error"], json!("deny_decision_intersection"));
        assert_eq!(
            denied["result"]["originReason"],
            json!("origin_agent_not_assignee")
        );
        assert_ne!(
            status_and_cancelled_at(&store, root_id).await.0,
            "cancelled"
        );
        assert_ne!(
            status_and_cancelled_at(&store, child.id).await.0,
            "cancelled"
        );
        assert_eq!(comment_bodies(&store, root_id).await, Vec::<String>::new());
    });
}

#[test]
fn cancel_tree_empty_signed_scope_executes_single() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let (company_id, run_id, decision_id, root_id, _agent_id) =
            seed_cancel_tree(&store, "P15E1").await;
        let signed = store
            .list_issue_descendant_ids(company_id, root_id)
            .await
            .expect("signed leaf descendants");
        assert_eq!(signed, Vec::<Uuid>::new());
        let stamp = fresh_stamp(&store, root_id).await;
        let executed = run_cancel(
            &store,
            decision_id,
            company_id,
            root_id,
            Some(&signed),
            run_id,
            Some(&stamp),
        )
        .await;
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(
            executed["result"],
            json!({ "cancelledIssueIds": [root_id.to_string()] })
        );
        let (status, cancelled_at) = status_and_cancelled_at(&store, root_id).await;
        assert_eq!(status, "cancelled");
        assert!(cancelled_at.is_some());
        assert_eq!(comment_bodies(&store, root_id).await, vec!["Cancel it."]);
    });
}
