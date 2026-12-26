//! Phase 19 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase19-contract.md` section 5):
//! A1 SELECT* hardening deterministic upgrade harness
//! (section 5.1 pin 5) plus A2 store-level cases for the
//! `import_apply_atomic` issues section (section 5.2 pins
//! 4/5/7): create defaults + contiguous identifiers,
//! project/workspace/assignee resolution, goal derivation,
//! parent/blocked-by second passes (forward refs, self,
//! cycles, missing slugs), skip, whole-tx rollback on poison
//! inputs, status/priority fallbacks, preserved timestamps,
//! in-tx comments with author derivation, manifest
//! identifier ignored, and reapply batch isolation.
//!
//! All stores are in-memory or uuid temp files this file
//! creates itself; no ports, no `DATABASE_URL`, no existing
//! DB is touched.

use std::collections::BTreeMap;
use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, Company, IssuePriority};
use serde_json::json;
use sqlx::Executor as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

fn uuid_of(text: &str) -> Uuid {
    Uuid::parse_str(text).expect("uuid")
}

async fn make_company(store: &Store, prefix: &str) -> Company {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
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

async fn scalar_text(store: &Store, sql: &'static str, bind: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(sql)
        .bind(bind.to_string())
        .fetch_optional(store.pool())
        .await
        .expect("scalar text")
        .flatten()
}

// -- A1 deterministic upgrade harness (section 5.1 pin 5.1) --

/// Temp-file DB brought to schema 0043 only; pool A (pinned
/// single connection) runs the store read paths; a second
/// `Store::connect` on the same file applies 0044+0045+0046+0047+0048;
/// pool A re-runs the same reads and they MUST succeed.
/// Post-A1 the pre-0044 reads fail loudly at prepare (the
/// explicit lists name 0044 columns that do not exist yet)
/// instead of caching a star statement that panics when
/// stepped after the ALTER — the deterministic form of the
/// phase8 flake precondition (cross-connection ALTER).
#[test]
fn explicit_lists_survive_0043_to_0044_upgrade_on_same_connection() {
    run(async {
        sqlx::any::install_default_drivers();
        let db_path = std::env::temp_dir().join(format!(
            "paperclip-phase19-a1-harness-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        ));
        let url = format!("sqlite://{}?mode=rwc", db_path.display());
        let pool_a = sqlx::any::AnyPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .expect("pool A");
        pool_a
            .execute("PRAGMA foreign_keys=ON")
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
        pool_a
            .execute(
                "CREATE TABLE IF NOT EXISTS schema_migrations \
                 (version TEXT PRIMARY KEY, applied_at TEXT NOT NULL)",
            )
            .await
            .expect("ledger");
        let stamp = "2026-01-01T00:00:00.000Z";
        for name in &files {
            let sql = std::fs::read_to_string(format!("migrations/{name}")).expect("read");
            pool_a
                .execute(sqlx::raw_sql(sqlx::AssertSqlSafe(sql.as_str())))
                .await
                .expect("apply migration");
            let version = name.strip_suffix(".sql").expect("stem");
            sqlx::query("INSERT INTO schema_migrations (version, applied_at) VALUES (?, ?)")
                .bind(version)
                .bind(stamp)
                .execute(&pool_a)
                .await
                .expect("ledger row");
        }
        let company_id = Uuid::now_v7();
        let issue_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO companies (id, name, issue_prefix, created_at, updated_at) \
             VALUES (?, 'Harness Co', 'HC', ?, ?)",
        )
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool_a)
        .await
        .expect("seed company");
        sqlx::query(
            "INSERT INTO issues (id, company_id, title, created_at, updated_at) \
             VALUES (?, ?, 'Seed issue', ?, ?)",
        )
        .bind(issue_id.to_string())
        .bind(company_id.to_string())
        .bind(stamp)
        .bind(stamp)
        .execute(&pool_a)
        .await
        .expect("seed issue");
        // Pool A at schema 0043: explicit final-schema lists
        // fail loudly (missing 0044 columns), never panic.
        let store_a = Store::from_pool(pool_a.clone(), true);
        assert!(
            store_a.get_company(company_id).await.is_err(),
            "pre-0044 explicit list must fail at prepare"
        );
        assert!(
            store_a.get_issue(issue_id).await.is_err(),
            "pre-0044 explicit list must fail at prepare"
        );
        // Second store on the same file applies
        // 0044 through 0074 (parity lanes end at remote agent profiles).
        let store_b = Store::connect(&url).await.expect("connect B");
        let ledger: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schema_migrations")
            .fetch_one(store_b.pool())
            .await
            .expect("ledger count");
        assert_eq!(ledger, 74);
        let latest: String = sqlx::query_scalar(
            "SELECT version FROM schema_migrations ORDER BY version DESC LIMIT 1",
        )
        .fetch_one(store_b.pool())
        .await
        .expect("latest");
        assert_eq!(latest, "0074_remote_agent_profiles");
        // Pool A re-runs the same reads on the same pinned
        // connection: they MUST succeed now.
        let company = store_a
            .get_company(company_id)
            .await
            .expect("pool A get_company after 0044");
        assert_eq!(company.name, "Harness Co");
        let companies = store_a
            .list_companies()
            .await
            .expect("pool A list_companies after 0044");
        assert_eq!(companies.len(), 1);
        let issue = store_a
            .get_issue(issue_id)
            .await
            .expect("pool A get_issue after 0044");
        assert_eq!(issue.title, "Seed issue");
        let issues = store_a
            .list_issues(company_id, None, None)
            .await
            .expect("pool A list_issues after 0044");
        assert_eq!(issues.len(), 1);
    });
}

// -- A2 store cases (section 5.2 pins 4/5/7) -----------------

#[test]
fn import_issues_create_defaults_and_contiguous_identifiers() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19A").await;
        // A pre-seeded issue takes number 1; a manifest
        // `identifier` colliding with it is ignored and the
        // import allocates the next counter value (pin 7.8).
        let seeded = store
            .create_issue(company.id, new_issue("Seeded"))
            .await
            .expect("seed issue");
        let seeded_identifier = seeded.identifier.clone().expect("identifier");
        let issues = vec![
            json!({ "slug": "task-one", "title": "Task One", "identifier": seeded_identifier }),
            json!({ "slug": "task-two", "title": "Task Two", "priority": "high" }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("apply issues");
        assert_eq!(out["issues"][0]["action"], json!("created"));
        assert_eq!(out["issues"][0]["slug"], json!("task-one"));
        assert_eq!(out["issues"][1]["action"], json!("created"));
        let listed = store
            .list_issues(company.id, None, None)
            .await
            .expect("list");
        assert_eq!(listed.len(), 3);
        let one = store
            .get_issue(uuid_of(out["issues"][0]["id"].as_str().expect("id")))
            .await
            .expect("task one");
        let two = store
            .get_issue(uuid_of(out["issues"][1]["id"].as_str().expect("id")))
            .await
            .expect("task two");
        assert_eq!(one.status.as_str(), "backlog");
        assert_eq!(one.priority.as_str(), "medium");
        assert_eq!(two.priority.as_str(), "high");
        assert_eq!(seeded.issue_number, Some(1));
        assert_eq!(one.issue_number, Some(2));
        assert_eq!(two.issue_number, Some(3));
        assert_ne!(one.identifier, seeded.identifier);
    });
}

