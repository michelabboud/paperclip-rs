//! Phase 33 C tool-connection READ route tests (contract
//! `docs/plans/2026-12-09-phase33-contract.md` E33-11/
//! E33-12, C-SRV): list envelope + exact 6-key projection
//! (absent upstream keys), refs parsed verbatim,
//! malformed/non-array stored refs `[]` fallback in
//! both arms, bare-object get, malformed/unknown id
//! 404 `Tool connection not found`, cross-company 404,
//! same-company agent 403 `board access required`,
//! `created_at,id` order, malformed company id 404.
//! Board-only gates are the E33-11 bounded divergence;
//! no test claims upstream agent parity.
//!
//! Oneshot + in-memory SQLite only; no ports, no network.

use std::collections::BTreeSet;
use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::hash_agent_key;
use paperclip_server::config::Config;
use paperclip_server::routes_tool_connections::routes as tool_connection_routes;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const STAMP: &str = "2026-12-09T00:00:00.000Z";
const NOT_FOUND: &str = "Tool connection not found";
const PROJECTION_KEYS: &[&str] = &[
    "id",
    "companyId",
    "credentialRefs",
    "credentialSecretRefs",
    "createdAt",
    "updatedAt",
];
const ABSENT_KEYS: &[&str] = &[
    "name",
    "config",
    "status",
    "installs",
    "hasSavedOAuthClientSecret",
];

async fn setup() -> (Router, paperclip_db::Store) {
    let store = paperclip_db::Store::connect_memory()
        .await
        .expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    (tool_connection_routes().with_state(state), store)
}

fn request(method: Method, uri: &str, bearer: Option<&str>, body: Value) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json");
    if let Some(token) = bearer {
        builder = builder.header("authorization", format!("Bearer {token}"));
    }
    let mut req = builder.body(Body::from(body.to_string())).expect("request");
    req.extensions_mut().insert(ConnectInfo(SocketAddr::new(
        IpAddr::from([127, 0, 0, 1]),
        49152,
    )));
    req
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("response");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body bytes");
    let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn make_company(store: &paperclip_db::Store, prefix: &str) -> Uuid {
    store
        .create_company(&format!("Company {prefix}"), prefix)
        .await
        .expect("create company")
        .id
}

fn list_uri(company_id: Uuid) -> String {
    format!("/api/companies/{company_id}/tools/connections")
}

fn get_uri(connection_id: Uuid) -> String {
    format!("/api/tool-connections/{connection_id}")
}

/// Seed one `tool_connections` row (0052 columns; refs
/// are raw stored TEXT so malformed cases seed here).
async fn seed_connection(
    store: &paperclip_db::Store,
    company_id: Uuid,
    credential_refs: &str,
    credential_secret_refs: &str,
    created_at: &str,
    updated_at: &str,
) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, credential_refs, \
         credential_secret_refs, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(credential_refs)
    .bind(credential_secret_refs)
    .bind(created_at)
    .bind(updated_at)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

async fn seed_agent(store: &paperclip_db::Store, company_id: Uuid, raw_key: &str) -> Uuid {
    let agent = store
        .create_agent(
            company_id,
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
            company_id,
            "test",
            &hash_agent_key(raw_key),
            "user-1",
        )
        .await
        .expect("agent key");
    agent.id
}

/// Exact projection key set (E33-12): the six 0052-backed
/// keys present, every named upstream-only key absent.
fn assert_projection_keys(body: &Value) {
    let obj = body.as_object().expect("projection object");
    let keys: BTreeSet<&str> = obj.keys().map(String::as_str).collect();
    let expected: BTreeSet<&str> = PROJECTION_KEYS.iter().copied().collect();
    assert_eq!(keys, expected, "projection keys: {body}");
    for absent in ABSENT_KEYS {
        assert!(
            !obj.contains_key(*absent),
            "{absent} must be absent: {body}"
        );
    }
}

#[tokio::test]
async fn list_empty_envelope_and_malformed_company_404() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C33A").await;

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &list_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"connections": [], "hiddenCount": 0}));

    // Malformed company segment: 404 `company not found`
    // verbatim (E33-11, routes_skill_sources precedent).
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            "/api/companies/not-a-uuid/tools/connections",
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("company not found"), "{body}");
}

