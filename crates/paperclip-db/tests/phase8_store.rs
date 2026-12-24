//! Phase 8 Lane D DB-half tests (contract sections 3.6, 4.4, 7,
//! 9): heartbeat sub-reads, skills catalog, execution-workspace
//! read tier, interaction claim/dismiss/delivery, environment
//! rename + null-clear + instance settings, and S7 read
//! redaction + activity `runId`. In-memory SQLite only; rows the
//! store has no insert op for this phase (workspaces, documents,
//! relations, interactions) are seeded with pool SQL, mirroring
//! the `store_swap.rs` bad-JSON seeding precedent.

use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, GoalLevel, IssuePriority};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const STAMP: &str = "2026-01-01T00:00:00.000Z";

async fn make_company(store: &Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> Uuid {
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
        .id
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, parent_id: Option<Uuid>) -> Uuid {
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
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("create issue")
        .id
}

#[test]
fn heartbeat_subreads_ancestors_cursor_comment_relations_and_default_goal() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "HBX").await;
        let other_company = make_company(&store, "HBY").await;
        let root = make_issue(&store, company, "Root", None).await;
        let mid = make_issue(&store, company, "Mid", Some(root)).await;
        let leaf = make_issue(&store, company, "Leaf", Some(mid)).await;

        // Ancestors: root-first, self excluded, pinned field set.
        let ancestors = store.list_issue_ancestors(leaf).await.expect("ancestors");
        assert_eq!(ancestors.len(), 2);
        assert_eq!(ancestors[0]["id"], json!(root.to_string()));
        assert_eq!(ancestors[0]["title"], "Root");
        assert_eq!(ancestors[1]["id"], json!(mid.to_string()));
        assert!(ancestors[0]["identifier"].is_string());
        assert!(
            store
                .list_issue_ancestors(root)
                .await
                .expect("root ancestors")
                .is_empty()
        );

        // Comments + cursor: deleted rows drop out of both.
        let first = store
            .create_comment(
                company,
                leaf,
                None,
                Some("user-1"),
                None,
                "first",
                None,
                None,
            )
            .await
            .expect("comment 1");
        let second = store
            .create_comment(
                company,
                leaf,
                None,
                Some("user-1"),
                None,
                "second",
                None,
                None,
            )
            .await
            .expect("comment 2");
        let cursor = store.get_comment_cursor(leaf).await.expect("cursor");
        assert_eq!(cursor["totalComments"], 2);
        assert_eq!(cursor["latestCommentId"], json!(second.to_string()));
        assert!(cursor["latestCommentAt"].is_string());
        let empty_cursor = store.get_comment_cursor(root).await.expect("empty cursor");
        assert_eq!(
            empty_cursor,
            json!({ "totalComments": 0, "latestCommentId": null, "latestCommentAt": null })
        );
        sqlx::query("UPDATE issue_comments SET deleted_at = ? WHERE id = ?")
            .bind(STAMP)
            .bind(second.to_string())
            .execute(store.pool())
            .await
            .expect("soft-delete");
        let cursor = store
            .get_comment_cursor(leaf)
            .await
            .expect("cursor after delete");
        assert_eq!(cursor["totalComments"], 1);
        assert_eq!(cursor["latestCommentId"], json!(first.to_string()));
        assert!(
            store
                .get_issue_comment(second)
                .await
                .expect("deleted comment")
                .is_none()
        );
        let live = store
            .get_issue_comment(first)
            .await
            .expect("live comment")
            .expect("comment row");
        assert_eq!(live["body"], "first");
        assert_eq!(live["issueId"], json!(leaf.to_string()));

        // Relations: same-company edges read; cross-company edges
        // are suppressed in SQL (no existence leak).
        let blocker = make_issue(&store, company, "Blocker", None).await;
        let blocked = make_issue(&store, company, "Blocked", None).await;
        let outsider = make_issue(&store, other_company, "Outsider", None).await;
        let insert_relation = |company_id: Uuid, issue_id: Uuid, related: Uuid| {
            let store = store.clone();
            async move {
                sqlx::query(
                    "INSERT INTO issue_relations \
                         (id, company_id, issue_id, related_issue_id, type, created_at, updated_at) \
                     VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(company_id.to_string())
                .bind(issue_id.to_string())
                .bind(related.to_string())
                .bind(STAMP)
                .bind(STAMP)
                .execute(store.pool())
                .await
                .expect("seed relation")
            }
        };
        insert_relation(company, blocker, leaf).await;
        insert_relation(company, leaf, blocked).await;
        insert_relation(company, outsider, leaf).await; // cross-company node
        insert_relation(other_company, leaf, outsider).await; // cross-company edge company
        let relations = store
            .get_issue_relation_summaries(leaf)
            .await
            .expect("relations");
        let blocked_by = relations["blockedBy"].as_array().expect("blockedBy array");
        assert_eq!(blocked_by.len(), 1);
        assert_eq!(blocked_by[0]["id"], json!(blocker.to_string()));
        assert_eq!(blocked_by[0]["title"], "Blocker");
        let blocks = relations["blocks"].as_array().expect("blocks array");
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["id"], json!(blocked.to_string()));

        // Default goal: earliest by (created_at, id); None when empty.
        assert!(
            store
                .get_default_company_goal(other_company)
                .await
                .expect("no goals")
                .is_none()
        );
        let later = store
            .create_goal(company, "Later", GoalLevel::Task, None, None)
            .await
            .expect("goal later");
        let earlier_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO goals (id, company_id, title, level, status, created_at, updated_at) \
             VALUES (?, ?, 'Earlier', 'task', 'planned', '2025-01-01T00:00:00.000Z', '2025-01-01T00:00:00.000Z')",
        )
        .bind(earlier_id.to_string())
        .bind(company.to_string())
        .execute(store.pool())
        .await
        .expect("seed earlier goal");
        let default_goal = store
            .get_default_company_goal(company)
            .await
            .expect("default goal")
            .expect("goal present");
        assert_eq!(default_goal.id, earlier_id);
        assert_ne!(default_goal.id, later.id);
    });
}

