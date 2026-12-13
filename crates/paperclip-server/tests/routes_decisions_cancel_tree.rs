//! Phase 15 W2 tests (contract 5.2 pin 6): `cancel_issue_tree`
//! executes end to end — HTTP create signs the BFS descendant
//! scope into the target snapshot, decide cancels the signed
//! tree in reverse order with the interpolated `reasonComment`
//! on the target only, strict tree changes skip, missing
//! signed references and legacy snapshots fail loud, the
//! in-tx origin deny covers every referenced issue, and
//! replay is claim-once. Oneshot + in-memory SQLite only;
//! fake fixture secrets; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole, HeartbeatRunStatus, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_decisions::routes as decision_routes;
use paperclip_server::services::decision_signing::sign_decision_spec;
use paperclip_server::services::heartbeat;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const RUN_SECRET: &str = "phase15-cancel-tree-run-secret-01234";
const DECISION_SECRET: &str = "phase15-cancel-tree-decision-secret";
const STAMP: &str = "2026-01-01T00:00:00Z";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
    agent_other: Uuid,
    origin_issue: Uuid,
    run_a: Uuid,
    token_a: String,
}

async fn setup() -> (Router, AppState, paperclip_db::Store, Seed) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let company_a = store
        .create_company("Alpha", "ALA")
        .await
        .expect("company a");
    let company_b = store
        .create_company("Beta", "BET")
        .await
        .expect("company b");
    let agent = store
        .create_agent(
            company_a.id,
            "Worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    let agent_other_row = store
        .create_agent(
            company_a.id,
            "Other",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("other agent");
    let agent_other = agent_other_row.id;
    store
        .insert_agent_key(
            agent.id,
            company_a.id,
            "t",
            &hash_agent_key("key-a"),
            "user-1",
        )
        .await
        .expect("agent key");
    let origin_issue = make_issue(&store, company_a.id, "Origin", None, Some(agent.id)).await;
    let run_a = {
        let id = paperclip_domain::new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_a.id.to_string())
        .bind(agent.id.to_string())
        .bind(origin_issue.to_string())
        .bind(STAMP)
        .bind(STAMP)
        .execute(store.pool())
        .await
        .expect("run row");
        id
    };
    let token_a = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        agent.id,
        company_a.id,
        run_a,
        "user-1",
    );
    store
        .set_run_token(
            run_a,
            &sha256_hex(&token_a),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let mut state = AppState::new(store.clone(), config);
    state.decision_signing_secret = DECISION_SECRET.to_owned();
    let router = Router::new()
        .merge(decision_routes())
        .with_state(state.clone());
    (
        router,
        state,
        store,
        Seed {
            company_a: company_a.id,
            company_b: company_b.id,
            agent_a: agent.id,
            agent_other,
            origin_issue,
            run_a,
            token_a,
        },
    )
}

