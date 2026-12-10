//! Phase 7 Lane D store-swap tests (contract sections 6.3, 7.2,
//! 8.4 DB halves): approval links/comments (0008), environments
//! (0009), plugin configs (0013), workspace preferences (0012),
//! and the 0010/0011 migration tables. In-memory SQLite only;
//! `sqlx::test_block_on` runtime like `store.rs` (no tokio dep).

use std::future::Future;

use paperclip_db::{NewIssue, Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole, ApprovalType, IssuePriority};
use serde_json::json;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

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

async fn make_issue(store: &Store, company_id: Uuid, title: &str) -> Uuid {
    store
        .create_issue(
            company_id,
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
            },
        )
        .await
        .expect("create issue")
        .id
}

async fn make_approval(store: &Store, company_id: Uuid) -> Uuid {
    store
        .create_approval(
            company_id,
            ApprovalType::RequestBoardApproval,
            None,
            None,
            &json!({}),
        )
        .await
        .expect("create approval")
        .id
}

// -- 0008 approval links ---------------------------------------------------

#[test]
fn approval_link_ok_idempotent_unlink_true_false_and_lists() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "ALA").await;
        let agent = make_agent(&store, company, "Worker").await;
        let issue = make_issue(&store, company, "Issue A").await;
        let approval = make_approval(&store, company).await;

        store
            .link_issue_approval(issue, approval, company, Some(agent), None)
            .await
            .expect("link");
        // Idempotent re-link succeeds without duplicating.
        store
            .link_issue_approval(issue, approval, company, None, Some("local-board".into()))
            .await
            .expect("re-link");

        let approvals = store
            .list_approvals_for_issue(issue)
            .await
            .expect("list approvals");
        assert_eq!(approvals.len(), 1);
        assert_eq!(approvals[0].id, approval);
        let issues = store
            .list_issues_for_approval(approval)
            .await
            .expect("list issues");
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].id, issue);

        assert!(
            store
                .unlink_issue_approval(issue, approval)
                .await
                .expect("unlink")
        );
        assert!(
            !store
                .unlink_issue_approval(issue, approval)
                .await
                .expect("unlink again")
        );
        assert_eq!(
            store
                .list_approvals_for_issue(issue)
                .await
                .expect("list")
                .len(),
            0
        );
    });
}

#[test]
fn approval_link_cross_company_and_missing_parents_not_found_no_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "ALA").await;
        let company_b = make_company(&store, "BET").await;
        let issue_a = make_issue(&store, company_a, "Issue A").await;
        let approval_b = make_approval(&store, company_b).await;

        let err = store
            .link_issue_approval(issue_a, approval_b, company_a, None, None)
            .await
            .expect_err("cross-company link must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        assert_eq!(
            store
                .list_approvals_for_issue(issue_a)
                .await
                .expect("list")
                .len(),
            0
        );

        let missing = Uuid::new_v4();
        let err = store
            .link_issue_approval(issue_a, missing, company_a, None, None)
            .await
            .expect_err("missing approval must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
        let err = store
            .link_issue_approval(missing, approval_b, company_b, None, None)
            .await
            .expect_err("missing issue must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
    });
}

#[test]
fn approval_lists_order_newest_first_and_exclude_corrupted_rows() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "ALA").await;
        let company_b = make_company(&store, "BET").await;
        let issue = make_issue(&store, company_a, "Issue A").await;
        let older = make_approval(&store, company_a).await;
        let newer = make_approval(&store, company_a).await;
        let foreign = make_approval(&store, company_b).await;
        for (approval, stamp) in [
            (older, "2026-01-01T00:00:00.000Z"),
            (newer, "2026-01-02T00:00:00.000Z"),
            (foreign, "2026-01-03T00:00:00.000Z"),
        ] {
            sqlx::query(
                "INSERT INTO issue_approvals \
                     (issue_id, approval_id, company_id, created_by_agent_id, created_by_user_id, created_at) \
                 VALUES (?, ?, ?, NULL, NULL, ?)",
            )
            .bind(issue.to_string())
            .bind(approval.to_string())
            .bind(company_a.to_string())
            .bind(stamp)
            .execute(store.pool())
            .await
            .expect("seed link row");
        }
        let approvals = store.list_approvals_for_issue(issue).await.expect("list");
        let ids: Vec<Uuid> = approvals.iter().map(|a| a.id).collect();
        assert_eq!(ids, vec![newer, older], "newest first, foreign excluded");
    });
}

