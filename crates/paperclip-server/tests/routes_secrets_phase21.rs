//! Phase 21 C1 server tests (contract
//! `docs/plans/2026-12-09-phase21-contract.md` section 5.1
//! pin 5 route matrix, as amended by section 12): declaration
//! mediation at the two former `DEFER_USER_SCOPE_BINDINGS`
//! sites in `routes_secrets.rs` — proposer-keyed declaration
//! fallback at create (B21-2, miss = 404 `"Source secret
//! binding not found"`, B21-3), widened store apply at
//! approve (B21-1/B21-4: definition-active gate 409 verbatim,
//! `user_secret_ref` write, in-tx declaration upsert, NO
//! `company_secret_bindings` row), direct-`secretId`
//! user-scope arm unchanged 404 (B21-5), company-scope
//! regression.
//!
//! Oneshot + in-memory SQLite only; fake fixtures only; no
//! ports, no network, no real provider calls. Fixture style
//! mirrors `routes_secrets_phase17.rs`.

use std::net::{IpAddr, SocketAddr};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use paperclip_db::{
    NewSecret, NewSecretProposal, NewUserSecretDefinition, Store, UserSecretDeclarationRef,
};
use paperclip_domain::{AdapterType, AgentRole};
use paperclip_server::AppState;
use paperclip_server::auth::{hash_agent_key, sha256_hex};
use paperclip_server::config::Config;
use paperclip_server::routes_core;
use paperclip_server::routes_issues;
use paperclip_server::routes_secrets;
use paperclip_server::services::run_token::mint_run_token;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

/// The person the proposing agent works for: an active member.
const PERSON: &str = "5b0c6f0e-6a5d-4d0e-9d58-0d6a3f1c2b7a";
const MASTER: &str = "01234567890123456789012345678901";
const RUN_SECRET: &str = "phase21-y2-run-secret-0123456789ab";
const STAMP: &str = "2026-06-01T12:00:00.000Z";

struct Seed {
    company_a: Uuid,
    agent_a: Uuid,
    run_a: Uuid,
    token_a: String,
}

fn loopback_peer() -> SocketAddr {
    SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
}

async fn setup() -> (Router, Store, Seed) {
    let store = Store::connect_memory().await.expect("memory store");
    let company_a = store
        .create_company("Alpha", "PXA")
        .await
        .expect("company a");
    sqlx::query(
        "INSERT INTO \"user\" (id, name, email, created_at, updated_at) \
         VALUES (?, 'Person', 'person@example.test', ?, ?)",
    )
    .bind(PERSON)
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("person");
    store
        .ensure_membership(company_a.id, "user", PERSON, Some("member"))
        .await
        .expect("membership");
    let agent_a = make_agent(&store, company_a.id, "Proposer").await;
    store
        .insert_agent_key(
            agent_a.id,
            company_a.id,
            "t",
            &hash_agent_key("key-a"),
            PERSON,
        )
        .await
        .expect("key a");
    let snapshot = json!({
        "paperclipSecrets": { "manifest": [] },
    });
    let (run_a, token_a) = seed_run(&store, company_a.id, agent_a.id, &snapshot).await;
    let home = std::env::temp_dir().join(format!(
        "paperclip-secrets-phase21-test-{}",
        std::process::id()
    ));
    let config = Config::from_getter(|key| match key {
        "PAPERCLIP_SECRETS_MASTER_KEY" => Some(MASTER.to_owned()),
        "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
        "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
        _ => None,
    })
    .expect("local_trusted config");
    let state = AppState::new(store.clone(), config);
    let router = routes_core::routes()
        .merge(routes_issues::routes())
        .merge(routes_secrets::routes())
        .with_state(state);
    (
        router,
        store,
        Seed {
            company_a: company_a.id,
            agent_a: agent_a.id,
            run_a,
            token_a,
        },
    )
}

async fn make_agent(store: &Store, company_id: Uuid, name: &str) -> paperclip_domain::Agent {
    store
        .create_agent(
            company_id,
            name,
            AgentRole::Engineer,
            &AdapterType::new("process").expect("adapter type"),
            &json!({}),
            Some(PERSON),
            false,
        )
        .await
        .expect("agent")
}