async fn make_issue(
    store: &paperclip_db::Store,
    company_id: Uuid,
    title: &str,
    parent: Option<Uuid>,
    agent: Option<Uuid>,
) -> Uuid {
    store
        .create_issue(
            company_id,
            paperclip_db::NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: parent,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id: agent,
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

// -- HTTP helpers ---------------------------------------------------------

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

async fn send_raw(router: Router, req: Request<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
    let mut req = req;
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body")
        .to_vec();
    (status, headers, bytes)
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _, bytes) = send_raw(router, req).await;
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_json(router: Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = request(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body");
    send(router, req).await
}

// -- decision helpers -----------------------------------------------------

fn cancel_effect(target: Uuid, staleness: &str, reason: &str) -> Value {
    json!({
        "type": "cancel_issue_tree",
        "targetIssueId": target.to_string(),
        "staleness": staleness,
        "reasonComment": reason,
    })
}

async fn create_cancel_http(
    router: &Router,
    seed: &Seed,
    effect: Value,
    style: &str,
    with_input: bool,
) -> (StatusCode, Value) {
    let mut payload = json!({
        "title": "Cancel tree?",
        "body": "Cancel the whole tree.",
        "options": [{
            "id": "go", "label": "Go", "style": style,
            "effects": [effect],
        }],
    });
    if with_input {
        payload["inputs"] = json!([{ "id": "why", "label": "Why" }]);
    }
    let req = request(
        "POST",
        &format!("/api/companies/{}/decisions", seed.company_a),
    )
    .header("authorization", format!("Bearer {}", seed.token_a))
    .header("x-paperclip-run-id", seed.run_a.to_string())
    .body(Body::from(payload.to_string()))
    .expect("request");
    send(router.clone(), req).await
}

fn created_id(created: &Value) -> Uuid {
    created["id"]
        .as_str()
        .expect("decision id")
        .parse()
        .expect("uuid")
}

async fn decide_http(router: &Router, decision_id: Uuid, body: Value) -> (StatusCode, Value) {
    send_json(
        router.clone(),
        "POST",
        &format!("/api/decisions/{decision_id}/decide"),
        body,
    )
    .await
}

async fn decide_go(router: &Router, decision_id: Uuid) -> (StatusCode, Value) {
    decide_http(router, decision_id, json!({ "optionId": "go" })).await
}

/// Seed a signed decision row directly with explicit target
/// snapshots (mirrors the HTTP create signer) for shapes the
/// create snapshot gate cannot produce.
async fn seed_decision_direct_with_snapshots(
    store: &paperclip_db::Store,
    seed: &Seed,
    options: Value,
    snapshots: Value,
) -> Uuid {
    let id = paperclip_domain::new_id();
    let spec = json!({
        "decisionId": id.to_string(),
        "options": options,
        "targetSnapshots": snapshots,
    });
    let signed = sign_decision_spec(DECISION_SECRET, &spec);
    sqlx::query(
        "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, origin_run_id, \
         title, body, options_json, status, expires_at, signed_spec, \
         target_snapshots_json, continuation_policy, metadata_json, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'Seeded', 'Body', ?, 'open', '2999-01-01T00:00:00Z', ?, ?, 'none', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(seed.origin_issue.to_string())
    .bind(seed.run_a.to_string())
    .bind(serde_json::to_string(&options).expect("options json"))
    .bind(signed)
    .bind(serde_json::to_string(&snapshots).expect("snapshots json"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed decision");
    id
}

async fn current_stamp(store: &paperclip_db::Store, issue_id: Uuid) -> String {
    store
        .get_issue(issue_id)
        .await
        .expect("issue")
        .updated_at
        .format(&time::format_description::well_known::Rfc3339)
        .expect("stamp")
}

fn snapshot_for(stamp: &str, descendant_ids: &[Uuid]) -> Value {
    json!({
        "status": "todo",
        "assigneeAgentId": null,
        "assigneeUserId": null,
        "updatedAt": stamp,
        "descendantCount": descendant_ids.len(),
        "descendantIds": descendant_ids.iter().map(|u| u.to_string()).collect::<Vec<_>>(),
    })
}

// -- readback helpers -----------------------------------------------------

async fn issue_status(store: &paperclip_db::Store, issue_id: Uuid) -> String {
    let issue = store.get_issue(issue_id).await.expect("issue");
    serde_json::to_value(issue.status)
        .expect("status")
        .as_str()
        .expect("status string")
        .to_owned()
}

async fn assert_cancelled(store: &paperclip_db::Store, issue_id: Uuid) {
    assert_eq!(issue_status(store, issue_id).await, "cancelled");
    let issue = store.get_issue(issue_id).await.expect("issue");
    assert!(issue.cancelled_at.is_some(), "cancelled_at set");
}

async fn assert_not_cancelled(store: &paperclip_db::Store, issue_id: Uuid) {
    assert_ne!(issue_status(store, issue_id).await, "cancelled");
    let issue = store.get_issue(issue_id).await.expect("issue");
    assert!(issue.cancelled_at.is_none(), "cancelled_at unset");
}

async fn comment_bodies(store: &paperclip_db::Store, issue_id: Uuid) -> Vec<String> {
    sqlx::query_scalar("SELECT body FROM issue_comments WHERE issue_id = ? ORDER BY created_at")
        .bind(issue_id.to_string())
        .fetch_all(store.pool())
        .await
        .expect("comments")
}

// -- tests ----------------------------------------------------------------

async fn unclaimed_wake(store: &paperclip_db::Store, seed: &Seed, issue: Uuid) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO agent_wakeup_requests (id, company_id, agent_id, source, payload, status, \
         requested_at, created_at, updated_at) VALUES (?, ?, ?, 'assignment', ?, \
         'deferred_issue_execution', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(json!({"taskId": issue}).to_string())
    .bind(STAMP)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .unwrap();
    id
}

async fn wake_status(store: &paperclip_db::Store, wake_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE id = ?")
        .bind(wake_id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap()
}

#[tokio::test]
async fn decision_cancel_tree_stops_only_signed_work() {
    let (router, _state, store, seed) = setup().await;
    let root = seed.origin_issue;
    let child = make_issue(
        &store,
        seed.company_a,
        "Child",
        Some(root),
        Some(seed.agent_a),
    )
    .await;
    let outside = make_issue(&store, seed.company_a, "Outside", None, Some(seed.agent_a)).await;
    store
        .checkout_issue(root, seed.agent_a, seed.run_a)
        .await
        .unwrap();
    let mut queued = Vec::new();
    for issue in [child, outside] {
        queued.push(
            heartbeat::wake(
                &store,
                seed.company_a,
                seed.agent_a,
                Some(issue),
                "assignment",
                &json!({}),
                None,
                None,
                None,
            )
            .await
            .unwrap(),
        );
    }
    let (child_run, outside_run) = (&queued[0], &queued[1]);
    let retry = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, context_snapshot, status, created_at, updated_at)
         VALUES (?, ?, ?, 'issue', ?, 'scheduled_retry', ?, ?)",
    )
    .bind(retry.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(json!({"issueId": child}).to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .unwrap();
    let child_wake = unclaimed_wake(&store, &seed, child).await;
    let outside_wake = unclaimed_wake(&store, &seed, outside).await;

    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "Obsolete"),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let (status, decided) = decide_go(&router, created_id(&created)).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], "succeeded", "{decided}");
    assert_cancelled(&store, root).await;
    assert_cancelled(&store, child).await;
    assert_not_cancelled(&store, outside).await;
    for run in [seed.run_a, child_run.id, retry] {
        assert_eq!(
            store.get_run(run).await.unwrap().status,
            HeartbeatRunStatus::Cancelled,
            "signed issue run {run}"
        );
    }
    assert!(store.get_run_token_row(seed.run_a).await.unwrap().is_none());
    assert!(!store.get_issue(root).await.unwrap().is_locked());
    let linked_wake_status: String =
        sqlx::query_scalar("SELECT status FROM agent_wakeup_requests WHERE run_id = ?")
            .bind(child_run.id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap();
    assert_eq!(linked_wake_status, "cancelled");
    assert_eq!(wake_status(&store, child_wake).await, "cancelled");
    assert_eq!(
        store.get_run(outside_run.id).await.unwrap().status,
        HeartbeatRunStatus::Queued
    );
    assert_eq!(
        wake_status(&store, outside_wake).await,
        "deferred_issue_execution"
    );
}

#[tokio::test]
async fn decision_cancel_tree_rolls_back_the_run_stop_with_the_effect() {
    let (router, _state, store, seed) = setup().await;
    let root = seed.origin_issue;
    store
        .checkout_issue(root, seed.agent_a, seed.run_a)
        .await
        .unwrap();
    let unclaimed = unclaimed_wake(&store, &seed, root).await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "Obsolete"),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    sqlx::query(
        "CREATE TRIGGER fail_reason_comment BEFORE INSERT ON issue_comments
         BEGIN
           SELECT CASE WHEN (SELECT status FROM issues WHERE id = NEW.issue_id) = 'cancelled'
                        AND (SELECT status FROM heartbeat_runs WHERE issue_id = NEW.issue_id) = 'cancelled'
                        AND (SELECT status FROM agent_wakeup_requests WHERE company_id = NEW.company_id) = 'cancelled'
             THEN RAISE(ABORT, 'fixture abort after atomic cancellation')
             ELSE RAISE(ABORT, 'fixture saw cancellation writes missing from transaction') END;
         END",
    ).execute(store.pool()).await.unwrap();
    let decision = created_id(&created);
    let stamp = current_stamp(&store, root).await;
    let error = store
        .execute_decision_cancel_tree_effect(
            decision,
            0,
            seed.company_a,
            root,
            Some(&[]),
            "Obsolete",
            "board",
            seed.run_a,
            Some(&stamp),
            "cancel-fixture",
            &json!({}),
        )
        .await
        .unwrap_err();
    assert_not_cancelled(&store, root).await;
    assert!(store.get_issue(root).await.unwrap().is_locked());
    assert_eq!(
        store.get_run(seed.run_a).await.unwrap().status,
        HeartbeatRunStatus::Running
    );
    assert!(store.get_run_token_row(seed.run_a).await.unwrap().is_some());
    assert_eq!(
        wake_status(&store, unclaimed).await,
        "deferred_issue_execution"
    );
    assert!(
        store
            .list_decision_effect_executions(decision)
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        error
            .to_string()
            .contains("fixture abort after atomic cancellation"),
        "{error}"
    );
}

#[tokio::test]
async fn cancel_tree_happy_path_signs_bfs_and_executes_with_replay() {
    let (router, _state, store, seed) = setup().await;
    // GAP-FIX fixtures: every referenced issue is assigned
    // to the origin agent (the assigned happy path is the
    // counterfactual for the unassigned/other denies).
    let root = make_issue(&store, seed.company_a, "Root", None, Some(seed.agent_a)).await;
    let child_a = make_issue(&store, seed.company_a, "A", Some(root), Some(seed.agent_a)).await;
    let child_b = make_issue(&store, seed.company_a, "B", Some(root), Some(seed.agent_a)).await;
    let grand_a = make_issue(
        &store,
        seed.company_a,
        "A1",
        Some(child_a),
        Some(seed.agent_a),
    )
    .await;

    let effect = cancel_effect(root, "strict", "Obsolete: {{input.why}}");
    let (status, created) = create_cancel_http(&router, &seed, effect, "destructive", true).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    // The signed snapshot pins the BFS scope (creation order
    // per parent, level order overall).
    let snapshot = &created["targetSnapshots"][root.to_string()];
    assert_eq!(snapshot["descendantCount"], json!(3), "{created}");
    assert_eq!(
        snapshot["descendantIds"],
        json!([
            child_a.to_string(),
            child_b.to_string(),
            grand_a.to_string(),
        ]),
        "{created}"
    );
    let decision_id = created_id(&created);

    let (status, decided) = decide_http(
        &router,
        decision_id,
        json!({ "optionId": "go", "inputValues": { "why": "duplicate" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(decided["executions"][0]["error"], Value::Null);
    // Result is exactly the reverse-signed order.
    let expected: Vec<String> = [root, child_a, child_b, grand_a]
        .iter()
        .map(|u| u.to_string())
        .rev()
        .collect();
    assert_eq!(
        decided["executions"][0]["result"],
        json!({ "cancelledIssueIds": expected }),
        "{decided}"
    );
    for issue in [root, child_a, child_b, grand_a] {
        assert_cancelled(&store, issue).await;
    }
    // Exactly one comment, interpolated, on the root only.
    assert_eq!(
        comment_bodies(&store, root).await,
        vec!["Obsolete: duplicate".to_owned()]
    );
    for issue in [child_a, child_b, grand_a] {
        assert!(comment_bodies(&store, issue).await.is_empty());
    }

    // Claim-once replay: deciding again returns the same
    // terminal row and never re-executes (still one comment).
    let (status, replay) = decide_http(
        &router,
        decision_id,
        json!({ "optionId": "go", "inputValues": { "why": "duplicate" } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["executions"][0]["status"], json!("executed"));
    assert_eq!(
        replay["executions"][0]["result"],
        json!({ "cancelledIssueIds": expected }),
        "{replay}"
    );
    assert_eq!(comment_bodies(&store, root).await.len(), 1);
}

#[tokio::test]
async fn cancel_tree_strict_changes_skip_with_nothing_cancelled() {
    let (router, _state, store, seed) = setup().await;

    // (a) Add-child after signing: fresh collect grows.
    let root_a = make_issue(&store, seed.company_a, "Root A", None, Some(seed.agent_a)).await;
    let child_a = make_issue(
        &store,
        seed.company_a,
        "A child",
        Some(root_a),
        Some(seed.agent_a),
    )
    .await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root_a, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_a = created_id(&created);
    let late = make_issue(&store, seed.company_a, "Late", Some(root_a), None).await;
    let (status, decided) = decide_go(&router, decision_a).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("target_changed"),
        "{decided}"
    );
    assert_not_cancelled(&store, root_a).await;
    assert_not_cancelled(&store, child_a).await;
    assert_not_cancelled(&store, late).await;
    assert!(comment_bodies(&store, root_a).await.is_empty());

    // (b) Shrink: a signed child reparented out of the tree.
    let root_b = make_issue(&store, seed.company_a, "Root B", None, Some(seed.agent_a)).await;
    let child_b = make_issue(
        &store,
        seed.company_a,
        "B child",
        Some(root_b),
        Some(seed.agent_a),
    )
    .await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root_b, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_b = created_id(&created);
    sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
        .bind(seed.origin_issue.to_string())
        .bind(child_b.to_string())
        .execute(store.pool())
        .await
        .expect("reparent out");
    let (status, decided) = decide_go(&router, decision_b).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("target_changed"),
        "{decided}"
    );
    assert_not_cancelled(&store, root_b).await;
    assert_not_cancelled(&store, child_b).await;
    assert!(comment_bodies(&store, root_b).await.is_empty());

    // (c) Root touched after signing: stamp mismatch.
    let root_c = make_issue(&store, seed.company_a, "Root C", None, Some(seed.agent_a)).await;
    let child_c = make_issue(
        &store,
        seed.company_a,
        "C child",
        Some(root_c),
        Some(seed.agent_a),
    )
    .await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root_c, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_c = created_id(&created);
    sqlx::query("UPDATE issues SET updated_at = '2031-05-05T05:05:05Z' WHERE id = ?")
        .bind(root_c.to_string())
        .execute(store.pool())
        .await
        .expect("touch root");
    let (status, decided) = decide_go(&router, decision_c).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("target_changed"),
        "{decided}"
    );
    assert_not_cancelled(&store, root_c).await;
    assert_not_cancelled(&store, child_c).await;
    assert!(comment_bodies(&store, root_c).await.is_empty());
}

#[tokio::test]
async fn cancel_tree_deleted_signed_descendant_fails_invalid_effect_reference() {
    let (router, _state, store, seed) = setup().await;
    let root = make_issue(&store, seed.company_a, "Root", None, Some(seed.agent_a)).await;
    let child = make_issue(
        &store,
        seed.company_a,
        "Child",
        Some(root),
        Some(seed.agent_a),
    )
    .await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id = created_id(&created);
    sqlx::query("DELETE FROM issues WHERE id = ?")
        .bind(child.to_string())
        .execute(store.pool())
        .await
        .expect("delete child");
    let (status, decided) = decide_go(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference"),
        "{decided}"
    );
    assert_not_cancelled(&store, root).await;
    assert!(comment_bodies(&store, root).await.is_empty());
}

#[tokio::test]
async fn cancel_tree_legacy_snapshot_without_descendant_scope_fails_loud() {
    let (router, _state, store, seed) = setup().await;
    let root = make_issue(&store, seed.company_a, "Legacy root", None, None).await;
    let _child = make_issue(&store, seed.company_a, "Legacy child", Some(root), None).await;
    // Signed snapshot carries the stamp but NO descendant
    // scope (pre-W2 legacy row): the executor must fail loud
    // `invalid_signed_cancellation_scope`, never expand scope.
    let stamp = current_stamp(&store, root).await;
    let snapshots = json!({
        root.to_string(): {
            "status": "todo",
            "assigneeAgentId": null,
            "assigneeUserId": null,
            "updatedAt": stamp,
        }
    });
    let options = json!([{
        "id": "go", "label": "Go", "style": "destructive",
        "effects": [cancel_effect(root, "strict", "No longer needed.")],
    }]);
    let decision_id = seed_decision_direct_with_snapshots(&store, &seed, options, snapshots).await;
    let (status, decided) = decide_go(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_signed_cancellation_scope"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["result"],
        json!({ "reason": "invalid_signed_cancellation_scope" }),
        "{decided}"
    );
    assert_not_cancelled(&store, root).await;
    assert!(comment_bodies(&store, root).await.is_empty());
}

#[tokio::test]
async fn cancel_tree_cross_company_signed_descendant_fails_and_create_422s() {
    let (router, _state, store, seed) = setup().await;
    let root = make_issue(&store, seed.company_a, "Root", None, None).await;
    let foreign = make_issue(&store, seed.company_b, "Foreign", None, None).await;

    // Cross-company signed descendant (seeded directly: the
    // HTTP create gate cannot produce it) -> loud
    // invalid_effect_reference, nothing cancelled.
    let stamp = current_stamp(&store, root).await;
    let snapshots = json!({
        root.to_string(): snapshot_for(&stamp, &[foreign]),
    });
    let options = json!([{
        "id": "go", "label": "Go", "style": "destructive",
        "effects": [cancel_effect(root, "strict", "No longer needed.")],
    }]);
    let decision_id = seed_decision_direct_with_snapshots(&store, &seed, options, snapshots).await;
    let (status, decided) = decide_go(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference"),
        "{decided}"
    );
    assert_not_cancelled(&store, root).await;
    assert_not_cancelled(&store, foreign).await;

    // Cross-company cancel target at HTTP create -> 422.
    let (status, body) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(foreign, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn cancel_tree_origin_denied_descendant_fails_intersection() {
    let (router, _state, store, seed) = setup().await;
    // Root is assigned to the origin agent; only the
    // other-agent descendant triggers the deny.
    let root = make_issue(&store, seed.company_a, "Root", None, Some(seed.agent_a)).await;
    let child = make_issue(
        &store,
        seed.company_a,
        "Child",
        Some(root),
        Some(seed.agent_other),
    )
    .await;
    // GAP-FIX: create-time per-descendant authz now refuses
    // to sign at all (403, upstream wording). The executor
    // deny for directly seeded rows is pinned by
    // `cancel_tree_unassigned_descendant_executor_denies`
    // below; the assigned happy path is the counterfactual.
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{created}");
    assert!(
        created.to_string().contains("origin authority boundary"),
        "{created}"
    );
    assert_not_cancelled(&store, root).await;
    assert_not_cancelled(&store, child).await;
    assert!(comment_bodies(&store, root).await.is_empty());
}

#[tokio::test]
async fn cancel_tree_unassigned_descendant_executor_denies() {
    let (router, _state, store, seed) = setup().await;
    // GAP-FIX regression (security review HIGH): a directly
    // seeded signed row over an unassigned descendant must
    // fail loud at execution — unassigned used to pass the
    // origin deny silently (the assigned happy path is the
    // counterfactual). Root is assigned to the origin
    // agent, so the child is the only deny trigger.
    let root = make_issue(&store, seed.company_a, "Root", None, Some(seed.agent_a)).await;
    let child = make_issue(&store, seed.company_a, "Child", Some(root), None).await;
    let stamp = current_stamp(&store, root).await;
    let snapshots = json!({
        root.to_string(): snapshot_for(&stamp, &[child]),
    });
    let options = json!([{
        "id": "go", "label": "Go", "style": "destructive",
        "effects": [cancel_effect(root, "strict", "No longer needed.")],
    }]);
    let decision_id = seed_decision_direct_with_snapshots(&store, &seed, options, snapshots).await;
    let (status, decided) = decide_go(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["result"]["originReason"],
        json!("origin_agent_not_assignee"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["result"]["userReason"],
        Value::Null,
        "{decided}"
    );
    assert_not_cancelled(&store, root).await;
    assert_not_cancelled(&store, child).await;
    assert!(comment_bodies(&store, root).await.is_empty());

    // And the same unassigned descendant refuses to sign
    // over HTTP create (create-time authz).
    let (status, body) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
}

#[tokio::test]
async fn cancel_tree_cycle_executes_once_per_issue() {
    let (router, _state, store, seed) = setup().await;
    let root = make_issue(&store, seed.company_a, "Root", None, Some(seed.agent_a)).await;
    let child = make_issue(
        &store,
        seed.company_a,
        "Child",
        Some(root),
        Some(seed.agent_a),
    )
    .await;
    let (status, created) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id = created_id(&created);
    // Close the cycle after signing: root's parent is its child.
    sqlx::query("UPDATE issues SET parent_id = ? WHERE id = ?")
        .bind(child.to_string())
        .bind(root.to_string())
        .execute(store.pool())
        .await
        .expect("close cycle");
    let (status, decided) = decide_go(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("executed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["result"],
        json!({ "cancelledIssueIds": [child.to_string(), root.to_string()] }),
        "{decided}"
    );
    assert_cancelled(&store, root).await;
    assert_cancelled(&store, child).await;
    assert_eq!(comment_bodies(&store, root).await.len(), 1);
    assert!(comment_bodies(&store, child).await.is_empty());
}

#[tokio::test]
async fn cancel_tree_create_422s_still_hold() {
    let (router, _state, store, seed) = setup().await;
    let root = make_issue(&store, seed.company_a, "Root", None, None).await;

    // Lenient cancel -> 422 (strict-only pin).
    let (status, body) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "lenient", "No longer needed."),
        "destructive",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Non-destructive style -> 422.
    let (status, body) = create_cancel_http(
        &router,
        &seed,
        cancel_effect(root, "strict", "No longer needed."),
        "default",
        false,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}
