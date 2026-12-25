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
    routes_issues::routes()
        .merge(paperclip_server::routes_budgets::routes())
        .with_state(state)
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

/// Seed a real user with an active company membership.
async fn seed_member(store: &paperclip_db::Store, company_id: Uuid, email: &str) -> Uuid {
    let user = store
        .create_user("Member", email, None)
        .await
        .expect("member user");
    store
        .ensure_membership(company_id, "user", &user.id.to_string(), Some("member"))
        .await
        .expect("membership");
    user.id
}

/// Seed an agent whose `responsible_user_id` is `responsible`.
async fn seed_agent_for(
    store: &paperclip_db::Store,
    company_id: Uuid,
    raw_key: &str,
    responsible: &str,
) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some(responsible),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(
            agent.id,
            company_id,
            "test",
            &hash_agent_key(raw_key),
            responsible,
        )
        .await
        .expect("agent key");
    agent.id
}

async fn session_token(store: &paperclip_db::Store, user_id: Uuid, raw: &str) {
    store
        .create_session(
            user_id,
            &paperclip_server::auth::sha256_hex(raw),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("session");
}

async fn send_session(
    router: axum::Router,
    method: &str,
    uri: &str,
    token: &str,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("cookie", format!("pc_session={token}"))
        .body(Body::empty())
        .expect("request");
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

async fn mark_conversation(
    store: &paperclip_db::Store,
    issue_id: &str,
    agent_id: Uuid,
    user_id: &str,
) {
    sqlx::query(
        "UPDATE issues SET conversation_agent_id = ?, conversation_user_id = ? WHERE id = ?",
    )
    .bind(agent_id.to_string())
    .bind(user_id)
    .bind(issue_id)
    .execute(store.pool())
    .await
    .expect("mark conversation");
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
        &format!("/api/companies/{company_id}/issues?status=todo"),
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
    // Member-backed responsible (D11 write gate; see the
    // get-comment fixture note).
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "replay-owner@example.com").await;
    let agent_id = seed_agent_for(&store, company.id, "agent-key", &owner.to_string()).await;
    let company_id = company.id;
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
    assert_eq!(by_agent[0]["amountSubCents"], 5_000_000);

    let (status, dash) = send(
        router(state),
        "GET",
        &format!("/api/companies/{company_id}/dashboard"),
        Some("agent-key"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{dash}");
    assert_eq!(dash["issueCounts"]["todo"], 1);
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
    // Member-backed responsible so the D10 `issue:read`
    // intersection passes (seed_agent's `"user-1"` fixture
    // would now deny at the read gate).
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "worker-owner@example.com").await;
    let agent_id = seed_agent_for(&store, company.id, "agent-key", &owner.to_string()).await;
    let company_id = company.id;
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

    // An agent from before agents had a look has the one of its id.
    sqlx::query("UPDATE agents SET appearance = NULL")
        .execute(board_state.store.pool())
        .await
        .expect("forget the look");
    let agent = board_state.store.get_agent(agent_id).await.expect("agent");
    let (_, rows) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-agent-model"),
        None,
        None,
    )
    .await;
    assert_eq!(rows[0]["agentAppearance"], json!(agent.appearance));
    assert_eq!(rows[0]["avatarUrl"], agent.avatar_url);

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
    assert_eq!(by_biller[0]["costCents"], 2.0);

    // The pages read these names, and a period.
    let read = async |at: &str| {
        let at = format!("/api/companies/{company_id}/costs/{at}");
        let (status, told) = send(router(board_state.clone()), "GET", &at, None, None).await;
        assert_eq!(status, StatusCode::OK, "{at} {told}");
        told
    };
    let summary = read("summary?period=all").await;
    assert_eq!(summary["spendCents"], 2.0, "{summary}");
    assert_eq!(summary["eventCount"], 2, "{summary}");
    assert_eq!(summary["budgetCents"], 0, "{summary}");
    let by_agent = read("by-agent").await;
    assert_eq!(by_agent[0]["agentId"], agent_id.to_string(), "{by_agent}");
    assert_eq!(by_agent[0]["agentName"], agent.name, "{by_agent}");
    assert_eq!(by_agent[0]["agentAppearance"], json!(agent.appearance));
    assert_eq!(by_agent[0]["costCentsExact"], "2.0000000", "{by_agent}");
    for report in ["by-agent", "by-agent-model", "by-provider", "by-project"] {
        let all = read(report).await;
        assert_eq!(all[0]["costCents"], 2.0, "{report} {all}");
        let before = read(&format!("{report}?to=2020-01-01")).await;
        assert_eq!(before, json!([]), "{report}");
    }
    // A day as its end is all of that day.
    sqlx::query("UPDATE cost_events SET occurred_at = '2026-03-31T18:00:00.000Z'")
        .execute(board_state.store.pool())
        .await
        .expect("move the costs");
    for (period, costs) in [
        ("from=2026-03-31&to=2026-03-31", 2.0),
        ("from=2026-03-01&to=2026-03-30", 0.0),
    ] {
        let summary = read(&format!("summary?{period}")).await;
        assert_eq!(summary["spendCents"], costs, "{period} {summary}");
    }

    // Range validation: invalid period/limit fail; all+from fails.
    let (status, _) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-provider?period=week"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/costs/by-provider?period=all&from=2026-01-01"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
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
            "calendar_month_utc",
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
    assert_eq!(resolved["status"], "dismissed");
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

    // W2-26: excludeRoot=true now shares the rollup in the legacy
    // shape. The fixture has only the root, so dropping it leaves
    // an empty rollup (root ID kept, zero counts).
    let (status, rollup) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{company_id}/issues/{issue_id}/cost-summary?excludeRoot=true"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rollup}");
    assert_eq!(rollup["issueId"], issue_id.to_string());
    assert_eq!(rollup["includeDescendants"], true);
    assert_eq!(rollup["issueCount"], 0);
    assert_eq!(rollup["eventCount"], 0);
    assert_eq!(rollup["amountSubCents"], 0);
    assert_eq!(rollup["spendCentsExact"], "0.0000000");
}