/// Seed one running heartbeat run + minted token whose
/// responsible user is [`PERSON`] (the declaration owner key).
async fn seed_run(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    snapshot: &Value,
) -> (Uuid, String) {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, \
         context_snapshot, created_at, updated_at) \
         VALUES (?, ?, ?, 'company', NULL, 'running', ?, ?, ?)",
    )
    .bind(id.to_string())
    .bind(company_id.to_string())
    .bind(agent_id.to_string())
    .bind(snapshot.to_string())
    .bind(STAMP)
    .bind(STAMP)
    .execute(store.pool())
    .await
    .expect("seed run");
    let token = mint_run_token(
        RUN_SECRET.as_bytes(),
        "default",
        agent_id,
        company_id,
        id,
        PERSON,
    );
    store
        .set_run_token(
            id,
            &sha256_hex(&token),
            paperclip_domain::now() + time::Duration::hours(1),
        )
        .await
        .expect("set run token");
    (id, token)
}

async fn make_definition(store: &Store, company_id: Uuid, key: &str) -> Uuid {
    store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id,
            key: key.to_owned(),
            name: format!("Definition {key}"),
            description: None,
            status: None,
            provider: None,
            managed_mode: None,
            provider_config_id: None,
            provider_metadata: None,
            usage_guidance: None,
            created_by_agent_id: None,
            created_by_user_id: Some(PERSON.to_owned()),
        })
        .await
        .expect("create definition")
        .id
}

#[allow(clippy::too_many_arguments)]
async fn make_secret(
    store: &Store,
    company_id: Uuid,
    name: &str,
    scope: &str,
    owner_user_id: Option<&str>,
    definition_id: Option<Uuid>,
) -> Uuid {
    store
        .create_secret_wide(NewSecret {
            company_id,
            name: name.to_owned(),
            key: Some(name.to_owned()),
            scope: scope.to_owned(),
            ciphertext: "fake-ciphertext-phase21".to_owned(),
            created_by_user_id: Some(PERSON.to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: None,
            external_ref: None,
            provider_config_id: None,
            owner_user_id: owner_user_id.map(str::to_owned),
            user_secret_definition_id: definition_id.map(|id| id.to_string()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex("fake-value-phase21"),
            fingerprint_sha256: sha256_hex("fake-ciphertext-phase21"),
        })
        .await
        .expect("seed secret")
        .id
}

/// Seed one declaration for (agent, config_path) through the
/// store sync op (B21-7: no route writes declarations).
async fn sync_declaration(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    definition_id: Uuid,
    config_path: &str,
    env_key: &str,
) {
    store
        .sync_user_secret_declarations_for_target(
            company_id,
            "agent",
            &agent_id.to_string(),
            &[UserSecretDeclarationRef {
                definition_id,
                config_path: config_path.to_owned(),
                env_key: env_key.to_owned(),
                version_selector: None,
                required: None,
                allow_missing_override: None,
                label: None,
            }],
            true,
            None,
        )
        .await
        .expect("sync declaration");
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

fn bearer_request(
    method: Method,
    uri: &str,
    credential: &str,
    body: Option<Value>,
) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "localhost")
        .header(
            axum::http::header::AUTHORIZATION,
            format!("Bearer {credential}"),
        )
        .header("content-type", "application/json")
        .body(match body {
            Some(value) => Body::from(value.to_string()),
            None => Body::empty(),
        })
        .expect("request")
}

async fn send_full(router: &Router, req: Request<Body>) -> (StatusCode, HeaderMap, Value) {
    let response = router.clone().oneshot(req).await.expect("oneshot");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn send(router: &Router, req: Request<Body>) -> (StatusCode, Value) {
    let (status, _headers, value) = send_full(router, req).await;
    (status, value)
}

fn error_text(body: &Value) -> String {
    body["error"].as_str().unwrap_or_default().to_owned()
}

async fn create_binding_proposal(
    router: &Router,
    token: &str,
    extra: Value,
) -> (StatusCode, Value) {
    let mut body = json!({ "kind": "binding", "justification": "bind it" });
    body.as_object_mut()
        .expect("object")
        .extend(extra.as_object().cloned().unwrap_or_default());
    send(
        router,
        bearer_request(
            Method::POST,
            "/api/agents/me/secret-proposals",
            token,
            Some(body),
        ),
    )
    .await
}

async fn approve(
    router: &Router,
    cid: Uuid,
    proposal_id: &str,
    body: Value,
) -> (StatusCode, Value) {
    send(
        router,
        board_request(
            Method::POST,
            &format!("/api/companies/{cid}/secret-proposals/{proposal_id}/approve"),
            Some(body),
        ),
    )
    .await
}

async fn proposal_status(store: &Store, cid: Uuid, id: Uuid) -> String {
    store
        .get_secret_proposal(cid, id)
        .await
        .expect("get proposal")
        .expect("proposal exists")
        .status
}

async fn agent_adapter_config(store: &Store, agent_id: Uuid) -> Value {
    store
        .get_agent(agent_id)
        .await
        .expect("get agent")
        .adapter_config
}

async fn bindings_for(store: &Store, cid: Uuid, agent_id: Uuid) -> Vec<Value> {
    store
        .list_agent_secret_bindings(cid, agent_id)
        .await
        .expect("list bindings")
}

async fn proposal_count(store: &Store, cid: Uuid, agent_id: Uuid) -> usize {
    store
        .list_secret_proposals_for_agent(cid, agent_id, 100, 0)
        .await
        .expect("list proposals")
        .len()
}

// -- R1: create declared via proposer-keyed declaration fallback -------

#[tokio::test]
async fn create_declared_via_declaration_fallback() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    let user_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key",
        "user",
        Some(PERSON),
        Some(definition),
    )
    .await;
    sync_declaration(
        &store,
        seed.company_a,
        seed.agent_a,
        definition,
        "env.SRC",
        "SRC",
    )
    .await;
    // No company binding row for env.SRC: resolution must go
    // through the declaration fallback on proposer keys.
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["secretId"], user_secret.to_string());
    assert_eq!(created["status"], "pending");
    assert_eq!(created["configPath"], "env.DST");
}

