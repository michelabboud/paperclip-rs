//! W3-04 store tests: agent interaction-permission merge patch
//! (parity-in-place in `agents.permissions.interactions`; no
//! migration). In-memory SQLite only (`Store::connect_memory`),
//! created by each test itself. Harness copied from
//! tool_catalog_store.rs.

use std::future::Future;

use paperclip_db::{ApplyInteractionsOutcome, Store};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::{Value, json};
use sqlx::Row as _;
use uuid::Uuid;

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn setup(store: &Store, prefix: &str, pending: bool) -> (Uuid, Uuid) {
    let cid = store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id;
    let agent = store
        .create_agent(
            cid,
            "Agent A",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            pending,
        )
        .await
        .expect("create agent");
    (cid, agent.id)
}

async fn set_permissions(store: &Store, agent_id: Uuid, raw: &str) {
    sqlx::query("UPDATE agents SET permissions = ? WHERE id = ?")
        .bind(raw)
        .bind(agent_id.to_string())
        .execute(store.pool())
        .await
        .expect("seed permissions");
}

async fn audit_rows(store: &Store, agent_id: Uuid) -> Vec<(String, Value)> {
    let rows = sqlx::query(
        "SELECT action, details FROM activity_log \
         WHERE action = 'agent.interaction_permissions_updated' AND entity_id = ? \
         ORDER BY created_at, id",
    )
    .bind(agent_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("read audit rows");
    rows.iter()
        .map(|row| {
            (
                row.try_get::<String, _>("action").expect("action"),
                serde_json::from_str::<Value>(
                    &row.try_get::<String, _>("details").expect("details"),
                )
                .expect("details json"),
            )
        })
        .collect()
}

fn patch(pairs: &[(&str, Option<bool>)]) -> Vec<(String, Option<bool>)> {
    pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect()
}

#[test]
fn merge_set_delete_and_sibling_preservation() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, agent) = setup(&store, "IA", false).await;
        set_permissions(
            &store,
            agent,
            r#"{"sibling":1,"interactions":{"canMentionAgents":true,"canEditOtherTasks":false}}"#,
        )
        .await;
        let outcome = store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[
                    ("canMentionAgents", None),
                    ("canCommentOnOtherTasks", Some(false)),
                ]),
                "user-1",
            )
            .await
            .expect("apply patch");
        let ApplyInteractionsOutcome::Updated { before, after } = outcome else {
            panic!("expected Updated, got {outcome:?}");
        };
        assert_eq!(
            before,
            json!({"canMentionAgents": true, "canEditOtherTasks": false})
        );
        assert_eq!(
            after,
            json!({"canEditOtherTasks": false, "canCommentOnOtherTasks": false})
        );
        let stored = store.get_agent_permissions(agent).await.expect("read back");
        assert_eq!(stored["sibling"], json!(1));
        assert_eq!(stored["interactions"], after);
    });
}

#[test]
fn all_false_reset_removes_interactions_key_and_noop_still_audits() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, agent) = setup(&store, "IB", false).await;
        store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("first patch");
        // No-op patch (same value) still writes + audits.
        store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("noop patch");
        let outcome = store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[("canMentionAgents", None)]),
                "user-1",
            )
            .await
            .expect("reset patch");
        let ApplyInteractionsOutcome::Updated { after, .. } = outcome else {
            panic!("expected Updated");
        };
        assert_eq!(after, json!({}));
        let stored = store.get_agent_permissions(agent).await.expect("read back");
        assert!(
            stored
                .as_object()
                .expect("object")
                .get("interactions")
                .is_none(),
            "interactions key removed, got {stored}"
        );
        let rows = audit_rows(&store, agent).await;
        assert_eq!(rows.len(), 3, "one audit row per successful patch");
        assert_eq!(rows[0].1["before"], json!({}));
        assert_eq!(rows[0].1["after"], json!({"canMentionAgents": false}));
        assert_eq!(rows[2].1["after"], json!({}));
    });
}

#[test]
fn pending_and_corrupt_and_wrong_company_outcomes_write_no_audit() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, pending_agent) = setup(&store, "IC", true).await;
        let (other_cid, _) = setup(&store, "IC2", false).await;
        let outcome = store
            .apply_agent_interaction_patch(
                cid,
                pending_agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("apply to pending");
        assert!(matches!(outcome, ApplyInteractionsOutcome::PendingApproval));

        let (cid, agent) = setup(&store, "IC3", false).await;
        // Corrupt: invalid JSON text.
        set_permissions(&store, agent, "not json").await;
        let outcome = store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("apply to corrupt");
        assert!(matches!(outcome, ApplyInteractionsOutcome::CorruptStored));
        // Corrupt: non-boolean interactions value.
        set_permissions(
            &store,
            agent,
            r#"{"interactions":{"canMentionAgents":"false"}}"#,
        )
        .await;
        let outcome = store
            .apply_agent_interaction_patch(
                cid,
                agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("apply to corrupt value");
        assert!(matches!(outcome, ApplyInteractionsOutcome::CorruptStored));
        // Wrong company fences to NotFound.
        let outcome = store
            .apply_agent_interaction_patch(
                other_cid,
                agent,
                &patch(&[("canMentionAgents", Some(false))]),
                "user-1",
            )
            .await
            .expect("apply wrong company");
        assert!(matches!(outcome, ApplyInteractionsOutcome::NotFound));

        assert!(audit_rows(&store, pending_agent).await.is_empty());
        assert!(audit_rows(&store, agent).await.is_empty());
    });
}

#[test]
fn state_lookup_round_trips_raw_permissions() {
    run(async {
        let store = Store::connect_memory().await.expect("memory store");
        let (cid, agent) = setup(&store, "ID", false).await;
        set_permissions(
            &store,
            agent,
            r#"{"interactions":{"canMentionAgents":false}}"#,
        )
        .await;
        let state = store
            .get_agent_interaction_state(agent)
            .await
            .expect("state lookup")
            .expect("agent present");
        assert_eq!(state.company_id, cid);
        assert_eq!(state.status, "idle");
        assert_eq!(
            state.permissions,
            r#"{"interactions":{"canMentionAgents":false}}"#
        );
        assert!(
            store
                .get_agent_interaction_state(Uuid::now_v7())
                .await
                .expect("missing lookup")
                .is_none()
        );
    });
}
