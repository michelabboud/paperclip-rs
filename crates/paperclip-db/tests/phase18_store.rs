//! Phase 18 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase18-contract.md` Z1/Z2, migration
//! 0044).
//!
//! In-memory SQLite only (`Store::connect_memory`), created by
//! each test itself (plus one staged-migration test that
//! applies 0001-0043 from disk, seeds pre-0044 comment rows,
//! then applies 0044). Route-level gates (HTTP stamp points,
//! portability preview/apply plumbing) are server-lane tests;
//! these pin store semantics: 0044 defaults + `author_type`
//! backfill, the conversation identity unique index,
//! `create_issue_stamped` prealloc roundtrip, attributed
//! comment derivations + widened projections, the upstream
//! `human_only` window predicate, the decision-effect comment
//! stamp, and the single-tx goals section of
//! `import_apply_atomic` (create/links/parent/owner, rename
//! trap, skip set-if-NULL, whole-tx rollback).

use std::collections::BTreeMap;
use std::future::Future;

use paperclip_db::{IssueCreator, NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, Agent, AgentRole, Company, GoalLevel, Issue, IssuePriority};
use serde_json::{Value, json};
use sqlx::Executor as _;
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

fn new_issue(title: &str) -> NewIssue {
    NewIssue {
        project_id: None,
        goal_id: None,
        parent_id: None,
        title: title.to_owned(),
        description: None,
        priority: IssuePriority::Medium,
        assignee_agent_id: None,
        assignee_user_id: None,
        blocked_by_issue_ids: vec![],
    }
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str) -> Issue {
    store
        .create_issue(company_id, new_issue(title))
        .await
        .expect("create issue")
}

async fn make_assigned_issue(
    store: &Store,
    company_id: Uuid,
    title: &str,
    agent_id: Uuid,
) -> Issue {
    let mut new = new_issue(title);
    new.assignee_agent_id = Some(agent_id);
    store
        .create_issue(company_id, new)
        .await
        .expect("create issue")
}

