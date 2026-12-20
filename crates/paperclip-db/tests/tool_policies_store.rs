//! W3-19 store ops: policy CRUD/list shapes, name conflict,
//! duplicate suffixes, reorder checks, trust-rule revoke/hit
//! config merges, rate-limit counters, audit events.
//! In-memory only (`Store::connect_memory`).

use std::future::Future;

use paperclip_db::{
    NewToolAccessAuditEvent, NewToolPolicy, ReorderPoliciesOutcome, Store, StoreError,
    ToolPolicyPatch,
};
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

macro_rules! db_test {
    ($name:ident, $body:block) => {
        #[test]
        fn $name() {
            run(async $body)
        }
    };
}

fn run<F: Future>(f: F) -> F::Output {
    sqlx::test_block_on(f)
}

async fn store() -> Store {
    Store::connect_memory().await.expect("in-memory store")
}

async fn seed_company(store: &Store) -> Uuid {
    let slug = format!("acme-{}", &Uuid::new_v4().to_string()[..8]);
    store
        .create_company("Acme", &slug)
        .await
        .expect("seed company")
        .id
}

fn generic(name: &str, policy_type: &str, priority: i64) -> NewToolPolicy {
    NewToolPolicy {
        name: name.to_owned(),
        description: None,
        policy_type: policy_type.to_owned(),
        priority,
        enabled: true,
        selectors: json!([{"kind": "all"}]),
        conditions: None,
        config: None,
        created_by_agent_id: None,
        created_by_user_id: None,
    }
}

db_test!(lists_exclude_trust_rules_and_order_by_priority, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let _low = store
        .create_policy(company_id, &generic("Low", "explicit_allow", 30))
        .await
        .expect("create low");
    let _high = store
        .create_policy(company_id, &generic("High", "explicit_allow", 10))
        .await
        .expect("create high");
    let mut trust = generic("Trusty", "trust_rule", 1);
    trust.config = Some(json!({
        "trustRule": {"ruleKind": "catalog_entry", "hitCount": 2}
    }));
    store
        .create_policy(company_id, &trust)
        .await
        .expect("create trust");

    let policies = store.list_policies(company_id).await.expect("list");
    assert_eq!(policies.len(), 2);
    assert_eq!(policies[0].name, "High");
    assert_eq!(policies[1].name, "Low");
    let rules = store
        .list_trust_rules(company_id)
        .await
        .expect("trust list");
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0].name, "Trusty");
    let enabled = store
        .list_enabled_policies(company_id)
        .await
        .expect("enabled");
    // TS parity (tool-access-policy.ts:1660): enabled list has
    // no policy_type filter — trust rules included, decide
    // order priority ASC / created_at ASC.
    assert_eq!(enabled.len(), 3);
    assert_eq!(enabled[0].name, "Trusty");
    assert_eq!(enabled[1].name, "High");
    assert_eq!(enabled[2].name, "Low");
});

db_test!(name_conflict_is_company_wide, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    store
        .create_policy(company_id, &generic("Same", "explicit_allow", 1))
        .await
        .expect("first");
    let err = store
        .create_policy(company_id, &generic("Same", "explicit_block", 1))
        .await
        .expect_err("duplicate name must conflict");
    match err {
        StoreError::Conflict(message) => {
            assert_eq!(message, "A tool policy with that name already exists");
        }
        other => panic!("expected Conflict, got {other:?}"),
    }
    let other_company = seed_company(&store).await;
    store
        .create_policy(other_company, &generic("Same", "explicit_allow", 1))
        .await
        .expect("other company ok");
});

db_test!(update_patch_and_delete, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let created = store
        .create_policy(company_id, &generic("P", "explicit_allow", 5))
        .await
        .expect("create");
    let updated = store
        .update_policy(
            created.id,
            &ToolPolicyPatch {
                name: None,
                policy_type: None,
                description: Some(Some("desc".to_owned())),
                priority: Some(9),
                enabled: Some(false),
                selectors: None,
                conditions: None,
                config: None,
            },
        )
        .await
        .expect("update");
    assert_eq!(updated.priority, 9);
    assert!(!updated.enabled);
    assert_eq!(updated.description.as_deref(), Some("desc"));

    let deleted = store.delete_policy(created.id).await.expect("delete");
    assert_eq!(deleted.expect("deleted row").id, created.id);
    assert!(
        store
            .find_generic_policy(company_id, created.id)
            .await
            .expect("find")
            .is_none()
    );
    assert!(
        store
            .delete_policy(created.id)
            .await
            .expect("delete again")
            .is_none()
    );
});