#[test]
fn document_by_key_reads_latest_body_and_misses_cleanly() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "DOC").await;
        let issue = make_issue(&store, company, "Doc issue", None).await;
        let document_id = Uuid::new_v4();
        let revision_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO documents \
                 (id, company_id, title, latest_body, latest_revision_id, latest_revision_number, created_at, updated_at) \
             VALUES (?, ?, 'Plan', 'body v3', ?, 3, ?, ?)",
        )
        .bind(document_id.to_string())
        .bind(company.to_string())
        .bind(revision_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed document");
        sqlx::query(
            "INSERT INTO issue_documents (id, company_id, issue_id, document_id, key, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'continuation-summary', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company.to_string())
        .bind(issue.to_string())
        .bind(document_id.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed issue document");

        let doc = store
            .get_issue_document_by_key(issue, "continuation-summary")
            .await
            .expect("by key")
            .expect("document present");
        assert_eq!(
            doc,
            json!({
                "key": "continuation-summary",
                "title": "Plan",
                "body": "body v3",
                "latestRevisionId": revision_id.to_string(),
                "latestRevisionNumber": 3,
                // Phase 11 S1.6: projection widened with the
                // parsed-or-null document trust stamp.
                "sourceTrust": Value::Null,
                "updatedAt": STAMP,
            })
        );
        assert!(
            store
                .get_issue_document_by_key(issue, "missing")
                .await
                .expect("missing key")
                .is_none()
        );
        assert!(
            store
                .get_issue_document_by_key(Uuid::new_v4(), "continuation-summary")
                .await
                .expect("missing issue")
                .is_none()
        );
    });
}

