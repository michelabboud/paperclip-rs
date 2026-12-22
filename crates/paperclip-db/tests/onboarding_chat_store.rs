//! W4-33 store tests: onboarding chat find-or-create + greeting
//! (no migration; conversation substrate + W4-34 seed row).
//!
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::Store;
use paperclip_domain::{AdapterType, AgentRole, GoalLevel};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn make_agent(store: &Store, cid: Uuid, name: &str) -> Uuid {
    store
        .create_agent(
            cid,
            name,
            AgentRole::Ceo,
            &AdapterType::new("claude_local").expect("adapter"),
            &json!({}),
            Some("system"),
            false,
        )
        .await
        .expect("agent")
        .id
}

async fn count_where(store: &Store, sql: &'static str, company: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .bind(company.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count")
}

#[test]
fn ensure_creates_unnumbered_conversation_with_seed_context() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let company = store
            .create_company("Chat Co", "CH33")
            .await
            .expect("company");
        let cid = company.id;
        let agent_id = make_agent(&store, cid, "Ada").await;
        store
            .create_goal(
                cid,
                "Launch a robotics newsletter",
                GoalLevel::Company,
                None,
                None,
            )
            .await
            .expect("goal");

        // W4-34 seed with first-task context.
        let prepared = store
            .prepare_onboarding_seed_agent(cid, "rev-1", Some("Ada"), None)
            .await
            .expect("prepare");
        store
            .apply_onboarding_seed(
                cid,
                "rev-1",
                Some("Mission"),
                Some("Ada"),
                None,
                Some("Draft an editorial plan"),
                Some("One page"),
                prepared,
                "board-user",
            )
            .await
            .expect("apply seed");

        let issue = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-1")
            .await
            .expect("ensure");
        assert_eq!(issue.title, "Chat with Ada");
        assert_eq!(issue.issue_number, None);
        assert_eq!(issue.identifier, None);
        assert_eq!(issue.conversation_agent_id, Some(agent_id));
        assert_eq!(issue.conversation_user_id.as_deref(), Some("user-1"));

        let row: (String, String, String, String, String, String) = sqlx::query_as(
            "SELECT status, scope, visibility, origin_kind, conversation_state, assignee_agent_id \
             FROM issues WHERE id = ?",
        )
        .bind(issue.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("raw row");
        assert_eq!(
            row,
            (
                "in_review".to_owned(),
                "chat".to_owned(),
                "private".to_owned(),
                "onboarding_chat".to_owned(),
                "waiting".to_owned(),
                agent_id.to_string()
            )
        );

        let description: Value =
            serde_json::from_str(issue.description.as_deref().expect("description"))
                .expect("description json");
        assert_eq!(description["organization"], "Chat Co");
        // The seed apply renamed the pre-existing default goal to
        // its mission; both goals appear in creation order.
        let goal_titles: Vec<&str> = description["goals"]
            .as_array()
            .expect("goals")
            .iter()
            .map(|goal| goal["title"].as_str().expect("goal title"))
            .collect();
        assert!(
            goal_titles.contains(&"Launch a robotics newsletter")
                || goal_titles.contains(&"Mission"),
            "{goal_titles:?}"
        );
        assert!(goal_titles.contains(&"Mission"), "{goal_titles:?}");
        assert_eq!(description["initialIdea"], "Draft an editorial plan");
        assert_eq!(description["initialDetails"], "One page");

        // Replay: same row, no second insert.
        let again = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-1")
            .await
            .expect("ensure again");
        assert_eq!(again.id, issue.id);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM issues WHERE company_id = ? AND conversation_agent_id = ?",
        )
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count");
        assert_eq!(count, 1);

        // Different user → different conversation.
        let other = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-2")
            .await
            .expect("ensure other");
        assert_ne!(other.id, issue.id);
    });
}

#[test]
fn ensure_absent_seed_pins_explicit_nulls() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Bare Co", "BR33")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Bea").await;

        let issue = store
            .ensure_onboarding_chat(cid, agent_id, "Bea", "user-9")
            .await
            .expect("ensure");
        let description: Value =
            serde_json::from_str(issue.description.as_deref().expect("description"))
                .expect("description json");
        assert_eq!(description["organization"], "Bare Co");
        assert_eq!(description["goals"], json!([]));
        assert_eq!(description["initialIdea"], Value::Null);
        assert_eq!(description["initialDetails"], Value::Null);
    });
}