async fn seed_run(store: &Store, company_id: Uuid, agent_id: Uuid, issue_id: Option<Uuid>) -> Uuid {
    let id = Uuid::now_v7();
    let stamp = "2026-01-01T00:00:00.000Z";
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         context_snapshot, created_at, updated_at) VALUES (?, ?, ?, ?, ?, 'running', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(if issue_id.is_some() {
        "issue"
    } else {
        "company"
    })
    .bind(issue_id.map(|u| u.to_string()))
    .bind(json!({ "origin": "test" }).to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

// -- migration 0044 ----------------------------------------------------------

#[test]
fn migration_0044_staged_backfill_and_defaults() {
    run(async {
        sqlx::any::install_default_drivers();
        let pool = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("pool");
        sqlx::query("PRAGMA foreign_keys=ON")
            .execute(&pool)
            .await
            .expect("fk on");
        let mut files: Vec<String> = std::fs::read_dir("migrations")
            .expect("migrations dir")
            .filter_map(|entry| {
                entry
                    .ok()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
            })
            .filter(|name| name.as_str() <= "0043_company_secret_proposals.sql")
            .collect();
        files.sort();
        assert_eq!(files.len(), 43, "{files:?}");
        for name in &files {
            let sql = std::fs::read_to_string(format!("migrations/{name}")).expect("read");
            pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str())))
                .await
                .expect("apply");
        }
        let company_id = Uuid::now_v7();
        let agent_id = Uuid::now_v7();
        let issue_id = Uuid::now_v7();
        let stamp = "2026-01-01T00:00:00.000Z";
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, created_at, updated_at) \
             VALUES (?, 'Co', 'CO', ?, ?)",
        )
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await
        .expect("seed company");
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, created_at, updated_at) \
             VALUES (?, ?, 'Worker', ?, ?)",
        )
        .bind(agent_id.to_string())
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await
        .expect("seed agent");
        sqlx::query(
            "INSERT INTO issues (id, company_id, title, created_at, updated_at) \
             VALUES (?, ?, 'T', ?, ?)",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool)
        .await
        .expect("seed issue");
        // Four pre-0044 comment shapes: agent-authored, user-
        // authored, neither author, and a preset author_type.
        let agent_comment = Uuid::now_v7();
        let user_comment = Uuid::now_v7();
        let system_comment = Uuid::now_v7();
        let preset_comment = Uuid::now_v7();
        for (id, agent, user, preset) in [
            (agent_comment, Some(agent_id.to_string()), None, None),
            (user_comment, None, Some("user-1".to_owned()), None),
            (system_comment, None, None, None),
            (
                preset_comment,
                None,
                Some("user-2".to_owned()),
                Some("system".to_owned()),
            ),
        ] {
            sqlx::query(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, \
                 author_user_id, author_type, body, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 'body', ?, ?)",
            )
            .bind(id.to_string())
            .bind(company_id.to_string())
            .bind(issue_id.to_string())
            .bind(agent)
            .bind(user)
            .bind(preset)
            .bind(stamp)
            .bind(stamp)
            .execute(&pool)
            .await
            .expect("seed comment");
        }
        let sql44 = std::fs::read_to_string("migrations/0044_issue_conversation_trust.sql")
            .expect("read 0044");
        pool.execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql44.as_str())))
            .await
            .expect("apply 0044");
        let author_type = |id: Uuid| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, Option<String>>(
                    "SELECT author_type FROM issue_comments WHERE id = ?",
                )
                .bind(id.to_string())
                .fetch_one(&pool)
                .await
                .expect("author_type")
            }
        };
        assert_eq!(author_type(agent_comment).await.as_deref(), Some("agent"));
        assert_eq!(author_type(user_comment).await.as_deref(), Some("user"));
        assert_eq!(author_type(system_comment).await, None);
        // Backfill never overwrites a preset author_type.
        assert_eq!(author_type(preset_comment).await.as_deref(), Some("system"));
        // Honest defaults on pre-existing rows.
        let governance: String = sqlx::query_scalar(
            "SELECT interaction_resolver_governance FROM companies WHERE id = ?",
        )
        .bind(company_id.to_string())
        .fetch_one(&pool)
        .await
        .expect("governance");
        assert_eq!(governance, "{}");
        let generation: i64 =
            sqlx::query_scalar("SELECT conversation_session_generation FROM issues WHERE id = ?")
                .bind(issue_id.to_string())
                .fetch_one(&pool)
                .await
                .expect("generation");
        assert_eq!(generation, 0);
        let source_trust: Option<String> =
            sqlx::query_scalar("SELECT source_trust FROM issues WHERE id = ?")
                .bind(issue_id.to_string())
                .fetch_one(&pool)
                .await
                .expect("source_trust");
        assert_eq!(source_trust, None);
    });
}

#[test]
fn migration_0044_fresh_defaults_and_conversation_identity_index() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18A").await;
        let governance: String = sqlx::query_scalar(
            "SELECT interaction_resolver_governance FROM companies WHERE id = ?",
        )
        .bind(company.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("governance");
        assert_eq!(governance, "{}");
        // Fresh issue defaults: unstamped, no conversation, gen 0.
        let issue = make_issue(&store, company.id, "Plain").await;
        assert_eq!(issue.source_trust, None);
        assert_eq!(issue.conversation_agent_id, None);
        assert_eq!(issue.conversation_user_id, None);
        assert_eq!(issue.conversation_state, None);
        assert_eq!(issue.conversation_boundary_comment_id, None);
        assert_eq!(issue.conversation_session_generation, 0);
        // Wire shape: sourceTrust always emitted (explicit null),
        // conversation optionals skipped when None, generation 0.
        let wire = serde_json::to_value(&issue).expect("serialize issue");
        assert!(wire["sourceTrust"].is_null(), "{wire}");
        assert!(wire.get("conversationAgentId").is_none(), "{wire}");
        assert_eq!(wire["conversationSessionGeneration"], json!(0));
        // Unique identity index: duplicate full triple rejects,
        // NULL-agent rows never collide.
        let agent = make_agent(&store, company.id, "Conv Agent").await;
        let first = make_issue(&store, company.id, "Conv One").await;
        let second = make_issue(&store, company.id, "Conv Two").await;
        let third = make_issue(&store, company.id, "Conv Three").await;
        sqlx::query(
            "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = 'conv-user' \
             WHERE id = ?",
        )
        .bind(agent.id.to_string())
        .bind(first.id.to_string())
        .execute(store.pool())
        .await
        .expect("first conversation identity");
        let dup = sqlx::query(
            "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = 'conv-user' \
             WHERE id = ?",
        )
        .bind(agent.id.to_string())
        .bind(second.id.to_string())
        .execute(store.pool())
        .await;
        assert!(dup.is_err(), "duplicate identity must reject: {dup:?}");
        sqlx::query("UPDATE issues SET conversation_user_id = 'conv-user' WHERE id = ?")
            .bind(third.id.to_string())
            .execute(store.pool())
            .await
            .expect("NULL-agent identity never collides");
        let fetched = store.get_issue(first.id).await.expect("get issue");
        assert_eq!(fetched.conversation_agent_id, Some(agent.id));
        assert_eq!(fetched.conversation_user_id.as_deref(), Some("conv-user"));
    });
}