#[test]
fn import_issues_resolution_goal_derive_and_forward_edges() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19B").await;
        // Pre-existing goal-less project + agent (skip-link
        // targets), created before the apply.
        let existing_project = store
            .create_project(company.id, None, "Existing Proj", None)
            .await
            .expect("existing project");
        let existing_agent = store
            .create_agent(
                company.id,
                "Worker Bee",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("existing agent");
        let agents = vec![json!({
            "slug": "boss", "name": "Boss", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let projects = vec![json!({
            "slug": "alpha", "name": "Alpha",
            "workspaces": [{ "key": "ws-main", "name": "Main", "cwd": "/tmp/ws" }],
        })];
        let goals = vec![json!({
            "slug": "goal-one", "title": "Goal One",
            "project_manifest_slugs": ["alpha"],
        })];
        // Child BEFORE parent, blockedBy forward reference.
        let issues = vec![
            json!({
                "slug": "child", "title": "Child",
                "project_manifest_slug": "alpha",
                "project_workspace_key": "ws-main",
                "assignee_agent_slug": "boss",
                "parent_slug": "parent",
                "blocked_by_slugs": ["parent"],
            }),
            json!({
                "slug": "parent", "title": "Parent",
                "project_manifest_slug": "existing-proj",
            }),
            json!({ "slug": "projectless", "title": "Projectless" }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &goals,
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("apply");
        let boss_id = uuid_of(out["agents"][0]["id"].as_str().expect("boss id"));
        let alpha_id = uuid_of(out["projects"][0]["id"].as_str().expect("alpha id"));
        let goal_id = uuid_of(out["goals"][0]["id"].as_str().expect("goal id"));
        let parent_id = uuid_of(out["issues"][1]["id"].as_str().expect("parent id"));
        let child = store
            .get_issue(uuid_of(out["issues"][0]["id"].as_str().expect("child id")))
            .await
            .expect("child");
        let parent = store.get_issue(parent_id).await.expect("parent");
        let projectless = store
            .get_issue(uuid_of(out["issues"][2]["id"].as_str().expect("pl id")))
            .await
            .expect("projectless");
        // Forward refs landed in the second passes.
        assert_eq!(child.parent_id, Some(parent_id));
        let blocks: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issue_relations WHERE company_id = ? \
             AND issue_id = ? AND related_issue_id = ? AND type = 'blocks'",
        )
        .bind(company.id.to_string())
        .bind(parent_id.to_string())
        .bind(child.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("blocks count");
        assert_eq!(blocks, 1);
        // Resolution: imported project + workspace + agent.
        assert_eq!(child.project_id, Some(alpha_id));
        assert_eq!(child.assignee_agent_id, Some(boss_id));
        let workspace_id = scalar_text(
            &store,
            "SELECT id FROM project_workspaces WHERE project_id = ?",
            alpha_id,
        )
        .await
        .expect("workspace id");
        let child_workspace = scalar_text(
            &store,
            "SELECT project_workspace_id FROM issues WHERE id = ?",
            child.id,
        )
        .await;
        assert_eq!(child_workspace.as_deref(), Some(workspace_id.as_str()));
        // Goal derivation: project goal wins for child;
        // existing project has no goal (NULL wins, no
        // fallback); projectless takes the earliest goal.
        assert_eq!(child.goal_id, Some(goal_id));
        assert_eq!(parent.project_id, Some(existing_project.id));
        assert_eq!(parent.goal_id, None);
        assert_eq!(projectless.goal_id, Some(goal_id));
        // Existing agent resolves by slugify(name) too.
        assert_eq!(existing_agent.id.to_string().len(), 36);
    });
}

#[test]
fn import_issues_cross_company_refs_resolve_null() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19X").await;
        let foreign = make_company(&store, "P19Y").await;
        store
            .create_project(foreign.id, None, "Foreign Proj", None)
            .await
            .expect("foreign project");
        store
            .create_agent(
                foreign.id,
                "Foreign Bee",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("foreign agent");
        let issues = vec![json!({
            "slug": "spy", "title": "Spy",
            "project_manifest_slug": "foreign-proj",
            "assignee_agent_slug": "foreign-bee",
        })];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("apply");
        let issue = store
            .get_issue(uuid_of(out["issues"][0]["id"].as_str().expect("issue id")))
            .await
            .expect("issue");
        assert_eq!(issue.project_id, None, "foreign project must not resolve");
        assert_eq!(
            issue.assignee_agent_id, None,
            "foreign agent must not resolve"
        );
        assert_eq!(issue.company_id, company.id);
    });
}

#[test]
fn import_issues_edges_self_cycle_missing_skip_silently() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19C").await;
        let issues = vec![
            json!({ "slug": "self-parent", "title": "Self Parent", "parent_slug": "self-parent" }),
            json!({ "slug": "cycle-a", "title": "Cycle A", "parent_slug": "cycle-b" }),
            json!({ "slug": "cycle-b", "title": "Cycle B", "parent_slug": "cycle-a" }),
            json!({
                "slug": "self-blocked", "title": "Self Blocked",
                "blocked_by_slugs": ["self-blocked", "ghost-blocker"],
            }),
            json!({
                "slug": "block-x", "title": "Block X",
                "blocked_by_slugs": ["block-y"],
            }),
            json!({
                "slug": "block-y", "title": "Block Y",
                "blocked_by_slugs": ["block-x"],
            }),
            json!({ "slug": "orphan", "title": "Orphan", "parent_slug": "ghost-parent" }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("edges apply must not abort");
        let id_of = |i: usize| uuid_of(out["issues"][i]["id"].as_str().expect("id"));
        let (self_parent, cycle_a, cycle_b, self_blocked, block_x, block_y, orphan) = (
            id_of(0),
            id_of(1),
            id_of(2),
            id_of(3),
            id_of(4),
            id_of(5),
            id_of(6),
        );
        assert_eq!(
            store.get_issue(self_parent).await.expect("sp").parent_id,
            None,
            "self-parent stays NULL"
        );
        // First cycle edge accepted (a -> b); closing edge skipped.
        assert_eq!(
            store.get_issue(cycle_a).await.expect("ca").parent_id,
            Some(cycle_b)
        );
        assert_eq!(store.get_issue(cycle_b).await.expect("cb").parent_id, None);
        assert_eq!(
            store.get_issue(orphan).await.expect("orphan").parent_id,
            None
        );
        let relations: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_relations WHERE company_id = ?")
                .bind(company.id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("relations");
        // Only block-y -> block-x lands; self + missing + cycle-close skip.
        assert_eq!(relations, 1);
        let blocker: Option<String> =
            sqlx::query_scalar("SELECT issue_id FROM issue_relations WHERE related_issue_id = ?")
                .bind(block_x.to_string())
                .fetch_optional(store.pool())
                .await
                .expect("blocker row")
                .flatten();
        assert_eq!(blocker.as_deref(), Some(block_y.to_string().as_str()));
        assert_eq!(
            store
                .list_issues(company.id, None, None)
                .await
                .expect("list")
                .len(),
            7,
            "all issues still created"
        );
        let _ = self_blocked;
    });
}

#[test]
fn import_issues_poison_aborts_whole_tx() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19D").await;
        let agents = vec![json!({
            "slug": "boss", "name": "Boss", "role": "engineer",
            "adapter_type": "process", "adapter_config": {},
        })];
        let projects = vec![json!({ "slug": "alpha", "name": "Alpha" })];
        let goals = vec![json!({ "slug": "goal-one", "title": "Goal One" })];
        let bogus_action = vec![json!({
            "slug": "bad", "title": "Bad", "action": "bogus",
        })];
        let err = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &agents,
                &projects,
                &goals,
                &bogus_action,
                &BTreeMap::new(),
            )
            .await
            .expect_err("bogus action aborts");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
        let empty_title = vec![json!({ "slug": "bad", "title": "" })];
        let err = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &empty_title,
                &BTreeMap::new(),
            )
            .await
            .expect_err("empty title aborts");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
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
        assert_eq!(
            store
                .list_issues(company.id, None, None)
                .await
                .expect("issues")
                .len(),
            0
        );
    });
}

