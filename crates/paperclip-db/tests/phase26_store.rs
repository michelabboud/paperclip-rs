//! Phase 26 C1 DB-half store tests (contract
//! `docs/plans/2026-12-09-phase26-contract.md` section 12
//! E26-5): migration 0049 `chat_endpoints.test_started_at`
//! — the `stamp_test_started_at` / `clear_test_started_at`
//! update pair mirroring the webhook pair, the row field on
//! every endpoint read, and the one new read op
//! `earliest_qualifying_chat_delivery_at` (endpoint +
//! principal filter, `message`/`mention` kinds,
//! `created_at >= since`, earliest first).
//!
//! In-memory SQLite only (`Store::connect_memory`), created
//! by each test itself. Delivery timestamps are backdated
//! with raw SQL on the test-owned pool (phase23
//! precedent) so ordering/since boundaries are exact.
//! Route-level finish/test-status coverage is the server
//! lane's.

use std::future::Future;

use paperclip_db::{ChatEndpointRow, ChatEndpointUpdate, Store};
use paperclip_domain::{AdapterType, AgentRole};
use serde_json::json;
use uuid::Uuid;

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

async fn endpoint(store: &Store, company_id: Uuid, agent_id: Uuid) -> ChatEndpointRow {
    store
        .create_chat_endpoint(company_id, "slack", agent_id, None, None, None, None, None)
        .await
        .expect("endpoint")
}

#[test]
fn chat_endpoint_test_started_at_stamp_clear_roundtrip() {
    run(chat_endpoint_test_started_at_stamp_clear_roundtrip_scenario());
}

