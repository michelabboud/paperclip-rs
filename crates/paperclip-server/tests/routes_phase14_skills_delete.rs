//! Phase 15 W1 shipped-behavior attestation (contract
//! `docs/plans/2026-12-09-phase15-contract.md` section 5.1 /
//! 8.1(a); flips the Phase 14 deferred-loud attestation).
//!
//! U14-2 is ACCEPTED conditioned on the in-tx guard recheck,
//! which shipped (L-DB `delete_company_skill_guarded` + Lane S
//! route wiring): board DELETE behind protected + in-use
//! guards, 200 with the pre-delete row on a clean delete. This
//! file attests the shipped shape over the Phase-14
//! using-agent fixture: board in-use 422 naming the agent
//! (row intact), agent 403 (board-only gate), absent 404.
//! Clean-200 and guard-matrix coverage lives in the NEW
//! `routes_skills_delete.rs`.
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
async fn skill_delete_shipped_guarded_422_403_404_and_row_intact() {
    let (router, store) = setup().await;
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let skill_id = store
        .insert_company_skill(company.id, "demo-skill", "Demo Skill", "# Demo\nBody.")
        .await
        .expect("skill");
    // An agent that desires the skill: board DELETE answers
    // the upstream-wording in-use 422 naming the agent.
    let_using_agent(&store, company.id).await;
    let uri = format!("/api/companies/{}/skills/{skill_id}", company.id);

    // Board DELETE: 422 in-use naming the using agent.
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body,
        json!({
            "error": "Cannot delete skill \"Demo Skill\" while it is still used by Worker One. Detach it from those agents first."
        }),
        "{body}"
    );

    // Row intact after the refused delete.
    let row = store
        .get_company_skill(company.id, skill_id)
        .await
        .expect("skill row intact");
    assert_eq!(row["name"], json!("Demo Skill"), "{row}");

    // Agent DELETE: 403 (the board-only gate now stands).
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, Some("agent-key"), json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body, json!({ "error": "board access required" }), "{body}");

    // Absent skill: 404 "Skill not found" from the resolver.
    let absent = format!("/api/companies/{}/skills/{}", company.id, Uuid::new_v4());
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &absent, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "Skill not found" }), "{body}");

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
