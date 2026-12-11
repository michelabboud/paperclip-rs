//! Phase 24 W1 route tests (contract
//! `docs/plans/2026-12-09-phase24-contract.md` section 5 as
//! amended by section 12-W): agent create/update collect
//! `user_secret_ref` bindings from `adapterConfig` (env site A
//! and top-level site B), resolve definition keys, and sync
//! declarations replace-all. Unknown keys answer the composed
//! upstream 404 with zero writes; invalid bindings are
//! silently skipped; the S7 credential reject stays ordered
//! before collect/resolve; inactive definitions sync.
//!
//! Oneshot + in-memory SQLite only; fake fixtures only; no
//! ports, no network. Env-var names deliberately avoid the
//! S7 credential substrings (token/secret/...) except the
//! S7-first case itself. Fixture style mirrors
//! `routes_core.rs` tests.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode};
use paperclip_db::{NewUserSecretDefinition, Store, UserSecretDeclarationRow};
use paperclip_server::AppState;
use paperclip_server::config::Config;
use paperclip_server::routes_core;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

async fn setup() -> (Router, Store, Uuid) {
    let store = Store::connect_memory().await.expect("memory store");
    let config = Config::from_getter(|_| None).expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes().with_state(state);
    let company = store.create_company("Alpha", "PXA").await.expect("company");
    (router, store, company.id)
}

fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
    let mut req = Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request");
    req.extensions_mut().insert(ConnectInfo(loopback_peer()));
    req
}

async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
    let response = router.oneshot(req).await.expect("oneshot");
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, value)
}

async fn make_definition(store: &Store, company_id: Uuid, key: &str, status: Option<&str>) -> Uuid {
    store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id,
            key: key.to_owned(),
            name: format!("Definition {key}"),
            description: None,
            status: status.map(str::to_owned),
            provider: None,
            managed_mode: None,
            provider_config_id: None,
            provider_metadata: None,
            usage_guidance: None,
            created_by_agent_id: None,
            created_by_user_id: Some("user-1".to_owned()),
        })
        .await
        .expect("create definition")
        .id
}

fn user_ref(key: &str) -> Value {
    json!({ "type": "user_secret_ref", "key": key })
}

async fn create_agent(
    router: &Router,
    company_id: Uuid,
    name: &str,
    adapter_config: Value,
) -> (StatusCode, Value) {
    send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{company_id}/agents"),
            Some(json!({ "name": name, "adapterConfig": adapter_config })),
        ),
    )
    .await
}

async fn patch_agent(router: &Router, agent_id: Uuid, body: Value) -> (StatusCode, Value) {
    send(
        router.clone(),
        board_request(
            Method::PATCH,
            &format!("/api/agents/{agent_id}"),
            Some(body),
        ),
    )
    .await
}

async fn get_agent(router: &Router, agent_id: Uuid) -> (StatusCode, Value) {
    send(
        router.clone(),
        board_request(Method::GET, &format!("/api/agents/{agent_id}"), None),
    )
    .await
}

async fn declaration(
    store: &Store,
    company_id: Uuid,
    definition_id: Uuid,
    agent_id: Uuid,
    config_path: &str,
) -> Option<UserSecretDeclarationRow> {
    store
        .get_user_secret_declaration(
            company_id,
            definition_id,
            "agent",
            &agent_id.to_string(),
            config_path,
        )
        .await
        .expect("get declaration")
}

async fn declaration_count(store: &Store, company_id: Uuid, agent_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM user_secret_declarations \
         WHERE company_id = ? AND target_type = 'agent' AND target_id = ?",
    )
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count declarations")
}

async fn company_declaration_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM user_secret_declarations WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count company declarations")
}

