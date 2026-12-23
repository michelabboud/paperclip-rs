//! Phase 14 U2 tests (contract 5.2): the decisions
//! `create_issue` executor arm — defaults parent/project
//! from the signed target, explicit draft fields honored,
//! blocked-by relations deduped and stamped with the
//! decider, agent/user/neither assignees, both-assignees
//! 422 at HTTP create and deferred row on seeded drift,
//! missing/cross-company references failing loud with no
//! issue, strict multi-ref staleness (target / parent /
//! blocker) skipping while lenient executes, claim-once
//! replay creating exactly one issue, and the nil-identity
//! board 401 guard. Oneshot + in-memory SQLite only; fake
//! fixture secrets; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole, GoalLevel, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_decisions::routes as decision_routes;
use paperclip_server::services::decision_signing::sign_decision_spec;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const RUN_SECRET: &str = "phase14-u2-run-secret-0123456789abcdef";
const DECISION_SECRET: &str = "phase14-u2-decision-secret-0123";
const STAMP: &str = "2026-01-01T00:00:00Z";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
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
    let origin_issue = make_issue(&store, company_a.id, "Origin", None).await;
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
            origin_issue,
            run_a,
            token_a,
        },
    )
}

#[allow(clippy::too_many_arguments)]
async fn make_issue_full(
    store: &paperclip_db::Store,
    company_id: Uuid,
    title: &str,
    project_id: Option<Uuid>,
    parent_id: Option<Uuid>,
) -> Uuid {
    store
        .create_issue(
            company_id,
            paperclip_db::NewIssue {
                project_id,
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
        .expect("issue")
        .id
}

async fn make_issue(
    store: &paperclip_db::Store,
    company_id: Uuid,
    title: &str,
    agent: Option<Uuid>,
) -> Uuid {
    // Phase 16 X1 (contract 8.1): honor the agent param
    // (`make_issue_full` always creates unassigned; callers
    // passing `None` are unchanged).
    let id = make_issue_full(store, company_id, title, None, None).await;
    if let Some(agent_id) = agent {
        sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
            .bind(agent_id.to_string())
            .bind(id.to_string())
            .execute(store.pool())
            .await
            .expect("assign issue");
    }
    id
}

async fn issue_count(store: &paperclip_db::Store, company_id: Uuid) -> usize {
    store
        .list_issues(company_id, None, None)
        .await
        .expect("issues")
        .len()
}

async fn touch_issue(store: &paperclip_db::Store, issue_id: Uuid) {
    sqlx::query("UPDATE issues SET updated_at = '2031-05-05T05:05:05Z' WHERE id = ?")
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("touch issue");
}

async fn blockers_of(
    store: &paperclip_db::Store,
    target: Uuid,
) -> Vec<(String, String, Option<String>, Option<String>)> {
    sqlx::query_as::<_, (String, String, Option<String>, Option<String>)>(
        "SELECT id, issue_id, created_by_user_id, created_by_agent_id \
         FROM issue_relations WHERE related_issue_id = ? AND type = 'blocks' ORDER BY issue_id ASC",
    )
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("blockers")
}

async fn relation_count(store: &paperclip_db::Store) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_relations")
        .fetch_one(store.pool())
        .await
        .expect("relation count")
}

// -- HTTP helpers ---------------------------------------------------------

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

#[allow(dead_code)]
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
        .expect("request");
    send(router, req).await
}

fn create_effect(target: Uuid, staleness: &str, draft: Value) -> Value {
    json!({
        "type": "create_issue",
        "targetIssueId": target.to_string(),
        "staleness": staleness,
        "draft": draft,
    })
}

