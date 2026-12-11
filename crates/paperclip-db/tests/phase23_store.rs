//! Chat foundation store ops (Phase 23 E1, migration 0047):
//! endpoint resources, external principals, identity links,
//! and the delivery principal stamp over in-memory SQLite.
//! Contract section 5.1 pin 5 cases S1-S8.

use std::future::Future;

use paperclip_db::{ChatEndpointResourceUpdate, Store, StoreError};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

/// Drive one async scenario on a real Tokio runtime (house
/// pattern: `paperclip-db` has no tokio dependency).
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

async fn endpoint(store: &Store, company_id: Uuid, agent_id: Uuid) -> Uuid {
    store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint")
        .id
}

#[allow(clippy::too_many_arguments)]
async fn resource(
    store: &Store,
    company_id: Uuid,
    endpoint_id: Uuid,
    resource_type: &str,
    provider_resource_id: &str,
    label: &str,
    availability: &str,
    enabled: bool,
) -> paperclip_db::ChatEndpointResourceRow {
    store
        .create_chat_endpoint_resource(
            company_id,
            endpoint_id,
            resource_type,
            provider_resource_id,
            None,
            label,
            None,
            None,
            availability,
            enabled,
            None,
            &json!({}),
        )
        .await
        .expect("resource")
}

async fn principal(
    store: &Store,
    company_id: Uuid,
    external_id: &str,
) -> paperclip_db::ChatExternalPrincipalRow {
    store
        .upsert_chat_external_principal(
            company_id,
            "slack",
            Some("T1"),
            external_id,
            "user",
            None,
            None,
            false,
        )
        .await
        .expect("principal")
}

const FUTURE: &str = "2030-01-01T00:00:00.000Z";
const NOW: &str = "2026-06-01T00:00:00.000Z";
const PAST: &str = "2020-01-01T00:00:00.000Z";

// -- S1 resource roundtrip ------------------------------------------

#[test]
fn s1_resource_roundtrip_list_order_and_dm_exclusion() {
    run(s1_scenario());
}

async fn s1_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let other_ep = endpoint(&store, company_id, agent_id).await;

    let beta = resource(
        &store,
        company_id,
        ep,
        "channel",
        "C2",
        "beta",
        "available",
        false,
    )
    .await;
    let alpha = resource(
        &store,
        company_id,
        ep,
        "channel",
        "C1",
        "alpha",
        "available",
        true,
    )
    .await;
    assert_eq!(alpha.company_id, company_id);
    assert_eq!(alpha.endpoint_id, ep);
    assert_eq!(alpha.resource_type, "channel");
    assert_eq!(alpha.provider_resource_id, "C1");
    assert!(alpha.enabled);
    assert_eq!(alpha.execution_defaults, None);
    assert_eq!(alpha.metadata, json!({}));
    resource(
        &store,
        company_id,
        ep,
        "direct_message",
        "D1",
        "0-dm",
        "available",
        true,
    )
    .await;
    resource(
        &store,
        company_id,
        other_ep,
        "channel",
        "C9",
        "aaa-other",
        "available",
        true,
    )
    .await;

    let list = store.list_chat_endpoint_resources(ep).await.expect("list");
    let ids: Vec<Uuid> = list.iter().map(|r| r.id).collect();
    assert_eq!(
        ids,
        vec![alpha.id, beta.id],
        "label ASC order, DM excluded, scoped"
    );
    assert_eq!(list[0].label, "alpha");
    assert!(list[0].enabled && !list[1].enabled);
}

// -- S2 replace netting ---------------------------------------------

#[test]
fn s2_replace_netting_rollback_and_conflict() {
    run(s2_scenario());
}

