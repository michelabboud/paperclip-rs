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
    let mut request = builder.body(payload).expect("request");
    // Loopback peer seam: local_trusted implicit board (and no effect
    // in authenticated mode, where credentials decide).
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(std::net::SocketAddr::new(
            std::net::IpAddr::from([127, 0, 0, 1]),
            49152,
        )));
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
                blocked_by_issue_ids: vec![],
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

fn board_setup_config() -> Config {
    // local_trusted: loopback peer with no key is implicit board.
    Config::from_getter(|_| None).expect("local_trusted config")
}

#[tokio::test]
async fn budget_breakdowns_board_only_with_exact_money() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let auth_state = AppState::new(store.clone(), config());

    // Agent actors are refused on the NEW breakdown reads (403) but
    // legacy by-agent keeps its gate (200).
    let (status, _) = send(
        router(auth_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-agent-model"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        router(auth_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-agent"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Seed two cost events through the legacy POST (board here).
    for (amount, provider) in [(15_000_000_i64, "openai"), (5_000_000_i64, "openai")] {
        let (status, body) = send(
            router(board_state.clone()),
            "POST",
            &format!("/api/companies/{company_id}/cost-events"),
            None,
            Some(json!({
                "amountSubCents": amount,
                "agentId": agent_id.to_string(),
                "provider": provider,
                "model": "gpt-test",
                "biller": "openai-billing",
                "billingType": "metered_api",
                "inputTokens": 100,
                "outputTokens": 40,
            })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
    }

    let (status, rows) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-agent-model"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    let arr = rows.as_array().expect("rows array");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["amountSubCents"], 20_000_000);
    assert_eq!(arr[0]["spendCentsExact"], "2.0000000");
    assert_eq!(arr[0]["spendCents"], 2.0);
    assert_eq!(arr[0]["provider"], "openai");
    assert_eq!(arr[0]["model"], "gpt-test");
    assert_eq!(arr[0]["inputTokens"], 200);

    let (status, by_biller) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-biller"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_biller}");
    assert_eq!(by_biller[0]["biller"], "openai-billing");

    // Range validation: invalid period/limit fail; all+from fails.
    let (status, _) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-provider?period=week"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-provider?period=all&from=2026-01-01"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-project?limit=999"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn budget_policy_overview_patch_sidewrite_and_incident_resolve() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());

    // PATCH company budget also upserts the company policy row.
    let (status, company) = send(
        router(board_state.clone()),
        "PATCH",
        &format!("/api/companies/{company_id}/budgets"),
        None,
        Some(json!({"monthlyCents": 50_000})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{company}");
    let (status, overview) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/budgets/overview"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{overview}");
    assert_eq!(overview["companyId"], company_id.to_string());
    let policies = overview["policies"].as_array().expect("policies");
    assert!(
        policies
            .iter()
            .any(|p| p["scopeType"] == "company" && p["amountCents"] == 50_000),
        "side-write policy visible: {policies:?}"
    );

    // Explicit policy upsert (agent scope).
    let (status, policy) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/budgets/policies"),
        None,
        Some(json!({
            "scopeType": "agent",
            "scopeId": agent_id.to_string(),
            "amount": 12_345,
            "warnPercent": 90,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{policy}");
    assert_eq!(policy["amountCents"], 12_345);
    assert_eq!(policy["warnPercent"], 90);
    assert_eq!(policy["hardStopEnabled"], true);

    // Open an incident directly in the store, resolve via HTTP.
    let policy_id: Uuid = policy["id"]
        .as_str()
        .expect("policy id")
        .parse()
        .expect("uuid");
    let now = time::OffsetDateTime::now_utc();
    let incident_id = store
        .open_budget_incident(
            company_id,
            policy_id,
            "agent",
            &agent_id.to_string(),
            "month",
            now,
            now + time::Duration::days(30),
            "hard",
            12_345,
            12_345,
            None,
        )
        .await
        .expect("open incident");
    let (status, resolved) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/budget-incidents/{incident_id}/resolve"),
        None,
        Some(json!({"action": "keep_paused"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{resolved}");
    assert_eq!(resolved["status"], "resolved");
}

#[tokio::test]
async fn issue_cost_summary_and_exclude_root_loud() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let issue = store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Costed".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("seed issue");
    let issue_id = issue.id;

    let (status, body) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/cost-events"),
        None,
        Some(json!({
            "amountSubCents": 15_000_000,
            "agentId": agent_id.to_string(),
            "issueId": issue_id.to_string(),
            "provider": "test",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    let (status, summary) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/issues/{issue_id}/cost-summary"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    assert_eq!(summary["amountSubCents"], 15_000_000);
    assert_eq!(summary["spendCentsExact"], "1.5000000");
    assert_eq!(summary["includeDescendants"], false);

    let (status, err) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/issues/{issue_id}/cost-summary?excludeRoot=true"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{err}");
    assert!(
        err.to_string().contains("subtree cost summary deferred"),
        "{err}"
    );
}

#[tokio::test]
async fn reference_sync_hooks_title_comment_and_delete() {
    let (state, store) = setup().await;
    let (agent_id, company_id) = seed_agent(&store, "PAP", "agent-key").await;
    // PAP-1 via store (identifier assigned by company prefix sequence).
    let first = store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: "Alpha".to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(agent_id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("first issue");
    assert_eq!(first.identifier.as_deref(), Some("PAP-1"));

    // PAP-2 via API; its title references PAP-1.
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/issues"),
        Some("agent-key"),
        Some(json!({
            "title": "Blocked by PAP-1",
            "assigneeAgentId": agent_id.to_string(),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let second_id: Uuid = body["id"].as_str().expect("id").parse().expect("uuid");

    let summary = store
        .list_issue_reference_summary(company_id, second_id)
        .await
        .expect("summary");
    let outbound = summary["outbound"].as_array().expect("outbound");
    assert_eq!(outbound.len(), 1, "{summary}");
    assert_eq!(outbound[0]["issueId"], first.id.to_string());
    assert_eq!(outbound[0]["label"], "PAP-1");
    assert_eq!(outbound[0]["mentionCount"], 1);

    // Comment referencing PAP-1 adds a second mention row.
    let (status, comment) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{second_id}/comments"),
        Some("agent-key"),
        Some(json!({"body": "see PAP-1 please"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let comment_id = comment["id"].as_str().expect("comment id").to_owned();
    let summary = store
        .list_issue_reference_summary(company_id, second_id)
        .await
        .expect("summary");
    assert_eq!(summary["outbound"][0]["mentionCount"], 2, "{summary}");

    // Deleting the comment clears only its rows (title row remains).
    let (status, _) = send(
        router(state.clone()),
        "DELETE",
        &format!("/api/issues/{second_id}/comments/{comment_id}"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let summary = store
        .list_issue_reference_summary(company_id, second_id)
        .await
        .expect("summary");
    assert_eq!(summary["outbound"][0]["mentionCount"], 1, "{summary}");

    // PATCH title away from the reference clears the title row.
    let (status, _) = send(
        router(state.clone()),
        "PATCH",
        &format!("/api/issues/{second_id}"),
        Some("agent-key"),
        Some(json!({"title": "Blocked by nothing"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let summary = store
        .list_issue_reference_summary(company_id, second_id)
        .await
        .expect("summary");
    assert_eq!(
        summary["outbound"].as_array().expect("outbound").len(),
        0,
        "{summary}"
    );
}

/// Phase 10 S6 finance Tier B2: board-only POST + reads, strict
/// body, idempotent replay (same → same row, different → 409),
/// negative/client-source rejections, belongs 404.
#[tokio::test]
async fn finance_events_board_only_idempotent_and_validated() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, company_id) = seed_agent(&store, "FIN", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let auth_state = AppState::new(store.clone(), config());
    let base = json!({
        "idempotencyKey": "fin-1",
        "agentId": agent_id.to_string(),
        "eventKind": "inference_charge",
        "biller": "openai-billing",
        "amountCents": "1.5000000",
        "occurredAt": "2026-01-15T10:00:00Z",
    });

    // Agent actors refused on POST and reads (board-only pin).
    for (method, uri) in [
        (
            "POST",
            format!("/api/companies/{company_id}/finance-events"),
        ),
        (
            "GET",
            format!("/api/companies/{company_id}/costs/finance-summary"),
        ),
        ("GET", format!("/api/companies/{company_id}/finance-events")),
    ] {
        let (status, _) = send(
            router(auth_state.clone()),
            method,
            &uri,
            Some("agent-key"),
            Some(base.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }

    // Board POST → 201 with exact money rendering.
    let (status, created) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/finance-events"),
        None,
        Some(base.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["amountCentsExact"], json!("1.5000000"), "{created}");
    assert_eq!(created["eventKind"], json!("inference_charge"), "{created}");
    let created_id = created["id"].clone();

    // Idempotent replay: same key + same body → same row.
    let (status, replayed) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/finance-events"),
        None,
        Some(base.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{replayed}");
    assert_eq!(replayed["id"], created_id, "{replayed}");

    // Same key, different receipt → 409.
    let mut changed = base.clone();
    changed["amountCents"] = json!("2.0000000");
    let (status, _) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/finance-events"),
        None,
        Some(changed),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Negative money → 422; client-set provider source → 422;
    // unknown field → 422; bad kind → 422.
    for mutate in [
        json!({ "amountCents": "-1.0000000", "idempotencyKey": "fin-neg" }),
        json!({
            "idempotencyKey": "fin-src",
            "metadataJson": { "source": "provider_cost_report" }
        }),
        json!({ "idempotencyKey": "fin-unk", "bogusField": 1 }),
        json!({ "idempotencyKey": "fin-kind", "eventKind": "nope" }),
    ] {
        let mut body = base.clone();
        body.as_object_mut()
            .expect("object")
            .extend(mutate.as_object().expect("object").clone());
        let (status, resp) = send(
            router(board_state.clone()),
            "POST",
            &format!("/api/companies/{company_id}/finance-events"),
            None,
            Some(body),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{resp}");
    }

    // Cross-company agentId → 404 (belongs pin).
    let (foreign_agent, _foreign_company) = seed_agent(&store, "FOR", "foreign-key").await;
    let mut body = base.clone();
    body["agentId"] = json!(foreign_agent.to_string());
    body["idempotencyKey"] = json!("fin-foreign");
    let (status, _) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{company_id}/finance-events"),
        None,
        Some(body),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Board reads: summary + list + by-biller all 200-shaped.
    let (status, summary) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/finance-summary"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{summary}");
    let (status, rows) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/finance-events"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rows}");
    assert_eq!(rows.as_array().expect("array").len(), 1, "{rows}");
    let (status, by_biller) = send(
        router(board_state),
        "GET",
        &format!("/api/companies/{company_id}/costs/finance-by-biller"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{by_biller}");
}
