//! Phase 14 U1 verdict-create reachability (contract
//! `docs/plans/2026-12-09-phase14-contract.md` section 5.1):
//! `request_item_verdicts` creatable via
//! `POST /api/issues/{id}/interactions`, end-to-end
//! create -> submit-verdicts over HTTP, pinned shape refusals,
//! idempotency, gates, closed-issue presentation, stale-target
//! payload-level flip, and accept/reject staying loud 422.
//!
//! Oneshot against an in-memory store the test itself creates;
//! no ports bound. Board via the `local_trusted` loopback-peer
//! seam, agents via Bearer keys, assignee via a minted run token.

use std::collections::HashMap;
use std::net::SocketAddr;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use paperclip_db::{NewIssue, Store};
use paperclip_domain::{AdapterType, AgentRole, IssuePriority, new_id, now};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_mcp4;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TEST_SECRET: &str = "phase14-verdicts-test-secret-0123456789";

fn auth_config() -> Config {
    let mut vars: HashMap<&str, String> = HashMap::new();
    vars.insert("PAPERCLIP_DEPLOYMENT_MODE", "authenticated".to_owned());
    vars.insert("PAPERCLIP_SIGNING_SECRET", TEST_SECRET.to_owned());
    Config::from_getter(|k| vars.get(k).cloned()).expect("test config")
}

fn board_config() -> Config {
    Config::from_getter(|_| None).expect("local_trusted config")
}

fn run_config() -> Config {
    Config::from_getter(|key| match key {
        "PAPERCLIP_SIGNING_SECRET" => Some(TEST_SECRET.to_owned()),
        _ => None,
    })
    .expect("run-token config")
}