async fn create_decision_http(router: &Router, seed: &Seed, effect: Value) -> (StatusCode, Value) {
    let payload = json!({
        "title": "Spawn?",
        "body": "Ready to spawn.",
        "options": [{ "id": "go", "label": "Go", "effects": [effect] }],
    });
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

async fn decide_http(router: &Router, decision_id: Uuid) -> (StatusCode, Value) {
    send_json(
        router.clone(),
        "POST",
        &format!("/api/decisions/{decision_id}/decide"),
        json!({ "optionId": "go" }),
    )
    .await
}

/// Seed a signed decision row directly (mirrors the HTTP create
/// signer) for shapes the create snapshot/validation gate
/// cannot produce: drift drafts, cross-company refs, missing
/// targets.
async fn seed_decision_direct(store: &paperclip_db::Store, seed: &Seed, options: Value) -> Uuid {
    let id = paperclip_domain::new_id();
    let snapshots = json!({});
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

async fn decide_seeded(
    router: &Router,
    store: &paperclip_db::Store,
    seed: &Seed,
    effect: Value,
) -> Value {
    let options = json!([{ "id": "go", "label": "Go", "effects": [effect] }]);
    let decision_id = seed_decision_direct(store, seed, options).await;
    let (status, decided) = decide_http(router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    decided
}

fn executed_issue_id(decided: &Value) -> Uuid {
    assert_eq!(
        decided["executions"][0]["status"],
        json!("executed"),
        "{decided}"
    );
    let result = decided["executions"][0]["result"]
        .as_object()
        .expect("result object");
    assert_eq!(result.len(), 1, "{decided}");
    result["issueId"]
        .as_str()
        .expect("issueId")
        .parse()
        .expect("uuid")
}

// -- tests ----------------------------------------------------------------

#[tokio::test]
async fn create_issue_defaults_parent_and_project_from_target() {
    let (router, _state, store, seed) = setup().await;
    let project = store
        .create_project(seed.company_a, None, "Target project", None)
        .await
        .expect("project");
    let target = make_issue_full(&store, seed.company_a, "Target", Some(project.id), None).await;
    // Phase 17 §8.1(a): origin-assigned so the create guard passes.
    assign_issue_to_agent(&store, target, seed.agent_a).await;
    let before = issue_count(&store, seed.company_a).await;

    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "lenient", json!({ "title": "Spawned default" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    // Signed target stays the execution row's target; the
    // new id rides only in the exact `{issueId}` result.
    assert_eq!(
        decided["executions"][0]["targetIssueId"],
        json!(target.to_string())
    );
    assert_eq!(
        decided["executions"][0]["effectType"],
        json!("create_issue")
    );
    assert!(
        !decided["executions"][0]["activityLogId"].is_null(),
        "{decided}"
    );
    let new_id = executed_issue_id(&decided);
    assert_ne!(new_id, target);

    let created_issue = store.get_issue(new_id).await.expect("created issue");
    assert_eq!(created_issue.title, "Spawned default");
    assert_eq!(created_issue.parent_id, Some(target));
    assert_eq!(created_issue.project_id, Some(project.id));
    assert_eq!(created_issue.goal_id, None);
    assert_eq!(created_issue.description, None);
    assert_eq!(created_issue.assignee_agent_id, None);
    assert_eq!(created_issue.assignee_user_id, None);
    assert_eq!(created_issue.priority, IssuePriority::Medium);
    assert!(blockers_of(&store, new_id).await.is_empty());
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
}

#[tokio::test]
async fn create_issue_explicit_fields_blockers_and_assignees() {
    let (router, _state, store, seed) = setup().await;
    let project = store
        .create_project(seed.company_a, None, "Explicit project", None)
        .await
        .expect("project");
    let goal = store
        .create_goal(
            seed.company_a,
            "Explicit goal",
            GoalLevel::Company,
            None,
            None,
        )
        .await
        .expect("goal");
    let target = make_issue(&store, seed.company_a, "Target", Some(seed.agent_a)).await;
    let parent = make_issue(
        &store,
        seed.company_a,
        "Explicit parent",
        Some(seed.agent_a),
    )
    .await;
    let blocker_one = make_issue(&store, seed.company_a, "Blocker one", Some(seed.agent_a)).await;
    let blocker_two = make_issue(&store, seed.company_a, "Blocker two", Some(seed.agent_a)).await;

    // Explicit parent/project/goal/description + agent
    // assignee + blockedBy with a duplicate: exactly two
    // deduped relation rows stamped with the decider.
    let draft = json!({
        "title": "Spawned explicit",
        "description": "Explicit description",
        "parentId": parent.to_string(),
        "projectId": project.id.to_string(),
        "goalId": goal.id.to_string(),
        "assigneeAgentId": seed.agent_a.to_string(),
        "blockedByIssueIds": [
            blocker_one.to_string(),
            blocker_two.to_string(),
            blocker_one.to_string(),
        ],
    });
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let new_id = executed_issue_id(&decided);
    let created_issue = store.get_issue(new_id).await.expect("created issue");
    assert_eq!(created_issue.parent_id, Some(parent));
    assert_eq!(created_issue.project_id, Some(project.id));
    assert_eq!(created_issue.goal_id, Some(goal.id));
    assert_eq!(
        created_issue.description.as_deref(),
        Some("Explicit description")
    );
    assert_eq!(created_issue.assignee_agent_id, Some(seed.agent_a));
    assert_eq!(created_issue.assignee_user_id, None);
    let incoming = blockers_of(&store, new_id).await;
    assert_eq!(incoming.len(), 2, "{incoming:?}");
    let mut blocker_ids: Vec<&str> = incoming.iter().map(|r| r.1.as_str()).collect();
    blocker_ids.sort_unstable();
    let mut expected = [blocker_one.to_string(), blocker_two.to_string()];
    expected.sort();
    assert_eq!(
        blocker_ids,
        expected.iter().map(String::as_str).collect::<Vec<_>>()
    );
    for (_, _, user, agent) in &incoming {
        assert_eq!(user.as_deref(), Some("local-implicit-board"));
        assert_eq!(*agent, None);
    }

    // User-only assignee variant executes.
    let draft = json!({ "title": "Spawned user", "assigneeUserId": "user-9" });
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision2: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision2).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let user_issue_id = executed_issue_id(&decided);
    let user_issue = store.get_issue(user_issue_id).await.expect("user issue");
    assert_eq!(user_issue.assignee_user_id.as_deref(), Some("user-9"));
    assert_eq!(user_issue.assignee_agent_id, None);

    // Both assignees at HTTP create: existing 422 stands.
    let draft = json!({
        "title": "Spawned both",
        "assigneeAgentId": seed.agent_a.to_string(),
        "assigneeUserId": "user-9",
    });
    let (status, body) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
}

#[tokio::test]
async fn create_issue_strict_multi_ref_stale_skips_lenient_executes() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Strict target", Some(seed.agent_a)).await;
    let parent = make_issue(&store, seed.company_a, "Strict parent", Some(seed.agent_a)).await;
    let blocker = make_issue(&store, seed.company_a, "Strict blocker", Some(seed.agent_a)).await;
    let before = issue_count(&store, seed.company_a).await;

    // Strict + BLOCKER touched after the snapshot: skipped /
    // target_changed (multi-ref pin; the target-only check
    // would have executed), no issue created.
    let draft = json!({
        "title": "Strict child",
        "parentId": parent.to_string(),
        "blockedByIssueIds": [blocker.to_string()],
    });
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "strict", draft.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    touch_issue(&store, blocker).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(decided["executions"][0]["error"], json!("target_changed"));
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, 0);

    // Strict + PARENT touched: also skipped, no issue.
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "strict", draft.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision2: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    touch_issue(&store, parent).await;
    let (status, decided) = decide_http(&router, decision2).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(decided["executions"][0]["error"], json!("target_changed"));
    assert_eq!(issue_count(&store, seed.company_a).await, before);

    // Strict + TARGET touched: skipped, no issue.
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "strict", draft.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision3: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    touch_issue(&store, target).await;
    let (status, decided) = decide_http(&router, decision3).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("skipped"),
        "{decided}"
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before);

    // Lenient + stale blocker: executes regardless.
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision4: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision4).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let new_id = executed_issue_id(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
    assert_eq!(blockers_of(&store, new_id).await.len(), 1);
    assert_eq!(relation_count(&store).await, 1);
}

#[tokio::test]
async fn create_issue_seeded_drift_and_bad_refs_fail_loud_without_issue() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Seeded target", None).await;
    let foreign = make_issue(&store, seed.company_b, "Foreign blocker", None).await;
    let before = issue_count(&store, seed.company_a).await;
    let relations_before = relation_count(&store).await;

    // Both assignees (seeded drift): loud deferred row, no issue.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            target,
            "lenient",
            json!({
                "title": "Both assignees",
                "assigneeAgentId": seed.agent_a.to_string(),
                "assigneeUserId": "user-9",
            }),
        ),
    )
    .await;
    assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("failed"));
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deferred_effect_type")
    );

    // Bad-UUID blocker (seeded drift): deferred row, no issue.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            target,
            "lenient",
            json!({ "title": "Bad blocker", "blockedByIssueIds": ["not-a-uuid"] }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deferred_effect_type")
    );

    // Missing title (seeded drift): deferred row, no issue.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(target, "lenient", json!({ "description": "no title" })),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deferred_effect_type")
    );

    // Missing target at execute: failed / invalid_effect_reference.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            paperclip_domain::new_id(),
            "lenient",
            json!({ "title": "Ghost target" }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference")
    );

    // Cross-company blocker: failed / invalid_effect_reference
    // with NO relation rows (NOT resolve_blocker no-op leniency).
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            target,
            "lenient",
            json!({
                "title": "Foreign blocked",
                "blockedByIssueIds": [foreign.to_string()],
            }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference")
    );

    // Missing agent assignee: failed / invalid_effect_reference.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            target,
            "lenient",
            json!({
                "title": "Ghost agent",
                "assigneeAgentId": paperclip_domain::new_id().to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference")
    );

    // Cross-company agent assignee: failed / invalid_effect_reference.
    let foreign_agent = store
        .create_agent(
            seed.company_b,
            "Foreign worker",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-2"),
            false,
        )
        .await
        .expect("foreign agent");
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            target,
            "lenient",
            json!({
                "title": "Foreign agent child",
                "assigneeAgentId": foreign_agent.id.to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("invalid_effect_reference")
    );

    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, relations_before);
}

