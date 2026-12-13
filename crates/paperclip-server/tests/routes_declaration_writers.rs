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
//! Phase 25 G2 additions (contract
//! `docs/plans/2026-12-09-phase25-contract.md` section 12
//! E25-8/E25-9): the plain `secret_ref` twin — collector
//! parity, pre-commit configPath/class-3/existence
//! validation, plain-before-user replace-all sync on
//! migration 0026 `company_secret_bindings`, and the S7
//! `secret_ref` reference exemption.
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
use paperclip_db::{NewSecret, NewUserSecretDefinition, Store, UserSecretDeclarationRow};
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

async fn company_approval_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM approvals WHERE company_id = ?")
        .bind(company_id.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count company approvals")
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
async fn sync_failure_on_create_rolls_back() {
    let (router, store, cid) = setup().await;
    let _definition_id = make_definition(&store, cid, "dup_key", None).await;

    // Site A `env.GREETING` and a top-level `env.GREETING` key
    // collect to the same config_path; the user sync unique
    // constraint fails inside the composed create
    // transaction (Phase 29 X1, E29-12), rolling it back.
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

    // E29-12 rollback assertion: no agent row, no residue.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(agents.is_empty(), "rolled-back create leaves no agent row");
    assert_eq!(company_declaration_count(&store, cid).await, 0);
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

// -- Phase 25 G2: plain `secret_ref` twin (section 12 E25-9) ---------

async fn make_secret(store: &Store, company_id: Uuid, name: &str, scope: &str) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: None,
            scope: scope.to_owned(),
            ciphertext: "fake-ciphertext".to_owned(),
            created_by_user_id: Some("user-1".to_owned()),
            provider: None,
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: (scope == "user").then(|| "user-1".to_owned()),
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: "fake-value-sha256".to_owned(),
            fingerprint_sha256: "fake-fingerprint".to_owned(),
        })
        .await
        .expect("create secret")
        .id
}

fn plain_ref(secret_id: Uuid) -> Value {
    json!({ "type": "secret_ref", "secretId": secret_id.to_string() })
}

async fn binding_rows(store: &Store, company_id: Uuid, agent_id: Uuid) -> Vec<Value> {
    store
        .list_agent_secret_bindings(company_id, agent_id)
        .await
        .expect("list agent secret bindings")
}

async fn binding_row(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    config_path: &str,
) -> Option<Value> {
    binding_rows(store, company_id, agent_id)
        .await
        .into_iter()
        .find(|row| row["configPath"].as_str() == Some(config_path))
}

async fn binding_count(store: &Store, company_id: Uuid, agent_id: Uuid) -> usize {
    binding_rows(store, company_id, agent_id).await.len()
}

async fn company_binding_count(store: &Store, company_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM company_secret_bindings WHERE company_id = ?",
    )
    .bind(company_id.to_string())
    .fetch_one(store.pool())
    .await
    .expect("count company bindings")
}

async fn soft_delete_secret(store: &Store, secret_id: Uuid) {
    sqlx::query("UPDATE company_secrets SET deleted_at = ? WHERE id = ?")
        .bind("2026-06-01T12:00:00.000Z")
        .bind(secret_id.to_string())
        .execute(store.pool())
        .await
        .expect("soft delete secret");
}

async fn stored_agent_config(store: &Store, company_id: Uuid, agent_id: Uuid) -> Value {
    store
        .list_agents(company_id)
        .await
        .expect("list agents")
        .into_iter()
        .find(|agent| agent.id == agent_id)
        .expect("agent row")
        .adapter_config
}

