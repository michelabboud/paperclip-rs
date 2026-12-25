//! Phase 13 T3 route tests (contract
//! `docs/plans/2026-12-09-phase13-contract.md`): diagnostics,
//! activity reads, recent-comments, presence, verdicts.
//!
//! Oneshot against an in-memory store the test itself creates;
//! no ports bound. Board via the `local_trusted` loopback-peer
//! seam, agents via Bearer keys (authenticated config).

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use paperclip_db::{NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority, new_id, now};
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::{AppState, routes_issues, routes_mcp4};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "test-signing-secret-0123456789";

fn auth_config() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    Config::from_getter(|k| vars.get(k).cloned()).expect("test config")
}

fn board_config() -> Config {
    // local_trusted: loopback peer with no key is implicit board.
    Config::from_getter(|_| None).expect("local_trusted config")
}

fn router(state: AppState) -> axum::Router {
    routes_issues::routes()
        .merge(routes_mcp4::routes())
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
    request
        .extensions_mut()
        .insert(axum::extract::ConnectInfo(SocketAddr::new(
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

fn stamp(at: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    at.to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("canonical stamp")
}

struct Seed {
    store: Store,
    board: axum::Router,
    auth: axum::Router,
    company_a: Uuid,
    agent_a: Uuid,
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str, key: &str) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    store
        .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
        .await
        .expect("agent key");
    agent.id
}

async fn make_issue(store: &Store, company_id: Uuid, title: &str, assignee: Option<Uuid>) -> Uuid {
    make_issue_with_parent(store, company_id, title, assignee, None).await
}

async fn make_issue_with_parent(
    store: &Store,
    company_id: Uuid,
    title: &str,
    assignee: Option<Uuid>,
    parent_id: Option<Uuid>,
) -> Uuid {
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: assignee,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

async fn set_status(store: &Store, issue_id: Uuid, status: &str) {
    sqlx::query("UPDATE issues SET status = ? WHERE id = ?")
        .bind(status)
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("set status");
}

async fn seed_relation(store: &Store, company_id: Uuid, blocker: Uuid, target: Uuid) {
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, \
         created_at, updated_at) VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(company_id.to_string())
    .bind(blocker.to_string())
    .bind(target.to_string())
    .bind(stamp(now()))
    .bind(stamp(now()))
    .execute(store.pool())
    .await
    .expect("seed relation");
}

#[allow(clippy::too_many_arguments)]
async fn seed_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    issue_id: Option<Uuid>,
    status: &str,
    created_at: &str,
    wakeup_request_id: Option<Uuid>,
    usage_json: Option<&Value>,
) -> Uuid {
    let id = new_id();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         wakeup_request_id, usage_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(if issue_id.is_some() {
        "issue"
    } else {
        "company"
    })
    .bind(issue_id.map(|u| u.to_string()))
    .bind(status)
    .bind(wakeup_request_id.map(|u| u.to_string()))
    .bind(usage_json.map(Value::to_string))
    .bind(created_at)
    .bind(created_at)
    .execute(store.pool())
    .await
    .expect("seed run");
    id
}

async fn seed_wakeup(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    status: &str,
    requested_at: &str,
) -> Uuid {
    let id = new_id();
    sqlx::query(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, status, \
         requested_at, created_at, updated_at) VALUES (?, ?, ?, 'assignment', ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(status)
    .bind(requested_at)
    .bind(requested_at)
    .bind(requested_at)
    .execute(store.pool())
    .await
    .expect("seed wakeup");
    id
}

async fn setup() -> Seed {
    let store = Store::connect_memory().await.expect("memory store");
    let company_a = store
        .create_company("Alpha", "ALA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "BET")
        .await
        .expect("company b");
    let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
    let _agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
    let board = router(AppState::new(store.clone(), board_config()));
    let auth = router(AppState::new(store.clone(), auth_config()));
    Seed {
        store,
        board,
        auth,
        company_a: company_a.id,
        agent_a,
    }
}

#[tokio::test]
async fn blocker_diagnostics_order_readiness_and_flags() {
    let seed = setup().await;
    let target = make_issue(&seed.store, seed.company_a, "Target", None).await;
    set_status(&seed.store, target, "blocked").await;
    let bravo = make_issue(&seed.store, seed.company_a, "Bravo", None).await;
    let alpha = make_issue(&seed.store, seed.company_a, "Alpha", None).await;
    set_status(&seed.store, alpha, "done").await;
    let charlie = make_issue(&seed.store, seed.company_a, "Charlie", None).await;
    set_status(&seed.store, charlie, "cancelled").await;
    for blocker in [bravo, alpha, charlie] {
        seed_relation(&seed.store, seed.company_a, blocker, target).await;
    }
    let uri = format!("/api/issues/{target}/diagnostics/blockers");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let blockers = body["blockers"].as_array().expect("blockers");
    let titles: Vec<&str> = blockers
        .iter()
        .map(|b| b["title"].as_str().expect("title"))
        .collect();
    assert_eq!(titles, ["Alpha", "Bravo", "Charlie"]);
    assert_eq!(body["truncated"], json!(false));
    assert_eq!(body["omittedUnauthorizedBlockerCount"], json!(0));
    // Readiness complete: unresolved = not-done (Bravo + Charlie).
    assert_eq!(body["readiness"]["unresolvedBlockerCount"], json!(2));
    assert_eq!(body["readiness"]["allBlockersDone"], json!(false));
    let alpha_node = &blockers[0];
    assert_eq!(alpha_node["isUnresolved"], json!(false));
    assert_eq!(alpha_node["isDependencyReady"], json!(true));
    assert_eq!(alpha_node["flags"], json!(["done_but_blocking"]));
    assert_eq!(blockers[2]["flags"], json!(["cancelled_blocker_in_set"]));
    let diagnosis = body["diagnosis"].as_str().expect("diagnosis");
    assert!(diagnosis.contains("is blocked by"), "{diagnosis}");

    // Cross-company agent: 404 (no oracle). Anon: 401.
    let (status, _) = send(seed.auth.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(seed.auth.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn blocker_diagnostics_truncation_nulls_readiness() {
    let seed = setup().await;
    let target = make_issue(&seed.store, seed.company_a, "Target", None).await;
    for _ in 0..101 {
        let blocker = make_issue(&seed.store, seed.company_a, "B", None).await;
        seed_relation(&seed.store, seed.company_a, blocker, target).await;
    }
    let uri = format!("/api/issues/{target}/diagnostics/blockers");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["blockers"].as_array().expect("len").len(), 100);
    assert_eq!(body["truncated"], json!(true));
    assert_eq!(body["readiness"], Value::Null);
    assert_eq!(body["omittedUnauthorizedBlockerCount"], Value::Null);
}

#[tokio::test]
async fn wake_diagnostics_merge_window_and_internal_ids() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Woken", Some(seed.agent_a)).await;
    let recent = stamp(now() - time::Duration::hours(2));
    let wake_recent = seed_wakeup(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        "completed",
        &recent,
    )
    .await;
    seed_run(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        Some(issue),
        "completed",
        &recent,
        Some(wake_recent),
        None,
    )
    .await;
    let old = stamp(now() - time::Duration::days(15));
    let wake_old = seed_wakeup(&seed.store, seed.company_a, seed.agent_a, "completed", &old).await;
    seed_run(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        Some(issue),
        "completed",
        &old,
        Some(wake_old),
        None,
    )
    .await;
    let uri = format!("/api/issues/{issue}/diagnostics/wakes");
    // Board (local implicit): internal ids present, 14d window.
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = body["events"].as_array().expect("events");
    assert_eq!(events.len(), 1, "{body}");
    assert_eq!(events[0]["kind"], json!("wake_request"));
    assert_eq!(events[0]["agentId"], json!(seed.agent_a.to_string()));
    assert_eq!(events[0]["status"], json!("completed"));
    assert_eq!(body["caps"]["lookbackDays"], json!(14));
    assert!(
        body["diagnosis"]
            .as_str()
            .expect("diagnosis")
            .contains("completed"),
        "{body}"
    );
    // Agent (same company): internal ids suppressed.
    let (status, body) = send(seed.auth.clone(), "GET", &uri, Some("key-a"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let events = body["events"].as_array().expect("events");
    assert_eq!(events[0]["agentId"], Value::Null);
    assert_eq!(events[0]["runId"], Value::Null);
    // An unscoped key for a non-admin member gets the same redacted diagnostics.
    let user = seed
        .store
        .create_user("Ada", "ada@example.com", None)
        .await
        .unwrap();
    seed.store
        .ensure_membership(
            seed.company_a,
            "user",
            &user.id.to_string(),
            Some("operator"),
        )
        .await
        .unwrap();
    let raw_key = "diagnostics-key";
    seed.store
        .create_board_key(
            user.id,
            None,
            "diagnostics",
            &sha256_hex(raw_key),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let (status, body) = send(seed.auth.clone(), "GET", &uri, Some(raw_key), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["events"][0]["agentId"], Value::Null, "{body}");
    assert_eq!(body["events"][0]["runId"], Value::Null, "{body}");
    // Cross-company agent: 404.
    let (status, _) = send(seed.auth.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn subtree_diagnostics_nodes_edges_and_diagnosis() {
    let seed = setup().await;
    let root = make_issue(&seed.store, seed.company_a, "Root", None).await;
    let child = make_issue_with_parent(
        &seed.store,
        seed.company_a,
        "Child",
        Some(seed.agent_a),
        Some(root),
    )
    .await;
    set_status(&seed.store, child, "blocked").await;
    let grandchild =
        make_issue_with_parent(&seed.store, seed.company_a, "Grandchild", None, Some(child)).await;
    let blocker = make_issue(&seed.store, seed.company_a, "Blocker", None).await;
    seed_relation(&seed.store, seed.company_a, blocker, child).await;

    let uri = format!("/api/issues/{root}/diagnostics/subtree");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["nodeCount"], json!(2));
    let nodes = body["nodes"].as_array().expect("nodes");
    assert_eq!(nodes[0]["depth"], json!(1));
    assert_eq!(nodes[1]["depth"], json!(2));
    // Child diagnosis names its blocker; subtree diagnosis points at child.
    assert_eq!(nodes[0]["blockers"].as_array().expect("len").len(), 1);
    let diagnosis = body["diagnosis"].as_str().expect("diagnosis");
    assert!(diagnosis.contains("subtree stall point"), "{diagnosis}");
    let edges = body["edges"].as_array().expect("edges");
    let kinds: Vec<&str> = edges
        .iter()
        .map(|e| e["kind"].as_str().expect("kind"))
        .collect();
    assert!(kinds.contains(&"parent"), "{kinds:?}");
    assert!(kinds.contains(&"blocks"), "{kinds:?}");
    let _ = grandchild;
}

async fn log_issue_activity(
    seed: &Seed,
    issue: Uuid,
    action: &str,
    details: Value,
    stamp_text: &str,
) -> String {
    let id = new_id();
    sqlx::query(
        "INSERT INTO activity_log (id, company_id, actor_type, actor_id, action, entity_type, \
         entity_id, agent_id, run_id, details, created_at) \
         VALUES (?, ?, 'agent', ?, ?, 'issue', ?, ?, NULL, ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(action)
    .bind(issue.to_string())
    .bind(seed.agent_a.to_string())
    .bind(details.to_string())
    .bind(stamp_text)
    .execute(seed.store.pool())
    .await
    .expect("seed activity");
    id.to_string()
}

#[tokio::test]
async fn activity_views_actor_names_and_comment_inputs_dedupe() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Tracked", None).await;
    let comment_id = new_id();
    let t0 = stamp(now() - time::Duration::hours(3));
    let t1 = stamp(now() - time::Duration::hours(2));
    let earliest = log_issue_activity(
        &seed,
        issue,
        "issue.comment_added",
        json!({ "commentId": comment_id.to_string() }),
        &t0,
    )
    .await;
    // Later duplicate for the same (commentId, action) must lose.
    log_issue_activity(
        &seed,
        issue,
        "issue.comment_added",
        json!({ "commentId": comment_id.to_string() }),
        &t1,
    )
    .await;
    log_issue_activity(&seed, issue, "issue.created", json!({}), &t1).await;

    // Default + recent views carry actorName.
    let uri = format!("/api/issues/{issue}/activity");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("rows");
    assert_eq!(rows.len(), 3, "{body}");
    assert!(
        rows.iter()
            .all(|r| r["actorName"].as_str() == Some("Worker")),
        "{body}"
    );
    let (status, body) = send(
        seed.board.clone(),
        "GET",
        &format!("{uri}?view=recent"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("rows").len(), 3);

    // comment-inputs: earliest per (commentId, action) only.
    let uri = format!("/api/issues/{issue}/activity?view=comment-inputs&commentIds={comment_id}");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], json!(earliest));
    // Absent commentIds -> [] (upstream parity).
    let uri = format!("/api/issues/{issue}/activity?view=comment-inputs");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));
    // Bad uuid -> 400.
    let uri = format!("/api/issues/{issue}/activity?view=comment-inputs&commentIds=nope");
    let (status, _) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // >100 ids -> 400.
    let many: Vec<String> = (0..101).map(|_| new_id().to_string()).collect();
    let uri = format!(
        "/api/issues/{issue}/activity?view=comment-inputs&commentIds={}",
        many.join(",")
    );
    let (status, _) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    // Cross-company: 404.
    let uri = format!("/api/issues/{issue}/activity");
    let (status, _) = send(seed.auth.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn runs_recent_selected_and_validation() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Runny", Some(seed.agent_a)).await;
    let mut run_ids = Vec::new();
    for hours in [3, 2, 1] {
        let at = stamp(now() - time::Duration::hours(hours));
        let run_id = seed_run(
            &seed.store,
            seed.company_a,
            seed.agent_a,
            Some(issue),
            "completed",
            &at,
            None,
            None,
        )
        .await;
        run_ids.push(run_id);
    }
    let uri = format!("/api/issues/{issue}/runs");
    let (status, body) = send(
        seed.board.clone(),
        "GET",
        &format!("{uri}?view=recent"),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body.as_array().expect("rows").len(), 2, "{body}");
    assert_eq!(body[0]["id"], json!(run_ids[2].to_string()));

    let uri = format!("/api/issues/{issue}/runs?runIds={}", run_ids[0]);
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], json!(run_ids[0].to_string()));

    let uri = format!("/api/issues/{issue}/runs?runIds=bad");
    let (status, _) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let uri = format!("/api/issues/{issue}/runs?runIds=");
    let (status, _) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn context_usage_null_without_assignee_and_mapped_with_run() {
    let seed = setup().await;
    let unassigned = make_issue(&seed.store, seed.company_a, "NoAssignee", None).await;
    let uri = format!("/api/issues/{unassigned}/context-usage");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, Value::Null);

    let assigned = make_issue(&seed.store, seed.company_a, "Assigned", Some(seed.agent_a)).await;
    let usage = json!({
        "context": { "usedTokens": 10, "windowTokens": 100 },
        "total": { "inputTokens": 5, "outputTokens": 2, "cacheReadTokens": 1, "providerCostUsd": 0.5 },
    });
    seed_run(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        Some(assigned),
        "completed",
        &stamp(now() - time::Duration::minutes(30)),
        None,
        Some(&usage),
    )
    .await;
    let uri = format!("/api/issues/{assigned}/context-usage");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["usedTokens"], json!(10.0), "{body}");
    assert_eq!(body["windowTokens"], json!(100.0));
    assert_eq!(body["totals"]["inputTokens"], json!(5.0));
    assert_eq!(body["costUsd"], json!(0.5));
    // process adapter cannot compact (upstream support rule).
    assert_eq!(body["compaction"]["status"], json!("unavailable"));
    assert_eq!(body["compaction"]["reasonCode"], json!("unsupported"));
}

#[tokio::test]
async fn issues_for_run_oracle_closure() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Linked", None).await;
    let run_id = seed_run(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        Some(issue),
        "running",
        &stamp(now()),
        None,
        None,
    )
    .await;
    let company_run = seed_run(
        &seed.store,
        seed.company_a,
        seed.agent_a,
        None,
        "running",
        &stamp(now()),
        None,
        None,
    )
    .await;
    let uri = format!("/api/heartbeat-runs/{run_id}/issues");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("rows");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["id"], json!(issue.to_string()));
    // Missing run, cross-company agent, and issue-less run all
    // answer the same 200 [].
    let (status, body) = send(
        seed.board.clone(),
        "GET",
        &format!("/api/heartbeat-runs/{}/issues", new_id()),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));
    let (status, body) = send(seed.auth.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));
    let uri = format!("/api/heartbeat-runs/{company_run}/issues");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!([]));
    // Anon: 401 (authenticated router).
    let uri = format!("/api/heartbeat-runs/{run_id}/issues");
    let (status, _) = send(seed.auth.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn recent_comments_dedupe_latest_and_has_more() {
    let seed = setup().await;
    // No description -> first-human branch included.
    let issue = make_issue(&seed.store, seed.company_a, "Chatty", None).await;
    let base = now() - time::Duration::hours(2);
    let mut ids: Vec<Uuid> = Vec::new();
    // c0 human oldest, then five agent comments.
    let c0 = seed
        .store
        .create_comment(
            seed.company_a,
            issue,
            None,
            Some("user-1"),
            None,
            "first human",
            None,
            None,
        )
        .await
        .expect("human comment");
    ids.push(c0);
    for index in 1..6 {
        let id = seed
            .store
            .create_comment(
                seed.company_a,
                issue,
                Some(seed.agent_a),
                None,
                None,
                &format!("agent {index}"),
                None,
                None,
            )
            .await
            .expect("agent comment");
        ids.push(id);
    }
    // Stagger created_at deterministically (insert order).
    for (index, id) in ids.iter().enumerate() {
        let at = stamp(base + time::Duration::minutes(index as i64));
        sqlx::query("UPDATE issue_comments SET created_at = ? WHERE id = ?")
            .bind(at)
            .bind(id.to_string())
            .execute(seed.store.pool())
            .await
            .expect("restamp comment");
    }
    let uri = format!("/api/issues/{issue}/recent-comments");
    let (status, body) = send(seed.board.clone(), "GET", &uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let comments = body["comments"].as_array().expect("comments");
    let got: Vec<String> = comments
        .iter()
        .map(|c| c["id"].as_str().expect("id").to_owned())
        .collect();
    // [firstHuman=c0, human=c0 deduped, recent desc 4 = c5,c4,c3,c2]
    assert_eq!(
        got,
        vec![
            ids[0].to_string(),
            ids[5].to_string(),
            ids[4].to_string(),
            ids[3].to_string(),
            ids[2].to_string()
        ],
        "{body}"
    );
    assert_eq!(body["latestCommentId"], json!(ids[5].to_string()));
    // recent.slice(4) = [c1, c0]; c1 not included -> hasMore.
    assert_eq!(body["hasMore"], json!(true));
    // Cross-company: 404.
    let (status, _) = send(seed.auth.clone(), "GET", &uri, Some("key-b"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn presence_read_unread_archive_cycle_and_gates() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Presence", None).await;
    let read_uri = format!("/api/issues/{issue}/read");
    // Board mark read (local implicit board -> local-board user).
    let (status, body) = send(seed.board.clone(), "POST", &read_uri, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("local-board"));
    assert_eq!(body["issueId"], json!(issue.to_string()));
    let read_id = body["id"].clone();
    // Upsert: same row id on re-mark.
    let (status, body) = send(seed.board.clone(), "POST", &read_uri, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["id"], read_id);
    // Unread removes once, then reports false.
    let (status, body) = send(seed.board.clone(), "DELETE", &read_uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "id": issue.to_string(), "removed": true }));
    let (status, body) = send(seed.board.clone(), "DELETE", &read_uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "id": issue.to_string(), "removed": false }));
    // throughCommentId is deferred loud 422; unknown fields 422.
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &read_uri,
        None,
        Some(json!({ "throughCommentId": new_id().to_string() })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &read_uri,
        None,
        Some(json!({ "bogus": 1 })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Agent read gate 403; cross-company agent 404 at load; anon 401.
    let (status, _) = send(
        seed.auth.clone(),
        "POST",
        &read_uri,
        Some("key-a"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = send(
        seed.auth.clone(),
        "POST",
        &read_uri,
        Some("key-b"),
        Some(json!({})),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(seed.auth.clone(), "POST", &read_uri, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Archive cycle: board self only, body userId ignored.
    let archive_uri = format!("/api/issues/{issue}/inbox-archive");
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &archive_uri,
        None,
        Some(json!({ "userId": "someone-else" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("local-board"));
    assert_eq!(body["archivedByActorType"], json!("user"));
    let (status, body) = send(seed.board.clone(), "DELETE", &archive_uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("local-board"));
    // Second unarchive -> fallback {ok:true,userId}.
    let (status, body) = send(seed.board.clone(), "DELETE", &archive_uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "ok": true, "userId": "local-board" }));
    // An agent keeps the inbox of the member it works for, and no other.
    let as_agent = |method: &'static str| {
        let body = (method == "POST").then(|| json!({}));
        send(seed.auth.clone(), method, &archive_uri, Some("key-a"), body)
    };
    assert_eq!(as_agent("POST").await.0, StatusCode::FORBIDDEN);
    seed.store
        .ensure_membership(seed.company_a, "user", "user-1", Some("member"))
        .await
        .expect("membership");
    let (status, body) = as_agent("POST").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("user-1"));
    assert_eq!(body["archivedByActorType"], json!("agent"));
    assert_eq!(body["archivedByAgentId"], json!(seed.agent_a));
    let (status, body) = as_agent("DELETE").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("user-1"));
}

#[tokio::test]
async fn presence_identity_less_board_key_answers_401_and_cannot_touch_local_board_state() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Presence guard", None).await;
    let read_uri = format!("/api/issues/{issue}/read");
    let archive_uri = format!("/api/issues/{issue}/inbox-archive");

    // Local board marks the issue read (the `local-board` row).
    let (status, body) = send(seed.board.clone(), "POST", &read_uri, None, Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["userId"], json!("local-board"));

    // Legacy identity-less board key (nil user id): every
    // presence verb answers 401 instead of sharing the
    // local-board principal.
    // Seeded by direct SQL with FK deferred (the store op
    // cannot mint a nil-user key; see the decisions guard test).
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(seed.store.pool())
        .await
        .expect("fk off");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, NULL, 'legacy', ?, ?)",
    )
    .bind(new_id().to_string())
    .bind(Uuid::nil().to_string())
    .bind(sha256_hex("legacy-presence-key"))
    .bind(stamp(now()))
    .execute(seed.store.pool())
    .await
    .expect("legacy board key");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(seed.store.pool())
        .await
        .expect("fk on");
    for (method, uri, body) in [
        ("POST", read_uri.as_str(), Some(json!({}))),
        ("DELETE", read_uri.as_str(), None),
        ("POST", archive_uri.as_str(), Some(json!({}))),
        ("DELETE", archive_uri.as_str(), None),
    ] {
        let (status, _) = send(
            seed.auth.clone(),
            method,
            uri,
            Some("legacy-presence-key"),
            body,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
    }

    // The local-board row survived untouched: board unread
    // still removes exactly that row.
    let (status, body) = send(seed.board.clone(), "DELETE", &read_uri, None, None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "id": issue.to_string(), "removed": true }));
}

