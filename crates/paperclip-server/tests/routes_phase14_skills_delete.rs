//! Phase 14 U3 Lane C attestation test (contract
//! `docs/plans/2026-12-09-phase14-contract.md` section 5.3).
//!
//! U3 is gated on the U14-2 coordinator ruling (section 9):
//! exact upstream protected parity is a FIRM DEFER and Lane C
//! ships DELETE only if the coordinator accepts the bounded
//! fail-closed approximation. No such ruling is recorded in
//! the tree, so the deferred-loud shape must stand: DELETE
//! answers 404 with the bounded-slice message for every
//! actor, never fake success, and the skill row stays
//! intact. This file pins that shape; it must flip together
//! with the section 8.1 skills flip if U14-2 ever ships U3.
//!
//! Oneshot + in-memory SQLite only; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::routes_skills::routes as skills_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const DEFERRED: &str = "Skill deletion is not available in the bounded skills slice";

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (skills_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let mut req = builder.body(Body::from(body.to_string())).expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn skill_delete_stays_deferred_loud_404_and_row_intact() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let skill_id = store
        .insert_company_skill(company.id, "demo-skill", "Demo Skill", "# Demo\nBody.")
        .await
        .expect("skill");
    // An agent that desires the skill: even a would-be usage
    // 422 (contract 5.3 pin 2) must not become a fake delete
    // while U3 is deferred.
    let_using_agent(&store, company.id).await;
    let uri = format!("/api/companies/{}/skills/{skill_id}", company.id);

    // Board DELETE: loud deferred 404, exact bounded message.
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": DEFERRED }), "{body}");

    // Row intact after the refused delete.
    let row = store
        .get_company_skill(company.id, skill_id)
        .await
        .expect("skill row intact");
    assert_eq!(row["name"], json!("Demo Skill"), "{row}");

    // Second DELETE: same loud 404, still no fake success.
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": DEFERRED }), "{body}");

    // Agent DELETE: same deferred 404 (the handler consults
    // no actor while deferred; the board-only gate of pin 4
    // lands only with a shipped U3).
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, Some("agent-key"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": DEFERRED }), "{body}");

    // Absent skill: still the deferred loud 404, never a
    // fabricated 200-with-row.
    let absent = format!("/api/companies/{}/skills/{}", company.id, Uuid::new_v4());
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &absent, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": DEFERRED }), "{body}");

    // The skill survived every refused delete above.
    store
        .get_company_skill(company.id, skill_id)
        .await
        .expect("skill row still intact");
}

async fn let_using_agent(store: &paperclip_db::Store, company_id: Uuid) {
    let agent = store
        .create_agent(
            company_id,
            "Worker One",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({
                "paperclipSkillSync": { "desiredSkills": ["demo-skill"] }
            }),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company_id,
            "test",
            &hash_agent_key("agent-key"),
            "user-1",
        )
        .await
        .expect("agent key");
}
