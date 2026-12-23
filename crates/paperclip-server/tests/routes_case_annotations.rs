//! Case annotations (Phase 12 S4): the seven annotation
//! routes over case documents — gate order, create/comment/
//! patch/reaction vertical, triple scoping, and PUT remap.
//! Loopback oneshot only; in-memory store created by the test.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};

use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_case_annotations::routes as annotation_routes;
use paperclip_server::routes_case_documents::routes as document_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

fn request(method: Method, uri: &str, body: Value) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(peer()));
    req
}

async fn send(router: axum::Router, method: Method, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .oneshot(request(method, uri, body))
        .await
        .expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn setup(enabled: bool) -> (axum::Router, paperclip_db::Store, Uuid, Uuid) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let company = store.create_company("Acme", "ACM").await.expect("company");
    let agent = store
        .create_agent(
            company.id,
            "Author",
            paperclip_domain::AgentRole::Engineer,
            &paperclip_domain::AdapterType::new("process").expect("adapter"),
            &json!({}),
            Some("user-1"),
            false,
        )
        .await
        .expect("agent");
    if enabled {
        store
            .set_instance_experimental(&json!({ "enableCases": true }))
            .await
            .expect("flag on");
    }
    let vars: HashMap<&str, String> = HashMap::new();
    let config = Config::from_getter(|key| vars.get(key).cloned()).expect("test config");
    let state = AppState::new(store.clone(), config);
    let router = axum::Router::new()
        .merge(document_routes())
        .merge(annotation_routes())
        .with_state(state);
    (router, store, company.id, agent.id)
}

async fn seed_case_document(
    store: &paperclip_db::Store,
    company_id: Uuid,
    agent_id: Uuid,
    key: &str,
    body: &str,
) -> (Uuid, String, i64) {
    let (case, _) = store
        .create_case_upsert(
            company_id,
            &json!({
                "caseType": "incident",
                "key": format!("case-{key}"),
                "title": "Outage",
                "createdByAgentId": agent_id.to_string(),
            }),
        )
        .await
        .expect("case");
    let case_id: Uuid = case["id"].as_str().expect("case id").parse().expect("uuid");
    store
        .put_case_document(
            company_id,
            case_id,
            key,
            None,
            "markdown",
            body,
            None,
            None,
            "user",
            Some("local-board"),
            None,
            None,
        )
        .await
        .expect("put document");
    let document = store
        .get_case_document(company_id, case_id, key)
        .await
        .expect("get document")
        .expect("document row");
    let revision_id = document["latestRevisionId"]
        .as_str()
        .expect("revision id")
        .to_owned();
    let revision_number = document["latestRevisionNumber"]
        .as_i64()
        .expect("revision number");
    (case_id, revision_id, revision_number)
}

fn selector() -> Value {
    json!({
        "quote": { "exact": "brave", "prefix": "Hello ", "suffix": " new" },
        "position": {
            "normalizedStart": 6, "normalizedEnd": 11,
            "markdownStart": 6, "markdownEnd": 11
        }
    })
}

