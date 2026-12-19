//! W3-34 store tests: skill test runs (migration 0081).
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. Harness copied from
//! skill_test_fixtures_store.rs.

use std::future::Future;

use paperclip_db::{NewSkillTestRun, SkillTestRunRow, Store};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";

async fn setup(store: &Store, prefix: &str) -> (Uuid, Uuid, Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let skill_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO company_skills (id, company_id, key, slug, name, created_at, updated_at) \
         VALUES (?, ?, 'demo-skill', 'demo-skill', 'Demo Skill', ?, ?)",
    )
    .bind(skill_id.to_string())
    .bind(cid.to_string())
    .bind(AT)
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed skill");
    let agent = store
        .create_agent(
            cid,
            "Agent A",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("create agent");
    let version_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO company_skill_versions \
         (id, company_id, company_skill_id, revision_number, created_at) \
         VALUES (?, ?, ?, 1, ?)",
    )
    .bind(version_id.to_string())
    .bind(cid.to_string())
    .bind(skill_id.to_string())
    .bind(AT)
    .execute(store.pool())
    .await
    .expect("seed version");
    (cid, skill_id, agent.id, version_id)
}

fn run_input(
    agent: Uuid,
    version: Uuid,
    input_id: Option<Uuid>,
    snapshot: &str,
) -> NewSkillTestRun {
    NewSkillTestRun {
        id: Uuid::now_v7(),
        issue_id: Uuid::now_v7(),
        input_id,
        input_snapshot: snapshot.to_owned(),
        skill_version_id: version,
        agent_id: agent,
        agent_config_snapshot: "{}".to_owned(),
        template_id: Some("built-in:default-test-template".to_owned()),
        template_name: Some("Default test template".to_owned()),
        template_body: Some("body".to_owned()),
        rendered_template_body: Some("rendered".to_owned()),
        harness_issue_description: format!("desc {snapshot}"),
        issue_title: "Skill test: Demo Skill".to_owned(),
        project_id: None,
        visibility: None,
        created_by_user_id: Some("user-1".to_owned()),
        retention_days: 7,
    }
}

async fn issue_stamp(store: &Store, issue_id: Uuid, column: &str) -> Option<String> {
    let sql = format!("SELECT {column} AS v FROM issues WHERE id = ?");
    let value: Option<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .bind(issue_id.to_string())
        .fetch_optional(store.pool())
        .await
        .expect("read issue stamp")
        .flatten();
    value
}

#[test]
fn create_round_trip_and_issue_stamps() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill, agent, version) = setup(&store, "RA").await;
        let input = store
            .create_skill_test_input(cid, skill, "in-1", "hello input", Some("user-1"))
            .await
            .expect("seed input");
        let new = run_input(agent, version, Some(input.id), "hello input");
        let run_id = new.id;
        let issue_id = new.issue_id;
        let row = store
            .create_skill_test_run(cid, skill, &new)
            .await
            .expect("create run");
        assert_eq!(row.id, run_id);
        assert_eq!(row.status, "queued");
        assert_eq!(row.output_document_key, "output");
        assert_eq!(row.output_snapshot, "");
        assert_eq!(row.input_snapshot, "hello input");
        assert_eq!(row.input_id, Some(input.id));
        assert_eq!(
            row.template_id.as_deref(),
            Some("built-in:default-test-template")
        );
        assert!(row.deleted_at.is_none());
        assert!(row.superseded_at.is_none());
        // Harness issue stamps.
        assert_eq!(
            issue_stamp(&store, issue_id, "status").await.as_deref(),
            Some("todo")
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "work_mode").await.as_deref(),
            Some("skill_test")
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "harness_kind")
                .await
                .as_deref(),
            Some("skill_test")
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "origin_kind")
                .await
                .as_deref(),
            Some("skill_test")
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "origin_id").await.as_deref(),
            Some(run_id.to_string()).as_deref()
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "origin_fingerprint")
                .await
                .as_deref(),
            Some(format!("skill_test:{run_id}")).as_deref()
        );
        assert_eq!(
            issue_stamp(&store, issue_id, "assignee_agent_id")
                .await
                .as_deref(),
            Some(agent.to_string()).as_deref()
        );
        // Cross-company reads are fenced.
        let other_cid = Uuid::now_v7();
        assert!(
            store
                .get_skill_test_run(other_cid, run_id)
                .await
                .expect("foreign get")
                .is_none()
        );
    });
}

