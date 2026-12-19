//! Phase 33 C READ + Phase 36 CW WRITE tool-connection
//! route tests (contracts
//! `docs/plans/2026-12-09-phase33-contract.md` E33-11/
//! E33-12 and `docs/plans/2026-12-09-phase36-contract.md`
//! E36-6..E36-14): list envelope + exact 22-key
//! projection (absent upstream keys), refs parsed
//! verbatim, malformed/non-array stored refs `[]`
//! fallback in both arms, bare-object get, POST
//! defaults/cascade/conflict/supplied-application,
//! the 400/422/404/409 rejection matrix (no row
//! created), PATCH merge/tri-state/quirk/guards,
//! DELETE soft-archive/idempotence, counts-only
//! activity rows. Board-only gates are the E33-11/
//! E36-6 bounded divergence; no test claims upstream
//! agent parity.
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
    "applicationId",
    "name",
    "uid",
    "connectionKind",
    "connectionPurpose",
    "ownership",
    "transport",
    "authKind",
    "credentialPolicy",
    "status",
    "enabled",
    "agentInstructions",
    "config",
    "transportConfig",
    "credentialRefs",
    "credentialSecretRefs",
    "createdByAgentId",
    "createdByUserId",
    "createdAt",
    "updatedAt",
    "healthStatus",
    "healthMessage",
    "healthCheckedAt",
    "lastHealthAt",
    "lastCatalogRefreshAt",
    "lastError",
];
const ABSENT_KEYS: &[&str] = &[
    "credentialSource",
    "externalCredential",
    "installs",
    "hasSavedOAuthClientSecret",
    "removal",
    "contentDeletion",
    "credentialParts",
];
const SECRET_MSG: &str = "Tool connection credential secrets must belong to the same company";
const CONFLICT_MSG: &str = "A tool access record with that name already exists";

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

fn post_uri(company_id: Uuid) -> String {
    list_uri(company_id)
}