async fn s2_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let r1 = resource(
        &store,
        company_id,
        ep,
        "channel",
        "C1",
        "one",
        "available",
        false,
    )
    .await;
    let r2 = resource(
        &store,
        company_id,
        ep,
        "channel",
        "C2",
        "two",
        "unavailable",
        false,
    )
    .await;
    let r3 = resource(
        &store,
        company_id,
        ep,
        "channel",
        "C3",
        "three",
        "available",
        false,
    )
    .await;

    // Happy netting: enable r1 + write defaults; clear r3 defaults (already NULL).
    let refreshed = store
        .replace_chat_endpoint_resources(
            company_id,
            ep,
            &[
                ChatEndpointResourceUpdate {
                    id: r1.id,
                    enabled: Some(true),
                    execution_defaults: Some(Some(json!({"projectId": "p1"}))),
                },
                ChatEndpointResourceUpdate {
                    id: r3.id,
                    enabled: None,
                    execution_defaults: Some(None),
                },
            ],
        )
        .await
        .expect("replace");
    let after = refreshed.iter().find(|r| r.id == r1.id).expect("r1");
    assert!(after.enabled);
    assert_eq!(after.execution_defaults, Some(json!({"projectId": "p1"})));

    // Foreign id: whole tx rolls back, prior rows byte-intact.
    let before = store
        .list_chat_endpoint_resources(ep)
        .await
        .expect("list before")
        .into_iter()
        .find(|r| r.id == r1.id)
        .expect("r1 before");
    let err = store
        .replace_chat_endpoint_resources(
            company_id,
            ep,
            &[
                ChatEndpointResourceUpdate {
                    id: r1.id,
                    enabled: Some(false),
                    execution_defaults: None,
                },
                ChatEndpointResourceUpdate {
                    id: Uuid::new_v4(),
                    enabled: Some(true),
                    execution_defaults: None,
                },
            ],
        )
        .await;
    assert!(matches!(err, Err(StoreError::NotFound(_))), "{err:?}");
    let intact = store
        .list_chat_endpoint_resources(ep)
        .await
        .expect("list after")
        .into_iter()
        .find(|r| r.id == r1.id)
        .expect("r1 after");
    assert_eq!(intact.enabled, before.enabled);
    assert_eq!(intact.execution_defaults, before.execution_defaults);
    assert_eq!(intact.updated_at, before.updated_at);

    // Enabling an unavailable row: loud Conflict, zero writes.
    let err = store
        .replace_chat_endpoint_resources(
            company_id,
            ep,
            &[ChatEndpointResourceUpdate {
                id: r2.id,
                enabled: Some(true),
                execution_defaults: None,
            }],
        )
        .await;
    assert!(matches!(err, Err(StoreError::Conflict(_))), "{err:?}");
    let r2_after = store
        .list_chat_endpoint_resources(ep)
        .await
        .expect("list")
        .into_iter()
        .find(|r| r.id == r2.id)
        .expect("r2");
    assert!(!r2_after.enabled);

    // Empty batch: no-op current list.
    let noop = store
        .replace_chat_endpoint_resources(company_id, ep, &[])
        .await
        .expect("empty replace");
    assert_eq!(noop.len(), 3);
}

// -- S3 principal upsert --------------------------------------------

#[test]
fn s3_principal_upsert_canonical_account_and_company_scope() {
    run(s3_scenario());
}

async fn s3_scenario() {
    let (store, company_id, _agent_id) = seeded().await;
    let first = store
        .upsert_chat_external_principal(
            company_id,
            "slack",
            None,
            "U1",
            "user",
            Some("Zoe"),
            Some("zoe"),
            false,
        )
        .await
        .expect("insert");
    assert_eq!(
        first.provider_account_id, "unknown",
        "absent account canonicalizes"
    );
    assert!(first.last_seen_at.is_some());

    let again = store
        .upsert_chat_external_principal(
            company_id,
            "slack",
            None,
            "U1",
            "bot",
            Some("Zoë"),
            Some("zoe2"),
            true,
        )
        .await
        .expect("re-upsert");
    assert_eq!(again.id, first.id, "one row per key");
    assert_eq!(again.display_name.as_deref(), Some("Zoë"));
    assert_eq!(again.handle.as_deref(), Some("zoe2"));
    assert!(again.is_bot);
    assert_eq!(
        again.kind, "user",
        "kind applies at insert only (pin DO UPDATE list)"
    );

    store
        .upsert_chat_external_principal(
            company_id,
            "slack",
            None,
            "U2",
            "user",
            Some("Aaron"),
            None,
            false,
        )
        .await
        .expect("second");
    let list = store
        .list_chat_external_principals(company_id, "slack", None)
        .await
        .expect("list");
    assert_eq!(list.len(), 2);
    assert_eq!(list[0].external_id, "U2", "display_name ASC order");

    let other = store
        .create_company("Other", "OTH")
        .await
        .expect("company 2");
    let foreign = store
        .upsert_chat_external_principal(other.id, "slack", None, "U1", "user", None, None, false)
        .await
        .expect("foreign company principal");
    assert_ne!(
        foreign.id, first.id,
        "same external id coexists per company"
    );
    assert_eq!(
        store
            .list_chat_external_principals(other.id, "slack", None)
            .await
            .expect("list")
            .len(),
        1
    );
}