#[tokio::test]
async fn create_with_env_user_secret_ref_writes_declaration() {
    let (router, store, cid) = setup().await;
    let definition_id = make_definition(&store, cid, "greeting_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Greeter",
        json!({
            "env": {
                "GREETING": {
                    "type": "user_secret_ref",
                    "key": "greeting_key",
                    "version": 2,
                    "required": false,
                    "allowMissingOverride": true,
                    "label": "dropped-label"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let row = declaration(&store, cid, definition_id, agent_id, "env.GREETING")
        .await
        .expect("declaration at env.GREETING");
    assert_eq!(row.target_type, "agent");
    assert_eq!(row.target_id, agent_id.to_string());
    assert_eq!(row.config_path, "env.GREETING");
    assert_eq!(row.env_key, "GREETING");
    assert_eq!(row.version_selector, "2");
    assert!(!row.required);
    assert!(row.allow_missing_override);
    // The agent collector never produces a label; stored NULL.
    assert_eq!(row.label, None);
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);
}

#[tokio::test]
async fn create_defaults_and_top_level_site_b() {
    let (router, store, cid) = setup().await;
    let plain_id = make_definition(&store, cid, "plain_key", None).await;
    let model_id = make_definition(&store, cid, "model_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Defaults",
        json!({
            "env": { "FEATURE_FLAG": user_ref("plain_key") },
            "model": {
                "type": "user_secret_ref",
                "key": "model_key",
                "version": "latest"
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let env_row = declaration(&store, cid, plain_id, agent_id, "env.FEATURE_FLAG")
        .await
        .expect("env declaration");
    assert_eq!(env_row.env_key, "FEATURE_FLAG");
    assert_eq!(env_row.version_selector, "latest");
    assert!(env_row.required);
    assert!(!env_row.allow_missing_override);
    assert_eq!(env_row.label, None);

    let top_row = declaration(&store, cid, model_id, agent_id, "model")
        .await
        .expect("top-level declaration");
    assert_eq!(top_row.env_key, "model");
    assert_eq!(top_row.version_selector, "latest");
    assert!(top_row.required);
    assert!(!top_row.allow_missing_override);
    assert_eq!(declaration_count(&store, cid, agent_id).await, 2);
}

#[tokio::test]
async fn create_unknown_definition_404_zero_writes() {
    let (router, store, cid) = setup().await;

    let (status, body) = create_agent(
        &router,
        cid,
        "Unknown",
        json!({ "env": { "GREETING": user_ref("missing_def") } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let error = body["error"].as_str().expect("error message");
    let prefix = "User secret definition not found for environment variable \"GREETING\", agent ";
    let suffix = ", definition key \"missing_def\"";
    assert!(error.starts_with(prefix), "{error}");
    assert!(error.ends_with(suffix), "{error}");
    let shown_id = &error[prefix.len()..error.len() - suffix.len()];
    Uuid::parse_str(shown_id).expect("route-generated agent uuid in message");

    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_declaration_count(&store, cid).await, 0);
}

#[tokio::test]
async fn update_replace_all_netting_and_no_adapter_config_no_sync() {
    let (router, store, cid) = setup().await;
    let first_id = make_definition(&store, cid, "first_key", None).await;
    let second_id = make_definition(&store, cid, "second_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Netting",
        json!({
            "env": {
                "FIRST": user_ref("first_key"),
                "SECOND": user_ref("second_key")
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert_eq!(declaration_count(&store, cid, agent_id).await, 2);

    // Replacing env nets stale rows away (replaceAll).
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "FIRST": user_ref("first_key") } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        declaration(&store, cid, first_id, agent_id, "env.FIRST")
            .await
            .is_some()
    );
    assert!(
        declaration(&store, cid, second_id, agent_id, "env.SECOND")
            .await
            .is_none()
    );
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);

    // No adapterConfig in the body means no sync at all.
    let (status, body) = patch_agent(&router, agent_id, json!({ "title": "Renamed" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);

    // An adapterConfig with no refs clears every declaration.
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "PLAIN": "hello" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(declaration_count(&store, cid, agent_id).await, 0);
}

#[tokio::test]
async fn update_unknown_definition_404_agent_unchanged() {
    let (router, store, cid) = setup().await;
    let definition_id = make_definition(&store, cid, "first_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Stable",
        json!({ "env": { "FIRST": user_ref("first_key") } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "FIRST": user_ref("missing_def") } } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(
        body["error"],
        format!(
            "User secret definition not found for environment variable \"FIRST\", agent {agent_id}, definition key \"missing_def\""
        )
    );

    let (status, fetched) = get_agent(&router, agent_id).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(
        fetched["adapterConfig"]["env"]["FIRST"]["key"], "first_key",
        "{fetched}"
    );
    assert!(
        declaration(&store, cid, definition_id, agent_id, "env.FIRST")
            .await
            .is_some()
    );
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);
}

#[tokio::test]
async fn inactive_definition_syncs_successfully() {
    let (router, store, cid) = setup().await;
    let definition_id = make_definition(&store, cid, "dormant_key", Some("inactive")).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Dormant",
        json!({ "env": { "GREETING": user_ref("dormant_key") } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert!(
        declaration(&store, cid, definition_id, agent_id, "env.GREETING")
            .await
            .is_some()
    );
}

#[tokio::test]
async fn invalid_bindings_silently_skipped() {
    let (router, store, cid) = setup().await;
    let good_id = make_definition(&store, cid, "good_key", None).await;
    let long_key = "k".repeat(121);

    let (status, agent) = create_agent(
        &router,
        cid,
        "Invalids",
        json!({
            "env": {
                "EMPTY_KEY": { "type": "user_secret_ref", "key": "  " },
                "BAD_CHARS": { "type": "user_secret_ref", "key": "bad key!" },
                "LONG_KEY": { "type": "user_secret_ref", "key": long_key },
                "BAD_VERSION_ZERO": {
                    "type": "user_secret_ref", "key": "good_key", "version": 0
                },
                "BAD_VERSION_STR": {
                    "type": "user_secret_ref", "key": "good_key", "version": "2"
                },
                "BAD_REQUIRED": {
                    "type": "user_secret_ref", "key": "good_key", "required": "yes"
                },
                "BAD_OVERRIDE": {
                    "type": "user_secret_ref",
                    "key": "good_key",
                    "allowMissingOverride": 1
                },
                "MISSING_KEY": { "type": "user_secret_ref" },
                // Numeric id: a string `secretId` would trip the
                // S7 credential walker before the collector runs.
                "WRONG_TYPE": {
                    "type": "secret_ref",
                    "secretId": 123
                },
                "PLAIN_STR": "hello",
                "GOOD": user_ref("good_key")
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert!(
        declaration(&store, cid, good_id, agent_id, "env.GOOD")
            .await
            .is_some()
    );
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);
}

#[tokio::test]
async fn deeper_than_two_levels_not_collected() {
    let (router, store, cid) = setup().await;
    let _definition_id = make_definition(&store, cid, "deep_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Deep",
        json!({
            "env": { "OUTER": { "INNER": user_ref("deep_key") } },
            "wrapper": { "inner": user_ref("deep_key") },
            "a": { "b": { "c": user_ref("deep_key") } }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert_eq!(declaration_count(&store, cid, agent_id).await, 0);
}

#[tokio::test]
async fn credential_shaped_env_rejected_by_s7_before_sync() {
    let (router, store, cid) = setup().await;
    let definition_id = make_definition(&store, cid, "greeting_key", None).await;

    // Create: S7 fires before resolve, so even an unknown
    // definition key surfaces the 422, never the composed 404.
    let (status, body) = create_agent(
        &router,
        cid,
        "CredShape",
        json!({ "env": { "API_TOKEN": user_ref("missing_def") } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("adapterConfig contains credential-shaped field \"API_TOKEN\""),
        "{body}"
    );
    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_declaration_count(&store, cid).await, 0);

    // Update: same ordering; the existing declaration survives.
    let (status, agent) = create_agent(
        &router,
        cid,
        "Stable",
        json!({ "env": { "GREETING": user_ref("greeting_key") } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "API_TOKEN": user_ref("missing_def") } } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        declaration(&store, cid, definition_id, agent_id, "env.GREETING")
            .await
            .is_some()
    );
    assert_eq!(declaration_count(&store, cid, agent_id).await, 1);
}

#[tokio::test]
async fn sync_failure_on_create_terminates_agent() {
    let (router, store, cid) = setup().await;
    let _definition_id = make_definition(&store, cid, "dup_key", None).await;

    // Site A `env.GREETING` and a top-level `env.GREETING` key
    // collect to the same config_path; the store sync unique
    // constraint fails after the create commit.
    let (status, body) = create_agent(
        &router,
        cid,
        "Duplicate",
        json!({
            "env": { "GREETING": user_ref("dup_key") },
            "env.GREETING": user_ref("dup_key")
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("user secret declaration already exists for config path env.GREETING"),
        "{body}"
    );

    let agents = store.list_agents(cid).await.expect("list agents");
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].status.as_str(), "terminated");
    assert_eq!(declaration_count(&store, cid, agents[0].id).await, 0);
}

#[tokio::test]
async fn create_pending_approval_still_syncs() {
    let (router, store, cid) = setup().await;
    let definition_id = make_definition(&store, cid, "greeting_key", None).await;
    store
        .update_company(cid, None, None, None, None, Some(true))
        .await
        .expect("enable hire gate");

    let (status, agent) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/agents"),
            Some(json!({
                "name": "Pending",
                "title": "Pending Hire",
                "adapterConfig": { "env": { "GREETING": user_ref("greeting_key") } }
            })),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    assert_eq!(agent["status"], "pending_approval");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert!(
        declaration(&store, cid, definition_id, agent_id, "env.GREETING")
            .await
            .is_some()
    );
}