#[test]
fn create_issue_stamped_prealloc_roundtrip_and_plain_null() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18B").await;
        let stamp = json!({
            "disposition": "quarantined",
            "sourceIssueId": "placeholder",
            "reason": "test",
        });
        let prealloc = Uuid::now_v7();
        let mut stamped_stamp = stamp.clone();
        stamped_stamp["sourceIssueId"] = json!(prealloc.to_string());
        let issued = store
            .create_issue_stamped(
                company.id,
                prealloc,
                Some(&stamped_stamp),
                &new_issue("Stamped"),
                &IssueCreator::default(),
            )
            .await
            .expect("stamped create");
        assert_eq!(issued.id, prealloc);
        assert_eq!(issued.source_trust, Some(stamped_stamp.clone()));
        let fetched = store.get_issue(prealloc).await.expect("get stamped");
        assert_eq!(fetched.source_trust, Some(stamped_stamp));
        // Board-style unstamped stamped-create stores NULL.
        let board_id = Uuid::now_v7();
        let board = store
            .create_issue_stamped(
                company.id,
                board_id,
                None,
                &new_issue("Board"),
                &IssueCreator::default(),
            )
            .await
            .expect("board create");
        assert_eq!(board.source_trust, None);
        // Plain create_issue still stamps NULL (byte-preserved path).
        let plain = make_issue(&store, company.id, "Plain Again").await;
        assert_eq!(plain.source_trust, None);
    });
}

// -- comments ----------------------------------------------------------------

#[test]
fn create_comment_attributed_derivations_and_widened_projections() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18C").await;
        let agent = make_agent(&store, company.id, "Commenter").await;
        let issue = make_issue(&store, company.id, "Discussed").await;
        let run_id = Uuid::now_v7();
        let agent_comment = store
            .create_comment_attributed(
                company.id,
                issue.id,
                Some(agent.id),
                None,
                Some(run_id),
                "agent note",
                Some("req-agent"),
                Some(&json!({ "disposition": "quarantined" })),
                Some("boss-user"),
            )
            .await
            .expect("agent comment");
        let user_comment = store
            .create_comment_attributed(
                company.id,
                issue.id,
                None,
                Some("user-1"),
                None,
                "user note",
                Some("req-user"),
                None,
                None,
            )
            .await
            .expect("user comment");
        let system_comment = store
            .create_comment_attributed(
                company.id,
                issue.id,
                None,
                None,
                None,
                "system note",
                Some("req-system"),
                None,
                None,
            )
            .await
            .expect("system comment");
        // The preserved-signature delegate stamps author_type too
        // and leaves on_behalf NULL.
        let delegated = store
            .create_comment(
                company.id,
                issue.id,
                Some(agent.id),
                None,
                None,
                "delegated note",
                Some("req-delegated"),
                None,
            )
            .await
            .expect("delegated comment");
        let comments = store.list_comments(issue.id).await.expect("list comments");
        assert_eq!(comments.len(), 4);
        let by_id: std::collections::HashMap<String, Value> = comments
            .iter()
            .map(|c| (c["id"].as_str().expect("id").to_owned(), c.clone()))
            .collect();
        let agent_row = &by_id[&agent_comment.to_string()];
        assert_eq!(agent_row["authorType"], json!("agent"));
        assert_eq!(agent_row["onBehalfOfUserId"], json!("boss-user"));
        assert_eq!(agent_row["createdByRunId"], json!(run_id.to_string()));
        assert!(agent_row["conversationSessionGeneration"].is_null());
        assert_eq!(
            agent_row["sourceTrust"]["disposition"],
            json!("quarantined")
        );
        assert_eq!(
            by_id[&user_comment.to_string()]["authorType"],
            json!("user")
        );
        assert!(by_id[&user_comment.to_string()]["onBehalfOfUserId"].is_null());
        assert_eq!(
            by_id[&system_comment.to_string()]["authorType"],
            json!("system")
        );
        let delegated_row = &by_id[&delegated.to_string()];
        assert_eq!(delegated_row["authorType"], json!("agent"));
        assert!(delegated_row["onBehalfOfUserId"].is_null());
        // All four widened keys are always present (null when NULL).
        for row in &comments {
            for key in [
                "authorType",
                "createdByRunId",
                "conversationSessionGeneration",
                "onBehalfOfUserId",
            ] {
                assert!(row.get(key).is_some(), "missing {key} in {row}");
            }
        }
        // get_issue_comment carries the same widened shape.
        let one = store
            .get_issue_comment(agent_comment)
            .await
            .expect("get comment")
            .expect("comment present");
        assert_eq!(one["authorType"], json!("agent"));
        assert_eq!(one["onBehalfOfUserId"], json!("boss-user"));
    });
}

