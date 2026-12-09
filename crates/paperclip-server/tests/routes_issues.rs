//! Issues-routes tests: oneshot against an in-memory store, mirroring
//! the foundation test pattern (authenticated mode + agent keys).

use std::collections::HashMap;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use paperclip_db::NewIssue;
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::{AppState, routes_issues};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn config() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    Config::from_getter(|k| vars.get(k).cloned()).expect("test config")
}

async fn setup() -> (AppState, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let state = AppState::new(store.clone(), config());
    (state, store)
}

fn router(state: AppState) -> axum::Router {
    routes_issues::routes().with_state(state)
}

async fn send(
    router: axum::Router,
    method: &str,
    uri: &str,
    key: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost");
    if let Some(key) = key {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    let payload = match body {
        Some(value) => {
            builder = builder.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    let request = builder.body(payload).expect("request");
    let response = router.oneshot(request).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn seed_agent(store: &paperclip_db::Store, prefix: &str, raw_key: &str) -> (Uuid, Uuid) {
    let company = store.create_company(prefix, prefix).await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company.id,
            "test",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    (agent.id, company.id)
}

async fn create_issue_via_api(
    state: AppState,
    key: &str,
    company_id: Uuid,
    agent_id: Uuid,
) -> (String, Value) {
    let (status, body) = send(
        router(state),
        "POST",
        &format!("/api/companies/{company_id}/issues"),
        Some(key),
        Some(json!({ "title": "Do work", "assigneeAgentId": agent_id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create issue: {body}");
    let id = body["id"].as_str().expect("issue id").to_owned();
    (id, body)
}

#[tokio::test]
async fn create_issue_identifier_and_get_by_ref() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (id, created) =
        create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;
    assert_eq!(created["identifier"], "PAP-1");

    let (status, by_ref) = send(
        router(state.clone()),
        "GET",
        "/api/issues/PAP-1",
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(by_ref["id"], id);

    let (status, list) = send(
        router(state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/issues?status=backlog"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.as_array().expect("list").len(), 1);

    let (status, _) = send(
        router(state),
        "GET",
        &format!("/api/companies/{company_id}/issues?status=nope"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn both_assignees_is_422() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (status, body) = send(
        router(state),
        "POST",
        &format!("/api/companies/{company_id}/issues"),
        Some("agent-key"),
        Some(json!({
            "title": "Bad",
            "assigneeAgentId": agent_id.to_string(),
            "assigneeUserId": "user-9",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn checkout_conflict_release_and_recheckout() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;
    let checkout_uri = format!("/api/issues/{id}/checkout");

    let (status, checked) = send(
        router(state.clone()),
        "POST",
        &checkout_uri,
        Some("agent-key"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{checked}");
    let run_id = checked["checkoutRunId"]
        .as_str()
        .expect("checkout run id")
        .to_owned();

    let (status, _) = send(
        router(state.clone()),
        "POST",
        &checkout_uri,
        Some("agent-key"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    let (status, released) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/release"),
        Some("agent-key"),
        Some(json!({ "runId": run_id })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{released}");
    assert!(released.get("checkoutRunId").is_none(), "{released}");

    let (status, again) = send(
        router(state),
        "POST",
        &checkout_uri,
        Some("agent-key"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{again}");
    assert!(again["checkoutRunId"].as_str().is_some());
}

#[tokio::test]
async fn comment_client_request_id_replay_is_409() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;
    let uri = format!("/api/issues/{id}/comments");
    let payload = json!({ "body": "hello", "clientRequestId": "req-1" });

    let (status, created) = send(
        router(state.clone()),
        "POST",
        &uri,
        Some("agent-key"),
        Some(payload.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["authorAgentId"], agent_id.to_string());

    let (status, _) = send(
        router(state),
        "POST",
        &uri,
        Some("agent-key"),
        Some(payload),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn cross_tenant_agent_gets_404() {
    let (state, store) = setup().await;
    let (_agent_a, _company_a) = seed_agent(&store, "AAA", "key-a").await;
    let (agent_b, company_b) = seed_agent(&store, "BBB", "key-b").await;
    let other = store
        .create_issue(
            company_b,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Secret".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_b),
                assignee_user_id: None,
            },
        )
        .await
        .expect("other issue");

    let (status, _) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{}", other.id),
        Some("key-a"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(
        router(state),
        "GET",
        &format!("/api/companies/{company_b}/issues"),
        Some("key-a"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn cost_summary_and_dashboard_counts() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;

    let (status, cost) = send(
        router(state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        Some("agent-key"),
        Some(json!({
            "amountSubCents": 5_000_000,
            "agentId": agent_id.to_string(),
            "provider": "test",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{cost}");
    assert!(cost["id"].as_str().is_some());

    let (status, summary) = send(
        router(state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/summary"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["totalAmountSubCents"], 5_000_000);

    let (status, by_agent) = send(
        router(state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-agent"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_agent}");
    assert_eq!(by_agent["byAgent"][0]["amountSubCents"], 5_000_000);

    let (status, dash) = send(
        router(state),
        "GET",
        &format!("/api/companies/{company_id}/dashboard"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dash}");
    assert_eq!(dash["issueCounts"]["backlog"], 1);
    assert_eq!(dash["agentCounts"]["idle"], 1);
    assert_eq!(dash["spentThisMonthSubCents"], 5_000_000);
    assert_eq!(dash["company"]["id"], company_id.to_string());
}

#[tokio::test]
async fn agent_cost_with_forged_agent_id_is_403_and_caps_are_422() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let other = store
        .create_agent(
            company_id,
            "Other",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("other agent");

    // Forged agentId (a real same-company colleague) -> 403.
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        Some("agent-key"),
        Some(json!({ "amountSubCents": 100, "agentId": other.id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // Over-cap amounts -> 422 (both spellings).
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        Some("agent-key"),
        Some(json!({ "amountSubCents": 100_000_000_000_001_i64, "agentId": agent_id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        Some("agent-key"),
        Some(json!({ "amountCents": 10_000_001.0, "agentId": agent_id.to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Own id (or omitted, forced to actor) still works.
    let (status, body) = send(
        router(state),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        Some("agent-key"),
        Some(json!({ "amountSubCents": 100 })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn agent_delete_issue_is_403_same_company_and_404_missing() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;

    let (status, body) = send(
        router(state.clone()),
        "DELETE",
        &format!("/api/issues/{id}"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, _) = send(
        router(state),
        "DELETE",
        &format!("/api/issues/{}", Uuid::new_v4()),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn get_comment_force_release_gate_and_malformed_path_404() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-key", company_id, agent_id).await;

    let (status, comment) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("agent-key"),
        Some(json!({ "body": "hello" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let comment_id = comment["id"].as_str().expect("comment id").to_owned();

    let (status, fetched) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments/{comment_id}"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["id"], comment_id);

    let (status, _) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments/{}", Uuid::new_v4()),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Force-release is board-only: same-company agent gets 403.
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/admin/force-release"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    // G: malformed UUID path params answer 404, not 400.
    let (status, _) = send(
        router(state.clone()),
        "GET",
        "/api/companies/not-a-uuid/issues",
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router(state),
        "DELETE",
        "/api/issues/not-a-uuid",
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