#[test]
fn approval_comments_add_list_authorship_order_and_missing_approval() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "ALA").await;
        let agent = make_agent(&store, company, "Worker").await;
        let approval = make_approval(&store, company).await;

        let by_agent = store
            .add_approval_comment(approval, Some(agent), None, "agent note")
            .await
            .expect("agent comment");
        assert_eq!(by_agent.author_agent_id, Some(agent));
        assert_eq!(by_agent.author_user_id, None);
        let by_board = store
            .add_approval_comment(approval, None, Some("local-board".to_owned()), "board note")
            .await
            .expect("board comment");
        assert_eq!(by_board.author_agent_id, None);
        assert_eq!(by_board.author_user_id, Some("local-board".to_owned()));

        // Seeded rows pin created_at ASC ordering deterministically.
        for (id, stamp, body) in [
            (Uuid::new_v4(), "2026-02-01T00:00:00.000Z", "earlier"),
            (Uuid::new_v4(), "2026-02-02T00:00:00.000Z", "later"),
        ] {
            sqlx::query(
                "INSERT INTO approval_comments \
                     (id, approval_id, author_agent_id, author_user_id, body, created_at) \
                 VALUES (?, ?, NULL, NULL, ?, ?)",
            )
            .bind(id.to_string())
            .bind(approval.to_string())
            .bind(body)
            .bind(stamp)
            .execute(store.pool())
            .await
            .expect("seed comment");
        }
        let comments = store
            .list_approval_comments(approval)
            .await
            .expect("list comments");
        assert_eq!(comments.len(), 4);
        let seeded: Vec<&str> = comments
            .iter()
            .filter(|c| c.body == "earlier" || c.body == "later")
            .map(|c| c.body.as_str())
            .collect();
        assert_eq!(seeded, vec!["earlier", "later"]);

        let err = store
            .add_approval_comment(Uuid::new_v4(), None, None, "nowhere")
            .await
            .expect_err("missing approval must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");
    });
}

#[test]
fn approval_links_and_comments_cascade_with_parents() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = make_company(&store, "ALA").await;
        let issue = make_issue(&store, company, "Issue A").await;
        let approval = make_approval(&store, company).await;
        store
            .link_issue_approval(issue, approval, company, None, None)
            .await
            .expect("link");
        store
            .add_approval_comment(approval, None, Some("local-board".into()), "note")
            .await
            .expect("comment");

        sqlx::query("DELETE FROM approvals WHERE id = ?")
            .bind(approval.to_string())
            .execute(store.pool())
            .await
            .expect("delete approval");
        assert_eq!(
            store
                .list_approvals_for_issue(issue)
                .await
                .expect("list")
                .len(),
            0
        );
        assert_eq!(
            store
                .list_approval_comments(approval)
                .await
                .expect("comments")
                .len(),
            0
        );
    });
}

// -- 0009 environments -----------------------------------------------------