#[test]
fn supersede_bucket_semantics() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill, agent, version) = setup(&store, "SB").await;

        async fn make(
            store: &Store,
            cid: Uuid,
            skill: Uuid,
            agent: Uuid,
            version: Uuid,
            input_id: Option<Uuid>,
            snapshot: &str,
        ) -> SkillTestRunRow {
            store
                .create_skill_test_run(cid, skill, &run_input(agent, version, input_id, snapshot))
                .await
                .expect("create run")
        }

        let r1 = make(&store, cid, skill, agent, version, None, "one").await;
        let r2 = make(&store, cid, skill, agent, version, None, "two").await;
        let r1_after = store
            .get_skill_test_run(cid, r1.id)
            .await
            .expect("reread r1")
            .expect("r1 row");
        assert!(r1_after.superseded_at.is_some(), "r1 superseded");
        assert_eq!(r1_after.status, "cancelled", "active superseded cancels");
        assert_eq!(r1_after.error.as_deref(), Some("Superseded by newer run"));
        assert!(
            r1_after.harness_issue_expires_at.is_some(),
            "expiry stamped on supersede"
        );
        assert!(r2.superseded_at.is_none());
        // Superseded transitions are silently ignored (TS pin).
        assert!(
            store
                .mark_skill_test_run_running(cid, r1.issue_id)
                .await
                .expect("mark superseded")
                .is_none()
        );
        assert!(
            store
                .complete_skill_test_run_for_issue(cid, r1.issue_id, "succeeded", None, None)
                .await
                .expect("complete superseded")
                .is_none()
        );
        assert!(
            store
                .find_skill_test_run_for_cancel(cid, skill, r1.id)
                .await
                .expect("cancel projection")
                .is_none(),
            "superseded cancel-404s"
        );
        // Input-scoped run does not supersede the ad-hoc bucket.
        let input = store
            .create_skill_test_input(cid, skill, "in-1", "x", None)
            .await
            .expect("seed input");
        let _r3 = make(&store, cid, skill, agent, version, Some(input.id), "three").await;
        assert!(
            store
                .get_skill_test_run(cid, r2.id)
                .await
                .expect("reread r2")
                .expect("r2 row")
                .superseded_at
                .is_none(),
            "different bucket untouched"
        );
        // Terminal prior keeps its status under supersession.
        let done = store
            .complete_skill_test_run_for_issue(cid, r2.issue_id, "succeeded", None, Some("out"))
            .await
            .expect("complete r2")
            .expect("r2 completed");
        assert_eq!(done.status, "succeeded");
        let _r4 = make(&store, cid, skill, agent, version, None, "four").await;
        let r2_after = store
            .get_skill_test_run(cid, r2.id)
            .await
            .expect("reread r2")
            .expect("r2 row");
        assert!(r2_after.superseded_at.is_some());
        assert_eq!(r2_after.status, "succeeded", "terminal status kept");
        assert_eq!(r2_after.error, None, "terminal error untouched");
    });
}