#[test]
fn human_only_window_uses_upstream_author_type_predicate() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18D").await;
        let agent = make_agent(&store, company.id, "Window Agent").await;
        let issue = make_issue(&store, company.id, "Windowed").await;
        struct Seed {
            author_type: Option<&'static str>,
            author_agent: Option<Uuid>,
            author_user: Option<&'static str>,
            stamp: &'static str,
        }
        let seeds = [
            // Stamped user row (arm 1) even with no user id.
            Seed {
                author_type: Some("user"),
                author_agent: None,
                author_user: None,
                stamp: "2026-01-01T00:00:01.000Z",
            },
            // Pre-0044 NULL-type row with a user id (arm 2).
            Seed {
                author_type: None,
                author_agent: None,
                author_user: Some("user-1"),
                stamp: "2026-01-01T00:00:02.000Z",
            },
            // Agent row: excluded.
            Seed {
                author_type: Some("agent"),
                author_agent: Some(agent.id),
                author_user: None,
                stamp: "2026-01-01T00:00:03.000Z",
            },
            // NULL-type agent row with no user id: excluded.
            Seed {
                author_type: None,
                author_agent: Some(agent.id),
                author_user: None,
                stamp: "2026-01-01T00:00:04.000Z",
            },
            // System row: excluded.
            Seed {
                author_type: Some("system"),
                author_agent: None,
                author_user: None,
                stamp: "2026-01-01T00:00:05.000Z",
            },
        ];
        for seed in &seeds {
            let Seed {
                author_type,
                author_agent,
                author_user,
                stamp,
            } = seed;
            sqlx::query(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_agent_id, \
                 author_user_id, author_type, body, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, ?, 'body', ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(company.id.to_string())
            .bind(issue.id.to_string())
            .bind(author_agent.map(|u| u.to_string()))
            .bind(author_user)
            .bind(author_type)
            .bind(stamp)
            .bind(stamp)
            .execute(store.pool())
            .await
            .expect("seed window comment");
        }
        let humans = store
            .list_comments_window(company.id, issue.id, false, 50, true)
            .await
            .expect("human window");
        assert_eq!(humans.len(), 2, "{humans:?}");
        assert_eq!(humans[0]["authorType"], json!("user"));
        assert!(humans[1]["authorType"].is_null(), "{humans:?}");
        let all = store
            .list_comments_window(company.id, issue.id, false, 50, false)
            .await
            .expect("full window");
        assert_eq!(all.len(), 5);
    });
}