// -- R2: create undeclared -> 404 miss, zero writes --------------------

#[tokio::test]
async fn create_undeclared_answers_404() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    let _user_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key",
        "user",
        Some(PERSON),
        Some(definition),
    )
    .await;
    // No declaration at all for env.SRC.
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Source secret binding not found");
    assert_eq!(
        proposal_count(&store, seed.company_a, seed.agent_a).await,
        0
    );
}

// -- R2b: declaration exists, only wrong-owner secret -> 404 -----------

#[tokio::test]
async fn create_wrong_owner_declaration_answers_404() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    // The only secret of this definition belongs to user-2;
    // the proposing run's responsible user is the person:
    // proposer-key miss, same 404 (no oracle).
    let _other_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key_other",
        "user",
        Some("user-2"),
        Some(definition),
    )
    .await;
    sync_declaration(
        &store,
        seed.company_a,
        seed.agent_a,
        definition,
        "env.SRC",
        "SRC",
    )
    .await;
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Source secret binding not found");
    assert_eq!(
        proposal_count(&store, seed.company_a, seed.agent_a).await,
        0
    );
}

// -- R3: approve declared -> user_secret_ref, upsert, no binding row ---

#[tokio::test]
async fn approve_declared_writes_user_ref_no_binding_row() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    let _user_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key",
        "user",
        Some(PERSON),
        Some(definition),
    )
    .await;
    sync_declaration(
        &store,
        seed.company_a,
        seed.agent_a,
        definition,
        "env.SRC",
        "SRC",
    )
    .await;
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();
    let (status, approved) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["appliedBindingConfigPath"], "env.DST");

    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(
        config["env"]["DST"],
        json!({
            "type": "user_secret_ref",
            "key": "acme_api_key",
            "version": "latest",
            "required": true,
            "allowMissingOverride": false,
        })
    );
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert_eq!(bindings.len(), 0, "no company binding row: {bindings:?}");
    // Declaration upserted in-tx for the proposal target/path.
    let declaration = store
        .get_user_secret_declaration(
            seed.company_a,
            definition,
            "agent",
            &seed.agent_a.to_string(),
            "env.DST",
        )
        .await
        .expect("get declaration")
        .expect("declaration upserted");
    assert_eq!(declaration.env_key, "DST");
    assert_eq!(
        proposal_status(
            &store,
            seed.company_a,
            Uuid::parse_str(&proposal_id).expect("uuid")
        )
        .await,
        "approved"
    );
}

// -- R4/B21-4: approve with inactive definition -> 409, stays pending --

#[tokio::test]
async fn approve_inactive_definition_conflicts_409() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    let _user_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key",
        "user",
        Some(PERSON),
        Some(definition),
    )
    .await;
    sync_declaration(
        &store,
        seed.company_a,
        seed.agent_a,
        definition,
        "env.SRC",
        "SRC",
    )
    .await;
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();
    sqlx::query("UPDATE user_secret_definitions SET status = 'disabled' WHERE id = ?")
        .bind(definition.to_string())
        .execute(store.pool())
        .await
        .expect("disable definition");
    let (status, body) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        error_text(&body),
        "Binding proposal user secret definition is not active"
    );
    assert_eq!(
        proposal_status(
            &store,
            seed.company_a,
            Uuid::parse_str(&proposal_id).expect("uuid")
        )
        .await,
        "pending"
    );
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert!(config["env"]["DST"].is_null(), "{config}");
    assert!(
        store
            .get_user_secret_declaration(
                seed.company_a,
                definition,
                "agent",
                &seed.agent_a.to_string(),
                "env.DST"
            )
            .await
            .expect("get declaration")
            .is_none()
    );
}

