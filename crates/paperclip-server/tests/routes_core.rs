//! Core-route tests: company create/dup-prefix, the hire-approval gate
//! (pending agent key is 403 until approval + agent approve, then a
//! wakeup returns 202 and lists), cross-tenant 404, and agent
//! self-hire 403. Board requests ride the local_trusted loopback-peer
//! seam from the foundation tests.

use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_core;
use serde_json::Value;
use tower::ServiceExt;
use uuid::Uuid;

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

async fn router() -> (axum::Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    // lib.rs already merges routes_core into `app()`; saturating a fresh
    // routes() here keeps this test independent of that wiring (and
    // avoids double-registering the same paths).
    let router = routes_core::routes().with_state(state);
    (router, store)
}

fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request");
    if req.headers().get("content-type").is_none() {
        req.headers_mut().insert(
            "content-type",
            axum::http::HeaderValue::from_static("application/json"),
        );
    }
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

fn agent_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request")
}

async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

#[tokio::test]
async fn company_create_and_duplicate_prefix_conflicts() {
    let (router, _store) = router().await;
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            "/api/companies",
            Some(serde_json::json!({ "name": "Acme", "issuePrefix": "ACM" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["issuePrefix"], "ACM");

    let (status, _body) = send(
        router,
        board_request(
            Method::POST,
            "/api/companies",
            Some(serde_json::json!({ "name": "Other", "issuePrefix": "ACM" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn hire_gate_pending_then_approve_then_wake() {
    let (router, store) = router().await;
    let (status, company) = send(
        router.clone(),
        board_request(
            Method::POST,
            "/api/companies",
            Some(serde_json::json!({ "name": "GateCo", "issuePrefix": "GATE" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{company}");
    let cid = company["id"].as_str().expect("company id");
    let company_uuid = Uuid::parse_str(cid).expect("uuid");
    store
        .update_company(company_uuid, None, None, None, None, Some(true))
        .await
        .expect("enable hire gate");

    let (status, agent) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/agents"),
            Some(serde_json::json!({ "name": "Newbie", "role": "engineer" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    assert_eq!(agent["status"], "pending_approval");
    let agent_id = agent["id"].as_str().expect("agent id");

    let (status, approvals) = send(
        router.clone(),
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/approvals?status=pending"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approvals}");
    let approval = approvals
        .as_array()
        .expect("approvals array")
        .iter()
        .find(|a| a["type"] == "hire_agent")
        .expect("hire approval")
        .clone();
    assert_eq!(approval["payload"]["agentId"], agent_id);
    let approval_id = approval["id"].as_str().expect("approval id");

    // Board issues a key; the pending agent's key is still 403 at the
    // extractor.
    let (status, key_body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/agents/{agent_id}/keys"),
            Some(serde_json::json!({ "name": "k1", "responsibleUserId": "user-1" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{key_body}");
    let raw_key = key_body["key"].as_str().expect("plaintext key once");
    assert!(raw_key.starts_with("pc_"));

    let (status, _body) = send(
        router.clone(),
        agent_request(Method::GET, "/api/agents/me", raw_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/approvals/{approval_id}/approve"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "approved");

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/agents/{agent_id}/approve"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "idle");

    // Now the agent authenticates and can be woken.
    let (status, body) = send(
        router.clone(),
        agent_request(Method::GET, "/api/agents/me", raw_key, None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], agent_id);

    let (status, run) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/agents/{agent_id}/wakeup"),
            Some(serde_json::json!({})),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["status"], "queued");
    assert_eq!(run["agentId"], agent_id);

    let (status, runs) = send(
        router,
        board_request(
            Method::GET,
            &format!("/api/companies/{cid}/heartbeat-runs"),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{runs}");
    let runs = runs.as_array().expect("runs array");
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["id"], run["id"]);
}

#[tokio::test]
async fn cross_tenant_agent_get_is_404_and_self_hire_is_403() {
    let (router, store) = router().await;
    use paperclip_domain::{AdapterType, AgentRole};
    use paperclip_server::auth::hash_agent_key;

    let seed = |store: paperclip_db::Store, prefix: &'static str, key: &'static str| async move {
        let company = store.create_company("Co", prefix).await.expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &serde_json::json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company.id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("key");
        (company.id, agent.id)
    };
    let (company_a, _agent_a) = seed(store.clone(), "AAA", "key-a").await;
    let (_company_b, agent_b) = seed(store, "BBB", "key-b").await;

    let (status, _body) = send(
        router.clone(),
        agent_request(
            Method::GET,
            &format!("/api/agents/{agent_b}"),
            "key-a",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _body) = send(
        router,
        agent_request(
            Method::POST,
            &format!("/api/companies/{company_a}/agents"),
            "key-a",
            Some(serde_json::json!({ "name": "Sneaky" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}