#[test]
fn decision_effect_comment_stamps_author_type_user_without_trust() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18E").await;
        let agent = make_agent(&store, company.id, "Decider").await;
        let origin = make_assigned_issue(&store, company.id, "Origin", agent.id).await;
        let target = make_assigned_issue(&store, company.id, "Target", agent.id).await;
        let run_id = seed_run(&store, company.id, agent.id, Some(origin.id)).await;
        let decision = store
            .create_decision(
                paperclip_domain::new_id(),
                company.id,
                None,
                agent.id,
                origin.id,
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
                &[target.id],
            )
            .await
            .expect("create decision");
        let decision_id =
            Uuid::parse_str(decision["id"].as_str().expect("decision id")).expect("uuid");
        store
            .claim_decision_decide(
                decision_id,
                "approve",
                &json!({}),
                "user-1",
                Some("decide-1"),
                false,
                None,
                &json!({ "source": "test" }),
            )
            .await
            .expect("claim decide");
        // Strict seconds-form expectation (phase11 precedent:
        // store stamps milliseconds, compare normalizes).
        let stored_updated: String =
            sqlx::query_scalar("SELECT updated_at FROM issues WHERE id = ?")
                .bind(target.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("target updated_at");
        let target_updated = format!("{}Z", &stored_updated[..stored_updated.len() - 5]);
        let executed = store
            .execute_decision_comment_effect(
                decision_id,
                0,
                company.id,
                target.id,
                "effect note",
                "user-1",
                run_id,
                "decision-effect:idx0",
                Some(&target_updated),
                &json!({ "originResponsibleUserId": "user-9" }),
            )
            .await
            .expect("comment effect");
        assert_eq!(executed["status"], "executed");
        let comment_id = executed["result"]["commentId"]
            .as_str()
            .expect("comment id")
            .to_owned();
        let author_type: Option<String> =
            sqlx::query_scalar("SELECT author_type FROM issue_comments WHERE id = ?")
                .bind(&comment_id)
                .fetch_one(store.pool())
                .await
                .expect("author_type");
        assert_eq!(author_type.as_deref(), Some("user"));
        // Decision comments carry NO source_trust stamp (parity).
        let source_trust: Option<String> =
            sqlx::query_scalar("SELECT source_trust FROM issue_comments WHERE id = ?")
                .bind(&comment_id)
                .fetch_one(store.pool())
                .await
                .expect("source_trust");
        assert_eq!(source_trust, None);
        let comments = store.list_comments(target.id).await.expect("comments");
        assert_eq!(comments[0]["authorType"], json!("user"));
    });
}

// -- import goals (Z2) ---------------------------------------------------------

#[test]
fn import_goals_create_links_parent_owner_and_first_goal_id() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18F").await;
        let agents = vec![json!({
            "slug": "boss", "name": "Boss", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let projects = vec![json!({
            "slug": "alpha", "name": "Alpha", "manifest_slug": "alpha",
        })];
        // Child listed BEFORE its parent (out-of-order manifest);
        // duplicate project ref must dedupe to one join row.
        let goals = vec![
            json!({
                "slug": "child-goal", "title": "Child Goal",
                "description": "kid", "level": "team", "status": "active",
                "parent_slug": "parent-goal", "owner_agent_slug": "boss",
                "project_manifest_slugs": ["alpha", "alpha"],
            }),
            json!({
                "slug": "parent-goal", "title": "Parent Goal",
                "level": "company", "status": "planned",
            }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &goals,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("apply with goals");
        assert_eq!(out["goals"][0]["action"], json!("created"));
        assert_eq!(out["goals"][0]["slug"], json!("child-goal"));
        let boss_id = out["agents"][0]["id"].as_str().expect("boss id").to_owned();
        let project_id = out["projects"][0]["id"]
            .as_str()
            .expect("project id")
            .to_owned();
        let child_id: Uuid =
            Uuid::parse_str(out["goals"][0]["id"].as_str().expect("child id")).expect("uuid");
        let parent_id: Uuid =
            Uuid::parse_str(out["goals"][1]["id"].as_str().expect("parent id")).expect("uuid");
        let child = store.get_goal(child_id).await.expect("child goal");
        assert_eq!(child.description.as_deref(), Some("kid"));
        assert_eq!(child.level.as_str(), "team");
        assert_eq!(child.status.as_str(), "active");
        assert_eq!(child.parent_id, Some(parent_id));
        assert_eq!(
            child.owner_agent_id.map(|u| u.to_string()).as_deref(),
            Some(boss_id.as_str())
        );
        let joins: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_goals WHERE project_id = ? AND goal_id = ?",
        )
        .bind(&project_id)
        .bind(child_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("join count");
        assert_eq!(joins, 1);
        let project = store
            .get_project(uuid_of(&project_id))
            .await
            .expect("project");
        assert_eq!(project.goal_id, Some(child_id));
    });
}

fn uuid_of(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("uuid")
}

#[test]
fn import_goals_rename_trap_links_new_project_not_existing_match() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18G").await;
        // Pre-existing project whose name collides with the manifest.
        let existing = store
            .create_project(company.id, None, "Alpha", None)
            .await
            .expect("existing project");
        // Route rename shape: store slug = slugify("Alpha (2)"),
        // manifest_slug keeps the original manifest slug "alpha".
        let projects = vec![json!({
            "slug": "alpha-2", "name": "Alpha (2)", "manifest_slug": "alpha",
        })];
        let goals = vec![json!({
            "slug": "trap-goal", "title": "Trap Goal", "action": "create",
            "project_manifest_slugs": ["alpha"],
        })];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &projects,
                &goals,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("rename apply");
        let new_project = uuid_of(out["projects"][0]["id"].as_str().expect("new project id"));
        let goal_id = uuid_of(out["goals"][0]["id"].as_str().expect("goal id"));
        assert_ne!(new_project, existing.id);
        let joins_existing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_goals WHERE project_id = ? AND goal_id = ?",
        )
        .bind(existing.id.to_string())
        .bind(goal_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("existing joins");
        assert_eq!(
            joins_existing, 0,
            "goal must NOT link the matched existing project"
        );
        let joins_new: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_goals WHERE project_id = ? AND goal_id = ?",
        )
        .bind(new_project.to_string())
        .bind(goal_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("new joins");
        assert_eq!(joins_new, 1, "goal must link the NEW renamed project");
        let renamed = store
            .get_project(new_project)
            .await
            .expect("renamed project");
        assert_eq!(renamed.goal_id, Some(goal_id));
        let untouched = store
            .get_project(existing.id)
            .await
            .expect("existing project");
        assert_eq!(untouched.goal_id, None);
    });
}