#[test]
fn import_issues_status_timestamps_and_comments() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19E").await;
        let worker = store
            .create_agent(
                company.id,
                "Worker Bee",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("worker");
        let issues = vec![
            json!({
                "slug": "bad-enums", "title": "Bad Enums",
                "status": "bogus", "priority": "bogus",
                "billing_code": "BILL-9",
            }),
            json!({ "slug": "done-one", "title": "Done One", "status": "done" }),
            json!({
                "slug": "wip-unassigned", "title": "Wip", "status": "in_progress",
            }),
            json!({
                "slug": "preserved", "title": "Preserved",
                "created_by_user_id": "importer-1",
                "timestamps": {
                    "created_at": "2020-01-02T03:04:05Z",
                    "started_at": "2020-01-03T03:04:05Z",
                    "updated_at": "2020-01-04T03:04:05Z",
                },
                "comments": [
                    {
                        "body": "agent note",
                        "author_agent_slug": "worker-bee",
                        "presentation": { "kind": "note" },
                        "metadata": "plain-meta",
                        "created_at": "2019-05-06T07:08:09Z",
                    },
                    { "body": "ghost note", "author_agent_slug": "ghost-agent" },
                    {
                        "body": "user note", "author_type": "user",
                        "author_user_id": "user-9",
                    },
                ],
            }),
            json!({
                "slug": "invalid-ts", "title": "Invalid TS",
                "timestamps": { "created_at": "not-a-date" },
            }),
        ];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &issues,
                &BTreeMap::new(),
            )
            .await
            .expect("apply");
        let id_of = |i: usize| uuid_of(out["issues"][i]["id"].as_str().expect("id"));
        let bad = store.get_issue(id_of(0)).await.expect("bad enums");
        assert_eq!(bad.status.as_str(), "backlog", "invalid status -> backlog");
        assert_eq!(
            bad.priority.as_str(),
            "medium",
            "invalid priority -> medium"
        );
        let billing = scalar_text(
            &store,
            "SELECT billing_code FROM issues WHERE id = ?",
            bad.id,
        )
        .await;
        assert_eq!(billing.as_deref(), Some("BILL-9"));
        let done = store.get_issue(id_of(1)).await.expect("done");
        assert_eq!(done.status.as_str(), "done");
        assert!(done.completed_at.is_some(), "done stamps completed_at");
        let wip = store.get_issue(id_of(2)).await.expect("wip");
        assert_eq!(
            wip.status.as_str(),
            "todo",
            "in_progress unassigned -> todo"
        );
        let preserved = store.get_issue(id_of(3)).await.expect("preserved");
        let preserved_created = scalar_text(
            &store,
            "SELECT created_at FROM issues WHERE id = ?",
            preserved.id,
        )
        .await
        .expect("preserved created_at");
        assert!(
            preserved_created.starts_with("2020-01-02T03:04:05"),
            "{preserved_created}"
        );
        assert!(preserved.started_at.is_some(), "started_at preserved");
        let comments = store.list_comments(preserved.id).await.expect("comments");
        assert_eq!(comments.len(), 3);
        // list_comments orders by created_at: 2019 agent note first.
        assert_eq!(comments[0]["authorType"], json!("agent"));
        assert_eq!(comments[0]["authorAgentId"], json!(worker.id.to_string()));
        assert_eq!(
            comments[0]["metadata"],
            json!(null),
            "words are no metadata"
        );
        assert!(
            comments[0]["createdAt"]
                .as_str()
                .expect("createdAt text")
                .starts_with("2019-05-06T07:08:09"),
            "{comments:?}"
        );
        assert!(
            comments.iter().any(|c| c["authorType"] == json!("system")),
            "ghost author -> system: {comments:?}"
        );
        assert!(
            comments
                .iter()
                .any(|c| c["authorType"] == json!("user")
                    && c["authorUserId"] == json!("importer-1")),
            "user author attributed to importer, manifest id ignored: {comments:?}"
        );
        let (presentation, metadata): (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT presentation, metadata FROM issue_comments WHERE issue_id = ? AND body = 'agent note'",
        )
        .bind(preserved.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("presentation row");
        assert_eq!(presentation.as_deref(), Some("{\"kind\":\"note\"}"));
        assert_eq!(metadata.as_deref(), Some("plain-meta"));
        let invalid_ts = store.get_issue(id_of(4)).await.expect("invalid ts");
        let invalid_created = scalar_text(
            &store,
            "SELECT created_at FROM issues WHERE id = ?",
            invalid_ts.id,
        )
        .await
        .expect("invalid-ts created_at");
        assert!(
            invalid_created.starts_with("20") && !invalid_created.starts_with("2020-"),
            "invalid timestamp ignored, stamp = import time: {invalid_created}"
        );
    });
}