#[tokio::test]
async fn reference_sync_hooks_title_comment_and_delete() {
    let (state, store) = setup().await;
    // Member-backed responsible (D11/D12 write gates).
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "refsync-owner@example.com").await;
    let agent_id = seed_agent_for(&store, company.id, "agent-key", &owner.to_string()).await;
    let company_id = company.id;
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

// -- W2-26 cost reports -------------------------------------------------------

async fn seed_board_user(store: &paperclip_db::Store, name: &str, email: &str) -> (Uuid, String) {
    let user = store
        .create_user(name, email, None)
        .await
        .expect("seed user");
    let raw_key = format!("cost-test-key-{email}");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, NULL, 'cost-test', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(user.id.to_string())
    .bind(paperclip_server::auth::sha256_hex(&raw_key))
    .execute(store.pool())
    .await
    .expect("seed board key");
    (user.id, raw_key)
}

async fn seed_membership(store: &paperclip_db::Store, cid: Uuid, user_id: Uuid, role: &str) {
    store
        .ensure_membership(cid, "user", &user_id.to_string(), Some(role))
        .await
        .expect("seed membership");
}

#[allow(clippy::too_many_arguments)]
async fn seed_cost_charge(
    store: &paperclip_db::Store,
    cid: Uuid,
    agent_id: Option<Uuid>,
    issue_id: Option<Uuid>,
    run_id: Option<Uuid>,
    responsible: Option<&str>,
    usage_kind: &str,
    billing_type: &str,
    cost_status: &str,
    provider: &str,
    model: &str,
    amount_sub_cents: i64,
    occurred_at: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO cost_events \
             (id, company_id, agent_id, issue_id, heartbeat_run_id, responsible_user_id, \
              usage_kind, provider, biller, billing_type, cost_status, model, \
              amount_sub_cents, occurred_at, created_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 'test-biller', ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent_id.map(|v| v.to_string()))
    .bind(issue_id.map(|v| v.to_string()))
    .bind(run_id.map(|v| v.to_string()))
    .bind(responsible)
    .bind(usage_kind)
    .bind(provider)
    .bind(billing_type)
    .bind(cost_status)
    .bind(model)
    .bind(amount_sub_cents)
    .bind(occurred_at)
    .bind(occurred_at)
    .execute(store.pool())
    .await
    .expect("seed cost charge");
    id
}