#[test]
fn import_goals_skip_links_set_if_null_and_reapply_idempotent() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18H").await;
        let goal = store
            .create_goal(company.id, "Existing Goal", GoalLevel::Task, None, None)
            .await
            .expect("existing goal");
        let other_goal = store
            .create_goal(company.id, "Other Goal", GoalLevel::Task, None, None)
            .await
            .expect("other goal");
        let p_one = store
            .create_project(company.id, None, "P One", None)
            .await
            .expect("project one");
        let p_two = store
            .create_project(company.id, Some(other_goal.id), "P Two", None)
            .await
            .expect("project two");
        // Goals-only apply (no project_inputs): refs resolve via
        // the slugify(name) fallback ("P One" -> "p-one").
        let goals = vec![json!({
            "slug": "existing-goal", "title": "Existing Goal", "action": "skip",
            "existing_goal_id": goal.id.to_string(),
            "project_manifest_slugs": ["p-one", "p-two"],
        })];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &goals,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("skip apply");
        assert_eq!(out["goals"][0]["action"], json!("skipped"));
        assert_eq!(out["goals"][0]["id"], json!(goal.id.to_string()));
        // No second goal row was created.
        assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 2);
        let joins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_goals WHERE goal_id = ?")
            .bind(goal.id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("join count");
        assert_eq!(joins, 2);
        let one = store.get_project(p_one.id).await.expect("project one");
        assert_eq!(one.goal_id, Some(goal.id), "NULL goal_id is set");
        let two = store.get_project(p_two.id).await.expect("project two");
        assert_eq!(two.goal_id, Some(other_goal.id), "set goal_id is untouched");
        // Reapply: identical skip leaves counts unchanged.
        store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &goals,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("reapply skip");
        let joins_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM project_goals WHERE goal_id = ?")
                .bind(goal.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("join count after");
        assert_eq!(joins_after, 2);
    });
}

