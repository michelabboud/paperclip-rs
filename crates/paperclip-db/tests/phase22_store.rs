//! Chat publications staging ledger (Phase 22 D1, migration
//! 0046): insert/get/batch ops, idempotency, FK cascades, and
//! the state CHECK over in-memory SQLite. Live dispatch is
//! deferred loud: staged rows stay `pending` with the D22-1
//! `redacted_error` marker and NULL provider fields.

use std::future::Future;

use paperclip_db::{CHAT_PUBLICATION_DISPATCH_DEFERRED, NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::json;
use uuid::Uuid;

/// Drive one async scenario on a real Tokio runtime (house
/// pattern: `paperclip-db` has no tokio dependency; see
/// `chat_store.rs`).
fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

struct Fixture {
    company_id: Uuid,
    endpoint_id: Uuid,
    conversation_id: Uuid,
    issue_id: Uuid,
    comment_id: Uuid,
}

/// One company + agent + Slack endpoint + issue + conversation
/// + comment, via the `chat_store.rs` precedents.
async fn seeded(store: &Store, prefix: &str, external: &str) -> Fixture {
    let company = store.create_company(prefix, prefix).await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Echo",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            None,
            false,
        )
        .await
        .expect("agent");
    let endpoint = store
        .create_chat_endpoint(company.id, "slack", agent.id, None, None, None, None, None)
        .await
        .expect("endpoint");
    let issue = store
        .create_issue(
            company.id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: format!("Chat {prefix}: hi"),
                description: Some("hi".to_owned()),
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent.id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");
    let conversation = store
        .create_chat_conversation(
            company.id,
            endpoint.id,
            issue.id,
            external,
            "111.1",
            1,
            external,
            None,
            false,
        )
        .await
        .expect("conversation");
    let conversation_id =
        Uuid::parse_str(conversation["id"].as_str().expect("conv id")).expect("uuid");
    let comment_id = store
        .create_comment(
            company.id,
            issue.id,
            None,
            Some("chat:slack:U1"),
            None,
            "hello staged",
            None,
            None,
        )
        .await
        .expect("comment");
    Fixture {
        company_id: company.id,
        endpoint_id: endpoint.id,
        conversation_id,
        issue_id: issue.id,
        comment_id,
    }
}

async fn publication_count(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM chat_publications")
        .fetch_one(store.pool())
        .await
        .expect("count publications")
}

#[test]
fn publication_insert_get_roundtrip_is_pending_staged() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22A", "C22A").await;
        let (row, inserted) = store
            .create_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                Some(fx.comment_id),
                "explicit:comment-a:endpoint-a",
                &json!({ "text": "hello staged" }),
            )
            .await
            .expect("stage");
        assert!(inserted);
        assert_eq!(row.state, "pending");
        assert_eq!(row.attempts, 0);
        assert_eq!(row.provider_message_id, None);
        assert_eq!(row.provider_url, None);
        assert_eq!(row.next_attempt_at, None);
        assert_eq!(row.published_at, None);
        assert_eq!(
            row.redacted_error.as_deref(),
            Some(CHAT_PUBLICATION_DISPATCH_DEFERRED)
        );
        assert_eq!(
            CHAT_PUBLICATION_DISPATCH_DEFERRED,
            "outbound dispatch is deferred loud in the bounded core; publication is staged pending and no message was sent"
        );
        assert_eq!(row.payload["text"], "hello staged");
        assert_eq!(row.company_id, fx.company_id);
        assert_eq!(row.comment_id, Some(fx.comment_id));

        let got = store
            .get_chat_publication(fx.company_id, fx.endpoint_id, None, row.id)
            .await
            .expect("get")
            .expect("row");
        assert_eq!(got.id, row.id);
        assert_eq!(got.idempotency_key, "explicit:comment-a:endpoint-a");

        // Company- and endpoint-scoped: foreign scope reads None.
        let wrong_company = store
            .get_chat_publication(Uuid::new_v4(), fx.endpoint_id, None, row.id)
            .await
            .expect("get foreign company");
        assert!(wrong_company.is_none());
        let wrong_endpoint = store
            .get_chat_publication(fx.company_id, Uuid::new_v4(), None, row.id)
            .await
            .expect("get foreign endpoint");
        assert!(wrong_endpoint.is_none());
    });
}