#[allow(clippy::too_many_arguments)]
async fn seed_run_row(
    store: &paperclip_db::Store,
    cid: Uuid,
    agent_id: Uuid,
    issue_id: Option<Uuid>,
    responsible: Option<&str>,
    status: &str,
    pending: i64,
    started_at: Option<&str>,
    finished_at: Option<&str>,
    usage_json: Option<&str>,
    accounted_at: Option<&str>,
    context_snapshot: Option<&str>,
    created_at: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    let scope_kind = if issue_id.is_some() {
        "issue"
    } else {
        "company"
    };
    sqlx::query(
        "INSERT INTO heartbeat_runs \
             (id, company_id, agent_id, scope_kind, issue_id, status, responsible_user_id, \
              started_at, finished_at, usage_json, context_snapshot, \
              cost_accounting_pending, cost_accounted_at, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(cid.to_string())
    .bind(agent_id.to_string())
    .bind(scope_kind)
    .bind(issue_id.map(|v| v.to_string()))
    .bind(status)
    .bind(responsible)
    .bind(started_at)
    .bind(finished_at)
    .bind(usage_json)
    .bind(context_snapshot)
    .bind(pending)
    .bind(accounted_at)
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn seed_tree_issue(
    store: &paperclip_db::Store,
    cid: Uuid,
    parent_id: Option<Uuid>,
    title: &str,
) -> (Uuid, String) {
    let issue = store
        .create_issue(
            cid,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: None,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("seed tree issue");
    let fetched = store.get_issue(issue.id).await.expect("fetch issue");
    (issue.id, fetched.identifier.expect("identifier assigned"))
}

fn cost_ts(value: time::OffsetDateTime) -> String {
    value
        .format(&time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .expect("canonical ts")
}

#[tokio::test]
async fn by_user_counts_zero_former_and_unattributed_users() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let (foreign_agent, foreign_cid) = seed_agent(&store, "FOR", "foreign-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());

    let (human1, _k1) = seed_board_user(&store, "Human One", "human1@example.com").await;
    let (human2, _k2) = seed_board_user(&store, "Human Two", "human2@example.com").await;
    let (former, _k3) = seed_board_user(&store, "Former Person", "former@example.com").await;
    seed_membership(&store, cid, human1, "member").await;
    seed_membership(&store, cid, human2, "member").await;
    seed_membership(&store, cid, former, "member").await;
    sqlx::query(
        "UPDATE company_memberships SET status = 'former' \
         WHERE company_id = ? AND principal_id = ?",
    )
    .bind(cid.to_string())
    .bind(former.to_string())
    .execute(store.pool())
    .await
    .expect("former status");

    let day = "2026-01-10T10:00:00.000Z";
    // human1: agent-kind charge via own run (100) + decision tool
    // charge with its own responsible (10).
    let run1 = seed_run_row(
        &store,
        cid,
        agent_id,
        None,
        Some(&human1.to_string()),
        "succeeded",
        0,
        Some("2026-01-10T09:00:00.000Z"),
        Some("2026-01-10T09:05:00.000Z"),
        None,
        None,
        None,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        Some(run1),
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        100,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        None,
        Some(&human1.to_string()),
        "decision",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        10,
        day,
    )
    .await;
    // former member charged via own run (50).
    let run2 = seed_run_row(
        &store,
        cid,
        agent_id,
        None,
        Some(&former.to_string()),
        "succeeded",
        0,
        Some("2026-01-10T09:00:00.000Z"),
        Some("2026-01-10T09:05:00.000Z"),
        None,
        None,
        None,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        Some(run2),
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        50,
        day,
    )
    .await;
    // Foreign run: run lives in company B, charge in A misses the join.
    let foreign_run = seed_run_row(
        &store,
        foreign_cid,
        foreign_agent,
        None,
        Some(&human1.to_string()),
        "succeeded",
        0,
        Some("2026-01-10T09:00:00.000Z"),
        Some("2026-01-10T09:05:00.000Z"),
        None,
        None,
        None,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        Some(foreign_run),
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        30,
        day,
    )
    .await;
    // Synthetic local-board decision charge (20) -> null group.
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        None,
        Some("local-board"),
        "decision",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        20,
        day,
    )
    .await;

    let (status, report) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{cid}/costs/by-user?period=all"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["activeUserCount"], 2);
    let rows = report["rows"].as_array().expect("rows");
    let by_user = |id: &str| {
        rows.iter()
            .find(|row| row["userId"].as_str() == Some(id))
            .cloned()
    };
    let human1_row = by_user(&human1.to_string()).expect("human1 row");
    assert_eq!(human1_row["userName"], "Human One");
    assert_eq!(human1_row["eventCount"], 2);
    assert_eq!(human1_row["runCount"], 1);
    assert_eq!(
        human1_row["amountSubCents"],
        Value::Null,
        "no raw amount field leak: {human1_row}"
    );
    assert_eq!(human1_row["costCentsExact"], cost_exact_of(110));
    let human2_row = by_user(&human2.to_string()).expect("zero row for human2");
    assert_eq!(human2_row["eventCount"], 0);
    assert_eq!(human2_row["costCentsExact"], "0.0000000");
    let former_row = by_user(&former.to_string()).expect("former row");
    assert_eq!(former_row["userName"], "Former Person");
    assert_eq!(former_row["costCentsExact"], cost_exact_of(50));
    let null_row = rows
        .iter()
        .find(|row| row["userId"] == Value::Null)
        .expect("null group row");
    assert_eq!(null_row["userName"], Value::Null);
    assert_eq!(null_row["eventCount"], 2);
    assert_eq!(null_row["costCentsExact"], cost_exact_of(50));
    let total_sub_cents: i64 = rows
        .iter()
        .map(|row| {
            let exact = row["costCentsExact"].as_str().expect("costCentsExact");
            let cents: f64 = exact.parse().expect("exact parses");
            (cents * 10_000_000.0).round() as i64
        })
        .sum();
    assert_eq!(
        total_sub_cents, 210,
        "exact sum equals seed spend: {rows:?}"
    );
    // Charged order: human1 (110) first, former vs null tie at 50:
    // non-null ID before null.
    let order: Vec<String> = rows
        .iter()
        .map(|row| row["userId"].as_str().unwrap_or("<null>").to_owned())
        .collect();
    assert_eq!(order[0], human1.to_string());
    assert_eq!(order[1], former.to_string());
    assert_eq!(order[2], "<null>");
    assert_eq!(
        order[3],
        human2.to_string(),
        "zero rows append last: {order:?}"
    );
}

fn cost_exact_of(sub_cents: i64) -> String {
    format!("{}.{:07}", sub_cents / 1_000_000, sub_cents % 1_000_000)
}

#[tokio::test]
async fn cost_data_quality_bounds_and_redacts_each_list() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let now = time::OffsetDateTime::now_utc();

    // 26 qualifying events (unknown billing), newest last seeded.
    let mut event_ids = Vec::new();
    for i in 0..26 {
        let occurred = format!("2026-01-{:02}T10:00:00.000Z", i + 1);
        let id = seed_cost_charge(
            &store,
            cid,
            Some(agent_id),
            None,
            None,
            None,
            "agent",
            "unknown",
            "reported",
            "someprov",
            "some-model",
            100,
            &occurred,
        )
        .await;
        event_ids.push(id);
    }
    // One missing-model (unpriced, model unknown) newest of all.
    let missing_model_event = seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        None,
        None,
        "agent",
        "metered_api",
        "unpriced",
        "someprov",
        "unknown",
        0,
        "2026-02-01T10:00:00.000Z",
    )
    .await;
    // Excluded: subscription-included unpriced, and a priced event.
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        None,
        None,
        "agent",
        "subscription_included",
        "unpriced",
        "someprov",
        "some-model",
        0,
        "2026-02-02T10:00:00.000Z",
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        None,
        None,
        None,
        "agent",
        "metered_api",
        "reported",
        "someprov",
        "some-model",
        100,
        "2026-02-03T10:00:00.000Z",
    )
    .await;

    // 26 pending terminal runs with receipt flags.
    let mut run_ids = Vec::new();
    for i in 0..26 {
        let created = format!("2026-01-{:02}T09:00:00.000Z", i + 1);
        let finished = format!("2026-01-{:02}T09:05:00.000Z", i + 1);
        let id = seed_run_row(
            &store,
            cid,
            agent_id,
            None,
            None,
            "succeeded",
            1,
            Some(&created),
            Some(&finished),
            Some("{}"),
            None,
            None,
            &created,
        )
        .await;
        run_ids.push(id);
    }
    // Boundary runs, newest: receipt_unavailable (20m ago), waiting
    // (just now), retryable-by-accounted (newest of all).
    let receipt_run = seed_run_row(
        &store, cid, agent_id, None, None, "succeeded", 1,
        Some(&cost_ts(now - time::Duration::minutes(25))),
        Some(&cost_ts(now - time::Duration::minutes(20))),
        Some(r#"{"accountingReceiptReady":false,"provider":"prov","model":"m1","error":"sk-secret-marker"}"#),
        None, None, &cost_ts(now - time::Duration::minutes(25)),
    )
    .await;
    let waiting_run = seed_run_row(
        &store,
        cid,
        agent_id,
        None,
        None,
        "succeeded",
        1,
        Some(&cost_ts(now - time::Duration::minutes(2))),
        Some(&cost_ts(now - time::Duration::minutes(1))),
        Some(r#"{"accountingReceiptReady":false}"#),
        None,
        None,
        &cost_ts(now - time::Duration::minutes(2)),
    )
    .await;
    let accounted_run = seed_run_row(
        &store,
        cid,
        agent_id,
        None,
        None,
        "failed",
        1,
        Some(&cost_ts(now - time::Duration::seconds(30))),
        Some(&cost_ts(now)),
        Some("{}"),
        Some(&cost_ts(now)),
        None,
        &cost_ts(now - time::Duration::seconds(30)),
    )
    .await;
    // Excluded: active (non-terminal) pending run.
    seed_run_row(
        &store,
        cid,
        agent_id,
        None,
        None,
        "running",
        1,
        Some(&cost_ts(now)),
        None,
        Some("{}"),
        None,
        None,
        &cost_ts(now),
    )
    .await;

    let (status, report) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{cid}/costs/data-quality?period=all"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{report}");
    assert_eq!(report["canRetry"], true);
    assert_eq!(report["hasMoreEvents"], true);
    assert_eq!(report["hasMoreRuns"], true);
    let events = report["events"].as_array().expect("events");
    let runs = report["runs"].as_array().expect("runs");
    assert_eq!(events.len(), 25);
    assert_eq!(runs.len(), 25);
    assert!(
        !report.to_string().contains("sk-secret-marker"),
        "raw secret-shaped error never projected: {report}"
    );
    // Newest event is the missing-model one; reason classification.
    assert_eq!(events[0]["id"], missing_model_event.to_string());
    assert_eq!(events[0]["reason"], "missing_model");
    assert_eq!(events[0]["provider"], "someprov");
    assert_eq!(events[0]["agentId"], agent_id.to_string());
    assert_eq!(events[0]["agentName"], "Worker");
    assert_eq!(events[0]["agentAppearance"]["characterVersion"], "cap-v1");
    assert!(
        events[1..].iter().all(|e| e["reason"] == "unknown_billing"),
        "remaining events unknown_billing: {events:?}"
    );
    // Runs are newest-first: accounted (retryable) leads.
    assert_eq!(runs[0]["id"], accounted_run.to_string());
    assert_eq!(runs[0]["reason"], "retryable");
    assert_eq!(runs[0]["runId"], accounted_run.to_string());
    let waiting = runs
        .iter()
        .find(|r| r["id"] == waiting_run.to_string())
        .expect("waiting run in page");
    assert_eq!(waiting["reason"], "waiting_for_receipt");
    let receipt = runs
        .iter()
        .find(|r| r["id"] == receipt_run.to_string())
        .expect("receipt run in page");
    assert_eq!(receipt["reason"], "receipt_unavailable");
    assert_eq!(receipt["provider"], "prov");
    assert_eq!(receipt["model"], "m1");
}

#[tokio::test]
async fn finance_events_alias_uses_existing_contract() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "FIN", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let (status, created) = send(
        router(board_state.clone()),
        "POST",
        &format!("/api/companies/{cid}/finance-events"),
        None,
        Some(json!({
            "idempotencyKey": "alias-1",
            "agentId": agent_id.to_string(),
            "eventKind": "inference_charge",
            "biller": "openai-billing",
            "amountCents": "1.5000000",
            "occurredAt": "2026-01-15T10:00:00Z",
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    let old = format!("/api/companies/{cid}/finance-events?limit=10");
    let alias = format!("/api/companies/{cid}/costs/finance-events?limit=10");
    let (old_status, old_body) = send(router(board_state.clone()), "GET", &old, None, None).await;
    let (alias_status, alias_body) =
        send(router(board_state.clone()), "GET", &alias, None, None).await;
    assert_eq!(old_status, StatusCode::OK, "{old_body}");
    assert_eq!(alias_status, old_status);
    assert_eq!(alias_body, old_body, "alias mirrors the existing contract");
    assert_eq!(alias_body[0]["amountCentsExact"], "1.5000000");

    for base in [
        format!("/api/companies/{cid}/finance-events"),
        format!("/api/companies/{cid}/costs/finance-events"),
    ] {
        let (status, body) = send(
            router(board_state.clone()),
            "GET",
            &format!("{base}?limit=999"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{base}: {body}");
        assert_eq!(body, json!({ "error": "invalid 'limit' value" }), "{base}");
    }
}

#[tokio::test]
async fn issue_rollup_accepts_ids_and_excludes_only_root() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let (_other_agent, other_cid) = seed_agent(&store, "OTH", "other-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());

    let (root, root_ref) = seed_tree_issue(&store, cid, None, "Root").await;
    let (child, _) = seed_tree_issue(&store, cid, Some(root), "Child").await;
    let (grandchild, _) = seed_tree_issue(&store, cid, Some(child), "Grandchild").await;
    let (sibling, _) = seed_tree_issue(&store, cid, Some(root), "Sibling").await;
    let (hidden_child, _) = seed_tree_issue(&store, cid, Some(root), "Hidden").await;
    let (hidden_kid, _) = seed_tree_issue(&store, cid, Some(hidden_child), "HiddenKid").await;
    sqlx::query("UPDATE issues SET hidden_at = '2026-01-01T00:00:00.000Z' WHERE id = ?")
        .bind(hidden_child.to_string())
        .execute(store.pool())
        .await
        .expect("hide child");

    let day = "2026-01-10T10:00:00.000Z";
    // One run, two charges on the grandchild: run counted once.
    let run = seed_run_row(
        &store,
        cid,
        agent_id,
        Some(grandchild),
        None,
        "succeeded",
        0,
        Some("2026-01-10T09:00:00.000Z"),
        Some("2026-01-10T09:01:00.000Z"),
        None,
        None,
        None,
        day,
    )
    .await;
    for amount in [40_i64, 10] {
        seed_cost_charge(
            &store,
            cid,
            Some(agent_id),
            Some(grandchild),
            Some(run),
            None,
            "agent",
            "metered_api",
            "reported",
            "openai",
            "gpt-test",
            amount,
            day,
        )
        .await;
    }
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        Some(root),
        None,
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        100,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        Some(sibling),
        None,
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        5,
        day,
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        Some(hidden_kid),
        None,
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        999,
        day,
    )
    .await;
    // Other-company charge naming the same root issue: excluded.
    seed_cost_charge(
        &store,
        other_cid,
        Some(agent_id),
        Some(root),
        None,
        None,
        "agent",
        "metered_api",
        "reported",
        "openai",
        "gpt-test",
        700,
        day,
    )
    .await;

    let by_uuid = format!("/api/issues/{root}/cost-summary");
    let by_ref = format!("/api/issues/{}/cost-summary", root_ref.to_lowercase());
    let (status, by_uuid_body) =
        send(router(board_state.clone()), "GET", &by_uuid, None, None).await;
    assert_eq!(status, StatusCode::OK, "{by_uuid_body}");
    let (status, by_ref_body) = send(router(board_state.clone()), "GET", &by_ref, None, None).await;
    assert_eq!(status, StatusCode::OK, "{by_ref_body}");
    assert_eq!(by_ref_body, by_uuid_body, "identifier and UUID agree");
    assert_eq!(by_uuid_body["issueId"], root.to_string());
    assert_eq!(by_uuid_body["includeDescendants"], true);
    assert_eq!(
        by_uuid_body["issueCount"], 4,
        "root+child+grandchild+sibling: {by_uuid_body}"
    );
    assert_eq!(by_uuid_body["eventCount"], 4);
    assert_eq!(by_uuid_body["runCount"], 1, "shared run counted once");
    assert_eq!(by_uuid_body["runtimeMs"], 60_000);
    assert_eq!(by_uuid_body["costCentsExact"], cost_exact_of(155));
    assert_eq!(by_uuid_body["costCents"], 0.0000155);

    let (status, excluded) = send(
        router(board_state.clone()),
        "GET",
        &format!("{by_uuid}?excludeRoot=1"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{excluded}");
    assert_eq!(excluded["issueCount"], 3, "root dropped alone");
    assert_eq!(excluded["eventCount"], 3);
    assert_eq!(excluded["costCentsExact"], cost_exact_of(55));
    assert_eq!(excluded["runCount"], 1);
}

#[tokio::test]
async fn issue_rollup_respects_another_persons_private_branch() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let auth_state = AppState::new(store.clone(), config());
    let (owner, owner_key) = seed_board_user(&store, "Owner", "owner@example.com").await;
    let (other, other_key) = seed_board_user(&store, "Other", "other@example.com").await;
    seed_membership(&store, cid, owner, "member").await;
    seed_membership(&store, cid, other, "member").await;

    let (root, _) = seed_tree_issue(&store, cid, None, "Root").await;
    let (private_child, _) = seed_tree_issue(&store, cid, Some(root), "PrivateChild").await;
    let (grandchild, _) = seed_tree_issue(&store, cid, Some(private_child), "Grandchild").await;
    sqlx::query(
        "UPDATE issues SET visibility = 'private', created_by_user_id = ?, \
         assignee_user_id = ? WHERE id = ?",
    )
    .bind(owner.to_string())
    .bind(owner.to_string())
    .bind(private_child.to_string())
    .execute(store.pool())
    .await
    .expect("privatize child");

    let day = "2026-01-10T10:00:00.000Z";
    for (issue, amount) in [(root, 100_i64), (grandchild, 50)] {
        seed_cost_charge(
            &store,
            cid,
            Some(agent_id),
            Some(issue),
            None,
            None,
            "agent",
            "metered_api",
            "reported",
            "openai",
            "gpt-test",
            amount,
            day,
        )
        .await;
    }
    let uri = format!("/api/issues/{root}/cost-summary");
    let (status, owner_body) = send(
        router(auth_state.clone()),
        "GET",
        &uri,
        Some(&owner_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{owner_body}");
    assert_eq!(owner_body["issueCount"], 3);
    assert_eq!(owner_body["costCentsExact"], cost_exact_of(150));

    let (status, other_body) = send(
        router(auth_state.clone()),
        "GET",
        &uri,
        Some(&other_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{other_body}");
    assert_eq!(other_body["issueCount"], 1, "private branch pruned");
    assert_eq!(other_body["costCentsExact"], cost_exact_of(100));
    assert_eq!(other_body["eventCount"], 1);
}

#[tokio::test]
async fn cost_reports_refuse_bad_inputs_and_callers() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (_agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let (_foreign_agent, foreign_cid) = seed_agent(&store, "FOR", "foreign-key").await;
    let auth_state = AppState::new(store.clone(), config());
    let board_state = AppState::new(store.clone(), board_setup_config());
    let (root, _) = seed_tree_issue(&store, cid, None, "Root").await;

    let (viewer, viewer_key) = seed_board_user(&store, "Viewer", "viewer@example.com").await;
    let (member, member_key) = seed_board_user(&store, "Member", "member@example.com").await;
    let (foreign_board, foreign_board_key) =
        seed_board_user(&store, "Foreign", "foreignb@example.com").await;
    seed_membership(&store, cid, viewer, "viewer").await;
    seed_membership(&store, cid, member, "member").await;
    seed_membership(&store, foreign_cid, foreign_board, "member").await;

    let by_user = format!("/api/companies/{cid}/costs/by-user");
    let data_quality = format!("/api/companies/{cid}/costs/data-quality");
    let finance_alias = format!("/api/companies/{cid}/costs/finance-events");
    let issue_route = format!("/api/issues/{root}/cost-summary");
    let all_reads = [&by_user, &data_quality, &finance_alias, &issue_route];

    // Nobody signed in (authenticated router, no credential): 401.
    for uri in &all_reads {
        let (status, body) = send(router(auth_state.clone()), "GET", uri, None, None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}: {body}");
        assert_eq!(body, json!({ "error": "authentication required" }), "{uri}");
    }
    // Agents of either company: 403 board access required, even
    // before lookup (missing company id still 403 for agents).
    for key in ["agent-key", "foreign-key"] {
        for uri in &all_reads {
            let (status, body) =
                send(router(auth_state.clone()), "GET", uri, Some(key), None).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{key} {uri}: {body}");
            assert_eq!(body, json!({ "error": "board access required" }), "{uri}");
        }
        let missing = Uuid::new_v4();
        let (status, _) = send(
            router(auth_state.clone()),
            "GET",
            &format!("/api/companies/{missing}/costs/by-user"),
            Some(key),
            None,
        )
        .await;
        assert_eq!(
            status,
            StatusCode::FORBIDDEN,
            "{key} missing-company by-user"
        );
    }
    // Foreign board: company routes 404 resource not found, issue
    // route 404 issue not found. Finance alias keeps the existing
    // handler's concealed 404 (require_company).
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &by_user,
        Some(&foreign_board_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &data_quality,
        Some(&foreign_board_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &finance_alias,
        Some(&foreign_board_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &issue_route,
        Some(&foreign_board_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "issue not found" }));

    // Viewer: reports 200 (canRetry false), finance alias shares
    // the existing handler (200 on GET), issue route 200.
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &data_quality,
        Some(&viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canRetry"], false);
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &by_user,
        Some(&viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &finance_alias,
        Some(&viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "viewer finance alias: {body}");
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &issue_route,
        Some(&viewer_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Member: canRetry true.
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &data_quality,
        Some(&member_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["canRetry"], true);

    // Bad inputs (local board): exact 400 texts; authorize-first
    // means foreign board + bad period still answers 404.
    for (uri, expected) in [
        (format!("{by_user}?period=week"), "invalid 'period'"),
        (format!("{by_user}?from=garbage"), "invalid 'from' date"),
        (
            format!("{by_user}?period=all&from=2026-01-01"),
            "all-time period cannot have date bounds",
        ),
        (
            format!("{by_user}?from=2026-01-03&to=2026-01-02"),
            "from must not be after to",
        ),
        (format!("{data_quality}?to=nope"), "invalid 'to' date"),
    ] {
        let (status, body) = send(router(board_state.clone()), "GET", &uri, None, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}: {body}");
        assert_eq!(body, json!({ "error": expected }), "{uri}");
    }
    let (status, body) = send(
        router(auth_state.clone()),
        "GET",
        &format!("{by_user}?period=week"),
        Some(&foreign_board_key),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
    // Missing company for a board user: concealed 404.
    let missing = Uuid::new_v4();
    let (status, body) = send(
        router(board_state.clone()),
        "GET",
        &format!("/api/companies/{missing}/costs/by-user"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
    // Malformed company id: 404 resource not found.
    let (status, body) = send(
        router(board_state.clone()),
        "GET",
        "/api/companies/nope/costs/by-user",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body, json!({ "error": "resource not found" }));
}

#[tokio::test]
async fn cost_reads_repeat_without_writes() {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let (agent_id, cid) = seed_agent(&store, "PAP", "agent-key").await;
    let board_state = AppState::new(store.clone(), board_setup_config());
    let (root, _) = seed_tree_issue(&store, cid, None, "Root").await;
    let run = seed_run_row(
        &store,
        cid,
        agent_id,
        Some(root),
        None,
        "succeeded",
        0,
        Some("2026-01-10T09:00:00.000Z"),
        Some("2026-01-10T09:02:00.000Z"),
        None,
        Some("2026-01-10T09:03:00.000Z"),
        None,
        "2026-01-10T09:00:00.000Z",
    )
    .await;
    seed_cost_charge(
        &store,
        cid,
        Some(agent_id),
        Some(root),
        Some(run),
        None,
        "agent",
        "unknown",
        "unpriced",
        "openai",
        "gpt-test",
        25,
        "2026-01-10T10:00:00.000Z",
    )
    .await;

    async fn snapshot(store: &paperclip_db::Store, run: Uuid) -> (i64, i64, Option<String>) {
        use sqlx::Row as _;
        let counts = sqlx::query(
            "SELECT (SELECT COUNT(*) FROM cost_events) AS events, \
             (SELECT COUNT(*) FROM finance_events) AS finance",
        )
        .fetch_one(store.pool())
        .await
        .expect("counts");
        let row = sqlx::query(
            "SELECT cost_accounting_pending, cost_accounted_at \
             FROM heartbeat_runs WHERE id = ?",
        )
        .bind(run.to_string())
        .fetch_one(store.pool())
        .await
        .expect("run row");
        (
            row.get::<i64, _>("cost_accounting_pending"),
            counts.get::<i64, _>("events"),
            row.get::<Option<String>, _>("cost_accounted_at"),
        )
    }
    let before = snapshot(&store, run).await;

    let uris = [
        format!("/api/companies/{cid}/costs/by-user?period=all"),
        format!("/api/companies/{cid}/costs/data-quality?period=all"),
        format!("/api/companies/{cid}/costs/finance-events?period=all"),
        format!("/api/issues/{root}/cost-summary"),
        format!("/api/companies/{cid}/issues/{root}/cost-summary"),
        format!("/api/companies/{cid}/issues/{root}/cost-summary?excludeRoot=true"),
    ];
    let mut first: Vec<Value> = Vec::new();
    for round in 0..2 {
        let mut bodies = Vec::new();
        for uri in &uris {
            let (status, body) = send(router(board_state.clone()), "GET", uri, None, None).await;
            assert_eq!(status, StatusCode::OK, "{uri}: {body}");
            bodies.push(body);
        }
        if round == 0 {
            first = bodies;
        } else {
            assert_eq!(bodies, first, "repeated reads return identical JSON");
        }
    }
    let after = snapshot(&store, run).await;
    assert_eq!(before, after, "reads change no rows or accounting flags");
}

#[tokio::test]
async fn issue_read_conversation_clause_list_get_recent() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "owner@example.com").await;
    let other = seed_member(&store, company.id, "other@example.com").await;
    let agent_a = seed_agent_for(&store, company.id, "agent-a", &owner.to_string()).await;
    let _agent_b = seed_agent_for(&store, company.id, "agent-b", &other.to_string()).await;
    let (id, created) = create_issue_via_api(state.clone(), "agent-a", company.id, agent_a).await;
    let identifier = created["identifier"]
        .as_str()
        .expect("identifier")
        .to_owned();
    let (status, comment) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("agent-a"),
        Some(json!({ "body": "hello conversation" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    let comment_id = comment["id"].as_str().expect("comment id").to_owned();
    mark_conversation(&store, &id, agent_a, &owner.to_string()).await;
    session_token(&store, owner, "session-owner").await;
    session_token(&store, other, "session-other").await;

    // Owner board reads the transcript on every surface.
    let (status, body) = send_session(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments"),
        "session-owner",
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send_session(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{identifier}/recent-comments"),
        "session-owner",
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Non-owner board (active member) is concealed everywhere.
    for uri in [
        format!("/api/issues/{id}/comments"),
        format!("/api/issues/{id}/comments/{comment_id}"),
        format!("/api/issues/{identifier}/recent-comments"),
    ] {
        let (status, body) =
            send_session(router(state.clone()), "GET", &uri, "session-other").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
    }

    // The conversation agent acting for the owner reads; a
    // same-company colleague agent does not.
    let (status, body) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments"),
        Some("agent-a"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments"),
        Some("agent-b"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn issue_read_left_responsible_denied_unknown_person_allowed() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "owner2@example.com").await;
    let left = seed_member(&store, company.id, "left@example.com").await;
    sqlx::query(
        "UPDATE company_memberships SET status = 'former' \
         WHERE company_id = ? AND principal_id = ?",
    )
    .bind(company.id.to_string())
    .bind(left.to_string())
    .execute(store.pool())
    .await
    .expect("mark left");
    let agent_ok = seed_agent_for(&store, company.id, "agent-ok", &owner.to_string()).await;
    let _agent_left = seed_agent_for(&store, company.id, "agent-left", &left.to_string()).await;
    let _agent_unknown = seed_agent_for(&store, company.id, "agent-unk", "unknown").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-ok", company.id, agent_ok).await;
    let (status, comment) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("agent-ok"),
        Some(json!({ "body": "hello" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");

    // Responsible person left the company: the agent-key
    // extractor's delegation check answers 403 before the
    // handler gate (the D10 intersection deny covers direct
    // actor callers the extractor does not reach).
    let (status, body) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments"),
        Some("agent-left"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"], "Responsible user is unavailable for this company",
        "{body}"
    );

    // D1: `"unknown"` responsible is no person; the agent
    // base stands and the plain-issue read succeeds.
    let (status, body) = send(
        router(state.clone()),
        "GET",
        &format!("/api/issues/{id}/comments"),
        Some("agent-unk"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

async fn send_session_json(
    router: axum::Router,
    method: &str,
    uri: &str,
    token: &str,
    body: Value,
) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("cookie", format!("pc_session={token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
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

#[tokio::test]
async fn comment_spoof_422_with_audit_and_board_ignored() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "spoof-owner@example.com").await;
    let agent_a = seed_agent_for(&store, company.id, "agent-a", &owner.to_string()).await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-a", company.id, agent_a).await;

    // Agent body attribution is a spoof: coded 422, no row,
    // one audit entry (run-identity D11).
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("agent-a"),
        Some(json!({ "body": "hi", "onBehalfOfUserId": "someone-else" })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["code"], "issue_write_attribution_spoof_rejected");
    assert_eq!(
        body["details"]["code"],
        "issue_write_attribution_spoof_rejected"
    );
    let stored = store
        .list_comments(Uuid::parse_str(&id).expect("issue id"))
        .await
        .expect("list comments");
    assert!(stored.is_empty(), "{stored:?}");
    let audit_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM activity_log \
         WHERE action = 'issue.attribution_spoof_rejected'",
    )
    .fetch_one(store.pool())
    .await
    .expect("audit count");
    assert_eq!(audit_count, 1);
    let details: String = sqlx::query_scalar(
        "SELECT details FROM activity_log \
         WHERE action = 'issue.attribution_spoof_rejected'",
    )
    .fetch_one(store.pool())
    .await
    .expect("audit details");
    assert!(details.contains("issue.comment.create"), "{details}");
    assert!(details.contains("someone-else"), "{details}");

    // Board bodies ignore the field (agent-only check).
    session_token(&store, owner, "session-owner").await;
    let (status, body) = send_session_json(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        "session-owner",
        json!({ "body": "board hi", "onBehalfOfUserId": "someone-else" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn comment_create_on_anothers_conversation_is_concealed() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "conv-owner@example.com").await;
    let other = seed_member(&store, company.id, "conv-other@example.com").await;
    let agent_a = seed_agent_for(&store, company.id, "agent-a", &owner.to_string()).await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-a", company.id, agent_a).await;
    mark_conversation(&store, &id, agent_a, &owner.to_string()).await;
    session_token(&store, owner, "session-owner").await;
    session_token(&store, other, "session-other").await;

    // Non-owner board: the chat answers as a missing task (W2-17 D74).
    let (status, body) = send_session_json(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        "session-other",
        json!({ "body": "intruder" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "resource not found");

    // Owner board posts.
    let (status, body) = send_session_json(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        "session-owner",
        json!({ "body": "owner reply" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
}

#[tokio::test]
async fn comment_delete_gate_before_author_and_board_arm_frozen() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "del-owner@example.com").await;
    let other = seed_member(&store, company.id, "del-other@example.com").await;
    let agent_a = seed_agent_for(&store, company.id, "agent-a", &owner.to_string()).await;
    let _agent_b = seed_agent_for(&store, company.id, "agent-b", &other.to_string()).await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-a", company.id, agent_a).await;
    let mut comment_ids = Vec::new();
    for text in ["first", "second"] {
        let (status, comment) = send(
            router(state.clone()),
            "POST",
            &format!("/api/issues/{id}/comments"),
            Some("agent-a"),
            Some(json!({ "body": text })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{comment}");
        comment_ids.push(comment["id"].as_str().expect("comment id").to_owned());
    }
    session_token(&store, other, "session-other").await;

    // Plain issue, non-author agent: gate passes, author
    // test denies 403.
    let (status, body) = send(
        router(state.clone()),
        "DELETE",
        &format!("/api/issues/{id}/comments/{}", comment_ids[0]),
        Some("agent-b"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(
        body["error"],
        "only the comment author or board may delete this comment"
    );

    // Frozen board arm: any board deletes any author's
    // comment on a plain issue.
    let (status, _) = send_session(
        router(state.clone()),
        "DELETE",
        &format!("/api/issues/{id}/comments/{}", comment_ids[0]),
        "session-other",
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Conversation issue: the D12 gate denies before the
    // author test (404 concealment, oracle closed).
    mark_conversation(&store, &id, agent_a, &owner.to_string()).await;
    let (status, body) = send(
        router(state.clone()),
        "DELETE",
        &format!("/api/issues/{id}/comments/{}", comment_ids[1]),
        Some("agent-b"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

#[tokio::test]
async fn comment_create_unknown_responsible_allowed_cross_company_404() {
    let (state, store) = setup().await;
    let company = store.create_company("PAP", "PAP").await.expect("company");
    let owner = seed_member(&store, company.id, "unk-owner@example.com").await;
    let agent_ok = seed_agent_for(&store, company.id, "agent-ok", &owner.to_string()).await;
    let _agent_unk = seed_agent_for(&store, company.id, "agent-unk", "unknown").await;
    let (_foreign_agent, _foreign_company) = seed_agent(&store, "FOR", "foreign-key").await;
    let (id, _) = create_issue_via_api(state.clone(), "agent-ok", company.id, agent_ok).await;

    // D1: `"unknown"` responsible is no person; the agent
    // write bases stand.
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("agent-unk"),
        Some(json!({ "body": "hello from no-person agent" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Cross-company create conceals as 404 at load_issue.
    let (status, body) = send(
        router(state.clone()),
        "POST",
        &format!("/api/issues/{id}/comments"),
        Some("foreign-key"),
        Some(json!({ "body": "cross company" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}
