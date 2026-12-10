//! Phase 14 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase14-contract.md` sections 5.2/5.3;
//! no migration — 0042 stays free).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself. These pin the L-DB store ops: `NewIssue`
//! blocked-by relations in `create_issue`,
//! `execute_decision_create_effect` (defaults, explicit fields,
//! deduped blockers, assignee variants, strict multi-ref stamps,
//! missing/cross-company refs, claim-once replay),
//! `delete_company_skill` cascades, and
//! `heartbeat_skill_protected_pins` fail-closed semantics.
//! Route-level coverage is the server lanes' tests.

use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, GoalLevel, Issue, IssuePriority};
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

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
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
    project_id: Option<Uuid>,
    goal_id: Option<Uuid>,
    parent_id: Option<Uuid>,
    assignee_agent_id: Option<Uuid>,
    assignee_user_id: Option<&str>,
    blocked_by_issue_ids: Vec<Uuid>,
) -> Issue {
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id,
                goal_id,
                parent_id,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id,
                assignee_user_id: assignee_user_id.map(str::to_owned),
                blocked_by_issue_ids,
            },
        )
        .await
        .expect("create issue")
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, agent: Option<Uuid>) -> Issue {
    make_issue_opts(
        store,
        company_id,
        title,
        None,
        None,
        None,
        agent,
        None,
        vec![],
    )
    .await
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
    store
        .claim_decision_decide(
            decision_id,
            "approve",
            &json!({}),
            "user-1",
            Some("decide-p14-1"),
            false,
            None,
            &json!({ "source": "test" }),
        )
        .await
        .expect("claim decide");
    decision_id
}

async fn incoming_blockers(
    store: &Store,
    company_id: Uuid,
    target: Uuid,
) -> Vec<(String, Option<String>, Option<String>)> {
    let rows = sqlx::query(
        "SELECT issue_id, created_by_agent_id, created_by_user_id FROM issue_relations \
         WHERE company_id = ? AND related_issue_id = ? AND type = 'blocks' \
         ORDER BY issue_id ASC",
    )
    .bind(company_id.to_string())
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("incoming blockers");
    rows.iter()
        .map(|row| {
            (
                row.try_get::<String, _>("issue_id").expect("issue_id"),
                row.try_get::<Option<String>, _>("created_by_agent_id")
                    .expect("agent"),
                row.try_get::<Option<String>, _>("created_by_user_id")
                    .expect("user"),
            )
        })
        .collect()
}

async fn issue_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM issues WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("issue count")
}

async fn fresh_stamp(store: &Store, issue_id: Uuid) -> String {
    stamp_of(store.get_issue(issue_id).await.expect("issue").updated_at)
}

#[test]
fn create_issue_blocked_by_dedupes_and_writes_relations() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14A").await;
        let blocker_one = make_issue(&store, company.id, "Blocker one", None).await;
        let blocker_two = make_issue(&store, company.id, "Blocker two", None).await;
        // Duplicate blocker in the input: exactly two relation rows.
        let created = make_issue_opts(
            &store,
            company.id,
            "Blocked new issue",
            None,
            None,
            None,
            None,
            None,
            vec![blocker_one.id, blocker_two.id, blocker_one.id],
        )
        .await;
        let incoming = incoming_blockers(&store, company.id, created.id).await;
        assert_eq!(incoming.len(), 2);
        let ids: std::collections::BTreeSet<&str> =
            incoming.iter().map(|row| row.0.as_str()).collect();
        let expected: std::collections::BTreeSet<String> =
            [blocker_one.id.to_string(), blocker_two.id.to_string()]
                .into_iter()
                .collect();
        assert_eq!(
            ids.iter().map(|id| (*id).to_owned()).collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>()
        );
        // Plain create path stamps no creator on relations.
        for row in &incoming {
            assert_eq!(row.1, None);
            assert_eq!(row.2, None);
        }
    });
}

#[test]
fn create_issue_blocked_by_missing_or_cross_company_refuses() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14B").await;
        let other_company = make_company(&store, "P14C").await;
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        let before = issue_count(&store, company.id).await;
        let cross = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Cross blocked".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![foreign.id],
                },
            )
            .await
            .expect_err("cross-company blocker");
        assert!(matches!(cross, StoreError::Conflict(_)), "{cross:?}");
        let missing = store
            .create_issue(
                company.id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Missing blocked".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![Uuid::now_v7()],
                },
            )
            .await
            .expect_err("missing blocker");
        assert!(matches!(missing, StoreError::Conflict(_)), "{missing:?}");
        // Refusals write no rows.
        assert_eq!(issue_count(&store, company.id).await, before);
        let relations: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("relation count");
        assert_eq!(relations, 0);
    });
}