#[test]
fn company_skills_insert_list_search_and_company_scope() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "SKA").await;
        let company_b = make_company(&store, "SKB").await;
        let deploy = store
            .insert_company_skill(company_a, "deploy", "Deploying", "# Deploy\nsteps")
            .await
            .expect("insert deploy");
        store
            .insert_company_skill(company_a, "review", "Code Review", "# Review")
            .await
            .expect("insert review");
        // Same key in another company is a different row.
        store
            .insert_company_skill(company_b, "deploy", "Deploy B", "# B")
            .await
            .expect("insert deploy B");

        let got = store
            .get_company_skill(company_a, deploy)
            .await
            .expect("get skill");
        assert_eq!(got["key"], "deploy");
        assert_eq!(got["slug"], "deploy");
        assert_eq!(got["markdown"], "# Deploy\nsteps");
        assert_eq!(got["categories"], json!([]));
        assert_eq!(got["sharingScope"], "company");
        assert_eq!(got["description"], Value::Null);
        // Cross-company and absent reads are NotFound, never a row.
        assert!(matches!(
            store.get_company_skill(company_b, deploy).await,
            Err(StoreError::NotFound(_))
        ));
        assert!(matches!(
            store.get_company_skill(company_a, Uuid::new_v4()).await,
            Err(StoreError::NotFound(_))
        ));
        // Duplicate key in one company conflicts; bogus company 404s.
        let dup = store
            .insert_company_skill(company_a, "deploy", "Again", "x")
            .await;
        assert!(matches!(dup, Err(StoreError::Conflict(_))), "{dup:?}");
        let bogus = store
            .insert_company_skill(Uuid::new_v4(), "deploy", "Again", "x")
            .await;
        assert!(matches!(bogus, Err(StoreError::NotFound(_))), "{bogus:?}");

        let all_a = store
            .list_company_skills(company_a, None)
            .await
            .expect("list A");
        assert_eq!(all_a.len(), 2);
        let searched = store
            .list_company_skills(company_a, Some("DEPLO"))
            .await
            .expect("search A");
        assert_eq!(searched.len(), 1);
        assert_eq!(searched[0]["id"], json!(deploy.to_string()));
        let list_b = store
            .list_company_skills(company_b, None)
            .await
            .expect("list B");
        assert_eq!(list_b.len(), 1);
        assert_eq!(list_b[0]["name"], "Deploy B");
    });
}

#[test]
fn execution_workspaces_read_tier_includes_services_and_issue_link() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "WSA").await;
        let company_b = make_company(&store, "WSB").await;
        let issue = make_issue(&store, company_a, "WS issue", None).await;
        let plain_issue = make_issue(&store, company_a, "Plain issue", None).await;
        let workspace_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO execution_workspaces \
                 (id, company_id, source_issue_id, mode, strategy_type, name, status, cwd, created_at, updated_at) \
             VALUES (?, ?, ?, 'shared', 'branch', 'ws-1', 'active', '/tmp/ws', ?, ?)",
        )
        .bind(workspace_id.to_string())
        .bind(company_a.to_string())
        .bind(issue.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed workspace");
        let insert_service = |company_id: Uuid, name: &str, status: &str, created: &str| {
            let store = store.clone();
            let workspace_id = workspace_id.to_string();
            let company_id = company_id.to_string();
            let name = name.to_owned();
            let status = status.to_owned();
            let created = created.to_owned();
            async move {
                sqlx::query(
                    "INSERT INTO workspace_runtime_services \
                         (id, company_id, execution_workspace_id, scope_type, service_name, status, lifecycle, provider, url, exposure_handle, created_at, updated_at) \
                     VALUES (?, ?, ?, 'execution_workspace', ?, ?, 'managed', 'local', 'http://127.0.0.1:9', 'secret-handle', ?, ?)",
                )
                .bind(Uuid::new_v4().to_string())
                .bind(&company_id)
                .bind(&workspace_id)
                .bind(&name)
                .bind(&status)
                .bind(&created)
                .bind(&created)
                .execute(store.pool())
                .await
                .expect("seed service")
            }
        };
        insert_service(company_a, "api", "running", "2026-01-01T00:00:00.000Z").await;
        insert_service(company_a, "web", "stopped", "2026-01-02T00:00:00.000Z").await;
        // Cross-company service row on the same workspace id: the
        // company bound in SQL must suppress it.
        insert_service(company_b, "foreign", "running", "2026-01-03T00:00:00.000Z").await;

        let bare = store
            .get_execution_workspace(workspace_id, false)
            .await
            .expect("get bare")
            .expect("workspace present");
        assert_eq!(bare["name"], "ws-1");
        assert_eq!(bare["companyId"], json!(company_a.to_string()));
        assert!(bare.get("runtimeServices").is_none(), "{bare}");

        let full = store
            .get_execution_workspace(workspace_id, true)
            .await
            .expect("get full")
            .expect("workspace present");
        let services = full["runtimeServices"].as_array().expect("services array");
        assert_eq!(services.len(), 2);
        // The newest first.
        assert_eq!(services[0]["serviceName"], "web");
        assert_eq!(services[1]["serviceName"], "api");
        assert_eq!(services[1]["status"], "running");
        assert_eq!(services[1]["url"], "http://127.0.0.1:9");
        // Server-private handle is stored but never projected.
        assert!(services[1].get("exposureHandle").is_none());
        assert!(services[1].get("backendUrl").is_none());

        assert!(
            store
                .get_execution_workspace(Uuid::new_v4(), true)
                .await
                .expect("get missing")
                .is_none()
        );

        // Issue link (migration 0015 column) resolves with services.
        sqlx::query("UPDATE issues SET execution_workspace_id = ? WHERE id = ?")
            .bind(workspace_id.to_string())
            .bind(issue.to_string())
            .execute(store.pool())
            .await
            .expect("link workspace");
        let for_issue = store
            .get_execution_workspace_for_issue(issue)
            .await
            .expect("for issue")
            .expect("linked workspace");
        assert_eq!(for_issue["id"], json!(workspace_id.to_string()));
        assert_eq!(
            for_issue["runtimeServices"]
                .as_array()
                .expect("services")
                .len(),
            2
        );
        assert!(
            store
                .get_execution_workspace_for_issue(plain_issue)
                .await
                .expect("unlinked issue")
                .is_none()
        );

        let list_a = store
            .list_execution_workspaces(company_a)
            .await
            .expect("list A");
        assert_eq!(list_a.len(), 1);
        assert!(list_a[0].get("runtimeServices").is_none());
        assert!(
            store
                .list_execution_workspaces(company_b)
                .await
                .expect("list B")
                .is_empty()
        );
    });
}