#[tokio::test]
async fn list_populated_envelope_keys_refs_and_order() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C33B").await;

    // Seeded out of chronological order: list order is
    // created_at ASC, id ASC regardless of insert order.
    let later_id = seed_connection(
        &store,
        company_id,
        r#"[{"name":"apiKey","secretId":"fake-secret-2"}]"#,
        "[]",
        "2026-12-09T00:00:02.000Z",
        "2026-12-09T00:00:03.000Z",
    )
    .await;
    let earlier_id = seed_connection(
        &store,
        company_id,
        r#"[{"name":"token","secretId":"fake-secret-1"}]"#,
        r#"[{"configPath":"credentials.token","secretId":"fake-secret-9"}]"#,
        "2026-12-09T00:00:01.000Z",
        "2026-12-09T00:00:01.000Z",
    )
    .await;

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &list_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hiddenCount"], json!(0), "{body}");
    let rows = body["connections"].as_array().expect("connections array");
    assert_eq!(rows.len(), 2, "{body}");
    assert_eq!(rows[0]["id"], json!(earlier_id.to_string()), "{body}");
    assert_eq!(rows[1]["id"], json!(later_id.to_string()), "{body}");

    for row in rows {
        assert_projection_keys(row);
        assert_eq!(row["companyId"], json!(company_id.to_string()), "{row}");
    }
    // Refs parse equal to the seeded JSON; timestamps
    // echo the stored TEXT verbatim (E33-10/E33-12).
    assert_eq!(
        rows[0]["credentialRefs"],
        json!([{"name": "token", "secretId": "fake-secret-1"}]),
        "{body}"
    );
    assert_eq!(
        rows[0]["credentialSecretRefs"],
        json!([{"configPath": "credentials.token", "secretId": "fake-secret-9"}]),
        "{body}"
    );
    assert_eq!(
        rows[0]["createdAt"],
        json!("2026-12-09T00:00:01.000Z"),
        "{body}"
    );
    assert_eq!(
        rows[0]["updatedAt"],
        json!("2026-12-09T00:00:01.000Z"),
        "{body}"
    );
    assert_eq!(
        rows[1]["credentialRefs"],
        json!([{"name": "apiKey", "secretId": "fake-secret-2"}]),
        "{body}"
    );
    assert_eq!(rows[1]["credentialSecretRefs"], json!([]), "{body}");
    assert_eq!(
        rows[1]["createdAt"],
        json!("2026-12-09T00:00:02.000Z"),
        "{body}"
    );
    assert_eq!(
        rows[1]["updatedAt"],
        json!("2026-12-09T00:00:03.000Z"),
        "{body}"
    );
}

#[tokio::test]
async fn malformed_refs_fall_back_to_empty_in_list_and_get() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C33C").await;
    // Malformed TEXT in credential_refs; valid-but-
    // non-array JSON in credential_secret_refs (E33-12
    // `[]` fallback, both arms).
    let connection_id = seed_connection(
        &store,
        company_id,
        "not-json{",
        r#"{"not":"an-array"}"#,
        STAMP,
        STAMP,
    )
    .await;

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &list_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["connections"].as_array().expect("connections array");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["credentialRefs"], json!([]), "{body}");
    assert_eq!(rows[0]["credentialSecretRefs"], json!([]), "{body}");

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");
    assert_eq!(body["credentialSecretRefs"], json!([]), "{body}");
}

#[tokio::test]
async fn get_bare_object_and_malformed_or_unknown_id_404() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C33D").await;
    let connection_id = seed_connection(
        &store,
        company_id,
        r#"[{"name":"token","secretId":"fake-secret-1"}]"#,
        "[]",
        STAMP,
        "2026-12-09T00:00:01.000Z",
    )
    .await;

    // Bare projection object (no envelope wrapper).
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_projection_keys(&body);
    assert_eq!(body["id"], json!(connection_id.to_string()), "{body}");
    assert_eq!(body["companyId"], json!(company_id.to_string()), "{body}");
    assert_eq!(
        body["credentialRefs"],
        json!([{"name": "token", "secretId": "fake-secret-1"}]),
        "{body}"
    );
    assert_eq!(body["credentialSecretRefs"], json!([]), "{body}");
    assert_eq!(body["createdAt"], json!(STAMP), "{body}");
    assert_eq!(
        body["updatedAt"],
        json!("2026-12-09T00:00:01.000Z"),
        "{body}"
    );

    // Malformed id and unknown id answer the same 404
    // verbatim (E33-11).
    for uri in [
        "/api/tool-connections/not-a-uuid".to_owned(),
        get_uri(Uuid::new_v4()),
    ] {
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &uri, None, json!(null)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!(NOT_FOUND), "{body}");
    }
}

#[tokio::test]
async fn gates_cross_company_404_and_same_company_agent_403() {
    let (router, store) = setup().await;
    let company_a = make_company(&store, "C33E").await;
    let company_b = make_company(&store, "C33F").await;
    let _agent_id = seed_agent(&store, company_a, "agent-key").await;
    let own_connection = seed_connection(&store, company_a, "[]", "[]", STAMP, STAMP).await;
    let other_connection = seed_connection(&store, company_b, "[]", "[]", STAMP, STAMP).await;

    // Cross-company via the agent of A: list and get
    // both answer 404 (no existence oracle, E33-11).
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &list_uri(company_b),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &get_uri(other_connection),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // Same-company agent: board-only reads answer 403
    // `board access required` on both routes (E33-11
    // bounded divergence — no agent parity claimed).
    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &list_uri(company_a),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::GET,
            &get_uri(own_connection),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");
}