#[test]
fn publication_idempotency_returns_existing_row() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22B", "C22B").await;
        let first = store
            .create_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                Some(fx.comment_id),
                "shared-key-0123456789",
                &json!({ "text": "first" }),
            )
            .await
            .expect("first");
        assert!(first.1);
        let second = store
            .create_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                Some(fx.comment_id),
                "shared-key-0123456789",
                &json!({ "text": "changed payload must not land" }),
            )
            .await
            .expect("second");
        assert!(!second.1);
        assert_eq!(second.0.id, first.0.id);
        assert_eq!(second.0.payload["text"], "first");
        assert_eq!(publication_count(&store).await, 1);

        // Same key under a different company coexists.
        let other = seeded(&store, "P22C", "C22C").await;
        let foreign = store
            .create_chat_publication(
                other.company_id,
                other.endpoint_id,
                other.conversation_id,
                other.issue_id,
                Some(other.comment_id),
                "shared-key-0123456789",
                &json!({ "text": "foreign" }),
            )
            .await
            .expect("foreign");
        assert!(foreign.1);
        assert_ne!(foreign.0.id, first.0.id);
        assert_eq!(publication_count(&store).await, 2);
    });
}

#[test]
fn publication_batch_list_orders_and_scopes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22D", "C22D").await;
        let mut ids = Vec::new();
        for part in ["part-one", "part-two", "part-three"] {
            let (row, inserted) = store
                .create_chat_publication(
                    fx.company_id,
                    fx.endpoint_id,
                    fx.conversation_id,
                    fx.issue_id,
                    Some(fx.comment_id),
                    &format!("batch-key-{part}-01234"),
                    &json!({ "text": part }),
                )
                .await
                .expect("stage part");
            assert!(inserted);
            ids.push(row.id);
        }
        // Stage distinct created_at so the ORDER BY clause (not
        // insertion order) decides: part-two, part-one, part-three.
        for (id, stamp) in [
            (ids[0], "2026-12-09T00:00:02.000Z"),
            (ids[1], "2026-12-09T00:00:01.000Z"),
            (ids[2], "2026-12-09T00:00:03.000Z"),
        ] {
            sqlx::query("UPDATE chat_publications SET created_at = ? WHERE id = ?")
                .bind(stamp)
                .bind(id.to_string())
                .execute(store.pool())
                .await
                .expect("stage created_at");
        }
        let batch = store
            .list_chat_publications_for_batch(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                Some(fx.comment_id),
                ids[0],
            )
            .await
            .expect("batch");
        let ordered: Vec<Uuid> = batch.iter().map(|row| row.id).collect();
        assert_eq!(ordered, vec![ids[1], ids[0], ids[2]]);

        // Anchor-only mode returns the anchor row alone.
        let anchor_only = store
            .list_chat_publications_for_batch(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                None,
                ids[0],
            )
            .await
            .expect("anchor only");
        assert_eq!(anchor_only.len(), 1);
        assert_eq!(anchor_only[0].id, ids[0]);

        // Wrong company / conversation scope reads empty.
        let wrong_company = store
            .list_chat_publications_for_batch(
                Uuid::new_v4(),
                fx.endpoint_id,
                fx.conversation_id,
                Some(fx.comment_id),
                ids[0],
            )
            .await
            .expect("wrong company batch");
        assert!(wrong_company.is_empty());
        let wrong_conversation = store
            .list_chat_publications_for_batch(
                fx.company_id,
                fx.endpoint_id,
                Uuid::new_v4(),
                Some(fx.comment_id),
                ids[0],
            )
            .await
            .expect("wrong conversation batch");
        assert!(wrong_conversation.is_empty());
    });
}

#[test]
fn publication_anchor_scope_requires_conversation_match() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22E", "C22E").await;
        let (row, _) = store
            .create_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                Some(fx.comment_id),
                "anchor-key-0123456789",
                &json!({ "text": "anchored" }),
            )
            .await
            .expect("stage");
        let scoped = store
            .get_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                Some(fx.conversation_id),
                row.id,
            )
            .await
            .expect("scoped get")
            .expect("row");
        assert_eq!(scoped.id, row.id);
        let wrong = store
            .get_chat_publication(fx.company_id, fx.endpoint_id, Some(Uuid::new_v4()), row.id)
            .await
            .expect("wrong conversation get");
        assert!(wrong.is_none());
        let unscoped = store
            .get_chat_publication(fx.company_id, fx.endpoint_id, None, row.id)
            .await
            .expect("unscoped get")
            .expect("row");
        assert_eq!(unscoped.id, row.id);
    });
}