#[test]
fn mark_running_and_complete_cas() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill, agent, version) = setup(&store, "MC").await;
        let created = store
            .create_skill_test_run(cid, skill, &run_input(agent, version, None, "snap"))
            .await
            .expect("create run");
        let running = store
            .mark_skill_test_run_running(cid, created.issue_id)
            .await
            .expect("mark running")
            .expect("row");
        assert_eq!(running.status, "running");
        // Second mark is a no-op (only queued->running fires).
        assert!(
            store
                .mark_skill_test_run_running(cid, created.issue_id)
                .await
                .expect("mark again")
                .is_none()
        );
        let done = store
            .complete_skill_test_run_for_issue(
                cid,
                created.issue_id,
                "succeeded",
                None,
                Some("output body"),
            )
            .await
            .expect("complete")
            .expect("row");
        assert_eq!(done.status, "succeeded");
        assert_eq!(done.output_snapshot, "output body");
        // Terminal completion is idempotent, never rewrites.
        let again = store
            .complete_skill_test_run_for_issue(cid, created.issue_id, "failed", Some("late"), None)
            .await
            .expect("complete again")
            .expect("row");
        assert_eq!(again.status, "succeeded");
        assert_eq!(again.output_snapshot, "output body");
        assert_eq!(again.error, None);
        // Unknown issue completes to None.
        assert!(
            store
                .complete_skill_test_run_for_issue(cid, Uuid::now_v7(), "failed", None, None)
                .await
                .expect("complete unknown")
                .is_none()
        );
        let _ = skill;
    });
}

#[test]
fn soft_delete_and_prune() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill, agent, version) = setup(&store, "SD").await;
        let first = store
            .create_skill_test_run(cid, skill, &run_input(agent, version, None, "one"))
            .await
            .expect("create r1");
        let second = store
            .create_skill_test_run(cid, skill, &run_input(agent, version, None, "two"))
            .await
            .expect("create r2 supersedes r1");
        store
            .complete_skill_test_run_for_issue(
                cid,
                second.issue_id,
                "succeeded",
                None,
                Some("kept"),
            )
            .await
            .expect("complete r2")
            .expect("row");
        // Delete projection sees superseded-but-terminal rows too.
        assert!(
            store
                .find_skill_test_run_for_delete(cid, skill, first.id)
                .await
                .expect("delete projection r1")
                .is_some()
        );
        let deleted = store
            .soft_delete_skill_test_run(cid, skill, second.id)
            .await
            .expect("soft delete")
            .expect("row");
        assert!(deleted.deleted_at.is_some());
        assert!(deleted.harness_issue_deleted_at.is_some());
        assert_eq!(deleted.output_snapshot, "kept", "snapshots survive delete");
        assert!(
            store
                .find_skill_test_run_for_delete(cid, skill, second.id)
                .await
                .expect("delete projection after")
                .is_none()
        );
        assert!(
            store
                .soft_delete_skill_test_run(cid, skill, second.id)
                .await
                .expect("second delete")
                .is_none()
        );
        // Force r1 expiry into the past, then prune (no-caller op).
        sqlx::query(
            "UPDATE company_skill_test_runs \
             SET harness_issue_expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(first.id.to_string())
        .execute(store.pool())
        .await
        .expect("force expiry");
        let pruned = store
            .prune_expired_skill_test_harness_issues(cid)
            .await
            .expect("prune");
        assert_eq!(pruned, 1);
        assert!(
            issue_stamp(&store, first.issue_id, "hidden_at")
                .await
                .is_some(),
            "prune hides harness issue"
        );
        let r1_after = store
            .get_skill_test_run(cid, first.id)
            .await
            .expect("reread r1")
            .expect("r1 row");
        assert!(r1_after.harness_issue_deleted_at.is_some());
        assert_eq!(
            r1_after.input_snapshot, "one",
            "run history kept after prune"
        );
        assert_eq!(
            store
                .prune_expired_skill_test_harness_issues(cid)
                .await
                .expect("prune again"),
            0
        );
    });
}

#[test]
fn unique_company_issue_enforced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, skill, agent, version) = setup(&store, "UQ").await;
        let first = run_input(agent, version, None, "one");
        let issue_id = first.issue_id;
        store
            .create_skill_test_run(cid, skill, &first)
            .await
            .expect("create r1");
        let mut dupe = run_input(agent, version, None, "two");
        dupe.issue_id = issue_id;
        let err = store.create_skill_test_run(cid, skill, &dupe).await;
        assert!(err.is_err(), "UNIQUE(company_id, issue_id) must reject");
    });
}