async fn seed_interaction(store: &Store, company_id: Uuid, issue_id: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO issue_thread_interactions \
             (id, company_id, issue_id, kind, status, payload, created_at, updated_at) \
         VALUES (?, ?, ?, 'ask_user_questions', 'pending', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(issue_id.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed interaction");
    id
}

#[test]
fn interaction_claim_once_dismiss_and_atomic_delivery() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "INT").await;
        let other_company = make_company(&store, "IN2").await;
        let issue = make_issue(&store, company, "Interaction issue", None).await;
        let agent = make_agent(&store, company, "Answerer").await;

        let first = seed_interaction(&store, company, issue).await;
        let fetched = store
            .get_interaction(company, issue, first)
            .await
            .expect("fetch")
            .expect("interaction present");
        assert_eq!(fetched["status"], "pending");
        assert_eq!(fetched["kind"], "ask_user_questions");
        assert_eq!(fetched["continuationPolicy"], "wake_assignee");
        assert!(
            store
                .get_interaction(other_company, issue, first)
                .await
                .expect("cross-company fetch")
                .is_none()
        );
        assert!(
            store
                .get_interaction(company, Uuid::new_v4(), first)
                .await
                .expect("cross-issue fetch")
                .is_none()
        );

        // Claim once: second claim is None (409 at the handler).
        let claimed = store
            .claim_interaction_resolution(
                company,
                issue,
                first,
                "answered",
                "{\"version\":1}",
                Some(agent),
                None,
                None,
                STAMP,
            )
            .await
            .expect("claim")
            .expect("first claim wins");
        assert_eq!(claimed["status"], "answered");
        assert_eq!(claimed["resolvedByAgentId"], json!(agent.to_string()));
        assert_eq!(claimed["resolvedAt"], STAMP);
        assert!(
            store
                .claim_interaction_resolution(
                    company,
                    issue,
                    first,
                    "answered",
                    "{\"version\":1}",
                    Some(agent),
                    None,
                    None,
                    STAMP,
                )
                .await
                .expect("second claim")
                .is_none()
        );

        // Respond composition: claim + delivery in ONE tx.
        let second = seed_interaction(&store, company, issue).await;
        let mut tx = store.begin_write().await.expect("begin tx");
        let claimed = Store::claim_interaction_resolution_tx(
            &mut tx,
            company,
            issue,
            second,
            "answered",
            "{\"version\":1,\"answers\":{}}",
            Some(agent),
            None,
            None,
            STAMP,
        )
        .await
        .expect("tx claim")
        .expect("tx claim wins");
        assert_eq!(claimed["status"], "answered");
        let delivery_id = Store::insert_question_delivery_tx(
            &mut tx,
            company,
            issue,
            second,
            Some(agent),
            None,
            "{\"version\":1,\"answers\":{}}",
        )
        .await
        .expect("tx delivery");
        tx.commit().await.expect("commit tx");
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM issue_question_deliveries WHERE id = ?")
                .bind(delivery_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("delivery count");
        assert_eq!(count, 1);

        // Rollback path: an uncommitted claim leaves the row pending.
        let third = seed_interaction(&store, company, issue).await;
        {
            let mut tx = store.begin_write().await.expect("begin rollback tx");
            let rolled = Store::claim_interaction_resolution_tx(
                &mut tx,
                company,
                issue,
                third,
                "answered",
                "{}",
                Some(agent),
                None,
                None,
                STAMP,
            )
            .await
            .expect("rollback claim")
            .expect("claim inside tx wins");
            assert_eq!(rolled["status"], "answered");
            // Drop without commit: tx rolls back.
        }
        let after_rollback = store
            .get_interaction(company, issue, third)
            .await
            .expect("fetch after rollback")
            .expect("interaction present");
        assert_eq!(after_rollback["status"], "pending");

        // Pinned non-tx delivery insert.
        let delivery2 = store
            .insert_question_delivery(company, issue, third, Some(agent), None, "{\"v\":1}")
            .await
            .expect("delivery insert");
        assert_ne!(delivery2, Uuid::nil());

        // Dismiss: stamps only, status stays pending, once only.
        let dismissed = store
            .dismiss_interaction(company, issue, third, "user-1".to_owned(), STAMP)
            .await
            .expect("dismiss")
            .expect("first dismiss wins");
        assert_eq!(dismissed["status"], "pending");
        assert_eq!(dismissed["dismissedAt"], STAMP);
        assert_eq!(dismissed["dismissedByUserId"], "user-1");
        assert!(
            store
                .dismiss_interaction(company, issue, third, "user-1".to_owned(), STAMP)
                .await
                .expect("second dismiss")
                .is_none()
        );
        // A dismissed-but-pending row still claims exactly once.
        assert!(
            store
                .claim_interaction_resolution(
                    company,
                    issue,
                    third,
                    "answered",
                    "{}",
                    Some(agent),
                    None,
                    None,
                    STAMP,
                )
                .await
                .expect("claim after dismiss")
                .is_some()
        );
    });
}