/// Seed one `tool_applications` parent row (0054).
async fn seed_application(store: &paperclip_db::Store, company_id: Uuid, app_type: &str) -> Uuid {
    let id = Uuid::new_v4();
    let suffix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_applications (id, company_id, application_key, name, \
         type, status, metadata, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'active', '{}', ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(format!("seed-app-{suffix}"))
    .bind(format!("Seed app {suffix}"))
    .bind(app_type)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed application");
    id
}

/// Seed one wide `tool_connections` row (0054 columns;
/// refs/config are raw stored TEXT so malformed cases
/// seed here). A fresh parent application is created.
#[allow(clippy::too_many_arguments)]
async fn seed_connection_full(
    store: &paperclip_db::Store,
    company_id: Uuid,
    credential_refs: &str,
    credential_secret_refs: &str,
    config: &str,
    transport_config: &str,
    status: &str,
    created_at: &str,
    updated_at: &str,
) -> Uuid {
    let application_id = seed_application(store, company_id, "rest_api").await;
    let id = Uuid::new_v4();
    let suffix = &id.to_string()[..8];
    sqlx::query(
        "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
         connection_kind, connection_purpose, ownership, transport, auth_kind, \
         credential_policy, status, enabled, config, transport_config, \
         credential_refs, credential_secret_refs, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, 'managed', 'tool', 'customer', 'rest_api', 'none', \
         'shared', ?, 0, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(application_id.to_string())
    .bind(format!("Seeded connection {suffix}"))
    .bind(format!("seed/seeded-connection-{suffix}"))
    .bind(status)
    .bind(config)
    .bind(transport_config)
    .bind(credential_refs)
    .bind(credential_secret_refs)
    .bind(created_at)
    .bind(updated_at)
    .execute(store.pool())
    .await
    .expect("seed connection");
    id
}

/// Seed one `tool_connections` row with default wide
/// columns (Phase 33 read-test shape preserved).
async fn seed_connection(
    store: &paperclip_db::Store,
    company_id: Uuid,
    credential_refs: &str,
    credential_secret_refs: &str,
    created_at: &str,
    updated_at: &str,
) -> Uuid {
    seed_connection_full(
        store,
        company_id,
        credential_refs,
        credential_secret_refs,
        "{}",
        "{}",
        "draft",
        created_at,
        updated_at,
    )
    .await
}

/// Create one company secret (fake ciphertext) for
/// credential-ref ownership cases.
async fn seed_secret(store: &paperclip_db::Store, company_id: Uuid, name: &str) -> Uuid {
    store
        .create_secret(company_id, name, "company", "fake-ciphertext", None)
        .await
        .expect("seed secret")
}

async fn connection_count(store: &paperclip_db::Store, company_id: Uuid) -> i64 {
    store
        .count_tool_connections(company_id)
        .await
        .expect("count connections")
}

/// `(action, details)` activity rows of one company in
/// insertion order (E36-14 assertions).
async fn activity_rows(store: &paperclip_db::Store, company_id: Uuid) -> Vec<(String, String)> {
    use sqlx::Row as _;
    let rows = sqlx::query(
        "SELECT action, details FROM activity_log WHERE company_id = ? \
         ORDER BY created_at ASC, id ASC",
    )
    .bind(company_id.to_string())
    .fetch_all(store.pool())
    .await
    .expect("activity rows");
    rows.iter()
        .map(|row| {
            (
                row.get::<String, _>("action"),
                row.get::<String, _>("details"),
            )
        })
        .collect()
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

/// Exact projection key set (E36-11, widened by W3-09):
/// the 22 widened keys plus the six health keys present,
/// every named upstream-only key absent.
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

#[tokio::test]
async fn post_happy_defaults_cascade_and_get_round_trip() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36A").await;

    // Minimal create: 201, exact 22 keys, defaults matrix
    // (status draft, enabled false, policy shared under
    // defaulted authKind none), uid shape, GET round-trip.
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "My Tool", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_projection_keys(&body);
    assert_eq!(body["companyId"], json!(company_id.to_string()), "{body}");
    assert_eq!(body["name"], json!("My Tool"), "{body}");
    assert_eq!(body["status"], json!("draft"), "{body}");
    assert_eq!(body["enabled"], json!(false), "{body}");
    assert_eq!(body["authKind"], json!("none"), "{body}");
    assert_eq!(body["credentialPolicy"], json!("shared"), "{body}");
    assert_eq!(body["ownership"], json!("customer"), "{body}");
    assert_eq!(body["connectionKind"], json!("managed"), "{body}");
    assert_eq!(body["connectionPurpose"], json!("tool"), "{body}");
    assert_eq!(body["transport"], json!("rest_api"), "{body}");
    assert_eq!(body["config"], json!({}), "{body}");
    assert_eq!(body["transportConfig"], json!({}), "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");
    assert_eq!(body["credentialSecretRefs"], json!([]), "{body}");
    assert_eq!(body["agentInstructions"], Value::Null, "{body}");
    assert_eq!(body["createdByAgentId"], Value::Null, "{body}");
    assert_eq!(body["createdByUserId"], json!("local-board"), "{body}");
    let id = body["id"].as_str().expect("id string").to_owned();
    assert_eq!(
        body["uid"],
        json!(format!("my-tool/my-tool-{}", &id[..8])),
        "{body}"
    );
    assert!(
        body["applicationId"].is_string() && body["applicationId"] != json!(id),
        "{body}"
    );

    // GET round-trips the POST projection byte-for-value.
    let (get_status, get_body) = send(
        router.clone(),
        request(
            Method::GET,
            &get_uri(Uuid::parse_str(&id).unwrap()),
            None,
            json!(null),
        ),
    )
    .await;
    assert_eq!(get_status, StatusCode::OK, "{get_body}");
    assert_eq!(get_body, body, "POST/GET projections must agree");

    // OAuth default: credentialPolicy follows authKind.
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "OAuth Tool", "transport": "mcp_remote", "authKind": "oauth"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["credentialPolicy"], json!("per_user"), "{body}");

    // Config cascade: config-only mirrors into
    // transportConfig; transportConfig-only mirrors back.
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "Cfg Only", "transport": "rest_api", "config": {"a": 1}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["config"], json!({"a": 1}), "{body}");
    assert_eq!(body["transportConfig"], json!({"a": 1}), "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "Tc Only", "transport": "rest_api", "transportConfig": {"b": 2}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["config"], json!({"b": 2}), "{body}");
    assert_eq!(body["transportConfig"], json!({"b": 2}), "{body}");
    assert_eq!(connection_count(&store, company_id).await, 4);
}

#[tokio::test]
async fn post_rejections_create_no_row() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36C").await;
    let other_company = make_company(&store, "C36D").await;
    let _agent_id = seed_agent(&store, company_id, "agent-key").await;
    let own_secret = seed_secret(&store, company_id, "own-secret").await;
    let foreign_secret = seed_secret(&store, other_company, "foreign-secret").await;

    // Each case: (body, expected status, expected error
    // substring). No row may survive any rejection.
    let cases: Vec<(Value, StatusCode, String)> = vec![
        (
            json!({"name": "No Transport"}),
            StatusCode::BAD_REQUEST,
            "Tool connection transport is required".to_owned(),
        ),
        (
            json!({"name": "Channel Tool", "transport": "rest_api", "connectionPurpose": "channel"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "Only tool connections can be created here".to_owned(),
        ),
        (
            json!({"name": "Chat Tool", "transport": "chat_sdk"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "Chat and voice connections cannot be created here".to_owned(),
        ),
        (
            json!({"name": "Bad Enum", "transport": "rest_api", "authKind": "bogus"}),
            StatusCode::BAD_REQUEST,
            "authKind".to_owned(),
        ),
        (
            json!({"name": "   ", "transport": "rest_api"}),
            StatusCode::BAD_REQUEST,
            "name".to_owned(),
        ),
        (
            json!({"name": "x".repeat(161), "transport": "rest_api"}),
            StatusCode::BAD_REQUEST,
            "name".to_owned(),
        ),
        (
            json!({
                "name": "Bad Secret Id",
                "transport": "rest_api",
                "credentialSecretRefs": [{"secretId": "not-a-guid", "configPath": "credentials.t"}],
            }),
            StatusCode::BAD_REQUEST,
            "secretId".to_owned(),
        ),
        (
            json!({
                "name": "Unknown Secret",
                "transport": "rest_api",
                "credentialSecretRefs": [{
                    "secretId": Uuid::new_v4().to_string(),
                    "configPath": "credentials.t",
                }],
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            SECRET_MSG.to_owned(),
        ),
        (
            json!({
                "name": "Foreign Secret",
                "transport": "rest_api",
                "credentialRefs": [{
                    "name": "apiKey",
                    "secretId": foreign_secret.to_string(),
                    "placement": "header",
                    "key": "X-Api-Key",
                }],
            }),
            StatusCode::UNPROCESSABLE_ENTITY,
            SECRET_MSG.to_owned(),
        ),
        (
            json!({
                "name": "Sensitive Config",
                "transport": "rest_api",
                "config": {"outer": {"inner": {"password": "hunter2"}}},
            }),
            StatusCode::BAD_REQUEST,
            "sensitive field: password".to_owned(),
        ),
    ];
    for (payload, expected_status, expected_error) in cases {
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &post_uri(company_id), None, payload.clone()),
        )
        .await;
        assert_eq!(status, expected_status, "{body} for {payload}");
        let message = body["error"].as_str().expect("error message");
        assert!(
            message.contains(&expected_error),
            "error {message:?} must contain {expected_error:?}: {body}"
        );
        assert_eq!(
            connection_count(&store, company_id).await,
            0,
            "rejected POST must not create a row: {payload}"
        );
    }

    // `credentialParts` is an unknown key: stripped (201,
    // absent from response and from the stored row).
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Stripped Tool",
                "transport": "rest_api",
                "credentialParts": {"inline": "value"},
                "credentialSecretRefs": [{
                    "secretId": own_secret.to_string(),
                    "configPath": "credentials.t",
                }],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_projection_keys(&body);
    assert_eq!(
        body["credentialSecretRefs"],
        json!([{"secretId": own_secret.to_string(), "configPath": "credentials.t"}]),
        "{body}"
    );
    assert_eq!(connection_count(&store, company_id).await, 1);

    // Gates: same-company agent 403; agent of this company
    // against another company 404; malformed company 404.
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            Some("agent-key"),
            json!({"name": "Agent Tool", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(other_company),
            Some("agent-key"),
            json!({"name": "Cross Tool", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            "/api/companies/not-a-uuid/tools/connections",
            None,
            json!({"name": "Bad Company", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("company not found"), "{body}");
    assert_eq!(connection_count(&store, company_id).await, 1);
    assert_eq!(connection_count(&store, other_company).await, 0);
}

#[tokio::test]
async fn post_auto_application_conflict_and_supplied_application() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36B").await;

    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "Dup Tool", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");

    // Second auto-create with the same name: 409 verbatim
    // and NO orphan connection row (tx rollback, E36-3).
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({"name": "Dup Tool", "transport": "rest_api"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"], json!(CONFLICT_MSG), "{body}");
    assert_eq!(connection_count(&store, company_id).await, 1);

    // Supplied application: same connection name is fine
    // (parity), namespace comes from the application row.
    let app_id = seed_application(&store, company_id, "mcp_http").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Dup Tool",
                "transport": "mcp_remote",
                "applicationId": app_id.to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["applicationId"], json!(app_id.to_string()), "{body}");
    assert_eq!(connection_count(&store, company_id).await, 2);

    // Unknown applicationId: 404 verbatim, no row.
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Orphan Tool",
                "transport": "rest_api",
                "applicationId": Uuid::new_v4().to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!("Tool application not found"), "{body}");
    assert_eq!(connection_count(&store, company_id).await, 2);

    // Transport/type mismatch: 422 verbatim, no row.
    let rest_app_id = seed_application(&store, company_id, "rest_api").await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Mismatch Tool",
                "transport": "mcp_remote",
                "applicationId": rest_app_id.to_string(),
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        json!("Connection transport must match application type"),
        "{body}"
    );
    assert_eq!(connection_count(&store, company_id).await, 2);
}

#[tokio::test]
async fn patch_merge_tri_state_ignored_only_and_quirk() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36E").await;
    let secret_id = seed_secret(&store, company_id, "patch-secret").await;

    // Seed via POST with distinct config/transportConfig
    // and one credential ref (real company secret).
    let (status, created) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Patch Tool",
                "transport": "rest_api",
                "status": "active",
                "config": {"a": 1},
                "transportConfig": {"b": 2},
                "credentialRefs": [{
                    "name": "apiKey",
                    "secretId": secret_id.to_string(),
                    "placement": "header",
                    "key": "X-Api-Key",
                }],
                "agentInstructions": {"enabled": true, "text": "old text"},
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let connection_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();
    assert_eq!(created["config"], json!({"a": 1}), "{created}");
    assert_eq!(created["transportConfig"], json!({"b": 2}), "{created}");

    // Merge: name/status/enabled/policy write; omitted
    // refs keep; neither-config PATCH applies the quirk
    // (transportConfig := existing.config).
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({
                "name": "Renamed Tool",
                "enabled": true,
                "credentialPolicy": "per_agent",
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_projection_keys(&body);
    assert_eq!(body["name"], json!("Renamed Tool"), "{body}");
    assert_eq!(body["enabled"], json!(true), "{body}");
    assert_eq!(body["credentialPolicy"], json!("per_agent"), "{body}");
    assert_eq!(body["status"], json!("active"), "{body}");
    assert_eq!(
        body["credentialRefs"][0]["secretId"],
        json!(secret_id.to_string()),
        "{body}"
    );
    assert_eq!(body["config"], json!({"a": 1}), "{body}");
    assert_eq!(body["transportConfig"], json!({"a": 1}), "{body}");

    // agentInstructions tri-state: omitted keeps (above
    // PATCH omitted it and the value survived), value
    // sets (trimmed), explicit null clears.
    assert_eq!(
        body["agentInstructions"],
        json!({"enabled": true, "text": "old text"}),
        "{body}"
    );
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"agentInstructions": {"enabled": false, "text": "  new text  "}}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["agentInstructions"],
        json!({"enabled": false, "text": "new text"}),
        "{body}"
    );
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"agentInstructions": null}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["agentInstructions"], Value::Null, "{body}");

    // Whole-array replace: `[]` clears refs.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"credentialRefs": []}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");

    // Rejections leave the row unchanged.
    let other_company = make_company(&store, "C36E2").await;
    let foreign_secret = seed_secret(&store, other_company, "foreign-secret").await;
    for (payload, expected_status, expected_error) in [
        (
            json!({}),
            StatusCode::BAD_REQUEST,
            "At least one tool connection field is required".to_owned(),
        ),
        (
            json!({"bogusKey": 1}),
            StatusCode::BAD_REQUEST,
            "At least one tool connection field is required".to_owned(),
        ),
        (
            json!({"applicationId": Uuid::new_v4().to_string()}),
            StatusCode::BAD_REQUEST,
            "At least one tool connection field is required".to_owned(),
        ),
        (
            json!({"transport": "bogus"}),
            StatusCode::BAD_REQUEST,
            "transport".to_owned(),
        ),
        (
            json!({"credentialSecretRefs": [{"secretId": foreign_secret.to_string(), "configPath": "credentials.t"}]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            SECRET_MSG.to_owned(),
        ),
    ] {
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &get_uri(connection_id),
                None,
                payload.clone(),
            ),
        )
        .await;
        assert_eq!(status, expected_status, "{body} for {payload}");
        let message = body["error"].as_str().expect("error message");
        assert!(
            message.contains(&expected_error),
            "error {message:?} must contain {expected_error:?}: {body}"
        );
    }
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], json!("Renamed Tool"), "{body}");
    assert_eq!(body["transport"], json!("rest_api"), "{body}");
    assert_eq!(body["credentialSecretRefs"], json!([]), "{body}");

    // PATCH status=archived writes status ONLY: refs
    // are NOT cleared (unlike DELETE archive).
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({
                "status": "archived",
                "credentialRefs": [{
                    "name": "apiKey",
                    "secretId": secret_id.to_string(),
                    "placement": "header",
                    "key": "X-Api-Key",
                }],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"status": "archived"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("archived"), "{body}");
    assert_eq!(
        body["credentialRefs"][0]["secretId"],
        json!(secret_id.to_string()),
        "PATCH-archive must not clear refs: {body}"
    );
}

#[tokio::test]
async fn patch_ignored_only_bumps_updated_at_and_gates() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36F").await;
    let other_company = make_company(&store, "C36G").await;
    let _agent_id = seed_agent(&store, company_id, "agent-key").await;
    // Seeded row with an old stamp so the bump is visible.
    let connection_id = seed_connection_full(
        &store,
        company_id,
        "[]",
        "[]",
        "{\"a\":1}",
        "{\"b\":2}",
        "draft",
        STAMP,
        "2020-01-01T00:00:00.000Z",
    )
    .await;

    // Ignored-only PATCH (transport) succeeds, transport
    // unchanged, updated_at bumps, quirk applies.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"transport": "local_stdio"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["transport"], json!("rest_api"), "{body}");
    assert_ne!(
        body["updatedAt"],
        json!("2020-01-01T00:00:00.000Z"),
        "{body}"
    );
    assert_eq!(body["transportConfig"], json!({"a": 1}), "{body}");

    // Gates: agent 403, cross-company agent 404,
    // malformed id 404.
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            Some("agent-key"),
            json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");

    let other_id = seed_connection(&store, other_company, "[]", "[]", STAMP, STAMP).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(other_id),
            Some("agent-key"),
            json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    // Cross-company body masks as missing (Phase 36
    // MEDIUM): no existence/company leak via the gate.
    assert_eq!(body["error"], json!(NOT_FOUND), "{body}");

    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            "/api/tool-connections/not-a-uuid",
            None,
            json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], json!(NOT_FOUND), "{body}");
}