#[test]
fn decision_create_effect_defaults_explicit_blockers_and_replay() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14D").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let project = store
            .create_project(company.id, None, "Target project", None)
            .await
            .expect("project");
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue_opts(
            &store,
            company.id,
            "Target",
            Some(project.id),
            None,
            None,
            Some(agent.id),
            None,
            vec![],
        )
        .await;
        let _blocker_one = make_issue(&store, company.id, "Blocker one", None).await;
        let _blocker_two = make_issue(&store, company.id, "Blocker two", None).await;
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[target.id],
        )
        .await;
        let details = json!({ "source": "test" });
        let before = issue_count(&store, company.id).await;
        // Default draft {title} only: parent = target, project =
        // target's, goal NULL, unassigned, priority medium, no
        // relations; result exactly {"issueId": ...}.
        let executed = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "Spawned default",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("create effect default");
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(executed["effectType"], json!("create_issue"));
        assert_eq!(executed["targetIssueId"], json!(target.id.to_string()));
        let new_id = Uuid::parse_str(executed["result"]["issueId"].as_str().expect("issueId"))
            .expect("new id uuid");
        assert_eq!(executed["result"], json!({ "issueId": new_id.to_string() }));
        let created = store.get_issue(new_id).await.expect("created issue");
        assert_eq!(created.title, "Spawned default");
        assert_eq!(created.parent_id, Some(target.id));
        assert_eq!(created.project_id, Some(project.id));
        assert_eq!(created.goal_id, None);
        assert_eq!(created.description, None);
        assert_eq!(created.priority, IssuePriority::Medium);
        assert_eq!(created.assignee_agent_id, None);
        assert_eq!(created.assignee_user_id, None);
        assert_eq!(incoming_blockers(&store, company.id, new_id).await.len(), 0);
        assert_eq!(issue_count(&store, company.id).await, before + 1);
        // Claim-once replay: same row + same issueId, no duplicate.
        let replay = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "Different title ignored",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("replay");
        assert_eq!(replay["id"], executed["id"]);
        assert_eq!(replay["result"], executed["result"]);
        assert_eq!(issue_count(&store, company.id).await, before + 1);
    });
}