// -- S4 CHECKs -------------------------------------------------------

#[test]
fn s4_check_constraints_reject_bogus_values() {
    run(s4_scenario());
}

async fn s4_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let p = principal(&store, company_id, "U1").await;
    let stamp = NOW;

    let bad_availability: Result<_, _> = sqlx::query(
        "INSERT INTO chat_endpoint_resources (id, company_id, endpoint_id, type, provider_resource_id, label, availability, created_at, updated_at) VALUES (?, ?, ?, 'channel', 'CX', 'x', 'bogus', ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(ep.to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await;
    assert!(
        bad_availability.is_err(),
        "bogus availability must fail CHECK"
    );

    let bad_kind: Result<_, _> = sqlx::query(
        "INSERT INTO chat_external_principals (id, company_id, provider, provider_account_id, external_id, kind, created_at, updated_at) VALUES (?, ?, 'slack', 'T1', 'UX', 'bogus', ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await;
    assert!(bad_kind.is_err(), "bogus kind must fail CHECK");

    let bad_status: Result<_, _> = sqlx::query(
        "INSERT INTO chat_identity_links (id, company_id, endpoint_id, principal_id, status, created_at, updated_at) VALUES (?, ?, ?, ?, 'bogus', ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(ep.to_string())
    .bind(p.id.to_string())
    .bind(stamp)
    .bind(stamp)
    .execute(store.pool())
    .await;
    assert!(bad_status.is_err(), "bogus link status must fail CHECK");
}

// -- S5 link intent ---------------------------------------------------

#[test]
fn s5_link_intent_reset_conflict_and_unique() {
    run(s5_scenario());
}

async fn s5_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let p = principal(&store, company_id, "U1").await;

    let intent = store
        .create_link_intent(company_id, ep, p.id, "hash-1", FUTURE)
        .await
        .expect("intent");
    assert_eq!(intent.status, "pending");
    assert_eq!(intent.confirmation_token_hash.as_deref(), Some("hash-1"));
    assert_eq!(intent.expires_at.as_deref(), Some(FUTURE));
    assert_eq!(intent.paperclip_user_id, None);

    // Simulate a previously-confirmed-shaped row, then re-intent resets it.
    sqlx::query(
        "UPDATE chat_identity_links SET paperclip_user_id = 'user-old', confirmed_at = ?, revoked_at = ? WHERE id = ?",
    )
    .bind(NOW)
    .bind(NOW)
    .bind(intent.id.to_string())
    .execute(store.pool())
    .await
    .expect("seed reset state");
    let reset = store
        .create_link_intent(company_id, ep, p.id, "hash-2", FUTURE)
        .await
        .expect("re-intent");
    assert_eq!(reset.id, intent.id, "upsert keeps the row");
    assert_eq!(reset.status, "pending");
    assert_eq!(reset.confirmation_token_hash.as_deref(), Some("hash-2"));
    assert_eq!(
        reset.paperclip_user_id, None,
        "reset clears the linked user"
    );
    assert_eq!(reset.confirmed_at, None);
    assert_eq!(reset.revoked_at, None);

    // Unique (endpoint, principal) holds under a raw duplicate insert.
    let dup: Result<_, _> = sqlx::query(
        "INSERT INTO chat_identity_links (id, company_id, endpoint_id, principal_id, status, created_at, updated_at) VALUES (?, ?, ?, ?, 'pending', ?, ?)",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(company_id.to_string())
    .bind(ep.to_string())
    .bind(p.id.to_string())
    .bind(NOW)
    .bind(NOW)
    .execute(store.pool())
    .await;
    assert!(dup.is_err(), "duplicate (endpoint, principal) must fail");

    // Confirm, then a fresh intent is a loud Conflict.
    store
        .confirm_identity_link(reset.id, "hash-2", "user-9", NOW)
        .await
        .expect("confirm")
        .expect("linked");
    let err = store
        .create_link_intent(company_id, ep, p.id, "hash-3", FUTURE)
        .await;
    assert!(matches!(err, Err(StoreError::Conflict(_))), "{err:?}");
}

// -- S6 confirm CAS ---------------------------------------------------

#[test]
fn s6_confirm_cas_happy_replay_and_expiry() {
    run(s6_scenario());
}

async fn s6_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let p = principal(&store, company_id, "U1").await;
    let intent = store
        .create_link_intent(company_id, ep, p.id, "tok-hash", FUTURE)
        .await
        .expect("intent");

    let pending = store
        .get_pending_identity_link_by_token_hash("tok-hash")
        .await
        .expect("pending lookup")
        .expect("pending row");
    assert_eq!(pending.id, intent.id);
    assert!(
        store
            .get_pending_identity_link_by_token_hash("absent")
            .await
            .expect("absent lookup")
            .is_none()
    );

    // Wrong hash: CAS miss, row untouched.
    let miss = store
        .confirm_identity_link(intent.id, "wrong", "user-1", NOW)
        .await
        .expect("wrong-hash confirm");
    assert!(miss.is_none());
    assert_eq!(
        store
            .get_chat_identity_link(company_id, ep, p.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "pending"
    );

    // Happy path.
    let confirmed = store
        .confirm_identity_link(intent.id, "tok-hash", "user-1", NOW)
        .await
        .expect("confirm")
        .expect("linked row");
    assert_eq!(confirmed.status, "linked");
    assert_eq!(confirmed.paperclip_user_id.as_deref(), Some("user-1"));
    assert_eq!(confirmed.confirmation_token_hash, None);
    assert_eq!(confirmed.confirmed_at.as_deref(), Some(NOW));

    // Replay: hash cleared, CAS misses.
    let replay = store
        .confirm_identity_link(intent.id, "tok-hash", "user-1", NOW)
        .await
        .expect("replay");
    assert!(replay.is_none());

    // Expired intent: caller-visible CAS miss, still pending.
    let p2 = principal(&store, company_id, "U2").await;
    let stale = store
        .create_link_intent(company_id, ep, p2.id, "old-hash", PAST)
        .await
        .expect("stale intent");
    let expired = store
        .confirm_identity_link(stale.id, "old-hash", "user-1", NOW)
        .await
        .expect("expired confirm");
    assert!(expired.is_none());
    assert_eq!(
        store
            .get_chat_identity_link(company_id, ep, p2.id)
            .await
            .expect("get")
            .expect("row")
            .status,
        "pending"
    );
}

// -- S7 revoke + cascades ----------------------------------------------

#[test]
fn s7_revoke_and_cascades() {
    run(s7_scenario());
}

async fn s7_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    resource(
        &store,
        company_id,
        ep,
        "channel",
        "C1",
        "one",
        "available",
        true,
    )
    .await;
    let p = principal(&store, company_id, "U1").await;
    let intent = store
        .create_link_intent(company_id, ep, p.id, "tok", FUTURE)
        .await
        .expect("intent");
    store
        .confirm_identity_link(intent.id, "tok", "user-1", NOW)
        .await
        .expect("confirm")
        .expect("linked");

    // Delivery stamped with the principal (cascade target below).
    let (delivery, _) = store
        .insert_chat_delivery(
            company_id,
            ep,
            "Ev1",
            "Ev1",
            "message",
            &json!({"text": "hi"}),
        )
        .await
        .expect("delivery");
    let delivery_id = Uuid::parse_str(delivery["id"].as_str().expect("id")).expect("uuid");
    store
        .set_chat_delivery_principal(delivery_id, p.id)
        .await
        .expect("stamp");

    let revoked = store
        .revoke_identity_link(company_id, ep, p.id)
        .await
        .expect("revoke")
        .expect("row");
    assert_eq!(revoked.status, "revoked");
    assert_eq!(revoked.paperclip_user_id, None);
    assert_eq!(revoked.confirmation_token_hash, None);
    assert!(revoked.revoked_at.is_some());

    // Absent link (principal without any row) revokes to None.
    let p2 = principal(&store, company_id, "U2").await;
    assert!(
        store
            .revoke_identity_link(company_id, ep, p2.id)
            .await
            .expect("revoke absent")
            .is_none()
    );

    // Principal delete: links gone, delivery principal SET NULL.
    sqlx::query("DELETE FROM chat_external_principals WHERE id = ?")
        .bind(p.id.to_string())
        .execute(store.pool())
        .await
        .expect("delete principal");
    assert!(
        store
            .get_chat_identity_link(company_id, ep, p.id)
            .await
            .expect("get after cascade")
            .is_none()
    );
    let delivery_after = store
        .get_chat_delivery(delivery_id)
        .await
        .expect("get delivery")
        .expect("row");
    assert_eq!(
        delivery_after["principalId"],
        serde_json::Value::Null,
        "FK SET NULL"
    );

    // Endpoint delete: resources + links gone.
    let p3 = principal(&store, company_id, "U3").await;
    store
        .create_link_intent(company_id, ep, p3.id, "tok3", FUTURE)
        .await
        .expect("intent 3");
    sqlx::query("DELETE FROM chat_endpoints WHERE id = ?")
        .bind(ep.to_string())
        .execute(store.pool())
        .await
        .expect("delete endpoint");
    assert!(
        store
            .list_chat_endpoint_resources(ep)
            .await
            .expect("list")
            .is_empty()
    );
    assert!(
        store
            .list_chat_identity_links_for_endpoint(ep)
            .await
            .expect("links")
            .is_empty()
    );
}

// -- S8 delivery stamp ---------------------------------------------------

#[test]
fn s8_delivery_principal_stamp_and_tenant_guard() {
    run(s8_scenario());
}

async fn s8_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let p = principal(&store, company_id, "U1").await;
    let (delivery, _) = store
        .insert_chat_delivery(
            company_id,
            ep,
            "Ev1",
            "Ev1",
            "message",
            &json!({"text": "hi"}),
        )
        .await
        .expect("delivery");
    let delivery_id = Uuid::parse_str(delivery["id"].as_str().expect("id")).expect("uuid");
    assert_eq!(delivery["principalId"], serde_json::Value::Null);

    store
        .set_chat_delivery_principal(delivery_id, p.id)
        .await
        .expect("stamp");
    let stamped = store
        .get_chat_delivery(delivery_id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(stamped["principalId"], p.id.to_string());

    // Wrong-company principal: loud Conflict, stamp unchanged.
    let other = store
        .create_company("Other", "OTH")
        .await
        .expect("company 2");
    let foreign = store
        .upsert_chat_external_principal(
            other.id,
            "slack",
            Some("T1"),
            "U1",
            "user",
            None,
            None,
            false,
        )
        .await
        .expect("foreign principal");
    let err = store
        .set_chat_delivery_principal(delivery_id, foreign.id)
        .await;
    assert!(matches!(err, Err(StoreError::Conflict(_))), "{err:?}");
    let after = store
        .get_chat_delivery(delivery_id)
        .await
        .expect("get")
        .expect("row");
    assert_eq!(after["principalId"], p.id.to_string());

    // Absent delivery / principal: loud NotFound.
    let err = store
        .set_chat_delivery_principal(Uuid::new_v4(), p.id)
        .await;
    assert!(matches!(err, Err(StoreError::NotFound(_))), "{err:?}");
    let err = store
        .set_chat_delivery_principal(delivery_id, Uuid::new_v4())
        .await;
    assert!(matches!(err, Err(StoreError::NotFound(_))), "{err:?}");
}