#[test]
fn import_goals_rollback_bad_skip_target_and_bad_level() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18I").await;
        let agents = vec![json!({
            "slug": "newbie", "name": "Newbie", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let projects = vec![json!({ "slug": "gamma", "name": "Gamma" })];
        // Bad existing_goal_id aborts the WHOLE tx (agents+projects too).
        let bad_skip = vec![json!({
            "slug": "ghost-goal", "title": "Ghost Goal", "action": "skip",
            "existing_goal_id": Uuid::now_v7().to_string(),
        })];
        let aborted = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &bad_skip,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect_err("bad skip target aborts");
        assert!(
            matches!(aborted, StoreError::InvalidData(_, _)),
            "{aborted:?}"
        );
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            0
        );
        assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
        // Bad level is a pre-validation abort: zero writes as well.
        let bad_level = vec![json!({
            "slug": "bad-goal", "title": "Bad Goal", "level": "bogus",
        })];
        let aborted = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &bad_level,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect_err("bad level aborts");
        assert!(
            matches!(aborted, StoreError::InvalidData(_, _)),
            "{aborted:?}"
        );
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        assert_eq!(
            store
                .list_projects(company.id)
                .await
                .expect("projects")
                .len(),
            0
        );
        assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
    });
}

#[test]
fn import_goals_defaults_unknown_refs_silent_and_mn_first_goal_id() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18J").await;
        let first = store
            .create_project(company.id, None, "First Proj", None)
            .await
            .expect("first project");
        let second = store
            .create_project(company.id, None, "Second Proj", None)
            .await
            .expect("second project");
        // No level/status (defaults), unknown owner/parent/project
        // refs stay silent in-tx; two real projects link M:N with
        // duplicates deduped and goal_id = first resolved link.
        // A self-parent goal also stays parentless.
        let goals = vec![
            json!({
                "slug": "lone-goal", "title": "Lone Goal",
                "owner_agent_slug": "ghost-agent", "parent_slug": "ghost-parent",
                "project_manifest_slugs": ["first-proj", "no-such-proj", "second-proj", "first-proj"],
            }),
            json!({
                "slug": "self-goal", "title": "Self Goal", "parent_slug": "self-goal",
            }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &goals,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect("apply with unknown refs");
        let lone_id = uuid_of(out["goals"][0]["id"].as_str().expect("lone id"));
        let lone = store.get_goal(lone_id).await.expect("lone goal");
        assert_eq!(lone.level.as_str(), "task");
        assert_eq!(lone.status.as_str(), "planned");
        assert_eq!(lone.parent_id, None);
        assert_eq!(lone.owner_agent_id, None);
        let joins: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM project_goals WHERE goal_id = ?")
            .bind(lone_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("join count");
        assert_eq!(joins, 2);
        let first_project = store.get_project(first.id).await.expect("first");
        assert_eq!(first_project.goal_id, Some(lone_id));
        let second_project = store.get_project(second.id).await.expect("second");
        assert_eq!(second_project.goal_id, None, "only first link sets goal_id");
        let self_id = uuid_of(out["goals"][1]["id"].as_str().expect("self id"));
        let self_parented = store.get_goal(self_id).await.expect("self goal");
        assert_eq!(self_parented.parent_id, None, "self-parent stays NULL");
    });
}

/// Parent cycle (Phase 18 review MEDIUM): a 2-cycle and a
/// 3-cycle manifest abort the whole import tx with zero
/// writes (agents included). Without the cycle guard both
/// applies would succeed and persist cyclic goal parents.
#[test]
fn import_goals_parent_cycle_aborts_whole_tx() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P18K").await;
        let agents = vec![json!({
            "slug": "boss", "name": "Boss", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let two_cycle = vec![
            json!({"slug": "goal-a", "title": "Goal A", "parent_slug": "goal-b"}),
            json!({"slug": "goal-b", "title": "Goal B", "parent_slug": "goal-a"}),
        ];
        let err = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &[],
                &two_cycle,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect_err("2-cycle must abort");
        assert!(err.to_string().contains("cycle"), "{err}");
        assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
        assert_eq!(
            store.list_agents(company.id).await.expect("agents").len(),
            0
        );
        let three_cycle = vec![
            json!({"slug": "goal-x", "title": "Goal X", "parent_slug": "goal-y"}),
            json!({"slug": "goal-y", "title": "Goal Y", "parent_slug": "goal-z"}),
            json!({"slug": "goal-z", "title": "Goal Z", "parent_slug": "goal-x"}),
        ];
        let err = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &three_cycle,
                &[],
                &BTreeMap::new(),
            )
            .await
            .expect_err("3-cycle must abort");
        assert!(err.to_string().contains("cycle"), "{err}");
        assert_eq!(store.list_goals(company.id).await.expect("goals").len(), 0);
    });
}