#[tokio::test]
async fn create_issue_replay_creates_exactly_one_issue() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Replay target", Some(seed.agent_a)).await;
    let depending = make_issue(&store, seed.company_a, "Replay blocker", Some(seed.agent_a)).await;
    let before = issue_count(&store, seed.company_a).await;
    let draft = json!({
        "title": "Replay child",
        "blockedByIssueIds": [depending.to_string()],
    });
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");

    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let new_id = executed_issue_id(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
    assert_eq!(blockers_of(&store, new_id).await.len(), 1);

    // Claim-once replay: same row, same issueId, zero duplicates.
    let (status, replay) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{replay}");
    assert_eq!(replay["executions"].as_array().expect("execs").len(), 1);
    assert_eq!(replay["executions"][0]["status"], json!("executed"));
    assert_eq!(
        replay["executions"][0]["result"]["issueId"],
        json!(new_id.to_string())
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
    assert_eq!(blockers_of(&store, new_id).await.len(), 1);
    assert_eq!(relation_count(&store).await, 1);
}

#[tokio::test]
async fn create_issue_identity_less_board_key_cannot_decide() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Guarded target", Some(seed.agent_a)).await;
    let before = issue_count(&store, seed.company_a).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "lenient", json!({ "title": "Guarded child" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");

    // Legacy identity-less board key: user_id is the nil UUID
    // (seeded by direct SQL with FK deferred; see Phase 13
    // suite for the same precedent).
    sqlx::query("PRAGMA foreign_keys = OFF")
        .execute(store.pool())
        .await
        .expect("fk off");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, ?, 'legacy', ?, ?)",
    )
    .bind(paperclip_domain::new_id().to_string())
    .bind(Uuid::nil().to_string())
    .bind(seed.company_a.to_string())
    .bind(sha256_hex("legacy-board-key-u2"))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("legacy board key");
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(store.pool())
        .await
        .expect("fk on");
    let req = request("POST", &format!("/api/decisions/{decision_id}/decide"))
        .header("authorization", "Bearer [REDACTED]")
        .body(Body::from(json!({ "optionId": "go" }).to_string()))
        .expect("request");
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");

    // The guard runs before any effect: decision still open,
    // zero executions, zero new issues.
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert!(
        store
            .list_decision_effect_executions(decision_id)
            .await
            .expect("executions")
            .is_empty()
    );

    // The same decision still decides under the local board,
    // proving the 401 was the identity gate, not a dead row.
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let _new_id = executed_issue_id(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
}

// -- GAP-FIX origin-intersection tests ---------------------------------------

async fn assign_issue_to_agent(store: &paperclip_db::Store, issue_id: Uuid, agent_id: Uuid) {
    sqlx::query("UPDATE issues SET assignee_agent_id = ? WHERE id = ?")
        .bind(agent_id.to_string())
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("assign fixture agent");
}

#[tokio::test]
async fn create_issue_origin_without_mutate_denied_no_issue() {
    let (router, _state, store, seed) = setup().await;
    let victim = store
        .create_agent(
            seed.company_a,
            "Victim",
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some("user-2"),
            false,
        )
        .await
        .expect("victim agent");
    let plain_target = make_issue(&store, seed.company_a, "Plain target", None).await;
    let assigned_target = make_issue(
        &store,
        seed.company_a,
        "Assigned target",
        Some(seed.agent_a),
    )
    .await;
    let victim_parent = make_issue(&store, seed.company_a, "Victim parent", None).await;
    assign_issue_to_agent(&store, victim_parent, victim.id).await;
    let victim_target = make_issue(&store, seed.company_a, "Victim target", None).await;
    assign_issue_to_agent(&store, victim_target, victim.id).await;
    let before = issue_count(&store, seed.company_a).await;
    const BOUNDARY: &str = "Decision effect exceeds the origin authority boundary";

    // Phase 17 §8.1(f) rewrite, HTTP half: parent assigned to
    // another agent now 403s at create (boundary) before any
    // signing; nothing is created.
    let draft = json!({
        "title": "Spawn under victim parent",
        "parentId": victim_parent.to_string(),
    });
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_effect(plain_target, "lenient", draft.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY));

    // Target itself assigned to another agent: same create 403.
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_effect(
            victim_target,
            "lenient",
            json!({ "title": "Spawn under victim target" }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY));
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, 0);

    // Decide-deny coverage via the seeded-direct bypass (the
    // create guard cannot produce these rows): origin-assigned
    // target under a victim parent denies in-tx, no issue.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(assigned_target, "lenient", draft),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(
        decided["executions"][0]["result"]["originReason"],
        json!("origin_agent_not_assignee")
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, 0);

    // Target itself assigned to another agent: same in-tx deny.
    let decided = decide_seeded(
        &router,
        &store,
        &seed,
        create_effect(
            victim_target,
            "lenient",
            json!({ "title": "Spawn under victim target" }),
        ),
    )
    .await;
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, 0);
}