#[tokio::test]
async fn create_env_secret_ref_writes_binding_with_store_defaults() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "greeting_secret", "company").await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Plain",
        json!({
            "env": {
                "GREETING": plain_ref(secret_id),
                "FEATURE": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "version": 3,
                    "required": false,
                    "label": "collector-dropped"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let row = binding_row(&store, cid, agent_id, "env.GREETING")
        .await
        .expect("binding at env.GREETING");
    assert_eq!(row["secretId"], secret_id.to_string());
    assert_eq!(row["targetType"], "agent");
    assert_eq!(row["targetId"], agent_id.to_string());
    assert_eq!(row["versionSelector"], "latest");
    assert_eq!(row["required"], true);
    assert_eq!(row["label"], Value::Null);
    assert_eq!(row["projectionClass"], "unclassified");
    assert_eq!(row["projectionAllowlistKey"], Value::Null);

    // Collector row carries no required/label (E25-9): the
    // store defaults fire even when the JSON claims values.
    let feature = binding_row(&store, cid, agent_id, "env.FEATURE")
        .await
        .expect("binding at env.FEATURE");
    assert_eq!(feature["versionSelector"], "3");
    assert_eq!(feature["required"], true);
    assert_eq!(feature["label"], Value::Null);
    assert_eq!(binding_count(&store, cid, agent_id).await, 2);
}

#[tokio::test]
async fn create_top_level_site_b_and_valid_access_alias() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "model_secret", "company").await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "SiteB",
        json!({
            "model": plain_ref(secret_id),
            "access.MYALIAS": plain_ref(secret_id)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert!(
        binding_row(&store, cid, agent_id, "model").await.is_some(),
        "top-level site B binding"
    );
    assert!(
        binding_row(&store, cid, agent_id, "access.MYALIAS")
            .await
            .is_some(),
        "valid access alias binding"
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 2);
}

#[tokio::test]
async fn collector_skips_invalid_plain_bindings_agent_still_created() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "good_secret", "company").await;
    let long_key = "k".repeat(161);

    // Non-GUID `secretId` values are rejected by S7 BEFORE
    // the collector runs (security fix: the exemption now
    // requires a GUID-shaped `secretId`, so a stashed token
    // cannot ride the collector-skip path into
    // `adapterConfig`). Invalid bindings whose `secretId`
    // IS a GUID still skip silently below.
    for (label, bad_secret_id) in [
        ("BAD_GUID", "not-a-guid".to_owned()),
        ("TRIMMED_GUID", format!(" {secret_id} ")),
    ] {
        let (status, body) = create_agent(
            &router,
            cid,
            label,
            json!({
                "env": {
                    label: { "type": "secret_ref", "secretId": bad_secret_id }
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{label}: {body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error message")
                .contains("adapterConfig contains credential-shaped field"),
            "{label}: {body}"
        );
    }
    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty(),
        "S7 rejections write no agent"
    );

    let (status, agent) = create_agent(
        &router,
        cid,
        "Skips",
        json!({
            "env": {
                "NULL_VERSION": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "version": null
                },
                "NULL_CLASS": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionClass": null
                },
                "BLANK_ALLOWLIST": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionAllowlistKey": "   "
                },
                "LONG_ALLOWLIST": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionAllowlistKey": long_key
                },
                "GOOD": plain_ref(secret_id)
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert!(
        binding_row(&store, cid, agent_id, "env.GOOD")
            .await
            .is_some(),
        "only the valid binding syncs"
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);
}

#[tokio::test]
async fn access_alias_invalid_and_credential_rejected_zero_write() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "alias_secret", "company").await;

    // Invalid env-name shape (upstream `assertSafeAccessAlias`).
    let (status, body) = create_agent(
        &router,
        cid,
        "BadAlias",
        json!({ "access.9BAD": plain_ref(secret_id) }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "Invalid agent secret access alias: 9BAD");

    // Empty alias renders `(empty)`.
    let (status, body) = create_agent(
        &router,
        cid,
        "EmptyAlias",
        json!({ "access.": plain_ref(secret_id) }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "Invalid agent secret access alias: (empty)");

    // Credential-shaped alias (token pattern 1) fires first.
    let (status, body) = create_agent(
        &router,
        cid,
        "CredAlias",
        json!({ "access.ghp_1234567890abcdef": plain_ref(secret_id) }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "Secret access alias looks like a secret or API token. Put an alias name (for example GH_TOKEN) in Alias, not the token itself."
    );

    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);

    // Patch: same refusals leave the agent + bindings unchanged.
    let (status, agent) = create_agent(
        &router,
        cid,
        "Stable",
        json!({ "env": { "FIRST": plain_ref(secret_id) } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "access.9BAD": plain_ref(secret_id) } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"], "Invalid agent secret access alias: 9BAD");
    assert!(
        binding_row(&store, cid, agent_id, "env.FIRST")
            .await
            .is_some()
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);
    let stored = stored_agent_config(&store, cid, agent_id).await;
    assert_eq!(stored["env"]["FIRST"]["type"], "secret_ref", "{stored}");
}

#[tokio::test]
async fn class3_blank_and_outside_allowlist_rejected_zero_write() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "class3_secret", "company").await;

    // Blank-after-trim (here: absent) allowlist key.
    let (status, body) = create_agent(
        &router,
        cid,
        "BlankKey",
        json!({
            "env": {
                "GREETING": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionClass": "class_3_static_lease"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "Class-3 static lease bindings require an allowlist key"
    );

    // Right key, wrong config path: outside the 6-entry list.
    let (status, body) = create_agent(
        &router,
        cid,
        "Outside",
        json!({
            "env": {
                "GREETING": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionClass": "class_3_static_lease",
                    "projectionAllowlistKey": "slack.bot_token"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "Class-3 static lease binding is outside the approved allowlist"
    );

    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);
}

#[tokio::test]
async fn class3_slack_agent_allowed_with_trimmed_key() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "slack_secret", "company").await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Slacky",
        json!({
            "env": {
                "SLACK_BOT_TOKEN": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "projectionClass": "class_3_static_lease",
                    "projectionAllowlistKey": "  slack.bot_token  "
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    let row = binding_row(&store, cid, agent_id, "env.SLACK_BOT_TOKEN")
        .await
        .expect("slack binding");
    assert_eq!(row["projectionClass"], "class_3_static_lease");
    // Collector trims the allowlist key (zod parity).
    assert_eq!(row["projectionAllowlistKey"], "slack.bot_token");
}

#[tokio::test]
async fn unknown_and_deleted_secret_404_zero_write() {
    let (router, store, cid) = setup().await;
    let deleted_id = make_secret(&store, cid, "doomed_secret", "company").await;
    soft_delete_secret(&store, deleted_id).await;

    let (status, body) = create_agent(
        &router,
        cid,
        "UnknownSecret",
        json!({ "env": { "GREETING": plain_ref(Uuid::new_v4()) } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Secret not found");

    let (status, body) = create_agent(
        &router,
        cid,
        "DeletedSecret",
        json!({ "env": { "GREETING": plain_ref(deleted_id) } }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"], "Secret not found");

    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);
}

#[tokio::test]
async fn cross_company_and_user_scope_secret_rejected_zero_write() {
    let (router, store, cid) = setup().await;
    let other = store
        .create_company("Beta", "PXB")
        .await
        .expect("other company");
    let foreign_id = make_secret(&store, other.id, "foreign_secret", "company").await;
    let user_scope_id = make_secret(&store, cid, "user_secret", "user").await;

    let missing = create_agent(
        &router,
        cid,
        "Missing",
        json!({ "env": { "GREETING": plain_ref(Uuid::new_v4()) } }),
    )
    .await;
    let foreign = create_agent(
        &router,
        cid,
        "Foreign",
        json!({ "env": { "GREETING": plain_ref(foreign_id) } }),
    )
    .await;
    assert_eq!(missing.0, StatusCode::NOT_FOUND, "{missing:?}");
    assert_eq!(missing.1["error"], "Secret not found");
    assert_eq!(foreign, missing);

    let (status, body) = create_agent(
        &router,
        cid,
        "UserScope",
        json!({ "env": { "GREETING": plain_ref(user_scope_id) } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(
        body["error"],
        "Secret references require company-scoped secrets"
    );

    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);
}

#[tokio::test]
async fn update_replace_all_netting_and_no_adapter_config_no_plain_sync() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "net_secret", "company").await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Netting",
        json!({
            "env": {
                "FIRST": plain_ref(secret_id),
                "SECOND": plain_ref(secret_id)
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    assert_eq!(binding_count(&store, cid, agent_id).await, 2);

    // Replacing env nets stale plain rows away (replaceAll).
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "FIRST": plain_ref(secret_id) } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        binding_row(&store, cid, agent_id, "env.FIRST")
            .await
            .is_some()
    );
    assert!(
        binding_row(&store, cid, agent_id, "env.SECOND")
            .await
            .is_none()
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);

    // No adapterConfig in the body means no plain sync at all.
    let (status, body) = patch_agent(&router, agent_id, json!({ "title": "Renamed" })).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);

    // An adapterConfig with no refs clears every plain binding.
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": { "env": { "PLAIN": "hello" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(binding_count(&store, cid, agent_id).await, 0);
}

#[tokio::test]
async fn plain_sync_failure_on_create_rolls_back() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "dup_secret", "company").await;

    // Site A `env.GREETING` and a top-level `env.GREETING`
    // key collect to the same config_path; the plain sync
    // unique constraint fails inside the composed create
    // transaction (Phase 29 X1, E29-12), rolling it back.
    let (status, body) = create_agent(
        &router,
        cid,
        "Duplicate",
        json!({
            "env": { "GREETING": plain_ref(secret_id) },
            "env.GREETING": plain_ref(secret_id)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("secret binding already exists for config path env.GREETING"),
        "{body}"
    );

    // E29-12 rollback assertion: no agent row, no residue.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(agents.is_empty(), "rolled-back create leaves no agent row");
    assert_eq!(company_binding_count(&store, cid).await, 0);
}

#[tokio::test]
async fn plain_sync_runs_before_user_sync_on_create_rolls_back() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "order_secret", "company").await;
    let _definition_id = make_definition(&store, cid, "order_key", None).await;

    // The plain sync fails (duplicate config path) inside
    // the composed create transaction, before the user sync
    // runs (Phase 29 X1, E29-12): the whole transaction
    // rolls back, leaving zero of both sets.
    let (status, body) = create_agent(
        &router,
        cid,
        "Ordered",
        json!({
            "env": {
                "GREETING": plain_ref(secret_id),
                "WELCOME": user_ref("order_key")
            },
            "env.GREETING": plain_ref(secret_id)
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("secret binding already exists for config path env.GREETING"),
        "{body}"
    );

    // E29-12 rollback assertion: no agent row, no residue.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(agents.is_empty(), "rolled-back create leaves no agent row");
    assert_eq!(company_binding_count(&store, cid).await, 0);
    assert_eq!(company_declaration_count(&store, cid).await, 0);
}

#[tokio::test]
async fn patch_plain_sync_failure_rolls_back_old_config_and_bindings() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "patch_secret", "company").await;
    let definition_id = make_definition(&store, cid, "patch_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Stable",
        json!({
            "env": {
                "FIRST": plain_ref(secret_id),
                "SECOND": user_ref("patch_key")
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    let old_config = stored_agent_config(&store, cid, agent_id).await;

    // Duplicate plain config paths fail the plain sync. Per
    // Phase 30 U1 (E30-6) the whole composed patch
    // transaction rolls back: the agent row keeps the OLD
    // adapterConfig and both binding sets stay intact.
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({
            "adapterConfig": {
                "env": { "NEW": plain_ref(secret_id) },
                "env.NEW": plain_ref(secret_id)
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");

    let stored = stored_agent_config(&store, cid, agent_id).await;
    assert_eq!(stored, old_config, "rolled-back patch keeps old config");
    assert!(
        binding_row(&store, cid, agent_id, "env.FIRST")
            .await
            .is_some(),
        "old plain bindings intact after rollback"
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);
    assert!(
        declaration(&store, cid, definition_id, agent_id, "env.SECOND")
            .await
            .is_some(),
        "old declarations intact (user sync never ran)"
    );
}

#[tokio::test]
async fn s7_still_rejects_smuggled_credential_field_in_secret_ref() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "smuggle_secret", "company").await;

    // The `secret_ref` exemption covers the reference fields
    // only; an inline credential field smuggled into the same
    // object still trips S7 before collect/resolve.
    let (status, body) = create_agent(
        &router,
        cid,
        "Smuggled",
        json!({
            "env": {
                "GREETING": {
                    "type": "secret_ref",
                    "secretId": secret_id.to_string(),
                    "db_password": "inline-material"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("adapterConfig contains credential-shaped field \"db_password\""),
        "{body}"
    );
    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty()
    );
}

#[tokio::test]
async fn s7_rejects_non_guid_secret_id_stashed_credential_create_and_patch() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "stash_secret", "company").await;

    // Regression (security MEDIUM-1): a non-GUID token
    // stashed as `secretId` must not ride the collector-skip
    // path into `adapterConfig`. Benign parent key: the
    // `secretId` field itself flags.
    let (status, body) = create_agent(
        &router,
        cid,
        "StashedBenign",
        json!({
            "env": {
                "GREETING": {
                    "type": "secret_ref",
                    "secretId": "plaintext-stashed-token-value"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("adapterConfig contains credential-shaped field \"secretId\""),
        "{body}"
    );

    // Credential-shaped parent key: the parent flags (the
    // `ref_value` exemption requires a GUID `secretId` too).
    let (status, body) = create_agent(
        &router,
        cid,
        "StashedParent",
        json!({
            "env": {
                "MY_SECRET_TOKEN": {
                    "type": "secret_ref",
                    "secretId": "plaintext-stashed-token-value"
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("adapterConfig contains credential-shaped field \"MY_SECRET_TOKEN\""),
        "{body}"
    );

    // Top-level site B with a non-string `secretId` object:
    // also material under a credential-shaped field name.
    let (status, body) = create_agent(
        &router,
        cid,
        "StashedObject",
        json!({
            "api_token": {
                "type": "secret_ref",
                "secretId": { "nested": "plaintext-stashed-token-value" }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        store
            .list_agents(cid)
            .await
            .expect("list agents")
            .is_empty(),
        "no stashed agent persisted"
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);

    // Patch: same rejection, stored config + bindings unchanged.
    let (status, agent) = create_agent(
        &router,
        cid,
        "Stable",
        json!({ "env": { "FIRST": plain_ref(secret_id) } }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");

    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({
            "adapterConfig": {
                "env": {
                    "GREETING": {
                        "type": "secret_ref",
                        "secretId": "plaintext-stashed-token-value"
                    }
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("adapterConfig contains credential-shaped field"),
        "{body}"
    );
    let stored = stored_agent_config(&store, cid, agent_id).await;
    assert_eq!(stored["env"]["FIRST"]["type"], "secret_ref", "{stored}");
    assert_eq!(
        stored["env"]["FIRST"]["secretId"],
        json!(secret_id.to_string()),
        "{stored}"
    );
    assert_eq!(binding_count(&store, cid, agent_id).await, 1);
}

// -- Phase 28 T1 compensation (contract section 12 E28-8) -----------

type PlainTuple = (
    String,
    String,
    String,
    bool,
    Option<String>,
    String,
    Option<String>,
);
type DeclarationTuple = (Uuid, String, String, String, bool, bool, Option<String>);

async fn plain_tuples(store: &Store, cid: Uuid, agent_id: Uuid) -> Vec<PlainTuple> {
    binding_rows(store, cid, agent_id)
        .await
        .into_iter()
        .map(|row| {
            (
                row["secretId"].as_str().expect("secretId").to_owned(),
                row["configPath"].as_str().expect("configPath").to_owned(),
                row["versionSelector"]
                    .as_str()
                    .expect("versionSelector")
                    .to_owned(),
                row["required"].as_bool().expect("required"),
                row["label"].as_str().map(str::to_owned),
                row["projectionClass"]
                    .as_str()
                    .expect("projectionClass")
                    .to_owned(),
                row["projectionAllowlistKey"].as_str().map(str::to_owned),
            )
        })
        .collect()
}

async fn declaration_tuples(store: &Store, cid: Uuid, agent_id: Uuid) -> Vec<DeclarationTuple> {
    store
        .list_agent_user_secret_declarations(cid, agent_id)
        .await
        .expect("list agent declarations")
        .into_iter()
        .map(|row| {
            (
                row.user_secret_definition_id,
                row.config_path,
                row.env_key,
                row.version_selector,
                row.required,
                row.allow_missing_override,
                row.label,
            )
        })
        .collect()
}

#[tokio::test]
async fn create_second_sync_failure_rolls_back_both_binding_sets() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "purge_secret", "company").await;
    let _definition_id = make_definition(&store, cid, "purge_key", None).await;

    // The plain sync inserts `env.PLAIN` in the composed
    // create transaction; the user sync then fails on the
    // duplicated `env.GREETING` config path. Phase 29 X1
    // (E29-12): the whole transaction rolls back — no
    // agent, no residue in either set — and the original
    // 409 returns unchanged.
    let (status, body) = create_agent(
        &router,
        cid,
        "Purge",
        json!({
            "env": {
                "PLAIN": plain_ref(secret_id),
                "GREETING": user_ref("purge_key")
            },
            "env.GREETING": user_ref("purge_key")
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

    // E29-12 rollback assertion (store-level counts, no
    // reliance on compensation): no agent row, zero residue
    // in either binding set.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(agents.is_empty(), "rolled-back create leaves no agent row");
    assert_eq!(company_binding_count(&store, cid).await, 0);
    assert_eq!(company_declaration_count(&store, cid).await, 0);
}

#[tokio::test]
async fn patch_second_sync_failure_rolls_back_both_prior_sets() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "restore_secret", "company").await;
    let _definition_id = make_definition(&store, cid, "restore_key", None).await;

    let (status, agent) = create_agent(
        &router,
        cid,
        "Restore",
        json!({
            "env": {
                "FIRST": plain_ref(secret_id),
                "GREETING": user_ref("restore_key")
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let agent_id = Uuid::parse_str(agent["id"].as_str().expect("agent id")).expect("uuid");
    let prior_plain = plain_tuples(&store, cid, agent_id).await;
    let prior_declarations = declaration_tuples(&store, cid, agent_id).await;
    let prior_config = stored_agent_config(&store, cid, agent_id).await;
    assert_eq!(prior_plain.len(), 1);
    assert_eq!(prior_declarations.len(), 1);

    // The plain sync runs first in the composed patch
    // transaction; the user sync then fails on the
    // duplicated `env.WELCOME` config path. Per Phase 30
    // U1 (E30-6) the whole transaction rolls back: both
    // prior sets and the OLD config stay intact, and the
    // original 409 returns.
    let new_config = json!({
        "env": {
            "NEWPLAIN": plain_ref(secret_id),
            "WELCOME": user_ref("restore_key")
        },
        "env.WELCOME": user_ref("restore_key")
    });
    let (status, body) = patch_agent(
        &router,
        agent_id,
        json!({ "adapterConfig": new_config.clone() }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(
        body["error"]
            .as_str()
            .expect("error message")
            .contains("user secret declaration already exists for config path env.WELCOME"),
        "{body}"
    );

    assert_eq!(
        plain_tuples(&store, cid, agent_id).await,
        prior_plain,
        "plain bindings rolled back tuple-identical"
    );
    assert_eq!(
        declaration_tuples(&store, cid, agent_id).await,
        prior_declarations,
        "declarations rolled back tuple-identical"
    );
    assert_eq!(
        stored_agent_config(&store, cid, agent_id).await,
        prior_config,
        "agent row keeps the old config after rollback"
    );
}

// -- Phase 30 H2: approval-in-tx (E30-7/E30-8) -------------------

/// Discriminating recipe (E30-8, formerly E29-8): pending
/// company + one plain + one user binding, then a trigger
/// aborting the `approvals` insert inside the composed
/// create transaction. The whole transaction rolls back:
/// no agent, no bindings of either set, no approval row,
/// and the original error surfaces as the generic 500.
#[tokio::test]
async fn hire_approval_failure_rolls_back_create() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "hire_comp_secret", "company").await;
    let _definition_id = make_definition(&store, cid, "hire_comp_key", None).await;
    store
        .update_company(cid, None, None, None, None, Some(true))
        .await
        .expect("enable hire gate");
    sqlx::query(
        "CREATE TRIGGER phase29_hire_approval_abort BEFORE INSERT ON approvals \
         BEGIN SELECT RAISE(ABORT, 'phase29 hire approval abort'); END",
    )
    .execute(store.pool())
    .await
    .expect("install approval abort trigger");

    let (status, body) = create_agent(
        &router,
        cid,
        "HireFail",
        json!({
            "env": {
                "PLAIN": plain_ref(secret_id),
                "GREETING": user_ref("hire_comp_key")
            }
        }),
    )
    .await;

    sqlx::query("DROP TRIGGER IF EXISTS phase29_hire_approval_abort")
        .execute(store.pool())
        .await
        .expect("drop approval abort trigger");

    // Original approval database error preserved: it
    // surfaces as the generic internal 500.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal server error", "{body}");

    // Rollback (E30-8): zero residue of any kind.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(
        agents.is_empty(),
        "approval failure rolls back the agent row"
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);
    assert_eq!(company_declaration_count(&store, cid).await, 0);
    assert_eq!(company_approval_count(&store, cid).await, 0);
}

/// C1 fold pin (E30-7/E30-8, formerly the E29-8 terminate
/// pin): the org-field update now runs inside the composed
/// create transaction, so its failure (`BEFORE UPDATE ON
/// agents` abort, on a create carrying a title so
/// `org_update` is `Some`) rolls back everything — agent,
/// both binding sets, and the hire approval inserted
/// earlier in the same transaction. The terminate step no
/// longer exists on this path.
#[tokio::test]
async fn hire_org_update_failure_rolls_back_create() {
    let (router, store, cid) = setup().await;
    let secret_id = make_secret(&store, cid, "hire_comp2_secret", "company").await;
    let _definition_id = make_definition(&store, cid, "hire_comp2_key", None).await;
    store
        .update_company(cid, None, None, None, None, Some(true))
        .await
        .expect("enable hire gate");
    sqlx::query(
        "CREATE TRIGGER phase30_hire_org_update_abort BEFORE UPDATE ON agents \
         BEGIN SELECT RAISE(ABORT, 'phase30 hire org update abort'); END",
    )
    .execute(store.pool())
    .await
    .expect("install org update abort trigger");

    let (status, body) = send(
        router.clone(),
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/agents"),
            Some(json!({
                "name": "HireFail2",
                "title": "Failing Hire",
                "adapterConfig": {
                    "env": {
                        "PLAIN": plain_ref(secret_id),
                        "GREETING": user_ref("hire_comp2_key")
                    }
                }
            })),
        ),
    )
    .await;

    sqlx::query("DROP TRIGGER IF EXISTS phase30_hire_org_update_abort")
        .execute(store.pool())
        .await
        .expect("drop org update abort trigger");

    // Org-update database error: the generic internal 500.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["error"], "internal server error", "{body}");

    // Rollback (E30-8 C1 fold): zero residue of any kind.
    let agents = store.list_agents(cid).await.expect("list agents");
    assert!(
        agents.is_empty(),
        "org update failure rolls back the agent row"
    );
    assert_eq!(company_binding_count(&store, cid).await, 0);
    assert_eq!(company_declaration_count(&store, cid).await, 0);
    assert_eq!(company_approval_count(&store, cid).await, 0);
}