fn router(state: AppState) -> axum::Router {
    routes_mcp4::routes().with_state(state)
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

struct Seed {
    store: Store,
    board: axum::Router,
    auth: axum::Router,
    run: axum::Router,
    agent_b: Uuid,
    issue_a: Uuid,
    token_a: String,
    run_b: Uuid,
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
    store
        .create_issue(
            company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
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

async fn make_run(store: &Store, company_id: Uuid, agent_id: Uuid, issue_id: Uuid) -> Uuid {
    let id = new_id();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
         VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(issue_id.to_string())
    .bind("2026-01-01T00:00:00Z")
    .bind("2026-01-01T00:00:00Z")
    .execute(store.pool())
    .await
    .expect("run row");
    id
}

async fn set_status(store: &Store, issue_id: Uuid, status: &str) {
    sqlx::query("UPDATE issues SET status = ? WHERE id = ?")
        .bind(status)
        .bind(issue_id.to_string())
        .execute(store.pool())
        .await
        .expect("set status");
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
    let _agent_a2 = make_agent(&store, company_a.id, "Reviewer", "key-a2").await;
    let agent_b = make_agent(&store, company_b.id, "Outsider", "key-b").await;
    let issue_a = make_issue(&store, company_a.id, "Issue A", Some(agent_a)).await;
    let run_a = make_run(&store, company_a.id, agent_a, issue_a).await;
    let token_a = mint_run_token(
        TEST_SECRET.as_bytes(),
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
            now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    let issue_b = make_issue(&store, company_b.id, "Issue B", None).await;
    let run_b = make_run(&store, company_b.id, agent_b, issue_b).await;
    Seed {
        board: router(AppState::new(store.clone(), board_config())),
        auth: router(AppState::new(store.clone(), auth_config())),
        run: router(AppState::new(store.clone(), run_config())),
        store,
        agent_b,
        issue_a,
        token_a,
        run_b,
    }
}

fn interactions_uri(issue: Uuid) -> String {
    format!("/api/issues/{issue}/interactions")
}

fn valid_payload() -> Value {
    json!({
        "version": 1,
        "prompt": "Review?",
        "items": [
            { "id": "a", "label": "A" },
            { "id": "b", "label": "B" },
        ],
    })
}

async fn create_verdicts(seed: &Seed, issue: Uuid, payload: Value) -> (StatusCode, Value) {
    send(
        seed.board.clone(),
        "POST",
        &interactions_uri(issue),
        None,
        Some(json!({ "kind": "request_item_verdicts", "payload": payload })),
    )
    .await
}

#[tokio::test]
async fn e2e_create_then_submit_verdicts_chain() {
    let seed = setup().await;

    // Board create, minimal valid payload: 201 pending with the
    // named defaults inserted into the stored payload.
    let (status, body) = create_verdicts(&seed, seed.issue_a, valid_payload()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["kind"], json!("request_item_verdicts"));
    assert_eq!(body["status"], json!("pending"));
    assert_eq!(body["continuationPolicy"], json!("wake_assignee"));
    assert_eq!(body["payload"]["verdicts"], json!(["approve", "reject"]));
    assert_eq!(body["payload"]["requireReasonOn"], json!(["reject"]));
    assert_eq!(body["payload"]["allowBulkApprove"], json!(true));
    assert_eq!(body["payload"]["supersedeOnUserComment"], json!(false));
    let interaction = body["id"].as_str().expect("interaction id").to_owned();
    let uri = format!(
        "/api/issues/{}/interactions/{interaction}/verdicts",
        seed.issue_a
    );

    // Partial submit: still pending, incomplete.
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

    // Reject without the required reason: 422.
    let (status, _) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({ "verdicts": [{ "id": "b", "verdict": "reject" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Reject with reason completes the request; result items stay
    // in payload order.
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
    let ids: Vec<&str> = body["result"]["items"]
        .as_array()
        .expect("items")
        .iter()
        .map(|item| item["id"].as_str().expect("item id"))
        .collect();
    assert_eq!(ids, ["a", "b"]);

    // Assignee agent via run token may also create.
    let (status, body) = send(
        seed.run.clone(),
        "POST",
        &interactions_uri(seed.issue_a),
        Some(&seed.token_a),
        Some(json!({ "kind": "request_item_verdicts", "payload": valid_payload() })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["kind"], json!("request_item_verdicts"));
    assert_eq!(body["status"], json!("pending"));
}

#[tokio::test]
async fn shape_refusals_matrix() {
    let seed = setup().await;
    let long_prompt = "x".repeat(1001);
    let long_details = "x".repeat(20_001);
    let long_text = "x".repeat(20_001);
    let many_items: Vec<Value> = (0..201)
        .map(|i| json!({ "id": format!("i{i}"), "label": "L" }))
        .collect();

    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut case = |name: &'static str, mutate: &dyn Fn(&mut Value)| {
        let mut payload = valid_payload();
        mutate(&mut payload);
        cases.push((name, payload));
    };
    case("version not 1", &|p| p["version"] = json!(2));
    case("prompt blank", &|p| p["prompt"] = json!("   "));
    case("prompt over 1000", &|p| p["prompt"] = json!(long_prompt));
    case("detailsMarkdown over 20000", &|p| {
        p["detailsMarkdown"] = json!(long_details)
    });
    case("detailsMarkdown non-string", &|p| {
        p["detailsMarkdown"] = json!(123)
    });
    case("items missing", &|p| {
        p.as_object_mut().expect("payload").remove("items");
    });
    case("items empty", &|p| p["items"] = json!([]));
    case("items 201", &|p| p["items"] = json!(many_items));
    case("duplicate item id", &|p| {
        p["items"] = json!([
            { "id": "a", "label": "A" },
            { "id": "a", "label": "again" },
        ])
    });
    case("item id blank", &|p| p["items"][0]["id"] = json!("  "));
    case("item id over 120", &|p| {
        p["items"][0]["id"] = json!("x".repeat(121))
    });
    case("item label blank", &|p| p["items"][0]["label"] = json!(""));
    case("item label over 120", &|p| {
        p["items"][0]["label"] = json!("x".repeat(121))
    });
    case("description over 500", &|p| {
        p["items"][0]["description"] = json!("x".repeat(501))
    });
    case("previewMarkdown over 20000", &|p| {
        p["items"][0]["previewMarkdown"] = json!(long_text)
    });
    case("href protocol-relative", &|p| {
        p["items"][0]["href"] = json!("//evil.example/x")
    });
    case("href javascript scheme", &|p| {
        p["items"][0]["href"] = json!("javascript:alert(1)")
    });
    case("href over 2000", &|p| {
        p["items"][0]["href"] = json!(format!("/{}", "x".repeat(2000)))
    });
    case("attachmentId not a guid", &|p| {
        p["items"][0]["attachmentId"] = json!("nope")
    });
    case("per-item target bad type", &|p| {
        p["items"][0]["target"] = json!({ "type": "bogus", "key": "k" })
    });
    case("payload target bad type", &|p| {
        p["target"] = json!({ "type": "bogus", "key": "k" })
    });
    case("verdicts empty", &|p| p["verdicts"] = json!([]));
    case("verdicts len 1 approve only", &|p| {
        p["verdicts"] = json!(["approve"])
    });
    case("verdicts len 4", &|p| {
        p["verdicts"] = json!(["approve", "reject", "defer", "approve"])
    });
    case("verdicts duplicate", &|p| {
        p["verdicts"] = json!(["approve", "reject", "reject"])
    });
    case("verdicts reject+defer missing approve", &|p| {
        p["verdicts"] = json!(["reject", "defer"])
    });
    case("verdicts unknown value", &|p| {
        p["verdicts"] = json!(["approve", "nope"])
    });
    case("requireReasonOn duplicate", &|p| {
        p["requireReasonOn"] = json!(["reject", "reject"])
    });
    case("requireReasonOn len 4", &|p| {
        p["requireReasonOn"] = json!(["approve", "reject", "defer", "approve"])
    });
    case("requireReasonOn unknown", &|p| {
        p["requireReasonOn"] = json!(["nope"])
    });
    case("requireReasonOn not enabled", &|p| {
        p["requireReasonOn"] = json!(["defer"])
    });
    case("reasonLabel over 160", &|p| {
        p["reasonLabel"] = json!("x".repeat(161))
    });
    case("allowBulkApprove non-bool", &|p| {
        p["allowBulkApprove"] = json!("yes")
    });
    case("supersedeOnUserComment non-bool", &|p| {
        p["supersedeOnUserComment"] = json!(1)
    });

    for (name, payload) in &cases {
        let (status, body) = create_verdicts(&seed, seed.issue_a, payload.clone()).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "case {name}: {body}"
        );
    }

    // Any non-null qualityReview binding refuses loudly with the
    // pinned message (never a fake-success unbound row).
    let mut payload = valid_payload();
    payload["items"][0]["qualityReview"] = json!({ "key": "gate-1" });
    let (status, body) = create_verdicts(&seed, seed.issue_a, payload).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let message = body["error"].as_str().expect("error message");
    assert!(
        message.contains("quality review binding is not supported"),
        "{message}"
    );
}

#[tokio::test]
async fn boundary_shapes_are_accepted() {
    let seed = setup().await;

    // Exactly 200 items.
    let items: Vec<Value> = (0..200)
        .map(|i| json!({ "id": format!("i{i}"), "label": "L" }))
        .collect();
    let mut payload = valid_payload();
    payload["items"] = json!(items);
    let (status, body) = create_verdicts(&seed, seed.issue_a, payload).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Full verdict set with defer-gated reason.
    let mut payload = valid_payload();
    payload["verdicts"] = json!(["approve", "reject", "defer"]);
    payload["requireReasonOn"] = json!(["defer"]);
    let (status, body) = create_verdicts(&seed, seed.issue_a, payload).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["payload"]["requireReasonOn"], json!(["defer"]));

    // Empty requireReasonOn is allowed.
    let mut payload = valid_payload();
    payload["requireReasonOn"] = json!([]);
    let (status, body) = create_verdicts(&seed, seed.issue_a, payload).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["payload"]["requireReasonOn"], json!([]));
}

#[tokio::test]
async fn idempotency_replay_and_conflict() {
    let seed = setup().await;
    let uri = interactions_uri(seed.issue_a);
    let request = json!({
        "kind": "request_item_verdicts",
        "idempotencyKey": "vk-1",
        "payload": valid_payload(),
    });
    let (status, first) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(request.clone()),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{first}");
    let (status, replay) = send(seed.board.clone(), "POST", &uri, None, Some(request)).await;
    assert_eq!(status, StatusCode::CREATED, "{replay}");
    assert_eq!(replay["id"], first["id"]);

    // Same key, different items: loud conflict.
    let mut different = valid_payload();
    different["items"] = json!([{ "id": "only", "label": "Only" }]);
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &uri,
        None,
        Some(json!({
            "kind": "request_item_verdicts",
            "idempotencyKey": "vk-1",
            "payload": different,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
}

#[tokio::test]
async fn create_gates() {
    let seed = setup().await;
    let uri = interactions_uri(seed.issue_a);
    let valid_body = || json!({ "kind": "request_item_verdicts", "payload": valid_payload() });

    // Cross-company agent: 404 (no oracle).
    let (status, _) = send(
        seed.auth.clone(),
        "POST",
        &uri,
        Some("key-b"),
        Some(valid_body()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Anonymous: 401.
    let (status, _) = send(seed.auth.clone(), "POST", &uri, None, Some(valid_body())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Non-assignee same-company agent: 403.
    let (status, _) = send(
        seed.auth.clone(),
        "POST",
        &uri,
        Some("key-a2"),
        Some(valid_body()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

async fn assert_hidden_interaction_reference(
    router: &axum::Router,
    uri: &str,
    key: Option<&str>,
    field: &str,
    foreign_id: Uuid,
) {
    let create_with = |id| {
        let mut body = json!({ "kind": "request_item_verdicts", "payload": valid_payload() });
        body[field] = json!(id);
        send(router.clone(), "POST", uri, key, Some(body))
    };
    let missing = create_with(Uuid::new_v4()).await;
    let foreign = create_with(foreign_id).await;
    assert_eq!(missing.0, StatusCode::UNPROCESSABLE_ENTITY, "{missing:?}");
    assert_eq!(missing.1["error"], format!("{field} was not found"));
    assert_eq!(foreign, missing);
}

#[tokio::test]
async fn foreign_addressee_agent_looks_missing() {
    let seed = setup().await;
    assert_hidden_interaction_reference(
        &seed.board,
        &interactions_uri(seed.issue_a),
        None,
        "addresseeAgentId",
        seed.agent_b,
    )
    .await;
}

#[tokio::test]
async fn foreign_source_run_looks_missing_for_board() {
    let seed = setup().await;
    assert_hidden_interaction_reference(
        &seed.board,
        &interactions_uri(seed.issue_a),
        None,
        "sourceRunId",
        seed.run_b,
    )
    .await;
}

#[tokio::test]
async fn foreign_source_run_looks_missing_for_api_key_agent() {
    let seed = setup().await;
    assert_hidden_interaction_reference(
        &seed.auth,
        &interactions_uri(seed.issue_a),
        Some("key-a"),
        "sourceRunId",
        seed.run_b,
    )
    .await;
}

#[tokio::test]
async fn closed_issue_conflict_and_expired_presentation() {
    let seed = setup().await;
    let (status, created) = create_verdicts(&seed, seed.issue_a, valid_payload()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let interaction = created["id"].as_str().expect("interaction id").to_owned();

    set_status(&seed.store, seed.issue_a, "done").await;

    // Fresh creates on a closed issue conflict.
    let (status, body) = create_verdicts(&seed, seed.issue_a, valid_payload()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    // The pending row presents expired with the verdicts
    // administrative outcome on read.
    let (status, body) = send(
        seed.board.clone(),
        "GET",
        &interactions_uri(seed.issue_a),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let row = body
        .as_array()
        .expect("interaction list")
        .iter()
        .find(|row| row["id"].as_str() == Some(interaction.as_str()))
        .expect("verdicts row");
    assert_eq!(row["status"], json!("expired"));
    assert_eq!(row["result"]["outcome"], json!("issue_closed"));
    assert_eq!(row["result"]["complete"], json!(false));
    assert_eq!(row["result"]["items"], json!([]));
}

#[tokio::test]
async fn accept_and_reject_stay_loud_422_on_verdicts_kind() {
    let seed = setup().await;
    let (status, created) = create_verdicts(&seed, seed.issue_a, valid_payload()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let interaction = created["id"].as_str().expect("interaction id");
    for verb in ["accept", "reject"] {
        let uri = format!(
            "/api/issues/{}/interactions/{interaction}/{verb}",
            seed.issue_a
        );
        let (status, body) = send(seed.board.clone(), "POST", &uri, None, Some(json!({}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{verb}: {body}");
    }
}

#[tokio::test]
async fn stale_payload_target_flips_verdicts_preserving_items() {
    let seed = setup().await;
    let doc_uri = format!("/api/issues/{}/documents/plan", seed.issue_a);
    let (status, body) = send(
        seed.board.clone(),
        "PUT",
        &doc_uri,
        None,
        Some(json!({ "format": "markdown", "body": "v1" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let rev1 = body["latestRevisionId"].as_str().expect("rev1").to_owned();

    // Payload-level target row flips; per-item-target-only row and
    // items already verdicted are handled per the pin.
    let mut payload = valid_payload();
    payload["target"] = json!({
        "type": "issue_document", "key": "plan", "revisionId": rev1,
    });
    let (status, created) = create_verdicts(&seed, seed.issue_a, payload).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let targeted = created["id"].as_str().expect("interaction id").to_owned();

    let mut item_targeted = valid_payload();
    item_targeted["items"][0]["target"] = json!({
        "type": "issue_document", "key": "plan", "revisionId": rev1,
    });
    let (status, created) = create_verdicts(&seed, seed.issue_a, item_targeted).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let per_item = created["id"].as_str().expect("interaction id").to_owned();

    // Partial verdict lands on the targeted row before the flip.
    let submit_uri = format!(
        "/api/issues/{}/interactions/{targeted}/verdicts",
        seed.issue_a
    );
    let (status, body) = send(
        seed.board.clone(),
        "POST",
        &submit_uri,
        None,
        Some(json!({ "verdicts": [{ "id": "a", "verdict": "approve" }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("pending"));

    // Superseding revision flips the payload-target row only.
    let (status, body) = send(
        seed.board.clone(),
        "PUT",
        &doc_uri,
        None,
        Some(json!({
            "format": "markdown", "body": "v2", "baseRevisionId": rev1,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        seed.board.clone(),
        "GET",
        &interactions_uri(seed.issue_a),
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body.as_array().expect("interaction list");
    let flipped = rows
        .iter()
        .find(|row| row["id"].as_str() == Some(targeted.as_str()))
        .expect("targeted row");
    assert_eq!(flipped["status"], json!("expired"));
    assert_eq!(flipped["result"]["outcome"], json!("stale_target"));
    assert_eq!(flipped["result"]["complete"], json!(false));
    let items = flipped["result"]["items"].as_array().expect("items");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], json!("a"));
    assert_eq!(flipped["result"]["staleTarget"]["revisionId"], json!(rev1));

    let untouched = rows
        .iter()
        .find(|row| row["id"].as_str() == Some(per_item.as_str()))
        .expect("per-item row");
    assert_eq!(untouched["status"], json!("pending"));
}