#[test]
fn environments_rename_null_clear_and_instance_settings() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let first = store
            .create_environment(
                "alpha",
                Some("keep-or-clear"),
                "ssh",
                Some("archived"),
                &json!({"image": "alpine"}),
                &json!({}),
                &json!({"owner": "platform"}),
            )
            .await
            .expect("create archived ssh");
        assert_eq!(first.status, "archived");
        let second = store
            .create_environment(
                "beta",
                None,
                "sandbox",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect("create beta defaults active");
        assert_eq!(second.status, "active");

        // Rename: duplicate (excluding self) conflicts; own name ok.
        let dup = store
            .update_environment(second.id, Some("alpha"), None, None, None, None, None, None)
            .await;
        assert!(matches!(dup, Err(StoreError::Conflict(_))), "{dup:?}");
        let renamed = store
            .update_environment(
                second.id,
                Some("beta-renamed"),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("rename");
        assert_eq!(renamed.name, "beta-renamed");
        let same = store
            .update_environment(first.id, Some("alpha"), None, None, None, None, None, None)
            .await
            .expect("rename to own name");
        assert_eq!(same.name, "alpha");

        // Null-clear: description Some(None) -> NULL; metadata
        // Some(None) -> stored {} (now also returned as {}).
        let cleared = store
            .update_environment(
                first.id,
                None,
                Some(None),
                None,
                None,
                None,
                None,
                Some(None),
            )
            .await
            .expect("null clear");
        assert_eq!(cleared.description, None);
        assert_eq!(cleared.metadata, json!({}));
        // Absent (outer None) keeps cleared values; absent row 404s.
        let kept = store
            .update_environment(first.id, None, None, None, None, None, None, None)
            .await
            .expect("keep");
        assert_eq!(kept.description, None);
        assert_eq!(kept.config, json!({"image": "alpine"}));
        assert!(matches!(
            store
                .update_environment(Uuid::new_v4(), None, None, None, None, None, None, None)
                .await,
            Err(StoreError::NotFound(_))
        ));

        // Instance settings singleton: seeded empty, set/get/clear,
        // bogus env id is NotFound (never a dangling default).
        let settings = store.get_instance_settings().await.expect("settings");
        assert_eq!(settings["defaultEnvironmentId"], Value::Null);
        assert_eq!(settings["experimental"], json!({}));
        store
            .set_instance_default_environment(Some(first.id))
            .await
            .expect("set default");
        let settings = store
            .get_instance_settings()
            .await
            .expect("settings after set");
        assert_eq!(
            settings["defaultEnvironmentId"],
            json!(first.id.to_string())
        );
        assert!(matches!(
            store
                .set_instance_default_environment(Some(Uuid::new_v4()))
                .await,
            Err(StoreError::NotFound(_))
        ));
        store
            .set_instance_default_environment(None)
            .await
            .expect("clear default");
        let settings = store
            .get_instance_settings()
            .await
            .expect("settings cleared");
        assert_eq!(settings["defaultEnvironmentId"], Value::Null);
    });
}