db_test!(duplicate_suffixes_and_priority, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let source = store
        .create_policy(company_id, &generic("Alpha", "explicit_allow", 40))
        .await
        .expect("create");
    let first = store
        .duplicate_policy(company_id, source.id, None, None, None)
        .await
        .expect("dup 1");
    assert_eq!(first.name, "Alpha copy");
    assert_eq!(first.priority, 41);
    assert!(!first.enabled);

    let second = store
        .duplicate_policy(company_id, source.id, None, None, None)
        .await
        .expect("dup 2");
    assert_eq!(second.name, "Alpha copy 2");

    let named = store
        .duplicate_policy(company_id, source.id, Some("Beta"), None, None)
        .await
        .expect("dup named");
    assert_eq!(named.name, "Beta");

    let named_taken = store
        .duplicate_policy(company_id, source.id, Some("Beta"), None, None)
        .await
        .expect("dup named taken");
    assert_eq!(named_taken.name, "Beta 2");
});

db_test!(reorder_applies_priorities_and_checks_sets, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let a = store
        .create_policy(company_id, &generic("A", "explicit_allow", 1))
        .await
        .expect("a");
    let b = store
        .create_policy(company_id, &generic("B", "explicit_allow", 2))
        .await
        .expect("b");
    let c = store
        .create_policy(company_id, &generic("C", "explicit_allow", 3))
        .await
        .expect("c");

    let applied = store
        .reorder_policies(company_id, &[c.id, a.id, b.id])
        .await
        .expect("reorder");
    match applied {
        ReorderPoliciesOutcome::Applied(rows) => {
            assert_eq!(
                rows.iter().map(|row| row.id).collect::<Vec<_>>(),
                vec![c.id, a.id, b.id]
            );
            assert_eq!(
                rows.iter().map(|row| row.priority).collect::<Vec<_>>(),
                vec![100, 200, 300]
            );
        }
        other => panic!("expected Applied, got {other:?}"),
    }

    let missing_id = Uuid::new_v4();
    let missing = store
        .reorder_policies(company_id, &[a.id, b.id, missing_id])
        .await
        .expect("reorder missing");
    assert!(matches!(
        missing,
        ReorderPoliciesOutcome::Missing(ids) if ids == vec![missing_id]
    ));

    let incomplete = store
        .reorder_policies(company_id, &[a.id, b.id])
        .await
        .expect("reorder incomplete");
    assert!(matches!(
        incomplete,
        ReorderPoliciesOutcome::Incomplete {
            expected: 3,
            received: 2
        }
    ));
});

db_test!(revoke_preserves_hit_fields_and_first_revoked_at, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let mut trust = generic("Rule", "trust_rule", 1);
    trust.config = Some(json!({
        "trustRule": {"ruleKind": "catalog_entry", "hitCount": 4, "lastHitAt": "2026-01-01T00:00:00.000Z"}
    }));
    let rule = store
        .create_policy(company_id, &trust)
        .await
        .expect("create");
    let revoked_by = Uuid::new_v4();

    let first = store
        .revoke_trust_rule(company_id, rule.id, Some("nope"), Some(revoked_by), None)
        .await
        .expect("revoke");
    assert!(!first.enabled);
    let config = first.config.expect("config");
    let trust_rule = &config["trustRule"];
    assert_eq!(trust_rule["hitCount"], json!(4));
    assert_eq!(trust_rule["revocationReason"], json!("nope"));
    assert_eq!(
        trust_rule["revokedByAgentId"],
        json!(revoked_by.to_string())
    );
    let first_revoked_at = trust_rule["revokedAt"].as_str().expect("revokedAt");
    assert!(!first_revoked_at.is_empty());

    let second = store
        .revoke_trust_rule(company_id, rule.id, Some("again"), None, Some("user-1"))
        .await
        .expect("re-revoke");
    let config2 = second.config.expect("config2");
    assert_eq!(config2["trustRule"]["revokedAt"], json!(first_revoked_at));
    assert_eq!(config2["trustRule"]["revokedByUserId"], json!("user-1"));
});