#[test]
fn environment_crud_round_trip_filters_and_absent_semantics() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let local = store
            .create_environment(
                "local-box",
                None,
                "local",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect("create local");
        assert_eq!(local.status, "active");
        assert_eq!(local.driver, "local");
        let docker = store
            .create_environment(
                "docker-box",
                Some("containers"),
                "docker",
                None,
                &json!({"image": "alpine"}),
                &json!({"K": "V"}),
                &json!({}),
            )
            .await
            .expect("create docker");

        let got = store
            .get_environment(docker.id)
            .await
            .expect("get")
            .expect("row present");
        assert_eq!(got.description, Some("containers".to_owned()));
        assert_eq!(got.config, json!({"image": "alpine"}));
        assert_eq!(got.env_vars, json!({"K": "V"}));
        assert!(
            store
                .get_environment(Uuid::new_v4())
                .await
                .expect("get absent")
                .is_none()
        );

        let all = store.list_environments(None, None).await.expect("list all");
        assert_eq!(all.len(), 2);
        let locals = store
            .list_environments(None, Some("local"))
            .await
            .expect("list local");
        assert_eq!(locals.len(), 1);
        assert_eq!(locals[0].id, local.id);
        let actives = store
            .list_environments(Some("active"), None)
            .await
            .expect("list active");
        assert_eq!(actives.len(), 2);
        assert_eq!(
            store
                .list_environments(Some("retired"), None)
                .await
                .expect("list retired")
                .len(),
            0
        );

        assert!(store.delete_environment(docker.id).await.expect("delete"));
        assert!(
            !store
                .delete_environment(docker.id)
                .await
                .expect("delete again")
        );
        assert!(
            store
                .get_environment(docker.id)
                .await
                .expect("get deleted")
                .is_none()
        );
    });
}

#[test]
fn environment_conflicts_coalesce_update_and_bad_json() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let local = store
            .create_environment(
                "local-box",
                None,
                "local",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect("create local");
        let docker = store
            .create_environment(
                "docker-box",
                Some("keep me"),
                "docker",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect("create docker");

        // Duplicate name -> Conflict with the pinned message.
        let err = store
            .create_environment(
                "docker-box",
                None,
                "ssh",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect_err("duplicate name must fail");
        assert!(
            matches!(err, StoreError::Conflict(ref m) if m.contains("already exists")),
            "{err:?}"
        );

        // Second local on create -> Conflict.
        let err = store
            .create_environment(
                "other-local",
                None,
                "local",
                None,
                &json!({}),
                &json!({}),
                &json!({}),
            )
            .await
            .expect_err("second local must fail");
        assert!(
            matches!(err, StoreError::Conflict(ref m) if m.contains("local environment")),
            "{err:?}"
        );

        // Patch docker -> local while a local row exists -> Conflict, row unchanged.
        let err = store
            .update_environment(docker.id, None, None, Some("local"), None, None, None, None)
            .await
            .expect_err("patch to local must fail");
        assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
        let held = store
            .get_environment(docker.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(held.driver, "docker");

        // Own-local patch (driver untouched) is fine; COALESCE keeps
        // unspecified fields and bumps updated_at off a seeded stamp.
        sqlx::query("UPDATE environments SET updated_at = '2020-01-01T00:00:00.000Z' WHERE id = ?")
            .bind(local.id.to_string())
            .execute(store.pool())
            .await
            .expect("seed old stamp");
        let patched = store
            .update_environment(
                local.id,
                None,
                Some(Some("renamed desc")),
                None,
                None,
                None,
                None,
                None,
            )
            .await
            .expect("own-local patch");
        assert_eq!(patched.description, Some("renamed desc".to_owned()));
        assert_eq!(patched.driver, "local");
        assert_ne!(patched.updated_at, "2020-01-01T00:00:00.000Z");

        // Unspecified description survives a status-only patch.
        let patched = store
            .update_environment(
                docker.id,
                None,
                None,
                None,
                Some("paused"),
                None,
                None,
                None,
            )
            .await
            .expect("status patch");
        assert_eq!(patched.description, Some("keep me".to_owned()));
        assert_eq!(patched.status, "paused");

        // Absent update -> NotFound.
        let err = store
            .update_environment(Uuid::new_v4(), None, None, None, None, None, None, None)
            .await
            .expect_err("absent update must fail");
        assert!(matches!(err, StoreError::NotFound(_)), "{err:?}");

        // Seeded bad JSON surfaces as InvalidJson, never {}.
        let bad_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO environments \
                 (id, name, description, driver, status, config_json, env_vars_json, metadata_json, created_at, updated_at) \
             VALUES (?, 'broken', NULL, 'ssh', 'active', 'not-json', '{}', '{}', \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(bad_id.to_string())
        .execute(store.pool())
        .await
        .expect("seed bad json");
        let err = store
            .get_environment(bad_id)
            .await
            .expect_err("bad json must fail");
        assert!(matches!(err, StoreError::InvalidJson(..)), "{err:?}");
    });
}

// -- 0013 plugin configs + 0012 workspace preferences ----------------------

#[test]
fn plugin_config_round_trip_upsert_and_company_isolation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company_a = make_company(&store, "ALA").await;
        let company_b = make_company(&store, "BET").await;

        assert_eq!(
            store
                .get_plugin_config("acme.a", company_a)
                .await
                .expect("get absent"),
            None
        );
        store
            .set_plugin_config("acme.a", company_a, &json!({"k": 1}))
            .await
            .expect("set a");
        store
            .set_plugin_config("acme.a", company_b, &json!({"k": 2}))
            .await
            .expect("set b");
        assert_eq!(
            store
                .get_plugin_config("acme.a", company_a)
                .await
                .expect("get a"),
            Some(json!({"k": 1}))
        );
        assert_eq!(
            store
                .get_plugin_config("acme.a", company_b)
                .await
                .expect("get b"),
            Some(json!({"k": 2}))
        );
        // Upsert updates in place (one row per plugin+company).
        store
            .set_plugin_config("acme.a", company_a, &json!({"k": 3}))
            .await
            .expect("set a2");
        assert_eq!(
            store
                .get_plugin_config("acme.a", company_a)
                .await
                .expect("get a2"),
            Some(json!({"k": 3}))
        );
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM plugin_configs WHERE plugin_id = 'acme.a' AND company_id = ?",
        )
        .bind(company_a.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count");
        assert_eq!(count, 1);
    });
}