#[test]
fn read_redaction_and_activity_run_id_projection() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "RED").await;
        let agent = make_agent(&store, company, "Redactor").await;
        let issue = make_issue(&store, company, "Redaction issue", None).await;

        // Comments: verbatim storage, redacted read; plain text intact.
        store
            .create_comment(
                company,
                issue,
                None,
                Some("user-1"),
                None,
                "plain hello",
                None,
                None,
            )
            .await
            .expect("plain comment");
        store
            .create_comment(
                company,
                issue,
                None,
                Some("user-1"),
                None,
                "login password=hunter2 failed",
                None,
                None,
            )
            .await
            .expect("secret comment");
        let comments = store.list_comments(issue).await.expect("list comments");
        assert_eq!(comments[0]["body"], "plain hello");
        assert_eq!(comments[1]["body"], "login password=***REDACTED*** failed");

        // Run events seeded RAW (bypassing the write-side walker):
        // the read half must still redact message + payload.
        let queued = store
            .enqueue_wakeup(
                company,
                agent,
                None,
                "manual",
                None,
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .expect("enqueue run");
        let run_id = queued.id;
        sqlx::query(
            "INSERT INTO heartbeat_run_events \
                 (id, company_id, run_id, agent_id, seq, event_type, message, payload, created_at) \
             VALUES (?, ?, ?, ?, 1, 'log', 'Bearer abcdefghijtoken end', ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company.to_string())
        .bind(run_id.to_string())
        .bind(agent.to_string())
        .bind(json!({"password": "hunter2", "note": "ok", "token_count": 3}).to_string())
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed raw event");
        let events = store.list_run_events(run_id).await.expect("list events");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["message"], "Bearer ***REDACTED*** end");
        assert_eq!(events[0]["payload"]["password"], "***REDACTED***");
        assert_eq!(events[0]["payload"]["note"], "ok");
        assert_eq!(events[0]["payload"]["token_count"], 3);

        // Activity: runId projected by both list ops.
        store
            .log_activity(
                company,
                "agent",
                &agent.to_string(),
                "issue.checked_out",
                "issue",
                &issue.to_string(),
                Some(agent),
                Some(run_id),
                &json!({"api_key": "sk-live-1"}),
            )
            .await
            .expect("log activity");
        let activity = store
            .list_activity(
                company,
                &paperclip_db::resource_visibility::ReadScope::System,
                10,
            )
            .await
            .expect("list activity");
        // Newest first; the task's own creation is recorded too.
        assert_eq!(activity[0]["action"], "issue.checked_out");
        assert_eq!(activity[0]["runId"], json!(run_id.to_string()));
        let since = store
            .list_activity_since(
                company,
                &paperclip_db::resource_visibility::ReadScope::System,
                None,
                10,
            )
            .await
            .expect("list activity since")
            .0;
        // Oldest first.
        let newest = since.last().expect("an entry");
        assert_eq!(newest["runId"], json!(run_id.to_string()));
    });
}

