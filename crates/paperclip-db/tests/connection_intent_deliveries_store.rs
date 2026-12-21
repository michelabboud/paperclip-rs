//! W3-27 store tests: connection-intent interaction ops and
//! the `connection_intent_deliveries` outbox (migration 0098).
//! In-memory SQLite only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{NewConnectionIntent, NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use serde_json::{Value, json};
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

const AT: &str = "2026-06-01T12:00:00.000Z";
const AT2: &str = "2026-06-01T12:01:00.000Z";

async fn make_issue(store: &Store, cid: Uuid) -> Uuid {
    store
        .create_issue(
            cid,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Task".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

fn sample_intent(issue_id: Uuid, key: &str) -> NewConnectionIntent {
    NewConnectionIntent {
        issue_id,
        idempotency_key: Some(key.to_owned()),
        source_run_id: None,
        title: Some("Connect Notion".to_owned()),
        summary: None,
        created_by_agent_id: None,
        addressee_user_id: Some("user-1".to_owned()),
        payload_json: json!({
            "version": 1,
            "serviceSlug": "notion",
            "serviceName": "Notion",
            "requestingAgentId": "agent-1",
            "requestingAgentName": "Agent",
            "phase": "requested",
        })
        .to_string(),
    }
}

#[test]
fn create_intent_and_lookups_fenced() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "CI1").await.expect("company").id;
        let other = store
            .create_company("Other", "CI2")
            .await
            .expect("company2")
            .id;
        let issue_id = make_issue(&store, cid).await;
        let created = store
            .create_connection_intent(cid, &sample_intent(issue_id, "key-1"))
            .await
            .expect("create intent");
        let id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
        assert_eq!(created["kind"], "connection_intent");
        assert_eq!(created["status"], "pending");
        assert_eq!(created["continuationPolicy"], "wake_assignee");
        assert_eq!(created["requestedResolverPolicy"], "human_only");
        assert_eq!(created["effectiveResolverPolicy"], "human_only");
        assert_eq!(created["resolverPolicyProvenance"], "explicit");
        assert_eq!(created["effectiveResolverPolicySource"], "governed_action");
        assert_eq!(created["addresseeUserId"], "user-1");
        assert_eq!(created["payload"]["serviceSlug"], "notion");
        assert_eq!(created["result"], Value::Null);
        // By-id + idempotency lookups agree; fences hold.
        let by_id = store
            .get_interaction_by_id(cid, id)
            .await
            .expect("by id")
            .expect("present");
        assert_eq!(by_id["id"], created["id"]);
        let by_key = store
            .find_connection_intent_by_idempotency(cid, issue_id, "key-1")
            .await
            .expect("by key")
            .expect("present");
        assert_eq!(by_key["id"], created["id"]);
        assert!(
            store
                .get_interaction_by_id(other, id)
                .await
                .expect("cross by id")
                .is_none()
        );
        assert!(
            store
                .find_connection_intent_by_idempotency(other, issue_id, "key-1")
                .await
                .expect("cross by key")
                .is_none()
        );
        // Duplicate idempotency key surfaces as store error.
        let err = store
            .create_connection_intent(cid, &sample_intent(issue_id, "key-1"))
            .await
            .expect_err("duplicate intent must fail");
        assert!(err.to_string().contains("UNIQUE"), "{err}");
        // Pending list sees exactly the one card.
        let pending = store
            .list_pending_connection_intents(cid, issue_id)
            .await
            .expect("pending");
        assert_eq!(pending.len(), 1);
    });
}

#[test]
fn phase_update_and_supersede_are_pending_only() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "CI3").await.expect("company").id;
        let issue_id = make_issue(&store, cid).await;
        let created = store
            .create_connection_intent(cid, &sample_intent(issue_id, "key-2"))
            .await
            .expect("create");
        let id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
        let mut payload = created["payload"].clone();
        payload["phase"] = Value::String("authorizing".to_owned());
        let updated = store
            .update_connection_intent_phase(cid, issue_id, id, &payload.to_string(), AT)
            .await
            .expect("phase update")
            .expect("present");
        assert_eq!(updated["payload"]["phase"], "authorizing");
        assert_eq!(updated["status"], "pending");
        let result = json!({
            "version": 1,
            "outcome": "superseded",
            "supersededByInteractionId": Uuid::now_v7().to_string(),
        })
        .to_string();
        let superseded = store
            .supersede_connection_intent(cid, issue_id, id, &result, AT2)
            .await
            .expect("supersede")
            .expect("present");
        assert_eq!(superseded["status"], "expired");
        assert_eq!(superseded["result"]["outcome"], "superseded");
        // Terminal now: phase update and re-supersede are None.
        assert!(
            store
                .update_connection_intent_phase(cid, issue_id, id, &payload.to_string(), AT2)
                .await
                .expect("phase after terminal")
                .is_none()
        );
        assert!(
            store
                .supersede_connection_intent(cid, issue_id, id, &result, AT2)
                .await
                .expect("supersede after terminal")
                .is_none()
        );
        assert!(
            store
                .list_pending_connection_intents(cid, issue_id)
                .await
                .expect("pending after")
                .is_empty()
        );
    });
}

