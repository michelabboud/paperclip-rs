//! Phase 16 X1 tests (contract 5.1 pins 2/5): the positive
//! origin-assignment predicate at HTTP create (403 "Decision
//! effect exceeds the origin authority boundary" for
//! comment/status/assign/resolve targets, resolve remove ids
//! included; Phase 17 joins `create_issue` targets; no
//! board-origin exemption) and the executor origin deny
//! after seeded assignee drift (`deny_decision_intersection`
//! with `originReason: "origin_agent_not_assignee"`, payload
//! untouched; foreign/missing resolve remove ids stay
//! no-op lenient). Oneshot + in-memory SQLite only; fake
//! fixture secrets; no ports, no network.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_decisions::routes as decision_routes;
use paperclip_server::services::decision_signing::sign_decision_spec;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const RUN_SECRET: &str = "phase16-x1-run-secret-0123456789abcdef";
const DECISION_SECRET: &str = "phase16-x1-decision-secret-0123456";
const STAMP: &str = "2026-01-01T00:00:00Z";
const BOUNDARY_ERROR: &str = "Decision effect exceeds the origin authority boundary";

struct Seed {
    company_a: Uuid,
    company_b: Uuid,
    agent_a: Uuid,
    agent_b: Uuid,
    origin_issue: Uuid,
    run_a: Uuid,
    token_a: String,
}