#[test]
fn plugin_config_concurrent_first_writes_both_succeed() {
    run(async {
        // File-backed temp store (created by this test): the
        // in-memory pool is single-connection and its checkout
        // across spawned runtimes times out instead of racing.
        let db_path = std::env::temp_dir().join(format!(
            "paperclip-phase8-config-race-{}-{}.db",
            std::process::id(),
            Uuid::new_v4()
        ));
        let store = Store::connect(&format!("sqlite://{}?mode=rwc", db_path.display()))
            .await
            .expect("temp file store");
        let company = make_company(&store, "CFR").await;
        // Contract section 6.3: concurrent first-writes to the
        // same (plugin, company) key must both succeed under the
        // atomic upsert, leaving exactly one row. Threads are
        // released together to maximize overlap (the old
        // SELECT-then-INSERT raced here). Each thread drives its
        // own test_block_on runtime like the store.rs suite.
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let mut handles = Vec::new();
        for version in [1, 2] {
            let store = store.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                let _ = barrier.wait();
                run(async move {
                    store
                        .set_plugin_config("acme.a", company, &json!({ "v": version }))
                        .await
                        .expect("concurrent write")
                })
            }));
        }
        let _ = barrier.wait();
        for handle in handles {
            handle.join().expect("writer thread");
        }
        let row = store
            .get_plugin_config("acme.a", company)
            .await
            .expect("get config")
            .expect("one row");
        assert!(
            row == json!({ "v": 1 }) || row == json!({ "v": 2 }),
            "row: {row}"
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM plugin_configs WHERE plugin_id = 'acme.a' AND company_id = ?",
        )
        .bind(company.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count rows");
        assert_eq!(count, 1);
    });
}

#[test]
fn cross_company_mislinks_never_surface() {
    // Phase 8 review LOWs (defense in depth against corrupt rows):
    // a workspace whose company disagrees with the linked issue,
    // and a comment whose company disagrees with its issue, must
    // both read as absent — before the SQL company predicates
    // they surfaced verbatim.
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "MLA").await;
        let company_b = make_company(&store, "MLB").await;
        let issue = make_issue(&store, company_a, "Mislinked issue", None).await;

        // Workspace owned by B, linked from A's issue.
        let foreign_workspace = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO execution_workspaces \
                 (id, company_id, source_issue_id, mode, strategy_type, name, status, cwd, created_at, updated_at) \
             VALUES (?, ?, ?, 'shared', 'branch', 'foreign-ws', 'active', '/tmp/ws', ?, ?)",
        )
        .bind(foreign_workspace.to_string())
        .bind(company_b.to_string())
        .bind(issue.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("seed foreign workspace");
        sqlx::query("UPDATE issues SET execution_workspace_id = ? WHERE id = ?")
            .bind(foreign_workspace.to_string())
            .bind(issue.to_string())
            .execute(store.pool())
            .await
            .expect("mislink workspace");
        assert!(
            store
                .get_execution_workspace_for_issue(issue)
                .await
                .expect("for issue")
                .is_none(),
            "cross-company workspace must not surface"
        );

        // Comment whose company_id was corrupted to B.
        let comment_id = store
            .create_comment(
                company_a,
                issue,
                None,
                Some("user-1"),
                None,
                "body",
                None,
                None,
            )
            .await
            .expect("comment");
        assert!(
            store
                .get_issue_comment(comment_id)
                .await
                .expect("consistent comment")
                .is_some()
        );
        sqlx::query("UPDATE issue_comments SET company_id = ? WHERE id = ?")
            .bind(company_b.to_string())
            .bind(comment_id.to_string())
            .execute(store.pool())
            .await
            .expect("corrupt comment company");
        assert!(
            store
                .get_issue_comment(comment_id)
                .await
                .expect("corrupt comment")
                .is_none(),
            "cross-company comment must not surface"
        );
    });
}
