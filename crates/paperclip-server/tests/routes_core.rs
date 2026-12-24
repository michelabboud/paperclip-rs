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

    // The hire-approval hook activates the agent (upstream lifecycle
    // routing): no separate agent-approve call is needed or valid now.
    let (status, body) = send(
        router.clone(),
        board_request(Method::GET, &format!("/api/agents/{agent_id}"), None),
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

async fn seed_agent_with_key(
    store: &paperclip_db::Store,
    company_id: Uuid,
    name: &str,
    role: paperclip_domain::AgentRole,
    adapter_config: Value,
    raw_key: &str,
) -> Uuid {
    use paperclip_domain::AdapterType;
    use paperclip_server::auth::hash_agent_key;
    let agent = store
        .create_agent(
            company_id,
            name,
            role,
            &AdapterType::new("process").expect("adapter"),
            &adapter_config,
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company_id,
            "t",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("key");
    agent.id
}

#[tokio::test]
async fn ceo_agent_cannot_patch_company_budget() {
    let (router, store) = router().await;
    use paperclip_domain::AgentRole;
    let company = store.create_company("Co", "CEO").await.expect("company");
    let ceo_id = seed_agent_with_key(
        &store,
        company.id,
        "Boss",
        AgentRole::Ceo,
        serde_json::json!({}),
        "ceo-key",
    )
    .await;

    // CEO may patch name.
    let (status, body) = send(
        router.clone(),
        agent_request(
            Method::PATCH,
            &format!("/api/companies/{}", company.id),
            "ceo-key",
            Some(serde_json::json!({ "name": "Renamed" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Renamed");

    // CEO may not patch budget/status/hire-gate.
    for field in [
        "budgetMonthlyCents",
        "status",
        "requireBoardApprovalForNewAgents",
    ] {
        let value: Value = if field == "budgetMonthlyCents" {
            serde_json::json!(123)
        } else if field == "status" {
            serde_json::json!("paused")
        } else {
            serde_json::json!(true)
        };
        let (status, body) = send(
            router.clone(),
            agent_request(
                Method::PATCH,
                &format!("/api/companies/{}", company.id),
                "ceo-key",
                Some(serde_json::json!({ field: value })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{field}: {body}");
    }

    // Board path validates budget >= 0.
    let (status, body) = send(
        router,
        board_request(
            Method::PATCH,
            &format!("/api/companies/{}", company.id),
            Some(serde_json::json!({ "budgetMonthlyCents": -1 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let _ = ceo_id;
}

#[tokio::test]
async fn agent_get_other_agent_strips_adapter_and_runtime_config() {
    let (router, store) = router().await;
    use paperclip_domain::AgentRole;
    let company = store.create_company("Co", "STR").await.expect("company");
    let secret = serde_json::json!({ "env": { "API_KEY": "s3cret" }, "headers": { "X": "y" } });
    let viewer_id = seed_agent_with_key(
        &store,
        company.id,
        "Viewer",
        AgentRole::Engineer,
        serde_json::json!({}),
        "viewer-key",
    )
    .await;
    let target_id = seed_agent_with_key(
        &store,
        company.id,
        "Target",
        AgentRole::Engineer,
        secret.clone(),
        "target-key",
    )
    .await;
    // Give target a runtime config too.
    store
        .update_agent(
            target_id,
            paperclip_db::AgentUpdate {
                runtime_config: Some(serde_json::json!({ "timeout": 5 })),
                ..Default::default()
            },
        )
        .await
        .expect("runtime config");

    let (status, body) = send(
        router.clone(),
        agent_request(
            Method::GET,
            &format!("/api/agents/{target_id}"),
            "viewer-key",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["adapterConfig"], serde_json::json!({}), "{body}");
    assert_eq!(body["runtimeConfig"], serde_json::json!({}), "{body}");

    let (status, body) = send(
        router.clone(),
        agent_request(
            Method::GET,
            &format!("/api/companies/{}/agents", company.id),
            "viewer-key",
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    for agent in body.as_array().expect("agents array") {
        assert_eq!(agent["adapterConfig"], serde_json::json!({}), "{agent}");
    }

    // People see the settings with what may be a secret masked, wherever
    // the agent is shown, and saving that keeps the secret.
    let one = format!("/api/agents/{target_id}");
    let hidden = serde_json::json!({ "type": "plain", "value": "***REDACTED***" });
    let shown = serde_json::json!({ "env": { "API_KEY": hidden }, "headers": { "X": "y" } });
    let (status, body) = send(router.clone(), board_request(Method::GET, &one, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["adapterConfig"], shown);
    let list = format!("/api/companies/{}/agents", company.id);
    let (_, body) = send(router.clone(), board_request(Method::GET, &list, None)).await;
    assert!(!body.to_string().contains("s3cret"), "{body}");
    let mut edited = shown.clone();
    edited["headers"]["X"] = serde_json::json!("z");
    let edited = serde_json::json!({ "adapterConfig": edited });
    let (status, body) = send(
        router.clone(),
        board_request(Method::PATCH, &one, Some(edited)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(!body.to_string().contains("s3cret"), "{body}");
    let mut wanted = secret.clone();
    wanted["headers"]["X"] = serde_json::json!("z");
    let kept = store.get_agent(target_id).await.expect("agent");
    assert_eq!(kept.adapter_config, wanted);
    // A mask in another place stands for nothing.
    let moved = serde_json::json!({ "adapterConfig": { "env": { "OTHER": hidden } } });
    let (status, body) = send(
        router.clone(),
        board_request(Method::PATCH, &one, Some(moved)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    for verb in ["pause", "resume", "terminate"] {
        let path = format!("{one}/{verb}");
        let (status, body) = send(router.clone(), board_request(Method::POST, &path, None)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(!body.to_string().contains("s3cret"), "{body}");
    }
    let _ = viewer_id;
}

#[tokio::test]
async fn agent_cannot_create_hire_agent_approval() {
    let (router, store) = router().await;
    use paperclip_domain::AgentRole;
    let company = store.create_company("Co", "APP").await.expect("company");
    seed_agent_with_key(
        &store,
        company.id,
        "Worker",
        AgentRole::Engineer,
        serde_json::json!({}),
        "worker-key",
    )
    .await;

    let (status, body) = send(
        router.clone(),
        agent_request(
            Method::POST,
            &format!("/api/companies/{}/approvals", company.id),
            "worker-key",
            Some(serde_json::json!({ "type": "hire_agent", "payload": {} })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, body) = send(
        router,
        agent_request(
            Method::POST,
            &format!("/api/companies/{}/approvals", company.id),
            "worker-key",
            Some(serde_json::json!({ "type": "request_board_approval", "payload": {} })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn budget_override_without_requester_approves_without_resuming_an_agent() {
    use paperclip_domain::{AgentRole, AgentStatus};

    let (router, store) = router().await;
    let company = store.create_company("Co", "OPT").await.expect("company");
    let agent_id = seed_agent_with_key(
        &store,
        company.id,
        "Worker",
        AgentRole::Engineer,
        serde_json::json!({}),
        "paused-fixture",
    )
    .await;
    store
        .pause_agent_for_budget(company.id, agent_id)
        .await
        .expect("pause agent");
    let (status, created) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{}/approvals", company.id),
            Some(serde_json::json!({ "type": "budget_override_required" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["status"], "pending");
    assert!(created.get("requestedByAgentId").is_none());
    let id = created["id"].as_str().expect("approval id");
    let (status, approved) = send(
        router,
        board_request(Method::POST, &format!("/api/approvals/{id}/approve"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(
        store.get_agent(agent_id).await.expect("agent").status,
        AgentStatus::Paused
    );
}

#[tokio::test]
async fn foreign_approval_requester_looks_missing() {
    let (router, store) = router().await;
    let company = store.create_company("Alpha", "ALP").await.expect("company");
    let other = store
        .create_company("Beta", "BET")
        .await
        .expect("other company");
    let agent_id = seed_agent_with_key(
        &store,
        other.id,
        "Worker",
        paperclip_domain::AgentRole::Engineer,
        serde_json::json!({}),
        "foreign-fixture",
    )
    .await;
    let path = format!("/api/companies/{}/approvals", company.id);
    let create_with = |id| {
        send(
            router.clone(),
            board_request(
                Method::POST,
                &path,
                Some(serde_json::json!({
                    "type": "budget_override_required",
                    "requestedByAgentId": id,
                })),
            ),
        )
    };
    let missing = create_with(Uuid::new_v4()).await;
    let foreign = create_with(agent_id).await;
    assert_eq!(missing.0, StatusCode::UNPROCESSABLE_ENTITY, "{missing:?}");
    assert_eq!(missing.1["error"], "requestedByAgentId not found");
    assert_eq!(foreign, missing);
    assert!(
        store
            .list_approvals(
                company.id,
                &paperclip_db::resource_visibility::ReadScope::System,
                None
            )
            .await
            .expect("approvals")
            .is_empty()
    );
}

#[tokio::test]
async fn budget_override_preserves_a_manual_pause() {
    use paperclip_domain::{AgentRole, AgentStatus};

    let (router, store) = router().await;
    let company = store.create_company("Co", "PAUSE").await.unwrap();
    let agent_id = seed_agent_with_key(
        &store,
        company.id,
        "Worker",
        AgentRole::Engineer,
        serde_json::json!({}),
        "paused-fixture",
    )
    .await;
    store
        .set_agent_status(agent_id, AgentStatus::Paused)
        .await
        .unwrap();
    let (status, approval) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{}/approvals", company.id),
            Some(serde_json::json!({
                "type": "budget_override_required",
                "requestedByAgentId": agent_id,
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{approval}");
    let id = approval["id"].as_str().unwrap();
    let (status, body) = send(
        router,
        board_request(Method::POST, &format!("/api/approvals/{id}/approve"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        store.get_agent(agent_id).await.unwrap().status,
        AgentStatus::Paused
    );
}

#[tokio::test]
async fn aliases_and_pending_patch_and_budget_hook() {
    let (router, store) = router().await;
    use paperclip_domain::{AgentRole, AgentStatus};
    let company = store.create_company("Co", "ALIAS").await.expect("company");
    let agent_id = seed_agent_with_key(
        &store,
        company.id,
        "Worker",
        AgentRole::Engineer,
        serde_json::json!({}),
        "worker-key",
    )
    .await;
    let agent_uuid = Uuid::parse_str(&agent_id.to_string()).expect("uuid");

    // D alias: POST agent-hires creates an agent like POST agents.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{}/agent-hires", company.id),
            Some(serde_json::json!({ "name": "AliasHire", "role": "engineer" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // E: board PATCH cannot set pending_approval.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}"),
            Some(serde_json::json!({ "status": "pending_approval" })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // D: PATCH agent budgets is board-only and validates >= 0.
    let (status, body) = send(
        router.clone(),
        agent_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}/budgets"),
            "worker-key",
            Some(serde_json::json!({ "monthlyCents": 500 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}/budgets"),
            Some(serde_json::json!({ "monthlyCents": -5 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}/budgets"),
            Some(serde_json::json!({ "monthlyCents": 500 })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["budgetMonthlyCents"], 500);

    // C: approving a budget override resumes the requesting agent's budget hold.
    store
        .pause_agent_for_budget(company.id, agent_uuid)
        .await
        .expect("budget pause");
    let (status, approval) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{}/approvals", company.id),
            Some(serde_json::json!({
                "type": "budget_override_required",
                "requestedByAgentId": agent_id.to_string(),
                "payload": {},
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{approval}");
    let approval_id = approval["id"].as_str().expect("approval id");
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
    let resumed = store.get_agent(agent_uuid).await.expect("agent");
    assert_eq!(resumed.status, AgentStatus::Idle);

    // D alias: POST archive archives the company (board).
    let (status, body) = send(
        router,
        board_request(
            Method::POST,
            &format!("/api/companies/{}/archive", company.id),
            None,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "archived");
}

#[tokio::test]
async fn adapter_config_credential_shaped_values_rejected_at_write() {
    // S7 secret-shaped adapter_config (contract section 9): create
    // and PATCH reject credential-keyed values; vendor-enumerated
    // allowlisted fields and walker exemptions still save.
    let (router, store) = router().await;
    let company = store.create_company("Co", "CFG").await.expect("company");
    let create = |router: axum::Router, company_id: Uuid, body: Value| async move {
        send(
            router,
            board_request(
                Method::POST,
                &format!("/api/companies/{company_id}/agents"),
                Some(body),
            ),
        )
        .await
    };

    // Top-level credential key -> 422, value never echoed/persisted.
    let (status, body) = create(
        router.clone(),
        company.id,
        serde_json::json!({ "name": "Bad1", "adapterConfig": { "dbPassword": "hunter2" } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        !body.to_string().contains("hunter2"),
        "error must not echo the value: {body}"
    );

    // Nested credential key (env carry) -> 422.
    let (status, body) = create(
        router.clone(),
        company.id,
        serde_json::json!({ "name": "Bad2", "adapterConfig": { "env": { "API_KEY": "s3cret" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Vendor-allowlisted field (cursor_cloud apiKey) saves.
    let (status, created) = create(
        router.clone(),
        company.id,
        serde_json::json!({ "name": "Cloud", "adapterConfig": { "apiKey": "vendor-key" } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let agent_id = created["id"].as_str().expect("agent id").to_owned();

    // Non-credential config + walker exemptions (number/null/blank
    // under credential-shaped keys) save via PATCH.
    let (status, body) = send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}"),
            Some(serde_json::json!({
                "adapterConfig": { "model": "m1", "token_count": 42, "secret": null, "password": "" }
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    // PATCH credential key -> 422.
    let (status, body) = send(
        router,
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}"),
            Some(serde_json::json!({ "adapterConfig": { "clientSecret": "nope" } })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