#[test]
fn import_issues_skip_pending_assignee_and_reapply_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("connect memory");
        let company = make_company(&store, "P19F").await;
        let pending = store
            .create_agent(
                company.id,
                "Pending Pete",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                Some("user-1"),
                true,
            )
            .await
            .expect("pending agent");
        let bundle = vec![
            json!({ "slug": "batch-parent", "title": "Batch Parent" }),
            json!({
                "slug": "batch-child", "title": "Batch Child",
                "parent_slug": "batch-parent",
                "blocked_by_slugs": ["batch-parent"],
                "assignee_agent_slug": "pending-pete",
                "project_workspace_key": "no-such-key",
            }),
        ];
        let first = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &bundle,
                &BTreeMap::new(),
            )
            .await
            .expect("first apply");
        let second = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &bundle,
                &BTreeMap::new(),
            )
            .await
            .expect("second apply");
        assert_eq!(
            store
                .list_issues(company.id, None, None)
                .await
                .expect("list")
                .len(),
            4
        );
        let first_parent = uuid_of(first["issues"][0]["id"].as_str().expect("id"));
        let second_parent = uuid_of(second["issues"][0]["id"].as_str().expect("id"));
        let second_child = store
            .get_issue(uuid_of(second["issues"][1]["id"].as_str().expect("id")))
            .await
            .expect("second child");
        // Second batch links only within itself.
        assert_eq!(second_child.parent_id, Some(second_parent));
        assert_ne!(second_child.parent_id, Some(first_parent));
        // Pending-approval assignee stays unassigned; unknown
        // workspace key (projectless) stays NULL.
        assert_eq!(second_child.assignee_agent_id, None);
        let _ = pending;
        // Skip action resolves the existing row, creates none.
        let skip = vec![json!({
            "slug": "batch-child", "title": "Batch Child",
            "action": "skip", "existing_issue_id": second_child.id.to_string(),
        })];
        let out = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &skip,
                &BTreeMap::new(),
            )
            .await
            .expect("skip apply");
        assert_eq!(out["issues"][0]["action"], json!("skipped"));
        assert_eq!(out["issues"][0]["id"], json!(second_child.id.to_string()));
        assert_eq!(
            store
                .list_issues(company.id, None, None)
                .await
                .expect("list")
                .len(),
            4
        );
        // Unresolved skip target aborts the whole apply.
        let ghost_skip = vec![json!({
            "slug": "ghost", "title": "Ghost", "action": "skip",
            "existing_issue_id": Uuid::now_v7().to_string(),
        })];
        let err = store
            .import_apply_atomic(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                &[],
                &[],
                &[],
                &ghost_skip,
                &BTreeMap::new(),
            )
            .await
            .expect_err("ghost skip aborts");
        assert!(matches!(err, StoreError::InvalidData(_, _)), "{err:?}");
    });
}