#[tokio::test]
async fn case_annotation_vertical_scoping_and_remap() {
    // Flag off first: 404 cases_disabled before anything else.
    let (router, store, company_id, agent_id) = setup(false).await;
    let (case_id, _rev, _num) = seed_case_document(
        &store,
        company_id,
        agent_id,
        "notes",
        "Hello brave new world.",
    )
    .await;
    let base = format!("/api/cases/{case_id}/documents/notes");
    let (status, body) = send(
        router.clone(),
        Method::GET,
        &format!("{base}/annotations"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("cases_disabled"));

    drop(router);
    let (router, store, company_id, agent_id) = setup(true).await;
    let (case_id, revision_id, revision_number) = seed_case_document(
        &store,
        company_id,
        agent_id,
        "notes",
        "Hello brave new world.",
    )
    .await;
    let base = format!("/api/cases/{case_id}/documents/notes");
    let annotations_uri = format!("{base}/annotations");

    // Missing document -> 404; bad key -> 422.
    let (status, _) = send(
        router.clone(),
        Method::GET,
        &format!("/api/cases/{case_id}/documents/absent/annotations"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send(
        router.clone(),
        Method::GET,
        &format!("/api/cases/{case_id}/documents/bad%20key/annotations"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Create happy path (issueCommentId accepted-ignored).
    let (status, created) = send(
        router.clone(),
        Method::POST,
        &annotations_uri,
        json!({
            "baseRevisionId": revision_id,
            "baseRevisionNumber": revision_number,
            "selector": selector(),
            "body": "first note",
            "issueCommentId": Uuid::new_v4().to_string(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["caseId"], json!(case_id.to_string()));
    assert_eq!(created["issueId"], Value::Null);
    let thread_id = created["id"].as_str().expect("thread id").to_owned();
    let comment_id = created["comments"][0]["id"]
        .as_str()
        .expect("comment id")
        .to_owned();
    assert_eq!(created["comments"][0]["body"], json!("first note"));
    assert_eq!(created["comments"][0]["authorType"], json!("user"));
    assert_eq!(created["comments"][0]["caseId"], json!(case_id.to_string()));
    assert_eq!(
        created["comments"][0]["issueCommentId"],
        Value::Null,
        "case link forced null"
    );

    // Stale base revision -> 409; unknown key -> 422.
    let (status, _) = send(
        router.clone(),
        Method::POST,
        &annotations_uri,
        json!({
            "baseRevisionId": revision_id,
            "baseRevisionNumber": revision_number + 9,
            "selector": selector(),
            "body": "stale",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, _) = send(
        router.clone(),
        Method::POST,
        &annotations_uri,
        json!({
            "baseRevisionId": revision_id,
            "baseRevisionNumber": revision_number,
            "selector": selector(),
            "body": "x",
            "authorAgentId": agent_id.to_string(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // List + get one (triple scoped).
    let (status, listed) = send(
        router.clone(),
        Method::GET,
        &format!("{annotations_uri}?includeComments=true"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{listed}");
    assert_eq!(listed.as_array().expect("array").len(), 1, "{listed}");
    assert_eq!(listed[0]["comments"][0]["body"], json!("first note"));
    let (status, one) = send(
        router.clone(),
        Method::GET,
        &format!("{annotations_uri}/{thread_id}"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{one}");
    // Same thread id under a different document key -> 404.
    seed_case_document(&store, company_id, agent_id, "other", "Other body text.").await;
    let (status, _) = send(
        router.clone(),
        Method::GET,
        &format!("/api/cases/{case_id}/documents/other/annotations/{thread_id}"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Add comment + patch resolve/reopen.
    let (status, comment) = send(
        router.clone(),
        Method::POST,
        &format!("{annotations_uri}/{thread_id}/comments"),
        json!({ "body": "second note" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{comment}");
    assert_eq!(comment["authorType"], json!("user"));
    let (status, patched) = send(
        router.clone(),
        Method::PATCH,
        &format!("{annotations_uri}/{thread_id}"),
        json!({ "status": "resolved" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"], json!("resolved"));
    let (_status, listed) = send(
        router.clone(),
        Method::GET,
        &format!("{annotations_uri}?status=open"),
        json!(null),
    )
    .await;
    assert_eq!(listed.as_array().expect("array").len(), 0, "{listed}");
    let (status, patched) = send(
        router.clone(),
        Method::PATCH,
        &format!("{annotations_uri}/{thread_id}"),
        json!({ "status": "open" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{patched}");
    assert_eq!(patched["status"], json!("open"));

    // Reactions: add (idempotent), invalid 422, remove.
    let reaction_uri =
        format!("{annotations_uri}/{thread_id}/comments/{comment_id}/reactions/done");
    let (status, reacted) = send(router.clone(), Method::PUT, &reaction_uri, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{reacted}");
    assert_eq!(
        reacted["reactions"][0]["reaction"],
        json!("done"),
        "{reacted}"
    );
    assert_eq!(reacted["reactions"][0]["count"], json!(1));
    assert_eq!(reacted["reactions"][0]["reactedByMe"], json!(true));
    assert_eq!(reacted["caseId"], json!(case_id.to_string()));
    let (status, reacted_again) =
        send(router.clone(), Method::PUT, &reaction_uri, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{reacted_again}");
    assert_eq!(
        reacted_again["reactions"][0]["count"],
        json!(1),
        "idempotent"
    );
    let bad_uri = format!("{annotations_uri}/{thread_id}/comments/{comment_id}/reactions/nope");
    let (status, _) = send(router.clone(), Method::PUT, &bad_uri, json!(null)).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, unreacted) =
        send(router.clone(), Method::DELETE, &reaction_uri, json!(null)).await;
    assert_eq!(status, StatusCode::OK, "{unreacted}");
    assert_eq!(unreacted["reactions"], json!([]), "{unreacted}");

    // PUT remap: quote moves right when a prefix is inserted.
    let document = store
        .get_case_document(company_id, case_id, "notes")
        .await
        .expect("get document")
        .expect("document row");
    let current_revision = document["latestRevisionId"]
        .as_str()
        .expect("revision id")
        .to_owned();
    let (status, put) = send(
        router.clone(),
        Method::PUT,
        &base,
        json!({
            "body": "Say Hello brave new world.",
            "baseRevisionId": current_revision,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{put}");
    let (status, after) = send(
        router.clone(),
        Method::GET,
        &format!("{annotations_uri}/{thread_id}"),
        json!(null),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(
        after["position"]["normalizedStart"],
        json!(10),
        "anchor remapped: {after}"
    );
    assert_eq!(after["quote"], json!("brave"));
}