// -- R5/B21-5: direct secretId -> user-scope stays 404 ------------------

#[tokio::test]
async fn direct_secret_id_user_scope_stays_404() {
    let (router, store, seed) = setup().await;
    let definition = make_definition(&store, seed.company_a, "acme_api_key").await;
    let user_secret = make_secret(
        &store,
        seed.company_a,
        "acme_key",
        "user",
        Some(PERSON),
        Some(definition),
    )
    .await;
    sync_declaration(
        &store,
        seed.company_a,
        seed.agent_a,
        definition,
        "env.SRC",
        "SRC",
    )
    .await;
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": user_secret.to_string(),
            "configPath": "env.DST",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Secret not found");
    assert_eq!(
        proposal_count(&store, seed.company_a, seed.agent_a).await,
        0
    );
}

// -- R6/B21-4: NULL definition -> create 404; seeded approve 409 -------

#[tokio::test]
async fn null_definition_create_404_and_approve_409() {
    let (router, store, seed) = setup().await;
    let orphan = make_secret(
        &store,
        seed.company_a,
        "orphan_key",
        "user",
        Some(PERSON),
        None,
    )
    .await;
    let (status, body) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({ "sourceConfigPath": "env.SRC", "configPath": "env.DST" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(error_text(&body), "Source secret binding not found");
    assert_eq!(
        proposal_count(&store, seed.company_a, seed.agent_a).await,
        0
    );

    // A pending proposal can still carry the unlinked secret
    // (seeded at the store, as pre-0045 rows could): approve
    // fails closed in the store with the verbatim 409.
    let now = paperclip_domain::now();
    let proposal = store
        .create_secret_proposal(&NewSecretProposal {
            company_id: seed.company_a,
            kind: "binding".to_owned(),
            status: "pending".to_owned(),
            proposed_name: None,
            proposed_key: None,
            proposed_description: None,
            justification: "bind it".to_owned(),
            value_ciphertext: None,
            value_fingerprint_sha256: None,
            value_length: None,
            secret_id: Some(orphan),
            secret_proposal_id: None,
            target_type: Some("agent".to_owned()),
            target_id: Some(seed.agent_a),
            config_path: Some("env.DST".to_owned()),
            projection_class: "unclassified".to_owned(),
            binding_target_policy_snapshot: Some("self_and_reports".to_owned()),
            proposer_ancestor_ids_snapshot: Some("[]".to_owned()),
            target_ancestor_ids_snapshot: Some("[]".to_owned()),
            proposed_by_agent_id: seed.agent_a,
            origin_issue_id: None,
            origin_run_id: seed.run_a,
            interaction_id: None,
            resolved_by_user_id: None,
            resolved_at: None,
            resolution_reason: None,
            created_secret_id: None,
            applied_binding_config_path: None,
            ciphertext_scrubbed_at: None,
            expires_at: now + time::Duration::days(3650),
            created_at: now,
            updated_at: now,
        })
        .await
        .expect("seed binding proposal");
    let (status, body) =
        approve(&router, seed.company_a, &proposal.id.to_string(), json!({})).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        error_text(&body),
        "Binding proposal user secret definition is not active"
    );
    assert_eq!(
        proposal_status(&store, seed.company_a, proposal.id).await,
        "pending"
    );
}

// -- R7: company-scope create + approve regression ----------------------

#[tokio::test]
async fn company_scope_binding_regression() {
    let (router, store, seed) = setup().await;
    let secret_id = make_secret(&store, seed.company_a, "API_KEY", "company", None, None).await;
    let (status, created) = create_binding_proposal(
        &router,
        &seed.token_a,
        json!({
            "secretId": secret_id.to_string(),
            "configPath": "env.API_KEY",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let proposal_id = created["id"].as_str().expect("proposal id").to_owned();
    let (status, approved) = approve(&router, seed.company_a, &proposal_id, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{approved}");
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["appliedBindingConfigPath"], "env.API_KEY");
    let config = agent_adapter_config(&store, seed.agent_a).await;
    assert_eq!(
        config["env"]["API_KEY"],
        json!({ "type": "secret_ref", "secretId": secret_id.to_string(), "version": "latest" })
    );
    let bindings = bindings_for(&store, seed.company_a, seed.agent_a).await;
    assert!(
        bindings.iter().any(|b| b["configPath"] == "env.API_KEY"),
        "{bindings:?}"
    );
}