#[tokio::test]
async fn patch_and_delete_plugin_key_guard() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36H").await;
    let connection_id = seed_connection_full(
        &store,
        company_id,
        "[]",
        "[]",
        "{\"aiRouter\":{\"pluginKey\":\"pool-key\"}}",
        "{}",
        "active",
        STAMP,
        STAMP,
    )
    .await;

    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"name": "Nope"}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!("Update this connection pool through its pool settings."),
        "{body}"
    );

    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["error"],
        json!("Remove this connection pool through its revision-checked pool settings."),
        "{body}"
    );

    // Row untouched by both guards.
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("active"), "{body}");
}

#[tokio::test]
async fn delete_soft_archive_idempotent_and_gates() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36I").await;
    let other_company = make_company(&store, "C36J").await;
    let _agent_id = seed_agent(&store, company_id, "agent-key").await;
    let secret_id = seed_secret(&store, company_id, "delete-secret").await;

    let (status, created) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Delete Tool",
                "transport": "rest_api",
                "status": "active",
                "enabled": true,
                "credentialRefs": [{
                    "name": "apiKey",
                    "secretId": secret_id.to_string(),
                    "placement": "header",
                    "key": "X-Api-Key",
                }],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let connection_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // Gates first: agent 403, cross-company 404.
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &get_uri(connection_id),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"], json!("board access required"), "{body}");

    let other_id = seed_connection(&store, other_company, "[]", "[]", STAMP, STAMP).await;
    let (status, body) = send(
        router.clone(),
        request(
            Method::DELETE,
            &get_uri(other_id),
            Some("agent-key"),
            json!(null),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");

    // `deleteStoredContent=true` is accepted and ignored:
    // 200, no `contentDeletion` key (E36-10).
    let uri = format!("{}?deleteStoredContent=true", get_uri(connection_id));
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &uri, None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_projection_keys(&body);
    assert_eq!(body["status"], json!("archived"), "{body}");
    assert_eq!(body["enabled"], json!(false), "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");
    assert_eq!(body["credentialSecretRefs"], json!([]), "{body}");

    // GET after shows the archived, tombstoned row; the
    // list still contains it (no hiding filter, E36-11).
    let (status, body) = send(
        router.clone(),
        request(Method::GET, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("archived"), "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");

    let (status, body) = send(
        router.clone(),
        request(Method::GET, &list_uri(company_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let rows = body["connections"].as_array().expect("connections array");
    assert_eq!(rows.len(), 1, "{body}");
    assert_eq!(rows[0]["status"], json!("archived"), "{body}");

    // Re-DELETE is idempotent: 200, same archived shape.
    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], json!("archived"), "{body}");
    assert_eq!(body["credentialRefs"], json!([]), "{body}");
}

#[tokio::test]
async fn write_activity_rows_counts_only() {
    let (router, store) = setup().await;
    let company_id = make_company(&store, "C36K").await;
    let secret_id = seed_secret(&store, company_id, "activity-secret").await;

    let (status, created) = send(
        router.clone(),
        request(
            Method::POST,
            &post_uri(company_id),
            None,
            json!({
                "name": "Activity Tool",
                "transport": "rest_api",
                "credentialRefs": [{
                    "name": "apiKey",
                    "secretId": secret_id.to_string(),
                    "placement": "header",
                    "key": "X-Api-Key",
                }],
            }),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let connection_id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    let (status, body) = send(
        router.clone(),
        request(
            Method::PATCH,
            &get_uri(connection_id),
            None,
            json!({"enabled": true}),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = send(
        router.clone(),
        request(Method::DELETE, &get_uri(connection_id), None, json!(null)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let rows = activity_rows(&store, company_id).await;
    let actions: Vec<&str> = rows.iter().map(|(action, _)| action.as_str()).collect();
    assert_eq!(
        actions,
        vec![
            "tool_connection.created",
            "tool_connection.updated",
            "tool_connection.archived",
        ],
        "{rows:?}"
    );
    // Counts-only details: transport/status/enabled/
    // credentialRefCount present, no secret id or name.
    let created_details: Value = serde_json::from_str(&rows[0].1).expect("created details json");
    assert_eq!(created_details["transport"], json!("rest_api"), "{rows:?}");
    assert_eq!(created_details["credentialRefCount"], json!(1), "{rows:?}");
    for (_, details) in &rows {
        assert!(
            !details.contains(&secret_id.to_string()),
            "activity details must not carry secret ids: {details}"
        );
        assert!(
            !details.contains("apiKey"),
            "activity details must not carry secret names: {details}"
        );
    }
}