#[test]
fn greeting_writes_once_then_never_and_never_wakes() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Greet Co", "GR33")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Ada").await;
        let issue = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-1")
            .await
            .expect("ensure");

        let started = store
            .prepare_onboarding_greeting(issue.id, "Ada")
            .await
            .expect("greeting");
        assert!(started);

        let comments: Vec<(String, String, String)> = sqlx::query_as(
            "SELECT body, author_type, metadata FROM issue_comments WHERE issue_id = ?",
        )
        .bind(issue.id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("comments");
        assert_eq!(comments.len(), 1);
        assert_eq!(
            comments[0].0,
            "Welcome to Paperclip! I’m Ada, your first agent teammate."
        );
        assert_eq!(comments[0].1, "system");
        let metadata: Value = serde_json::from_str(&comments[0].2).expect("metadata");
        assert_eq!(metadata["version"], 1);
        assert_eq!(metadata["sections"], json!([]));
        assert_eq!(metadata["onboardingWelcomeAgentId"], agent_id.to_string());

        let cards: Vec<(String, String, String, String, String, String)> = sqlx::query_as(
            "SELECT kind, status, continuation_policy, requested_resolver_policy, \
                    addressee_user_id, payload \
             FROM issue_thread_interactions WHERE issue_id = ?",
        )
        .bind(issue.id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("cards");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].0, "ask_user_questions");
        assert_eq!(cards[0].1, "pending");
        assert_eq!(cards[0].2, "wake_assignee");
        assert_eq!(cards[0].3, "human_only");
        assert_eq!(cards[0].4, "user-1");
        let payload: Value = serde_json::from_str(&cards[0].5).expect("payload");
        assert_eq!(payload["version"], 1);
        assert_eq!(payload["submitLabel"], "Continue");
        assert_eq!(payload["questions"][0]["id"], "what_next");
        assert_eq!(payload["questions"][0]["required"], true);
        assert_eq!(payload["questions"][0]["options"][0]["id"], "interview");
        assert_eq!(payload["questions"][1]["id"], "task_description");
        assert_eq!(payload["questions"][1]["allowOther"], true);

        // Idempotency key pinned.
        let key: String = sqlx::query_scalar(
            "SELECT idempotency_key FROM issue_thread_interactions WHERE issue_id = ?",
        )
        .bind(issue.id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("key");
        assert_eq!(key, format!("onboarding-welcome-choice:{}", issue.id));

        // Second greeting: not started, counts unchanged.
        let again = store
            .prepare_onboarding_greeting(issue.id, "Ada")
            .await
            .expect("greeting again");
        assert!(!again);
        let comment_count = count_where(
            &store,
            "SELECT COUNT(*) FROM issue_comments WHERE company_id = ?",
            cid,
        )
        .await;
        assert_eq!(comment_count, 1);
        let card_count = count_where(
            &store,
            "SELECT COUNT(*) FROM issue_thread_interactions WHERE company_id = ?",
            cid,
        )
        .await;
        assert_eq!(card_count, 1);

        // Neither POST ever wakes an agent.
        let wakeups = count_where(
            &store,
            "SELECT COUNT(*) FROM agent_wakeup_requests WHERE company_id = ?",
            cid,
        )
        .await;
        assert_eq!(wakeups, 0);
    });
}

#[test]
fn greeting_predicate_blocks_on_existing_comment_and_generation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store
            .create_company("Pred Co", "PR33")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Ada").await;

        // Any pre-existing comment ends eligibility.
        let issue = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-1")
            .await
            .expect("ensure");
        store
            .create_comment_attributed(
                cid,
                issue.id,
                Some(agent_id),
                None,
                None,
                "already talking",
                None,
                None,
                None,
            )
            .await
            .expect("comment");
        let started = store
            .prepare_onboarding_greeting(issue.id, "Ada")
            .await
            .expect("greeting");
        assert!(!started);

        // Generation bump ends eligibility even with zero comments.
        let issue2 = store
            .ensure_onboarding_chat(cid, agent_id, "Ada", "user-2")
            .await
            .expect("ensure 2");
        sqlx::query("UPDATE issues SET conversation_session_generation = 1 WHERE id = ?")
            .bind(issue2.id.to_string())
            .execute(store.pool())
            .await
            .expect("bump generation");
        let started2 = store
            .prepare_onboarding_greeting(issue2.id, "Ada")
            .await
            .expect("greeting 2");
        assert!(!started2);
    });
}