async fn make_agent(store: &paperclip_db::Store, company_id: Uuid, name: &str, key: &str) -> Uuid {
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

async fn make_issue(
    store: &paperclip_db::Store,
    company_id: Uuid,
    title: &str,
    assignee_agent_id: Option<Uuid>,
    assignee_user_id: Option<&str>,
) -> Uuid {
    store
        .create_issue(
            company_id,
            paperclip_db::NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: title.to_owned(),
                description: None,
                priority: IssuePriority::Medium,
                assignee_agent_id,
                assignee_user_id: assignee_user_id.map(str::to_owned),
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .expect("issue")
        .id
}

async fn setup() -> (Router, paperclip_db::Store, Seed) {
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
    let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
    let agent_b = make_agent(&store, company_a.id, "Peer", "key-b").await;
    let origin_issue = make_issue(&store, company_a.id, "Origin", Some(agent_a), None).await;
    let run_a = {
        let id = paperclip_domain::new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_a.id.to_string())
        .bind(agent_a.to_string())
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
        agent_a,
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
    let router = Router::new().merge(decision_routes()).with_state(state);
    (
        router,
        store,
        Seed {
            company_a: company_a.id,
            company_b: company_b.id,
            agent_a,
            agent_b,
            origin_issue,
            run_a,
            token_a,
        },
    )
}

// -- HTTP helpers ---------------------------------------------------------

fn request(method: &str, uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let mut req = req;
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn send_json(router: &Router, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
    let req = request(method, uri)
        .body(Body::from(body.to_string()))
        .expect("request body");
    send(router.clone(), req).await
}

fn create_payload(effect: Value) -> Value {
    json!({
        "title": "Decide?",
        "body": "Ready to decide.",
        "options": [{ "id": "go", "label": "Go", "effects": [effect] }],
    })
}

async fn create_decision_http(router: &Router, seed: &Seed, effect: Value) -> (StatusCode, Value) {
    let req = request(
        "POST",
        &format!("/api/companies/{}/decisions", seed.company_a),
    )
    .header("authorization", format!("Bearer {}", seed.token_a))
    .header("x-paperclip-run-id", seed.run_a.to_string())
    .body(Body::from(create_payload(effect).to_string()))
    .expect("request");
    send(router.clone(), req).await
}

async fn decide_http(router: &Router, decision_id: Uuid) -> (StatusCode, Value) {
    send_json(
        router,
        "POST",
        &format!("/api/decisions/{decision_id}/decide"),
        json!({ "optionId": "go" }),
    )
    .await
}

async fn decide_with_token(router: &Router, decision_id: Uuid, token: &str) -> (StatusCode, Value) {
    let req = request("POST", &format!("/api/decisions/{decision_id}/decide"))
        .header("authorization", format!("Bearer {token}"))
        .body(Body::from(json!({ "optionId": "go" }).to_string()))
        .expect("request");
    send(router.clone(), req).await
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

/// Seed a signed decision row directly (bypasses the HTTP
/// create guard by construction) for drift/leniency shapes.
async fn seed_decision_direct(store: &paperclip_db::Store, seed: &Seed, options: Value) -> Uuid {
    let id = paperclip_domain::new_id();
    let spec = json!({
        "decisionId": id.to_string(),
        "options": options,
        "targetSnapshots": Value::Object(Default::default()),
    });
    let signed = sign_decision_spec(DECISION_SECRET, &spec);
    sqlx::query(
        "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, origin_run_id, \
         title, body, options_json, status, expires_at, signed_spec, \
         target_snapshots_json, continuation_policy, metadata_json, \
         created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'Seeded', 'Body', ?, 'open', '2999-01-01T00:00:00Z', ?, '{}', 'none', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(seed.company_a.to_string())
    .bind(seed.agent_a.to_string())
    .bind(seed.origin_issue.to_string())
    .bind(seed.run_a.to_string())
    .bind(serde_json::to_string(&options).expect("options json"))
    .bind(signed)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed decision");
    id
}

async fn seed_relation(
    store: &paperclip_db::Store,
    company_id: Uuid,
    blocker: Uuid,
    target: Uuid,
) -> String {
    let id = paperclip_domain::new_id();
    sqlx::query(
        "INSERT INTO issue_relations (id, company_id, issue_id, related_issue_id, type, created_at, updated_at) \
         VALUES (?, ?, ?, ?, 'blocks', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(blocker.to_string())
    .bind(target.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed relation");
    id.to_string()
}

async fn blockers_of(store: &paperclip_db::Store, target: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT issue_id FROM issue_relations WHERE related_issue_id = ? AND type = 'blocks' ORDER BY issue_id ASC",
    )
    .bind(target.to_string())
    .fetch_all(store.pool())
    .await
    .expect("blockers")
}

async fn comment_count(store: &paperclip_db::Store, issue_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_comments WHERE issue_id = ?")
        .bind(issue_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("comment count")
}

async fn set_assignee(
    store: &paperclip_db::Store,
    issue_id: Uuid,
    agent_id: Option<Uuid>,
    user_id: Option<&str>,
) {
    sqlx::query("UPDATE issues SET assignee_agent_id = ?, assignee_user_id = ? WHERE id = ?")
        .bind(agent_id.map(|id| id.to_string()))
        .bind(user_id.map(str::to_owned))
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("drift assignee");
}

// -- effect builders ------------------------------------------------------

fn effect_for(arm: &str, seed: &Seed, target: Uuid, remove_id: Uuid) -> Value {
    match arm {
        "comment_on_issue" => json!({
            "type": "comment_on_issue",
            "targetIssueId": target.to_string(),
            "staleness": "lenient",
            "bodyMarkdown": "Proceeding.",
        }),
        "update_issue_status" => json!({
            "type": "update_issue_status",
            "targetIssueId": target.to_string(),
            "staleness": "lenient",
            "status": "done",
        }),
        "assign_issue" => json!({
            "type": "assign_issue",
            "targetIssueId": target.to_string(),
            "staleness": "lenient",
            "assigneeAgentId": seed.agent_b.to_string(),
        }),
        _ => json!({
            "type": "resolve_blocker",
            "targetIssueId": target.to_string(),
            "staleness": "lenient",
            "removeBlockedByIssueIds": [remove_id.to_string()],
        }),
    }
}

fn assert_origin_deny(decided: &Value) {
    assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("failed"));
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(
        decided["executions"][0]["result"]["reason"],
        json!("deny_decision_intersection")
    );
    assert!(decided["executions"][0]["result"]["userReason"].is_null());
    assert_eq!(
        decided["executions"][0]["result"]["originReason"],
        json!("origin_agent_not_assignee")
    );
}

// -- tests ----------------------------------------------------------------

#[tokio::test]
async fn create_guard_403_per_arm_for_unassigned_other_and_user_targets() {
    let (router, store, seed) = setup().await;
    let remove_ok = make_issue(
        &store,
        seed.company_a,
        "Remove ok",
        Some(seed.agent_a),
        None,
    )
    .await;

    for arm in [
        "comment_on_issue",
        "update_issue_status",
        "assign_issue",
        "resolve_blocker",
    ] {
        // Unassigned, other-agent, and user-assigned targets
        // never sign (403 boundary error).
        for (label, agent, user) in [
            ("unassigned", None, None),
            ("other-agent", Some(seed.agent_b), None),
            ("user-assigned", None, Some("user-7")),
        ] {
            let target = make_issue(
                &store,
                seed.company_a,
                &format!("{arm} {label}"),
                agent,
                user,
            )
            .await;
            let (status, body) =
                create_decision_http(&router, &seed, effect_for(arm, &seed, target, remove_ok))
                    .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{arm} {label}: {body}");
            assert_eq!(body["error"], json!(BOUNDARY_ERROR), "{arm} {label}");
        }
        // Positively assigned to the origin agent: 201.
        let target = make_issue(
            &store,
            seed.company_a,
            &format!("{arm} assigned"),
            Some(seed.agent_a),
            None,
        )
        .await;
        let (status, created) =
            create_decision_http(&router, &seed, effect_for(arm, &seed, target, remove_ok)).await;
        assert_eq!(status, StatusCode::CREATED, "{arm} assigned: {created}");
    }

    // Resolve: assigned target but an unassigned in-company
    // remove id 403s at create (the guard covers remove ids).
    let target = make_issue(
        &store,
        seed.company_a,
        "Resolve target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let remove_bad = make_issue(&store, seed.company_a, "Remove bad", None, None).await;
    let (status, body) = create_decision_http(
        &router,
        &seed,
        effect_for("resolve_blocker", &seed, target, remove_bad),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY_ERROR));

    // Phase 17 (X16-8 closed): `create_issue` targets join
    // the guard — an unassigned target 403s at create (the
    // §8.1 flip of the former unguarded CREATED assertion).
    let plain = make_issue(&store, seed.company_a, "Plain parent", None, None).await;
    let (status, body) = create_decision_http(
        &router,
        &seed,
        json!({
            "type": "create_issue",
            "targetIssueId": plain.to_string(),
            "staleness": "lenient",
            "draft": { "title": "Spawned" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY_ERROR));

    // Positive control: an assigned target still signs.
    let (status, created) = create_decision_http(
        &router,
        &seed,
        json!({
            "type": "create_issue",
            "targetIssueId": seed.origin_issue.to_string(),
            "staleness": "lenient",
            "draft": { "title": "Spawned" },
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");

    // Bundles inherit the guard via `create_one`.
    let bundle_body = json!({
        "title": "Bundle",
        "summary": "Two decisions.",
        "decisions": [create_payload(effect_for(
            "comment_on_issue",
            &seed,
            remove_bad,
            remove_ok,
        ))],
    });
    let req = request(
        "POST",
        &format!("/api/companies/{}/decision-bundles", seed.company_a),
    )
    .header("authorization", format!("Bearer {}", seed.token_a))
    .header("x-paperclip-run-id", seed.run_a.to_string())
    .body(Body::from(bundle_body.to_string()))
    .expect("request");
    let (status, body) = send(router.clone(), req).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY_ERROR));

    // No board-origin exemption: a board POST create still
    // answers 403 "Agent run context required" (origin is
    // always a run-bound agent; pin 1/X16-2).
    let (status, body) = send_json(
        &router,
        "POST",
        &format!("/api/companies/{}/decisions", seed.company_a),
        create_payload(effect_for(
            "comment_on_issue",
            &seed,
            seed.origin_issue,
            remove_ok,
        )),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("Agent run context required"));
}

#[tokio::test]
async fn drifted_assignee_denies_at_decide_with_payload_untouched() {
    let (router, store, seed) = setup().await;

    // comment: drift to unassigned -> deny, no comment inserted.
    let target = make_issue(
        &store,
        seed.company_a,
        "Comment drift",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("comment_on_issue", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, None, None).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    assert_eq!(comment_count(&store, target).await, 0);

    // status: drift to another agent -> deny, status unchanged.
    let target = make_issue(
        &store,
        seed.company_a,
        "Status drift",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("update_issue_status", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, Some(seed.agent_b), None).await;
    let status_before: String = sqlx::query_scalar("SELECT status FROM issues WHERE id = ?")
        .bind(target.to_string())
        .fetch_one(store.pool())
        .await
        .expect("status before");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    let status_text: String = sqlx::query_scalar("SELECT status FROM issues WHERE id = ?")
        .bind(target.to_string())
        .fetch_one(store.pool())
        .await
        .expect("status text");
    assert_eq!(status_text, status_before);

    // assign: drift to unassigned -> deny, assignment not applied.
    let target = make_issue(
        &store,
        seed.company_a,
        "Assign drift",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("assign_issue", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, None, None).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    let after = store.get_issue(target).await.expect("target");
    assert_eq!(after.assignee_agent_id, None);
    assert_eq!(after.assignee_user_id, None);

    // resolve target: drift to a user assignee -> deny,
    // relations untouched.
    let target = make_issue(
        &store,
        seed.company_a,
        "Resolve drift",
        Some(seed.agent_a),
        None,
    )
    .await;
    let blocker = make_issue(
        &store,
        seed.company_a,
        "Resolve blocker",
        Some(seed.agent_a),
        None,
    )
    .await;
    seed_relation(&store, seed.company_a, blocker, target).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("resolve_blocker", &seed, target, blocker),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, None, Some("user-9")).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    assert_eq!(blockers_of(&store, target).await, vec![blocker.to_string()]);

    // resolve remove-id: target stays origin-assigned, the
    // remove blocker drifts -> same deny, relations untouched.
    let target = make_issue(
        &store,
        seed.company_a,
        "Resolve drift 2",
        Some(seed.agent_a),
        None,
    )
    .await;
    let blocker = make_issue(
        &store,
        seed.company_a,
        "Resolve blocker 2",
        Some(seed.agent_a),
        None,
    )
    .await;
    seed_relation(&store, seed.company_a, blocker, target).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("resolve_blocker", &seed, target, blocker),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, blocker, None, None).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    assert_eq!(blockers_of(&store, target).await, vec![blocker.to_string()]);
}

#[tokio::test]
async fn resolve_foreign_and_missing_remove_ids_stay_noop_executed() {
    let (router, store, seed) = setup().await;
    let target = make_issue(
        &store,
        seed.company_a,
        "Leniency target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let b1 = make_issue(
        &store,
        seed.company_a,
        "Leniency blocker 1",
        Some(seed.agent_a),
        None,
    )
    .await;
    let b2 = make_issue(&store, seed.company_a, "Leniency blocker 2", None, None).await;
    let foreign = make_issue(&store, seed.company_b, "Foreign issue", None, None).await;
    let missing = paperclip_domain::new_id();
    seed_relation(&store, seed.company_a, b1, target).await;
    seed_relation(&store, seed.company_a, b2, target).await;

    // Seeded directly: cross-company/missing remove ids can
    // only arrive via a drifted/seeded spec. Both stay no-op
    // (X16-3 leniency); the in-company assigned remove executes.
    let options = json!([{
        "id": "go", "label": "Go",
        "effects": [{
            "type": "resolve_blocker",
            "targetIssueId": target.to_string(),
            "staleness": "lenient",
            "removeBlockedByIssueIds": [
                b1.to_string(),
                foreign.to_string(),
                missing.to_string(),
            ],
        }],
    }]);
    let decision_id = seed_decision_direct(&store, &seed, options).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(decided["executions"][0]["error"], Value::Null);
    assert_eq!(
        decided["executions"][0]["result"]["removedBlockedByIssueIds"],
        json!([b1.to_string(), foreign.to_string(), missing.to_string()])
    );
    assert_eq!(blockers_of(&store, target).await, vec![b2.to_string()]);
}

#[tokio::test]
async fn assign_combined_deny_is_decider_first_then_operator_origin_deny() {
    let (router, store, seed) = setup().await;
    let member_token = seed_decider_key(
        &store,
        seed.company_a,
        "member@example.com",
        None,
        "member-key-x1",
    )
    .await;
    let operator_token = seed_decider_key(
        &store,
        seed.company_a,
        "operator@example.com",
        Some("operator"),
        "operator-key-x1",
    )
    .await;

    // Member without `tasks:assign` + drifted origin: the
    // executor decider half answers first (`userReason`
    // only, X16-9 executor-first recording).
    let target = make_issue(
        &store,
        seed.company_a,
        "Combined member",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("assign_issue", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, None, None).await;
    let (status, decided) = decide_with_token(&router, decision_id, &member_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deny_decision_intersection")
    );
    assert_eq!(
        decided["executions"][0]["result"]["userReason"],
        json!("deny_tasks_assign")
    );
    assert!(decided["executions"][0]["result"]["originReason"].is_null());
    let after = store.get_issue(target).await.expect("target");
    assert_eq!(after.assignee_agent_id, None);

    // Operator (holds `tasks:assign`) + same drift: the
    // store origin half answers (`originReason` only).
    let target = make_issue(
        &store,
        seed.company_a,
        "Combined operator",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("assign_issue", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target, None, None).await;
    let (status, decided) = decide_with_token(&router, decision_id, &operator_token).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    let after = store.get_issue(target).await.expect("target");
    assert_eq!(after.assignee_agent_id, None);
}

#[tokio::test]
async fn positively_assigned_happy_path_still_executes() {
    let (router, store, seed) = setup().await;
    let target = make_issue(
        &store,
        seed.company_a,
        "Happy target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        effect_for("comment_on_issue", &seed, target, target),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    assert_eq!(comment_count(&store, target).await, 1);
}

// -- Phase 17 Y1 create_issue guard (relocated by GAP-FIX from
// the former standalone `routes_phase17_create_align.rs` per
// contract section 4: no new Y1 test file) -------------------

fn create_issue_effect(target: Uuid, draft: Value) -> Value {
    json!({
        "type": "create_issue",
        "targetIssueId": target.to_string(),
        "staleness": "lenient",
        "draft": draft,
    })
}

async fn issue_count(store: &paperclip_db::Store, company_id: Uuid) -> usize {
    store
        .list_issues(company_id, None, None)
        .await
        .expect("issues")
        .len()
}

async fn relation_count(store: &paperclip_db::Store) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_relations")
        .fetch_one(store.pool())
        .await
        .expect("relation count")
}

fn assert_create_boundary(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!(BOUNDARY_ERROR));
}

#[tokio::test]
async fn create_issue_guard_403_unassigned_user_other_blocker_parent() {
    let (router, store, seed) = setup().await;
    let assigned = make_issue(&store, seed.company_a, "Assigned", Some(seed.agent_a), None).await;
    // Unassigned target.
    let plain = make_issue(&store, seed.company_a, "Plain", None, None).await;
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(plain, json!({ "title": "X" })),
    )
    .await;
    assert_create_boundary(status, &body);
    // User-assigned target.
    let user_target = make_issue(&store, seed.company_a, "User target", None, Some("user-7")).await;
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(user_target, json!({ "title": "X" })),
    )
    .await;
    assert_create_boundary(status, &body);
    // Assigned target, unassigned blocker only.
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(
            assigned,
            json!({ "title": "X", "blockedByIssueIds": [plain.to_string()] }),
        ),
    )
    .await;
    assert_create_boundary(status, &body);
    // Assigned target, user-assigned parent.
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(
            assigned,
            json!({ "title": "X", "parentId": user_target.to_string() }),
        ),
    )
    .await;
    assert_create_boundary(status, &body);
    // Assigned target, other-agent blocker.
    let other = make_issue(
        &store,
        seed.company_a,
        "Other blocker",
        Some(seed.agent_b),
        None,
    )
    .await;
    let (status, body) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(
            assigned,
            json!({ "title": "X", "blockedByIssueIds": [other.to_string()] }),
        ),
    )
    .await;
    assert_create_boundary(status, &body);
    // Bundle inherits the guard via `create_one`.
    let bundle = json!({
        "title": "Bundle",
        "summary": "Two decisions.",
        "decisions": [create_payload(create_issue_effect(
            assigned,
            json!({ "title": "X", "blockedByIssueIds": [plain.to_string()] }),
        ))],
    });
    let req = request(
        "POST",
        &format!("/api/companies/{}/decision-bundles", seed.company_a),
    )
    .header("authorization", format!("Bearer {}", seed.token_a))
    .header("x-paperclip-run-id", seed.run_a.to_string())
    .body(Body::from(bundle.to_string()))
    .expect("request");
    let (status, body) = send(router.clone(), req).await;
    assert_create_boundary(status, &body);
}

#[tokio::test]
async fn create_issue_assigned_happy_executes_and_drift_denies() {
    let (router, store, seed) = setup().await;
    let target = make_issue(
        &store,
        seed.company_a,
        "Happy target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let parent = make_issue(
        &store,
        seed.company_a,
        "Happy parent",
        Some(seed.agent_a),
        None,
    )
    .await;
    let blocker = make_issue(
        &store,
        seed.company_a,
        "Happy blocker",
        Some(seed.agent_a),
        None,
    )
    .await;
    let before = issue_count(&store, seed.company_a).await;
    let draft = json!({
        "title": "Spawned happy",
        "parentId": parent.to_string(),
        "blockedByIssueIds": [blocker.to_string()],
    });
    let (status, created) =
        create_decision_http(&router, &seed, create_issue_effect(target, draft)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("executed"));
    let result = decided["executions"][0]["result"]
        .as_object()
        .expect("result");
    assert_eq!(result.len(), 1, "{decided}");
    assert!(result["issueId"].as_str().is_some());
    assert_eq!(issue_count(&store, seed.company_a).await, before + 1);
    assert_eq!(relation_count(&store).await, 1);

    // Drift: assigned at create, blocker drifted to a user
    // assignee before decide -> in-tx deny, no new issue.
    let target2 = make_issue(
        &store,
        seed.company_a,
        "Drift target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let blocker2 = make_issue(
        &store,
        seed.company_a,
        "Drift blocker",
        Some(seed.agent_a),
        None,
    )
    .await;
    let before2 = issue_count(&store, seed.company_a).await;
    let rel_before = relation_count(&store).await;
    let draft2 = json!({
        "title": "Drift child",
        "blockedByIssueIds": [blocker2.to_string()],
    });
    let (status, created) =
        create_decision_http(&router, &seed, create_issue_effect(target2, draft2)).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision2: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, blocker2, None, Some("user-9")).await;
    let (status, decided) = decide_http(&router, decision2).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before2);
    assert_eq!(relation_count(&store).await, rel_before);

    // Drift to unassigned on the target itself: same deny.
    let target3 = make_issue(
        &store,
        seed.company_a,
        "Drift target 3",
        Some(seed.agent_a),
        None,
    )
    .await;
    let before3 = issue_count(&store, seed.company_a).await;
    let (status, created) = create_decision_http(
        &router,
        &seed,
        create_issue_effect(target3, json!({ "title": "Drift child 3" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let decision3: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
    set_assignee(&store, target3, None, None).await;
    let (status, decided) = decide_http(&router, decision3).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_origin_deny(&decided);
    assert_eq!(issue_count(&store, seed.company_a).await, before3);
}

#[tokio::test]
async fn strict_create_issue_missing_snapshot_defers_without_issue() {
    let (router, store, seed) = setup().await;
    // Both refs origin-assigned (origin predicate passes), but
    // the signed spec carries NO target snapshots
    // (`seed_decision_direct` stamps `{}`): a strict effect
    // missing a referenced stamp is drift -> loud deferred
    // row, no issue. GAP-FIX: never call the store op
    // stamp-less (that read as lenient and executed).
    let target = make_issue(
        &store,
        seed.company_a,
        "Strict target",
        Some(seed.agent_a),
        None,
    )
    .await;
    let blocker = make_issue(
        &store,
        seed.company_a,
        "Strict blocker",
        Some(seed.agent_a),
        None,
    )
    .await;
    let before = issue_count(&store, seed.company_a).await;
    let options = json!([{
        "id": "go", "label": "Go",
        "effects": [{
            "type": "create_issue",
            "targetIssueId": target.to_string(),
            "staleness": "strict",
            "draft": {
                "title": "Strict child",
                "blockedByIssueIds": [blocker.to_string()],
            },
        }],
    }]);
    let decision_id = seed_decision_direct(&store, &seed, options).await;
    let (status, decided) = decide_http(&router, decision_id).await;
    assert_eq!(status, StatusCode::OK, "{decided}");
    assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
    assert_eq!(decided["executions"][0]["status"], json!("failed"));
    assert_eq!(
        decided["executions"][0]["error"],
        json!("deferred_effect_type")
    );
    assert_eq!(
        decided["executions"][0]["result"]["reason"],
        json!("deferred_effect_type")
    );
    assert_eq!(
        decided["executions"][0]["result"]["effectType"],
        json!("create_issue")
    );
    assert_eq!(issue_count(&store, seed.company_a).await, before);
    assert_eq!(relation_count(&store).await, 0);
}