#[test]
fn delivery_claim_lease_and_settle() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "CI4").await.expect("company").id;
        let other = store
            .create_company("Other", "CI5")
            .await
            .expect("company2")
            .id;
        let issue_id = make_issue(&store, cid).await;
        let created = store
            .create_connection_intent(cid, &sample_intent(issue_id, "key-3"))
            .await
            .expect("create");
        let id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
        store
            .insert_connection_intent_delivery(cid, id, AT)
            .await
            .expect("insert delivery");
        let row = store
            .get_connection_intent_delivery(cid, id)
            .await
            .expect("get delivery")
            .expect("present");
        assert_eq!(row.company_id, cid);
        assert_eq!(row.next_attempt_at, AT);
        assert_eq!(row.delivered_at, None);
        // Future-due row cannot be claimed from an earlier now.
        assert!(
            store
                .claim_connection_intent_delivery(cid, id, "2026-05-01T00:00:00.000Z", AT2)
                .await
                .expect("claim early")
                .is_none()
        );
        // Due claim bumps next_attempt_at to the lease stamp.
        let claimed = store
            .claim_connection_intent_delivery(cid, id, AT, AT2)
            .await
            .expect("claim due")
            .expect("present");
        assert_eq!(claimed.next_attempt_at, AT2);
        // Second claim at the same now sees the lease (not due).
        assert!(
            store
                .claim_connection_intent_delivery(cid, id, AT, AT2)
                .await
                .expect("claim again")
                .is_none()
        );
        // Cross-company fence.
        assert!(
            store
                .get_connection_intent_delivery(other, id)
                .await
                .expect("cross get")
                .is_none()
        );
        // Settle is terminal-once; claim after settle is None.
        store
            .settle_connection_intent_delivery(cid, id, AT2)
            .await
            .expect("settle");
        let settled = store
            .get_connection_intent_delivery(cid, id)
            .await
            .expect("get settled")
            .expect("present");
        assert_eq!(settled.delivered_at.as_deref(), Some(AT2));
        assert!(
            store
                .claim_connection_intent_delivery(cid, id, "2999-01-01T00:00:00.000Z", AT2)
                .await
                .expect("claim settled")
                .is_none()
        );
        // Deleting the interaction cascades the outbox row.
        sqlx::query("DELETE FROM issue_thread_interactions WHERE id = ?")
            .bind(id.to_string())
            .execute(store.pool())
            .await
            .expect("delete interaction");
        assert!(
            store
                .get_connection_intent_delivery(cid, id)
                .await
                .expect("get cascaded")
                .is_none()
        );
    });
}

#[test]
fn get_run_reads_identity_slice() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let cid = store.create_company("Co", "CI6").await.expect("company").id;
        let other = store
            .create_company("Other", "CI7")
            .await
            .expect("company2")
            .id;
        let agent = store
            .create_agent(
                cid,
                "Agent",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent");
        let issue_id = make_issue(&store, cid).await;
        let run_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs \
             (id, company_id, agent_id, scope_kind, issue_id, status, \
              responsible_user_id, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', 'user-9', ?, ?, ?)",
        )
        .bind(run_id.to_string())
        .bind(cid.to_string())
        .bind(agent.id.to_string())
        .bind(issue_id.to_string())
        .bind("{\"issueId\":\"ctx\"}")
        .bind(AT)
        .bind(AT)
        .execute(store.pool())
        .await
        .expect("seed run");
        let row = store
            .get_run_context(cid, run_id)
            .await
            .expect("get run")
            .expect("present");
        assert_eq!(row.agent_id, agent.id);
        assert_eq!(row.status, "running");
        assert_eq!(row.responsible_user_id.as_deref(), Some("user-9"));
        assert_eq!(row.issue_id, Some(issue_id));
        assert_eq!(
            row.context_snapshot.as_deref(),
            Some("{\"issueId\":\"ctx\"}")
        );
        assert!(
            store
                .get_run_context(other, run_id)
                .await
                .expect("cross get run")
                .is_none()
        );
    });
}