#[test]
fn decision_create_effect_explicit_assignees_blockers_and_refusals() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14E").await;
        let other_company = make_company(&store, "P14F").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let project = store
            .create_project(company.id, None, "Explicit project", None)
            .await
            .expect("project");
        let goal = store
            .create_goal(company.id, "Explicit goal", GoalLevel::Company, None, None)
            .await
            .expect("goal");
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let parent = make_issue(&store, company.id, "Explicit parent", Some(agent.id)).await;
        let blocker_one = make_issue(&store, company.id, "Blocker one", Some(agent.id)).await;
        let blocker_two = make_issue(&store, company.id, "Blocker two", Some(agent.id)).await;
        let foreign = make_issue(&store, other_company.id, "Foreign", None).await;
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[target.id],
        )
        .await;
        let details = json!({ "source": "test" });
        // Explicit fields + agent assignee + blockers with a
        // duplicate: honored verbatim, exactly two relations
        // stamped with the decider.
        let executed = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "Spawned explicit",
                Some("Explicit description"),
                Some(parent.id),
                Some(project.id),
                Some(goal.id),
                Some(agent.id),
                None,
                &[blocker_one.id, blocker_two.id, blocker_one.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("create explicit");
        assert_eq!(executed["status"], json!("executed"));
        let new_id = Uuid::parse_str(executed["result"]["issueId"].as_str().expect("issueId"))
            .expect("new id");
        let created = store.get_issue(new_id).await.expect("created");
        assert_eq!(created.parent_id, Some(parent.id));
        assert_eq!(created.project_id, Some(project.id));
        assert_eq!(created.goal_id, Some(goal.id));
        assert_eq!(created.description.as_deref(), Some("Explicit description"));
        assert_eq!(created.assignee_agent_id, Some(agent.id));
        assert_eq!(created.assignee_user_id, None);
        let incoming = incoming_blockers(&store, company.id, new_id).await;
        assert_eq!(incoming.len(), 2);
        for row in &incoming {
            assert_eq!(row.1, None);
            assert_eq!(row.2.as_deref(), Some("user-9"));
        }
        // User-only assignee variant executes.
        let user_variant = store
            .execute_decision_create_effect(
                decision_id,
                1,
                company.id,
                target.id,
                "Spawned user assignee",
                None,
                None,
                None,
                None,
                None,
                Some("user-7"),
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("user assignee variant");
        assert_eq!(user_variant["status"], json!("executed"));
        let user_id = Uuid::parse_str(user_variant["result"]["issueId"].as_str().expect("issueId"))
            .expect("uuid");
        assert_eq!(
            store
                .get_issue(user_id)
                .await
                .expect("created")
                .assignee_user_id
                .as_deref(),
            Some("user-7")
        );
        // Both assignees: InvalidData before any tx/claim row.
        let both = store
            .execute_decision_create_effect(
                decision_id,
                2,
                company.id,
                target.id,
                "Spawned both",
                None,
                None,
                None,
                None,
                Some(agent.id),
                Some("user-7"),
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect_err("both assignees");
        assert!(matches!(both, StoreError::InvalidData(_, _)), "{both:?}");
        let executions = store
            .list_decision_effect_executions(decision_id)
            .await
            .expect("executions");
        assert_eq!(executions.len(), 2);
        // Missing agent assignee: failed/invalid_effect_reference.
        let missing_agent = store
            .execute_decision_create_effect(
                decision_id,
                3,
                company.id,
                target.id,
                "Spawned missing agent",
                None,
                None,
                None,
                None,
                Some(Uuid::now_v7()),
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("missing agent finish");
        assert_eq!(missing_agent["status"], json!("failed"));
        assert_eq!(missing_agent["error"], json!("invalid_effect_reference"));
        // Cross-company blocker: failed, no relations created.
        let relations_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("relations before");
        let cross_blocker = store
            .execute_decision_create_effect(
                decision_id,
                4,
                company.id,
                target.id,
                "Spawned cross blocker",
                None,
                None,
                None,
                None,
                None,
                None,
                &[foreign.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("cross blocker finish");
        assert_eq!(cross_blocker["status"], json!("failed"));
        assert_eq!(cross_blocker["error"], json!("invalid_effect_reference"));
        let relations_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("relations after");
        assert_eq!(relations_after, relations_before);
        // Missing decision -> NotFound.
        let missing_decision = store
            .execute_decision_create_effect(
                Uuid::now_v7(),
                0,
                company.id,
                target.id,
                "Nope",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect_err("missing decision");
        assert!(
            matches!(missing_decision, StoreError::NotFound(_)),
            "{missing_decision:?}"
        );
    });
}

#[test]
fn decision_create_effect_strict_multi_ref_stamps_and_missing_refs() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14G").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let origin = make_issue(&store, company.id, "Origin", Some(agent.id)).await;
        let target = make_issue(&store, company.id, "Target", Some(agent.id)).await;
        let parent = make_issue(&store, company.id, "Parent", Some(agent.id)).await;
        let blocker = make_issue(&store, company.id, "Blocker", Some(agent.id)).await;
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[target.id],
        )
        .await;
        let details = json!({ "source": "test" });
        let stale = "2000-01-01T00:00:00Z";
        let target_stamp = fresh_stamp(&store, target.id).await;
        let parent_stamp = fresh_stamp(&store, parent.id).await;
        let blocker_stamp = fresh_stamp(&store, blocker.id).await;
        // Strict, every referenced stamp fresh: executed.
        let stamps: [(Uuid, &str); 3] = [
            (target.id, &target_stamp),
            (parent.id, &parent_stamp),
            (blocker.id, &blocker_stamp),
        ];
        let fresh = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "Spawned strict fresh",
                None,
                Some(parent.id),
                None,
                None,
                None,
                None,
                &[blocker.id],
                "user-9",
                run_id,
                Some(&stamps),
                &details,
            )
            .await
            .expect("strict fresh");
        assert_eq!(fresh["status"], json!("executed"));
        // Strict, blocker stamp stale: skipped/target_changed, no issue.
        let before = issue_count(&store, company.id).await;
        let stale_blocker_stamps: [(Uuid, &str); 3] = [
            (target.id, &target_stamp),
            (parent.id, &parent_stamp),
            (blocker.id, stale),
        ];
        let skipped_blocker = store
            .execute_decision_create_effect(
                decision_id,
                1,
                company.id,
                target.id,
                "Spawned strict stale blocker",
                None,
                Some(parent.id),
                None,
                None,
                None,
                None,
                &[blocker.id],
                "user-9",
                run_id,
                Some(&stale_blocker_stamps),
                &details,
            )
            .await
            .expect("strict stale blocker");
        assert_eq!(skipped_blocker["status"], json!("skipped"));
        assert_eq!(skipped_blocker["error"], json!("target_changed"));
        assert_eq!(issue_count(&store, company.id).await, before);
        // Strict, target stamp stale: skipped.
        let stale_target_stamps: [(Uuid, &str); 1] = [(target.id, stale)];
        let skipped_target = store
            .execute_decision_create_effect(
                decision_id,
                2,
                company.id,
                target.id,
                "Spawned strict stale target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                Some(&stale_target_stamps),
                &details,
            )
            .await
            .expect("strict stale target");
        assert_eq!(skipped_target["status"], json!("skipped"));
        assert_eq!(skipped_target["error"], json!("target_changed"));
        assert_eq!(issue_count(&store, company.id).await, before);
        // Lenient (None): no stamp checks, executes.
        let lenient = store
            .execute_decision_create_effect(
                decision_id,
                3,
                company.id,
                target.id,
                "Spawned lenient",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("lenient");
        assert_eq!(lenient["status"], json!("executed"));
        // Missing target: failed/invalid_effect_reference.
        let missing_target = store
            .execute_decision_create_effect(
                decision_id,
                4,
                company.id,
                Uuid::now_v7(),
                "Spawned missing target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("missing target finish");
        assert_eq!(missing_target["status"], json!("failed"));
        assert_eq!(missing_target["error"], json!("invalid_effect_reference"));
        // Missing blocker: failed, no issue.
        let before = issue_count(&store, company.id).await;
        let missing_blocker = store
            .execute_decision_create_effect(
                decision_id,
                5,
                company.id,
                target.id,
                "Spawned missing blocker",
                None,
                None,
                None,
                None,
                None,
                None,
                &[Uuid::now_v7()],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("missing blocker finish");
        assert_eq!(missing_blocker["status"], json!("failed"));
        assert_eq!(missing_blocker["error"], json!("invalid_effect_reference"));
        assert_eq!(issue_count(&store, company.id).await, before);
    });
}

#[test]
fn decision_create_effect_origin_intersection_denies_other_assignee_refs() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14X").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let victim = make_agent(&store, company.id, "Victim").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let victim_target = make_issue(&store, company.id, "Victim target", Some(victim.id)).await;
        let plain_target = make_issue(&store, company.id, "Plain target", Some(agent.id)).await;
        let victim_parent = make_issue(&store, company.id, "Victim parent", Some(victim.id)).await;
        let victim_blocker =
            make_issue(&store, company.id, "Victim blocker", Some(victim.id)).await;
        let own_target = make_issue(&store, company.id, "Own target", Some(agent.id)).await;
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[plain_target.id],
        )
        .await;
        let details = json!({ "source": "test" });
        let before = issue_count(&store, company.id).await;

        // Target assigned to another agent: origin lacks
        // mutate on a referenced issue -> loud deny, no issue.
        let denied_target = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                victim_target.id,
                "Spawn under victim target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny victim target");
        assert_eq!(denied_target["status"], json!("failed"));
        assert_eq!(denied_target["error"], json!("deny_decision_intersection"));
        assert_eq!(
            denied_target["result"]["reason"],
            json!("deny_decision_intersection")
        );
        assert_eq!(
            denied_target["result"]["originReason"],
            json!("origin_agent_not_assignee")
        );
        assert!(denied_target["result"]["userReason"].is_null());
        assert_eq!(issue_count(&store, company.id).await, before);

        // Effective parent assigned to another agent: deny.
        let denied_parent = store
            .execute_decision_create_effect(
                decision_id,
                1,
                company.id,
                plain_target.id,
                "Spawn under victim parent",
                None,
                Some(victim_parent.id),
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny victim parent");
        assert_eq!(denied_parent["status"], json!("failed"));
        assert_eq!(denied_parent["error"], json!("deny_decision_intersection"));
        assert_eq!(issue_count(&store, company.id).await, before);
        assert_eq!(relation_count_for(&store, company.id).await, 0);

        // Blocker assigned to another agent: deny.
        let denied_blocker = store
            .execute_decision_create_effect(
                decision_id,
                2,
                company.id,
                plain_target.id,
                "Spawn blocked by victim",
                None,
                None,
                None,
                None,
                None,
                None,
                &[victim_blocker.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny victim blocker");
        assert_eq!(denied_blocker["status"], json!("failed"));
        assert_eq!(denied_blocker["error"], json!("deny_decision_intersection"));
        assert_eq!(issue_count(&store, company.id).await, before);
        assert_eq!(relation_count_for(&store, company.id).await, 0);

        // Control: target assigned to the origin agent itself
        // executes (the predicate's pass arm).
        let executed = store
            .execute_decision_create_effect(
                decision_id,
                3,
                company.id,
                own_target.id,
                "Spawn under own target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("control executed");
        assert_eq!(executed["status"], json!("executed"));
        assert_eq!(issue_count(&store, company.id).await, before + 1);
    });
}

#[test]
fn decision_create_effect_positive_predicate_denies_unassigned_user_and_drift() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P17Y").await;
        let agent = make_agent(&store, company.id, "Origin").await;
        let victim = make_agent(&store, company.id, "Victim").await;
        let origin = make_issue(&store, company.id, "Origin issue", Some(agent.id)).await;
        let own_target = make_issue(&store, company.id, "Own target", Some(agent.id)).await;
        let unassigned_target = make_issue(&store, company.id, "Unassigned target", None).await;
        let user_parent = make_issue_opts(
            &store,
            company.id,
            "User parent",
            None,
            None,
            None,
            None,
            Some("user-7"),
            vec![],
        )
        .await;
        let unassigned_blocker = make_issue(&store, company.id, "Unassigned blocker", None).await;
        let drift_blocker = make_issue(&store, company.id, "Drift blocker", Some(agent.id)).await;
        let drift_blocker_other =
            make_issue(&store, company.id, "Drift blocker other", Some(agent.id)).await;
        let run_id = seed_run(
            &store,
            company.id,
            agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        let decision_id = make_decision(
            &store,
            company.id,
            agent.id,
            origin.id,
            run_id,
            &[own_target.id],
        )
        .await;
        let details = json!({ "source": "test" });
        let before = issue_count(&store, company.id).await;
        let assert_deny = |row: &Value| {
            assert_eq!(row["status"], json!("failed"));
            assert_eq!(row["error"], json!("deny_decision_intersection"));
            assert_eq!(row["result"]["reason"], json!("deny_decision_intersection"));
            assert_eq!(
                row["result"]["originReason"],
                json!("origin_agent_not_assignee")
            );
            assert!(row["result"]["userReason"].is_null());
        };
        // Unassigned target: positive predicate denies.
        let denied_unassigned = store
            .execute_decision_create_effect(
                decision_id,
                0,
                company.id,
                unassigned_target.id,
                "Spawn under unassigned target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny unassigned target");
        assert_deny(&denied_unassigned);
        assert_eq!(issue_count(&store, company.id).await, before);
        // Unassigned blocker only (target own-assigned): deny,
        // no issue, no relations.
        let denied_blocker = store
            .execute_decision_create_effect(
                decision_id,
                1,
                company.id,
                own_target.id,
                "Spawn blocked by unassigned",
                None,
                None,
                None,
                None,
                None,
                None,
                &[unassigned_blocker.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny unassigned blocker");
        assert_deny(&denied_blocker);
        assert_eq!(issue_count(&store, company.id).await, before);
        assert_eq!(relation_count_for(&store, company.id).await, 0);
        // User-assigned parent (agent NULL): deny.
        let denied_parent = store
            .execute_decision_create_effect(
                decision_id,
                2,
                company.id,
                own_target.id,
                "Spawn under user parent",
                None,
                Some(user_parent.id),
                None,
                None,
                None,
                None,
                &[],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny user parent");
        assert_deny(&denied_parent);
        assert_eq!(issue_count(&store, company.id).await, before);
        // Drift after signing: blocker reassigned to a user
        // between create and decide -> deny, payload untouched.
        sqlx::query(
            "UPDATE issues SET assignee_agent_id = NULL, \
             assignee_user_id = 'user-9' WHERE id = ?",
        )
        .bind(drift_blocker.id.to_string())
        .execute(store.pool())
        .await
        .expect("drift blocker to user");
        let denied_drift = store
            .execute_decision_create_effect(
                decision_id,
                3,
                company.id,
                own_target.id,
                "Spawn blocked by drifted user blocker",
                None,
                None,
                None,
                None,
                None,
                None,
                &[drift_blocker.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny drifted blocker");
        assert_deny(&denied_drift);
        assert_eq!(issue_count(&store, company.id).await, before);
        assert_eq!(relation_count_for(&store, company.id).await, 0);
        // Drift to another agent: deny.
        sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
            .bind(victim.id.to_string())
            .bind(drift_blocker_other.id.to_string())
            .execute(store.pool())
            .await
            .expect("drift blocker to victim");
        let denied_drift_other = store
            .execute_decision_create_effect(
                decision_id,
                4,
                company.id,
                own_target.id,
                "Spawn blocked by drifted victim blocker",
                None,
                None,
                None,
                None,
                None,
                None,
                &[drift_blocker_other.id],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("deny drifted other blocker");
        assert_deny(&denied_drift_other);
        assert_eq!(issue_count(&store, company.id).await, before);
        // Strict-stale + unassigned ref: origin deny precedes
        // the strict skip (deny, not skipped/target_changed).
        let own_stamp = fresh_stamp(&store, own_target.id).await;
        let stale_stamps: [(Uuid, &str); 2] = [
            (own_target.id, &own_stamp),
            (unassigned_blocker.id, "2000-01-01T00:00:00Z"),
        ];
        let denied_stale = store
            .execute_decision_create_effect(
                decision_id,
                5,
                company.id,
                own_target.id,
                "Spawn strict stale unassigned blocker",
                None,
                None,
                None,
                None,
                None,
                None,
                &[unassigned_blocker.id],
                "user-9",
                run_id,
                Some(&stale_stamps),
                &details,
            )
            .await
            .expect("deny strict stale unassigned");
        assert_deny(&denied_stale);
        assert_eq!(issue_count(&store, company.id).await, before);
        // Existence precedes origin: missing blocker with an
        // unassigned target is invalid_effect_reference.
        let missing_blocker = store
            .execute_decision_create_effect(
                decision_id,
                6,
                company.id,
                unassigned_target.id,
                "Spawn missing blocker unassigned target",
                None,
                None,
                None,
                None,
                None,
                None,
                &[Uuid::now_v7()],
                "user-9",
                run_id,
                None,
                &details,
            )
            .await
            .expect("missing blocker finish");
        assert_eq!(missing_blocker["status"], json!("failed"));
        assert_eq!(missing_blocker["error"], json!("invalid_effect_reference"));
        assert_eq!(issue_count(&store, company.id).await, before);
        assert_eq!(relation_count_for(&store, company.id).await, 0);
    });
}

async fn relation_count_for(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("relation count")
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

#[test]
fn delete_company_skill_cascades_and_returns_pre_delete_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        let company = make_company(&store, "P14H").await;
        let other_company = make_company(&store, "P14I").await;
        let managed = store
            .create_company_skill_managed(
                company.id,
                &json!({
                    "key": "company/p14-parent",
                    "slug": "p14-parent",
                    "name": "Parent Skill",
                    "markdown": "# Parent",
                }),
            )
            .await
            .expect("managed skill");
        let skill_id = Uuid::parse_str(managed["id"].as_str().expect("id")).expect("uuid");
        // Star + comment + responsibility link children.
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
        // Fork child (forked_from_skill_id SET NULL on delete).
        let child = store
            .fork_skill_db_only(company.id, skill_id, "Child Skill", "p14-child")
            .await
            .expect("fork child");
        let child_id = Uuid::parse_str(child["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(
            skill_children_count(&store, company.id, skill_id).await,
            (1, 1, 1, 1)
        );
        // Cross-company delete: NotFound, row intact.
        let cross = store
            .delete_company_skill(other_company.id, skill_id)
            .await
            .expect_err("cross-company delete");
        assert!(matches!(cross, StoreError::NotFound(_)), "{cross:?}");
        store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("skill intact");
        // Delete returns the pre-delete row; cascades fire; the
        // fork child survives with a null fork pointer.
        let before = store
            .get_company_skill(company.id, skill_id)
            .await
            .expect("pre-delete row");
        let deleted = store
            .delete_company_skill(company.id, skill_id)
            .await
            .expect("delete skill");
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
        // Second delete: NotFound.
        let second = store
            .delete_company_skill(company.id, skill_id)
            .await
            .expect_err("second delete");
        assert!(matches!(second, StoreError::NotFound(_)), "{second:?}");
    });
}

#[test]
fn heartbeat_skill_protected_pins_fail_closed_semantics() {
    run(async {
        let store = Store::connect_memory().await.expect("memory");
        // No runs at all: Some([]).
        let empty = make_company(&store, "P14J").await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(empty.id)
                .await
                .expect("pins empty"),
            Some(vec![])
        );
        // Terminal + finished run never blocks, snapshot or not.
        let terminal = make_company(&store, "P14K").await;
        let terminal_agent = make_agent(&store, terminal.id, "Runner").await;
        seed_run(
            &store,
            terminal.id,
            terminal_agent.id,
            "succeeded",
            Some(STAMP),
            None,
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(terminal.id)
                .await
                .expect("pins terminal"),
            Some(vec![])
        );
        // Running + unfinished + snapshot absent: None (fail-closed).
        let unknown = make_company(&store, "P14L").await;
        let unknown_agent = make_agent(&store, unknown.id, "Runner").await;
        seed_run(&store, unknown.id, unknown_agent.id, "running", None, None).await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(unknown.id)
                .await
                .expect("pins unknown"),
            None
        );
        // Running + snapshot without skillVersions: None.
        seed_run(
            &store,
            unknown.id,
            unknown_agent.id,
            "running",
            None,
            Some(json!({ "origin": "test" })),
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(unknown.id)
                .await
                .expect("pins no versions key"),
            None
        );
        // Running + empty skillVersions object: Some([]).
        let empty_pins = make_company(&store, "P14M").await;
        let empty_agent = make_agent(&store, empty_pins.id, "Runner").await;
        seed_run(
            &store,
            empty_pins.id,
            empty_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": {} })),
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(empty_pins.id)
                .await
                .expect("pins empty object"),
            Some(vec![])
        );
        // Running + UUID pins: Some(all pin values).
        let pin_one = Uuid::now_v7();
        let pin_two = Uuid::now_v7();
        let pinned = make_company(&store, "P14N").await;
        let pinned_agent = make_agent(&store, pinned.id, "Runner").await;
        seed_run(
            &store,
            pinned.id,
            pinned_agent.id,
            "queued",
            None,
            Some(json!({
                "skillVersions": { "skill-a": pin_one.to_string(), "skill-b": pin_two.to_string() }
            })),
        )
        .await;
        let mut pins = store
            .heartbeat_skill_protected_pins(pinned.id)
            .await
            .expect("pins present")
            .expect("some pins");
        pins.sort();
        assert_eq!(
            pins,
            vec![pin_one.to_string(), pin_two.to_string()]
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        );
        // Running + non-string pin value: None.
        let malformed = make_company(&store, "P14O").await;
        let malformed_agent = make_agent(&store, malformed.id, "Runner").await;
        seed_run(
            &store,
            malformed.id,
            malformed_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": { "skill-a": 7 } })),
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(malformed.id)
                .await
                .expect("pins malformed type"),
            None
        );
        // Running + non-UUID string pin: None.
        let bad_uuid = make_company(&store, "P14P").await;
        let bad_agent = make_agent(&store, bad_uuid.id, "Runner").await;
        seed_run(
            &store,
            bad_uuid.id,
            bad_agent.id,
            "running",
            None,
            Some(json!({ "skillVersions": { "skill-a": "not-a-uuid" } })),
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(bad_uuid.id)
                .await
                .expect("pins bad uuid"),
            None
        );
        // Terminal status but finished_at NULL: still blocks (OR rule).
        let unfinished = make_company(&store, "P14Q").await;
        let unfinished_agent = make_agent(&store, unfinished.id, "Runner").await;
        seed_run(
            &store,
            unfinished.id,
            unfinished_agent.id,
            "succeeded",
            None,
            None,
        )
        .await;
        assert_eq!(
            store
                .heartbeat_skill_protected_pins(unfinished.id)
                .await
                .expect("pins unfinished"),
            None
        );
    });
}
