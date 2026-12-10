//! Chat store ops (Phase 12 lane R1 bounded core, migration
//! 0034): endpoint defaults/lookups, conversation generations,
//! delivery dedupe, and message links over in-memory SQLite.

use std::future::Future;

use paperclip_db::{ChatEndpointUpdate, NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::json;
use uuid::Uuid;

/// Drive one async scenario on a real Tokio runtime (house pattern:
/// `paperclip-db` has no tokio dependency; see `store.rs`).
fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn seeded() -> (Store, Uuid, Uuid) {
    let store = Store::connect_memory().await.expect("memory store");
    let company = store.create_company("Acme", "ACM").await.expect("company");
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
    (store, company.id, agent.id)
}

#[test]
fn chat_endpoint_defaults_and_public_lookup() {
    run(chat_endpoint_defaults_and_public_lookup_scenario());
}

async fn chat_endpoint_defaults_and_public_lookup_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let slack = store
        .create_chat_endpoint(
            company_id,
            "slack",
            agent_id,
            Some("user-1"),
            None,
            None,
            None,
            None,
        )
        .await
        .expect("slack endpoint");
    assert_eq!(slack.status, "draft");
    assert_eq!(slack.public_id.len(), 64);
    assert!(slack.require_at_mention);
    assert!(!slack.allow_unlinked_people);
    assert!(slack.allow_group_chats);
    assert_eq!(slack.capabilities["threads"], true);
    assert_eq!(slack.capabilities["slashCommands"], true);

    let github = store
        .create_chat_endpoint(
            company_id,
            "github",
            agent_id,
            None,
            Some("GH"),
            None,
            None,
            Some("4242"),
        )
        .await
        .expect("github endpoint");
    assert!(!github.require_at_mention);
    assert!(github.allow_unlinked_people);
    assert_eq!(github.installation_id.as_deref(), Some("4242"));
    assert_ne!(slack.public_id, github.public_id);
    assert_ne!(slack.connection_id, github.connection_id);

    // Public lookup is provider-bound.
    let found = store
        .get_chat_endpoint_by_public("slack", &slack.public_id)
        .await
        .expect("lookup");
    assert_eq!(found.expect("slack row").id, slack.id);
    let missed = store
        .get_chat_endpoint_by_public("github", &slack.public_id)
        .await
        .expect("lookup");
    assert!(missed.is_none());

    let list = store.list_chat_endpoints(company_id).await.expect("list");
    assert_eq!(list.len(), 2);

    // Cross-company agent is a Conflict, never a silent insert.
    let other = store.create_company("Other", "OTH").await.expect("company");
    let foreign = store
        .create_agent(
            other.id,
            "Foreign",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("foreign agent");
    let err = store
        .create_chat_endpoint(
            company_id, "slack", foreign.id, None, None, None, None, None,
        )
        .await;
    assert!(
        matches!(err, Err(paperclip_db::StoreError::Conflict(_))),
        "{err:?}"
    );

    // Patch: status + secret bind/clear + verified stamp flags.
    let secret_id = store
        .create_secret(company_id, "s1", "company", "cipher", Some("user-1"))
        .await
        .expect("secret");
    let patched = store
        .update_chat_endpoint(
            slack.id,
            &ChatEndpointUpdate {
                status: Some("verifying".to_owned()),
                signing_secret_id: Some(Some(secret_id)),
                stamp_webhook_verified_at: true,
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("patch");
    assert_eq!(patched.status, "verifying");
    assert_eq!(patched.signing_secret_id, Some(secret_id));
    assert!(patched.webhook_verified_at.is_some());
    let cleared = store
        .update_chat_endpoint(
            slack.id,
            &ChatEndpointUpdate {
                signing_secret_id: Some(None),
                clear_webhook_verified_at: true,
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("clear");
    assert_eq!(cleared.signing_secret_id, None);
    assert_eq!(cleared.webhook_verified_at, None);
}

#[test]
fn chat_conversation_delivery_and_link_ops() {
    run(chat_conversation_delivery_and_link_ops_scenario());
}

async fn chat_conversation_delivery_and_link_ops_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let endpoint = store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint");
    let issue = store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Chat C100: hi".to_owned(),
                description: Some("hi".to_owned()),
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue");

    assert_eq!(
        store
            .max_chat_session_generation(endpoint.id, "C100", "111.1")
            .await
            .expect("max gen"),
        0
    );
    let conversation = store
        .create_chat_conversation(
            company_id,
            endpoint.id,
            issue.id,
            "C100",
            "111.1",
            1,
            "C100",
            None,
            false,
        )
        .await
        .expect("conversation");
    let conversation_id =
        Uuid::parse_str(conversation["id"].as_str().expect("conv id")).expect("uuid");
    assert_eq!(
        store
            .max_chat_session_generation(endpoint.id, "C100", "111.1")
            .await
            .expect("max gen"),
        1
    );
    let by_thread = store
        .get_chat_conversation_by_thread(endpoint.id, "C100", "111.1", 1)
        .await
        .expect("by thread")
        .expect("row");
    assert_eq!(by_thread["id"], conversation["id"]);
    let for_issue = store
        .get_chat_conversation_for_issue(issue.id)
        .await
        .expect("for issue")
        .expect("row");
    assert_eq!(for_issue["id"], conversation["id"]);
    assert_eq!(
        store
            .list_chat_conversations(endpoint.id)
            .await
            .expect("list")
            .len(),
        1
    );

    // Delivery insert dedupes on (endpoint, provider_event_id).
    let normalized = json!({ "providerEventId": "Ev1", "text": "hi" });
    let (delivery, inserted) = store
        .insert_chat_delivery(
            company_id,
            endpoint.id,
            "Ev1",
            "Ev1",
            "message",
            &normalized,
        )
        .await
        .expect("insert");
    assert!(inserted);
    assert_eq!(delivery["state"], "received");
    let delivery_id = Uuid::parse_str(delivery["id"].as_str().expect("delivery id")).expect("uuid");
    let (again, inserted_again) = store
        .insert_chat_delivery(
            company_id,
            endpoint.id,
            "Ev1",
            "Ev1",
            "message",
            &normalized,
        )
        .await
        .expect("reinsert");
    assert!(!inserted_again);
    assert_eq!(again["id"], delivery["id"]);

    store
        .complete_chat_delivery(delivery_id, Some(conversation_id), "processed", None)
        .await
        .expect("complete");
    let completed = store
        .get_chat_delivery(delivery_id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(completed["state"], "processed");
    assert_eq!(completed["conversationId"], conversation_id.to_string());

    // Message link unique on (endpoint, conversation, provider message).
    let comment_id = store
        .create_comment(
            company_id,
            issue.id,
            None,
            Some("chat:slack:U1"),
            None,
            "hi",
            Some("Ev1"),
            None,
        )
        .await
        .expect("comment");
    store
        .create_chat_message_link(
            company_id,
            endpoint.id,
            conversation_id,
            Some(delivery_id),
            Some(comment_id),
            "111.1",
            "inbound",
        )
        .await
        .expect("link");
    let dup = store
        .create_chat_message_link(
            company_id,
            endpoint.id,
            conversation_id,
            Some(delivery_id),
            Some(comment_id),
            "111.1",
            "inbound",
        )
        .await;
    assert!(
        matches!(dup, Err(paperclip_db::StoreError::Conflict(_))),
        "{dup:?}"
    );
}