db_test!(revoke_rejects_non_trust_rule, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let policy = store
        .create_policy(company_id, &generic("G", "explicit_allow", 1))
        .await
        .expect("create");
    let err = store
        .revoke_trust_rule(company_id, policy.id, None, None, None)
        .await
        .expect_err("non-trust revoke");
    match err {
        StoreError::NotFound(message) => assert_eq!(message, "Tool trust rule not found"),
        other => panic!("expected NotFound, got {other:?}"),
    }
});

db_test!(trust_rule_hit_increments_and_stamps, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let mut trust = generic("Hits", "trust_rule", 1);
    trust.config = Some(json!({"trustRule": {"hitCount": 2}}));
    let rule = store
        .create_policy(company_id, &trust)
        .await
        .expect("create");
    let hits = store
        .record_trust_rule_hit(rule.id, "2026-12-12T01:02:03.000Z")
        .await
        .expect("hit");
    assert_eq!(hits, 3);
    let stored = store
        .find_policy(rule.id)
        .await
        .expect("find")
        .expect("row");
    let config: Value = stored.config.expect("config");
    assert_eq!(config["trustRule"]["hitCount"], json!(3));
    assert_eq!(
        config["trustRule"]["lastHitAt"],
        json!("2026-12-12T01:02:03.000Z")
    );
});

db_test!(rate_counter_spent_preserved_across_limit_edits, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let policy = store
        .create_policy(company_id, &generic("Rate", "rate_limit", 1))
        .await
        .expect("create");
    let window_start = "2026-12-12T00:00:00.000Z";
    let reset = "2026-12-12T01:00:00.000Z";

    let r1 = store
        .consume_rate_counter(
            company_id,
            policy.id,
            "k",
            "rolling",
            window_start,
            reset,
            5,
        )
        .await
        .expect("consume 1");
    assert_eq!(r1, Some(4));
    let r2 = store
        .consume_rate_counter(
            company_id,
            policy.id,
            "k",
            "rolling",
            window_start,
            reset,
            5,
        )
        .await
        .expect("consume 2");
    assert_eq!(r2, Some(3));

    // Limit lowered to 3: spent (2) preserved -> one admission left.
    let r3 = store
        .consume_rate_counter(
            company_id,
            policy.id,
            "k",
            "rolling",
            window_start,
            reset,
            3,
        )
        .await
        .expect("consume 3");
    assert_eq!(r3, Some(0));
    // Now spent == limit: at/over -> None (no write changing spent).
    let r4 = store
        .consume_rate_counter(
            company_id,
            policy.id,
            "k",
            "rolling",
            window_start,
            reset,
            3,
        )
        .await
        .expect("consume 4");
    assert_eq!(r4, None);

    let peeked = store
        .peek_rate_counter(company_id, policy.id, "k", "rolling", window_start)
        .await
        .expect("peek")
        .expect("counter row");
    assert_eq!(peeked.remaining, 0);
    assert_eq!(peeked.limit, 3);
});

db_test!(audit_events_insert_and_read_back, {
    let store = store().await;
    let company_id = seed_company(&store).await;
    let event = NewToolAccessAuditEvent {
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_name: None,
        correlation_id: None,
        connection_id: None,
        catalog_entry_id: None,
        actor_type: "user".to_owned(),
        actor_id: Some("user-1".to_owned()),
        action: "tool_access_decide".to_owned(),
        outcome: "allowed".to_owned(),
        reason_code: Some("allow_trust_rule".to_owned()),
        details: json!({"toolName": "x"}),
    };
    let inserted = store
        .insert_audit_event(company_id, &event)
        .await
        .expect("insert");
    assert_eq!(inserted.outcome, "allowed");
    assert_eq!(inserted.reason_code.as_deref(), Some("allow_trust_rule"));
    let connection = sqlx::query("SELECT COUNT(*) AS n FROM tool_access_audit_events")
        .fetch_one(store.pool())
        .await
        .expect("count");
    assert_eq!(connection.get::<i64, _>("n"), 1);
});