async fn chat_endpoint_test_started_at_stamp_clear_roundtrip_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;

    // Fresh row: NULL stamp on create and on every read path.
    assert_eq!(ep.test_started_at, None);
    assert_eq!(
        store
            .get_chat_endpoint(ep.id)
            .await
            .expect("get")
            .test_started_at,
        None
    );
    let listed = store.list_chat_endpoints(company_id).await.expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].test_started_at, None);
    let by_public = store
        .get_chat_endpoint_by_public("slack", &ep.public_id)
        .await
        .expect("by public")
        .expect("row");
    assert_eq!(by_public.test_started_at, None);

    // Stamp: persisted and visible on re-reads.
    let stamped = store
        .update_chat_endpoint(
            ep.id,
            &ChatEndpointUpdate {
                stamp_test_started_at: true,
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("stamp");
    let stamp_value = stamped.test_started_at.clone().expect("stamp set");
    assert!(!stamp_value.is_empty());
    assert_eq!(
        store
            .get_chat_endpoint(ep.id)
            .await
            .expect("get")
            .test_started_at
            .as_deref(),
        Some(stamp_value.as_str())
    );

    // An unrelated patch leaves the stamp untouched.
    let patched = store
        .update_chat_endpoint(
            ep.id,
            &ChatEndpointUpdate {
                status: Some("verifying".to_owned()),
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("status patch");
    assert_eq!(
        patched.test_started_at.as_deref(),
        Some(stamp_value.as_str())
    );

    // Clear: back to NULL everywhere.
    let cleared = store
        .update_chat_endpoint(
            ep.id,
            &ChatEndpointUpdate {
                clear_test_started_at: true,
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("clear");
    assert_eq!(cleared.test_started_at, None);
    assert_eq!(
        store
            .get_chat_endpoint(ep.id)
            .await
            .expect("get")
            .test_started_at,
        None
    );

    // Mirror of the webhook pair: stamp wins when both flags
    // are set in one patch.
    let both = store
        .update_chat_endpoint(
            ep.id,
            &ChatEndpointUpdate {
                clear_test_started_at: true,
                stamp_test_started_at: true,
                ..ChatEndpointUpdate::default()
            },
        )
        .await
        .expect("both flags");
    assert!(both.test_started_at.is_some());
}

#[test]
fn earliest_qualifying_chat_delivery_at_filters_and_orders() {
    run(earliest_qualifying_chat_delivery_at_scenario());
}

async fn principal(store: &Store, company_id: Uuid, external_id: &str) -> Uuid {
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
        .id
}

async fn delivery_at(
    store: &Store,
    company_id: Uuid,
    endpoint_id: Uuid,
    provider_event_id: &str,
    event_kind: &str,
    principal_id: Option<Uuid>,
    created_at: &str,
) -> Uuid {
    let (delivery, inserted) = store
        .insert_chat_delivery(
            company_id,
            endpoint_id,
            provider_event_id,
            provider_event_id,
            event_kind,
            &json!({"text": "hi"}),
        )
        .await
        .expect("delivery insert");
    assert!(inserted);
    let delivery_id = Uuid::parse_str(delivery["id"].as_str().expect("delivery id")).expect("uuid");
    if let Some(principal_id) = principal_id {
        store
            .set_chat_delivery_principal(delivery_id, principal_id)
            .await
            .expect("stamp principal");
    }
    // Backdate (or forward-date) the row stamps so the
    // since boundary and ordering are deterministic.
    sqlx::query("UPDATE chat_deliveries SET created_at = ?, received_at = ? WHERE id = ?")
        .bind(created_at)
        .bind(created_at)
        .bind(delivery_id.to_string())
        .execute(store.pool())
        .await
        .expect("backdate delivery");
    delivery_id
}

async fn earliest_qualifying_chat_delivery_at_scenario() {
    let (store, company_id, agent_id) = seeded().await;
    let ep = endpoint(&store, company_id, agent_id).await;
    let other_ep = endpoint(&store, company_id, agent_id).await;
    let p1 = principal(&store, company_id, "U1").await;
    let p2 = principal(&store, company_id, "U2").await;
    let p3 = principal(&store, company_id, "U3").await;

    const SINCE: &str = "2026-12-09T10:00:00.000Z";
    // Before `since`: excluded by the since filter.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvBefore",
        "message",
        Some(p1),
        "2026-12-09T09:59:59.000Z",
    )
    .await;
    // At `since` exactly (boundary is inclusive): the winner
    // for [p1, p2].
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvAtSince",
        "mention",
        Some(p1),
        SINCE,
    )
    .await;
    // Later message from the second principal.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvLater",
        "message",
        Some(p2),
        "2026-12-09T12:00:00.000Z",
    )
    .await;
    // Right after `since` but a non-qualifying kind.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvKind",
        "edit",
        Some(p1),
        "2026-12-09T10:00:01.000Z",
    )
    .await;
    // Right after `since` but from an unlisted principal.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvPrincipal",
        "message",
        Some(p3),
        "2026-12-09T10:00:02.000Z",
    )
    .await;
    // Right after `since` but on another endpoint.
    delivery_at(
        &store,
        company_id,
        other_ep.id,
        "EvEndpoint",
        "message",
        Some(p1),
        "2026-12-09T10:00:03.000Z",
    )
    .await;
    // No principal stamped at all.
    delivery_at(
        &store,
        company_id,
        ep.id,
        "EvNone",
        "message",
        None,
        "2026-12-09T10:00:04.000Z",
    )
    .await;

    // Earliest qualifying across both principals is the
    // boundary mention.
    assert_eq!(
        store
            .earliest_qualifying_chat_delivery_at(ep.id, &[p1, p2], SINCE)
            .await
            .expect("earliest both"),
        Some(SINCE.to_owned())
    );
    // Restricted to p2, only the later message qualifies.
    assert_eq!(
        store
            .earliest_qualifying_chat_delivery_at(ep.id, &[p2], SINCE)
            .await
            .expect("earliest p2"),
        Some("2026-12-09T12:00:00.000Z".to_owned())
    );
    // A since past every delivery qualifies nothing.
    assert_eq!(
        store
            .earliest_qualifying_chat_delivery_at(ep.id, &[p1, p2], "2026-12-09T13:00:00.000Z")
            .await
            .expect("earliest none"),
        None
    );
    // Empty principal slice: None without a query.
    assert_eq!(
        store
            .earliest_qualifying_chat_delivery_at(ep.id, &[], SINCE)
            .await
            .expect("earliest empty"),
        None
    );
    // Unknown endpoint: None, never an error.
    assert_eq!(
        store
            .earliest_qualifying_chat_delivery_at(Uuid::new_v4(), &[p1], SINCE)
            .await
            .expect("earliest unknown endpoint"),
        None
    );
}