async fn seed_decider_key(
    store: &paperclip_db::Store,
    company_id: Uuid,
    email: &str,
    role: Option<&str>,
    token: &str,
) -> String {
    let user = store
        .create_user("Decider", email, None)
        .await
        .expect("decider user");
    store
        .ensure_membership(company_id, "user", &user.id.to_string(), role)
        .await
        .expect("decider membership");
    sqlx::query(
        "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
         VALUES (?, ?, ?, 'decider', ?, ?)",
    )
    .bind(paperclip_domain::new_id().to_string())
    .bind(user.id.to_string())
    .bind(company_id.to_string())
    .bind(sha256_hex(token))
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("decider board key");
    token.to_owned()
}

async fn decide_with_token(router: &Router, decision_id: Uuid, token: &str) -> (StatusCode, Value) {
    let req = request("POST", &format!("/api/decisions/{decision_id}/decide"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "optionId": "go" }).to_string()))
        .expect("request");
    send(router.clone(), req).await
}

#[tokio::test]
async fn decider_tasks_assign_guard_create_and_assign() {
    let (router, _state, store, seed) = setup().await;
    let target = make_issue(&store, seed.company_a, "Guard target", Some(seed.agent_a)).await;
    let before = issue_count(&store, seed.company_a).await;
    let member_token = seed_decider_key(
        &store,
        seed.company_a,
        "member@example.com",
        None,
        "member-key-u2",
    )
    .await;
    let operator_token = seed_decider_key(
        &store,
        seed.company_a,
        "operator@example.com",
        Some("operator"),
        "operator-key-u2",
    )
    .await;

    // Assignee-bearing create decided by a member without
    // `tasks:assign`: loud deny, no issue created.
    let draft = json!({
        "title": "Guarded child",
        "assigneeAgentId": seed.agent_a.to_string(),
    });
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_effect(target, "lenient", draft.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_with_token(&router, decision_id, &member_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(
        decided["executions"][0]["result"]["userReason"],
        json!("deny_tasks_assign")
    );
    assert!(decided["executions"][0]["result"]["originReason"].is_null());
    assert_eq!(issue_count(&store, seed.company_a).await, before);

    // Same draft decided by an operator (role-default
    // `tasks:assign`): executes with the assignee applied.
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_with_token(&router, decision_id, &operator_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let new_id = executed_issue_id(&decided);
    assert_eq!(
        store
            .get_issue(new_id)
            .await
            .expect("created")
            .assignee_agent_id,
        Some(seed.agent_a)
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);

    // No-assignee create decided by the member without default grants executes
    // (board-direct branch: no assign scope needed).
    let draft = json!({ "title": "Unguarded child" });
    let (status, created) =
        create_decision_http(&router, &seed, create_effect(target, "lenient", draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_with_token(&router, decision_id, &member_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    let _unguarded_id = executed_issue_id(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before + 2);

    // `assign_issue` decided by the member without default grants: same deny, target
    // assignee untouched.
    let assign_effect = json!({
        "type": "assign_issue",
        "targetIssueId": target.to_string(),
        "staleness": "lenient",
        "assigneeAgentId": seed.agent_a.to_string(),
    });
    let (status, created) = create_decision_http(&router, &seed, assign_effect.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_with_token(&router, decision_id, &member_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("failed"),
        "{decided}"
    );
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(
        store
            .get_issue(target)
            .await
            .expect("target")
            .assignee_agent_id,
        Some(seed.agent_a)
    );

    // `assign_issue` decided by the operator executes.
    let (status, created) = create_decision_http(&router, &seed, assign_effect.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_with_token(&router, decision_id, &operator_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(
        decided["executions"][0]["status"],
        json!("executed"),
        "{decided}"
    );
    assert_eq!(
        store
            .get_issue(target)
            .await
            .expect("target")
            .assignee_agent_id,
        Some(seed.agent_a)
    );

    // On a private task that takes a manager of its access (D86).
    let operator: String = sqlx::query_scalar("SELECT id FROM \"user\" WHERE email = ?")
        .bind("operator@example.com")
        .fetch_one(store.pool())
        .await
        .expect("operator");
    sqlx::query(
        "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
    )
    .bind(target.to_string())
    .execute(store.pool())
    .await
    .expect("private");
    sqlx::query(
        "INSERT INTO issue_access_grants (id, issue_id, subject_type, subject_id, source, \
         created_at) VALUES (?, ?, 'user', ?, 'explicit', ?)",
    )
    .bind(paperclip_domain::new_id().to_string())
    .bind(target.to_string())
    .bind(&operator)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("grant");
    for (manages, outcome) in [(false, "failed"), (true, "executed")] {
        if manages {
            sqlx::query("UPDATE issues SET responsible_user_id = ? WHERE id = ?")
                .bind(&operator)
                .bind(target.to_string())
                .execute(store.pool())
                .await
                .expect("responsible");
        }
        let (status, created) = create_decision_http(&router, &seed, assign_effect.clone()).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
        let (status, decided) = decide_with_token(&router, decision_id, &operator_token).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executions"][0]["status"], outcome, "{decided}");
    }
}