#[test]
fn workspace_preference_defaults_partial_updates_and_classic_inverse() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let user = Uuid::new_v4();

        assert!(
            store
                .get_workspace_preference(user)
                .await
                .expect("get absent")
                .is_none()
        );
        // Insert with nothing supplied -> coordinator defaults on.
        let created = store
            .set_workspace_preference(user, None, None)
            .await
            .expect("create defaults");
        assert!(created.coordinator_workspace_enabled);
        assert!(!created.classic_workspace_enabled);
        assert_eq!(created.time_zone, None);

        // Partial updates keep unspecified fields; classic mirrors.
        let zoned = store
            .set_workspace_preference(user, Some(false), Some("Europe/Berlin".to_owned()))
            .await
            .expect("set false + zone");
        assert!(!zoned.coordinator_workspace_enabled);
        assert!(zoned.classic_workspace_enabled);
        assert_eq!(zoned.time_zone, Some("Europe/Berlin".to_owned()));
        assert_eq!(zoned.id, created.id, "upsert reuses the one per-user row");

        let back = store
            .set_workspace_preference(user, Some(true), None)
            .await
            .expect("set true keeps zone");
        assert!(back.coordinator_workspace_enabled);
        assert!(!back.classic_workspace_enabled);
        assert_eq!(back.time_zone, Some("Europe/Berlin".to_owned()));

        let got = store
            .get_workspace_preference(user)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.id, created.id);
        // Nil-UUID singleton (local-implicit board) is its own row.
        let local = store
            .set_workspace_preference(Uuid::nil(), Some(false), None)
            .await
            .expect("nil user row");
        assert!(!local.coordinator_workspace_enabled);
    });
}

#[test]
fn phase7_migration_tables_exist_on_fresh_memory_store() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let names: Vec<String> =
            sqlx::query_scalar("SELECT name FROM sqlite_master WHERE type = 'table'")
                .fetch_all(store.pool())
                .await
                .expect("list tables");
        for table in [
            "documents",
            "document_revisions",
            "issue_documents",
            "issue_thread_interactions",
            "user_workspace_preferences",
            "plugin_configs",
        ] {
            assert!(
                names.iter().any(|n| n == table),
                "missing table {table} in {names:?}"
            );
        }
        // Idempotency partial-unique index from 0011 is registered.
        let indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND tbl_name = 'issue_thread_interactions'",
        )
        .fetch_all(store.pool())
        .await
        .expect("list indexes");
        assert!(
            indexes
                .iter()
                .any(|n| n == "issue_thread_interactions_idem"),
            "{indexes:?}"
        );
    });
}