async fn seed_interaction(
    seed: &Seed,
    issue: Uuid,
    kind: &str,
    payload: Value,
    continuation_policy: &str,
    addressee_user_id: Option<&str>,
) -> Uuid {
    let id = new_id();
    let at = stamp(now());
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, \
         continuation_policy, addressee_user_id, payload, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'pending', ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(issue.to_string())
    .bind(kind)
    .bind(continuation_policy)
    .bind(addressee_user_id)
    .bind(payload.to_string())
    .bind(&at)
    .bind(&at)
    .execute(seed.store.pool())
    .await
    .expect("seed interaction");
    id
}

async fn queued_wakeups(seed: &Seed, agent_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM agent_wakeup_requests WHERE agent_id = ? AND source = 'issue.interaction.verdicts'",
    )
    .bind(agent_id.to_string())
    .fetch_one(seed.store.pool())
    .await
    .expect("wakeup count")
}

fn verdicts_payload() -> Value {
    json!({
        "version": 1,
        "prompt": "Review?",
        "items": [
            { "id": "a", "label": "A" },
            { "id": "b", "label": "B" },
        ],
        "verdicts": ["approve", "reject", "defer"],
        "requireReasonOn": ["reject"],
    })
}

#[tokio::test]
async fn verdicts_partial_complete_replay_and_wake_once() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Verdicts", Some(seed.agent_a)).await;
    let interaction = seed_interaction(
        &seed,
        issue,
        "request_item_verdicts",
        verdicts_payload(),
        "wake_assignee",
        None,
    )
    .await;
    let uri = format!("/api/issues/{issue}/interactions/{interaction}/verdicts");

    // Partial: stays pending with merged result; wakes assignee once.
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("pending"));
    assert_eq!(body["result"]["complete"], json!(false));
    assert_eq!(body["result"]["items"].as_array().expect("items").len(), 1);
    assert_eq!(queued_wakeups(&seed, seed.agent_a).await, 1);

    // Replay of the same verdict: no-op, no second wake.
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("pending"));
    assert_eq!(queued_wakeups(&seed, seed.agent_a).await, 1);

    // Reject without required reason: 422.
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "b", "verdict": "reject" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Complete: answered + wake.
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "b", "verdict": "reject", "reason": " no " }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("answered"));
    assert_eq!(body["result"]["complete"], json!(true));
    assert_eq!(body["result"]["items"].as_array().expect("items").len(), 2);
    // The completing verdict wakes too, but inside the same
    // 2000 ms coalesce bucket the idempotency key is identical,
    // so the burst stays one queued wake (upstream design).
    let wakes_after_complete = queued_wakeups(&seed, seed.agent_a).await;
    assert!(wakes_after_complete >= 1, "{wakes_after_complete}");

    // Answered replay: returns current row, no new wake.
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "reject", "reason": "x" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("answered"));
    assert_eq!(
        queued_wakeups(&seed, seed.agent_a).await,
        wakes_after_complete
    );

    // A fresh interaction completed in one shot wakes exactly once.
    let second = seed_interaction(
        &seed,
        issue,
        "request_item_verdicts",
        verdicts_payload(),
        "wake_assignee",
        None,
    )
    .await;
    let uri2 = format!("/api/issues/{issue}/interactions/{second}/verdicts");
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri2,
        None,
        Some(json!({ "verdicts": [
            { "id": "a", "verdict": "approve" },
            { "id": "b", "verdict": "defer" },
        ]})),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("answered"));
    assert_eq!(
        queued_wakeups(&seed, seed.agent_a).await,
        wakes_after_complete + 1
    );

    // Wake payload carries the verdicts key material.
    let payload_text: String = sqlx::query_scalar(
        "SELECT payload FROM agent_wakeup_requests WHERE agent_id = ? AND source = 'issue.interaction.verdicts' AND payload LIKE ? ORDER BY requested_at DESC, id DESC LIMIT 1",
    )
    .bind(seed.agent_a.to_string())
    .bind(format!("%{second}%"))
    .fetch_one(seed.store.pool())
    .await
    .expect("wakeup row");
    let payload: Value = serde_json::from_str(&payload_text).expect("payload json");
    assert_eq!(
        payload["itemVerdicts"]["newlyResolvedItemIds"],
        json!(["a", "b"])
    );
    assert_eq!(payload["mutation"], json!("interaction"));
}