#[test]
fn publication_cascades_endpoint_delete_and_comment_set_null() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22F", "C22F").await;
        let (row, _) = store
            .create_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                Some(fx.comment_id),
                "cascade-key-012345678",
                &json!({ "text": "cascade me" }),
            )
            .await
            .expect("stage");

        // Comment delete retains the row with comment_id NULL.
        sqlx::query("DELETE FROM issue_comments WHERE id = ?")
            .bind(fx.comment_id.to_string())
            .execute(store.pool())
            .await
            .expect("delete comment");
        let retained = store
            .get_chat_publication(fx.company_id, fx.endpoint_id, None, row.id)
            .await
            .expect("get after comment delete")
            .expect("row retained");
        assert_eq!(retained.comment_id, None);
        assert_eq!(publication_count(&store).await, 1);

        // Endpoint delete cascades the publication away.
        sqlx::query("DELETE FROM chat_endpoints WHERE id = ?")
            .bind(fx.endpoint_id.to_string())
            .execute(store.pool())
            .await
            .expect("delete endpoint");
        let gone = store
            .get_chat_publication(fx.company_id, fx.endpoint_id, None, row.id)
            .await
            .expect("get after endpoint delete");
        assert!(gone.is_none());
        assert_eq!(publication_count(&store).await, 0);
    });
}

#[test]
fn publication_bogus_state_raw_insert_fails_check() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22G", "C22G").await;
        let result = sqlx::query(
            "INSERT INTO chat_publications (id, company_id, endpoint_id, conversation_id, issue_id, comment_id, idempotency_key, payload, state, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(fx.company_id.to_string())
        .bind(fx.endpoint_id.to_string())
        .bind(fx.conversation_id.to_string())
        .bind(fx.issue_id.to_string())
        .bind(fx.comment_id.to_string())
        .bind("bogus-state-key-0123456")
        .bind("{\"text\":\"x\"}")
        .bind("bogus")
        .bind("2026-12-09T00:00:00.000Z")
        .bind("2026-12-09T00:00:00.000Z")
        .execute(store.pool())
        .await;
        assert!(
            result.is_err(),
            "bogus state must fail the CHECK: {result:?}"
        );
        assert_eq!(publication_count(&store).await, 0);
    });
}

async fn activity_count(store: &Store) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM activity_log")
        .fetch_one(store.pool())
        .await
        .expect("count activity")
}

/// Gap-fix F1: a failed board staging (bogus conversation FK)
/// rolls the comment back with it — no orphan visible comment,
/// no publication, no activity row.
#[test]
fn board_publication_failure_writes_no_orphan_comment() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22H", "C22H").await;
        let comments_before = store
            .list_comments(fx.issue_id)
            .await
            .expect("comments")
            .len();
        let result = store
            .create_board_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                Uuid::new_v4(),
                fx.issue_id,
                "board-user-1",
                "must not survive",
                "explicit-board:fail-key-0123456789",
                &json!({ "text": "must not survive" }),
            )
            .await;
        assert!(result.is_err(), "bogus conversation must fail: {result:?}");
        assert_eq!(
            store
                .list_comments(fx.issue_id)
                .await
                .expect("comments")
                .len(),
            comments_before
        );
        assert_eq!(publication_count(&store).await, 0);
        assert_eq!(activity_count(&store).await, 0);
    });
}

/// Gap-fix F1: the duplicate-key path writes no second comment
/// and no second activity row (atomic replay guarantee).
#[test]
fn board_publication_duplicate_writes_no_second_comment() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let fx = seeded(&store, "P22I", "C22I").await;
        let comments_before = store
            .list_comments(fx.issue_id)
            .await
            .expect("comments")
            .len();
        let key = format!(
            "explicit-board:{}:{}:dup-key-0123456789",
            fx.endpoint_id, fx.conversation_id
        );
        let (first, inserted, comment_id) = store
            .create_board_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                "board-user-1",
                "board body once",
                &key,
                &json!({ "text": "board body once" }),
            )
            .await
            .expect("first board stage");
        assert!(inserted);
        let comment_id = comment_id.expect("new comment id");
        assert_eq!(first.comment_id, Some(comment_id));
        let (second, inserted, duplicate_comment) = store
            .create_board_chat_publication(
                fx.company_id,
                fx.endpoint_id,
                fx.conversation_id,
                fx.issue_id,
                "board-user-1",
                "board body once",
                &key,
                &json!({ "text": "board body once" }),
            )
            .await
            .expect("duplicate board stage");
        assert!(!inserted);
        assert_eq!(duplicate_comment, None);
        assert_eq!(second.id, first.id);
        assert_eq!(
            store
                .list_comments(fx.issue_id)
                .await
                .expect("comments")
                .len(),
            comments_before + 1
        );
        assert_eq!(publication_count(&store).await, 1);
        assert_eq!(activity_count(&store).await, 1);
        let stored = store
            .get_issue_comment(comment_id)
            .await
            .expect("get comment")
            .expect("comment row");
        assert_eq!(stored["body"], "board body once");
    });
}