#[tokio::test]
async fn verdicts_refusals_matrix() {
    let seed = setup().await;
    let issue = make_issue(&seed.store, seed.company_a, "Refusals", Some(seed.agent_a)).await;
    let verdicts = seed_interaction(
        &seed,
        issue,
        "request_item_verdicts",
        verdicts_payload(),
        "none",
        None,
    )
    .await;
    let uri = format!("/api/issues/{issue}/interactions/{verdicts}/verdicts");

    // Unknown item id -> 422.
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "zzz", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // Empty body / empty list / duplicate ids -> 422.
    for body in [
        json!({}),
        json!({ "verdicts": [] }),
        json!({ "verdicts": [
            { "id": "a", "verdict": "approve" },
            { "id": "a", "verdict": "defer" },
        ]}),
        json!({ "verdicts": [{ "id": "a", "verdict": "maybe" }] }),
    ] {
        let (status, _) = send(seed.board.clone(), "POST", &uri, None, Some(body)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    }
    // Wrong kind -> 422.
    let confirmation = seed_interaction(
        &seed,
        issue,
        "request_confirmation",
        json!({ "version": 1, "prompt": "?", "target": null }),
        "none",
        None,
    )
    .await;
    let uri = format!("/api/issues/{issue}/interactions/{confirmation}/verdicts");
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Disabled verdict value (payload enables approve only) -> 422.
    let mut limited = verdicts_payload();
    limited["verdicts"] = json!(["approve"]);
    let limited_id =
        seed_interaction(&seed, issue, "request_item_verdicts", limited, "none", None).await;
    let uri = format!("/api/issues/{issue}/interactions/{limited_id}/verdicts");
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "defer" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Audience-denied board user (addressee mismatch) -> 403.
    let addressed = seed_interaction(
        &seed,
        issue,
        "request_item_verdicts",
        verdicts_payload(),
        "none",
        Some("other-user"),
    )
    .await;
    let uri = format!("/api/issues/{issue}/interactions/{addressed}/verdicts");
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Cross-company agent -> 404; anon -> 401; API-key agent -> 422.
    let uri = format!("/api/issues/{issue}/interactions/{verdicts}/verdicts");
    let body = Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] }));
    let (status, _) = send(seed.auth.clone(), "POST", &uri, Some("key-b"), body.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(seed.auth.clone(), "POST", &uri, None, body.clone()).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(seed.auth.clone(), "POST", &uri, Some("key-a"), body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Closed issue -> 409 (open gate before the store).
    set_status(&seed.store, issue, "done").await;
    let uri = format!("/api/issues/{issue}/interactions/{verdicts}/verdicts");
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
}
