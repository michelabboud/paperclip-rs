//! Accounting health, inspection and repair audit (W2-28):
//! board-gated company accounting projections. Reads return
//! health and integrity findings; the repair POST only appends
//! one guarded activity record.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::StoreError;
use serde_json::Value;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/accounting/health",
            get(get_accounting_health),
        )
        .route(
            "/api/companies/{cid}/accounting/inspect",
            get(inspect_accounting),
        )
        .route(
            "/api/companies/{cid}/accounting/repair",
            axum::routing::post(post_accounting_repair),
        )
}

type HandlerResult = Result<Response, ApiError>;

/// Accounting responses carry `Cache-Control: private, no-store`
/// (W2-28).
fn accounting_response(status: StatusCode, value: Value) -> HandlerResult {
    let mut response = (status, Json(value)).into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-store"),
    );
    Ok(response)
}

/// Store error mapping (W2-28): fingerprint conflicts stay 409
/// with their text; everything else follows the shared mapping.
fn accounting_error(err: StoreError) -> ApiError {
    match err {
        StoreError::Conflict(message) => ApiError::conflict(message),
        other => ApiError::from(other),
    }
}

/// Board + company gate (W2-28): board first, then company UUID,
/// access, and existence — absence concealed as one 404 text.
async fn require_accounting_company(
    state: &AppState,
    actor: &Actor,
    raw_cid: &str,
) -> Result<Uuid, ApiError> {
    actor.require_board()?;
    let cid = Uuid::parse_str(raw_cid).map_err(|_| ApiError::not_found("resource not found"))?;
    if !actor.can_access_company(cid) {
        return Err(ApiError::not_found("resource not found"));
    }
    match state.store.get_company(cid).await {
        Ok(_) => Ok(cid),
        Err(StoreError::NotFound(_)) => Err(ApiError::not_found("resource not found")),
        Err(err) => Err(ApiError::from(err)),
    }
}

async fn get_accounting_health(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = require_accounting_company(&state, &actor, &cid).await?;
    let health = state
        .store
        .accounting_health(cid)
        .await
        .map_err(accounting_error)?;
    accounting_response(StatusCode::OK, health)
}

async fn inspect_accounting(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = require_accounting_company(&state, &actor, &cid).await?;
    let inspected = state
        .store
        .inspect_accounting(cid)
        .await
        .map_err(accounting_error)?;
    accounting_response(StatusCode::OK, inspected)
}

fn is_valid_fingerprint(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn post_accounting_repair(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> HandlerResult {
    let cid = require_accounting_company(&state, &actor, &cid).await?;
    actor.require_company(cid)?;
    let Json(input) = match body {
        Ok(parts) => parts,
        Err(_) => return Err(ApiError::bad_request("Invalid repair body")),
    };
    if !input.is_object() {
        return Err(ApiError::bad_request("Invalid repair body"));
    }
    let fingerprint = input
        .get("fingerprint")
        .and_then(Value::as_str)
        .filter(|value| is_valid_fingerprint(value))
        .ok_or_else(|| ApiError::bad_request("Invalid repair fingerprint"))?;
    let reason = input
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| {
            let chars = value.chars().count();
            (1..=1000).contains(&chars)
        })
        .ok_or_else(|| ApiError::bad_request("A repair reason is required"))?;
    let actor_id = crate::routes_issues::board_user_id(&actor);
    let inspected = state
        .store
        .audit_accounting_repair(cid, fingerprint, reason, &actor_id)
        .await
        .map_err(accounting_error)?;
    accounting_response(StatusCode::OK, inspected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_domain::{AdapterType, AgentRole, new_id};
    use serde_json::json;
    use tower::ServiceExt;

    use crate::auth::sha256_hex;
    use crate::config::Config;
    use crate::routes_auth;
    use crate::routes_core;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn temp_home(tag: &str) -> String {
        std::env::temp_dir()
            .join(format!(
                "paperclip-{tag}-test-{}-{}",
                std::process::id(),
                new_id()
            ))
            .to_string_lossy()
            .into_owned()
    }

    fn local_config() -> Config {
        let home = temp_home("accounting-health");
        Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            _ => None,
        })
        .expect("local config")
    }

    fn auth_config() -> Config {
        let home = temp_home("accounting-health-auth");
        Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => {
                Some("accounting-test-signing-secret-0123456789".to_owned())
            }
            "PAPERCLIP_AUTH_DISABLE_SIGN_UP" => Some("false".to_owned()),
            _ => None,
        })
        .expect("auth config")
    }

    fn local_router(store: &paperclip_db::Store) -> Router {
        let state = AppState::new(store.clone(), local_config());
        Router::new()
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state)
    }

    fn auth_router(store: &paperclip_db::Store) -> Router {
        let state = AppState::new(store.clone(), auth_config());
        Router::new()
            .merge(routes_auth::routes())
            .merge(routes_core::routes())
            .merge(routes())
            .with_state(state)
    }

    /// Local-trusted board: loopback ConnectInfo, no credential.
    fn board_json_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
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
        req.extensions_mut().insert(ConnectInfo(peer(1)));
        req
    }

    fn key_json_request(
        method: Method,
        uri: &str,
        key: &str,
        body: Option<Value>,
    ) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer(44)));
        req
    }

    /// No ConnectInfo, no credential: the actor resolves to None.
    fn anonymous_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    async fn send(
        router: Router,
        req: Request<Body>,
    ) -> (StatusCode, Value, axum::http::HeaderMap) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value, headers)
    }

    async fn seed_board_user(
        store: &paperclip_db::Store,
        name: &str,
        email: &str,
    ) -> (Uuid, String) {
        let user = store
            .create_user(name, email, None)
            .await
            .expect("seed user");
        let raw_key = format!("accounting-test-key-{email}");
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, NULL, 'accounting-test', ?, '2026-01-01T00:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(user.id.to_string())
        .bind(sha256_hex(&raw_key))
        .execute(store.pool())
        .await
        .expect("seed board key");
        (user.id, raw_key)
    }

    async fn seed_member(store: &paperclip_db::Store, cid: Uuid, user_id: Uuid, role: &str) {
        store
            .ensure_membership(cid, "user", &user_id.to_string(), Some(role))
            .await
            .expect("seed membership");
    }

    async fn make_agent(store: &paperclip_db::Store, cid: Uuid, name: &str) -> Uuid {
        store
            .create_agent(
                cid,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("seed agent")
            .id
    }

    /// One agent in `cid` with a live API key (local router).
    async fn agent_key(router: &Router, cid: Uuid) -> String {
        let (status, agent, _) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &format!("/api/companies/{cid}/agents"),
                Some(json!({ "name": "Worker" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{agent}");
        let agent_id = agent["id"].as_str().expect("agent id");
        let (status, key_body, _) = send(
            router.clone(),
            board_json_request(
                Method::POST,
                &format!("/api/agents/{agent_id}/keys"),
                Some(json!({ "name": "k1", "responsibleUserId": "user-1" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{key_body}");
        key_body["key"].as_str().expect("plaintext key").to_owned()
    }

    /// Seed a heartbeat run; `patch` overrides columns by name
    /// (status, pending, accountedAt, version, lastError,
    /// attempts, lastAttemptAt, finishedAt, createdAt, usage,
    /// result).
    async fn seed_run(
        store: &paperclip_db::Store,
        cid: Uuid,
        agent_id: Uuid,
        patch: Value,
    ) -> Uuid {
        let stamp = "2026-01-15T10:00:00.000Z";
        let str_field = |key: &str, fallback: &str| -> String {
            patch
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_owned()
        };
        let opt_field = |key: &str| {
            patch
                .get(key)
                .and_then(Value::as_str)
                .map(ToOwned::to_owned)
        };
        let id = new_id();
        sqlx::query(
            "INSERT INTO heartbeat_runs \
                 (id, company_id, agent_id, status, finished_at, created_at, updated_at, \
                  cost_accounting_pending, cost_accounted_at, accounting_projection_version, \
                  accounting_last_error, accounting_attempt_count, accounting_last_attempt_at, \
                  usage_json, result_json) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(str_field("status", "succeeded"))
        .bind(str_field("finishedAt", stamp))
        .bind(str_field("createdAt", stamp))
        .bind(stamp)
        .bind(patch.get("pending").and_then(Value::as_i64).unwrap_or(0))
        .bind(opt_field("accountedAt"))
        .bind(opt_field("version"))
        .bind(opt_field("lastError"))
        .bind(patch.get("attempts").and_then(Value::as_i64).unwrap_or(0))
        .bind(opt_field("lastAttemptAt"))
        .bind(
            patch
                .get("usage")
                .cloned()
                .unwrap_or_else(|| json!({}))
                .to_string(),
        )
        .bind(
            patch
                .get("result")
                .cloned()
                .unwrap_or_else(|| json!({}))
                .to_string(),
        )
        .execute(store.pool())
        .await
        .expect("seed run");
        id
    }

    /// Seed one receipt/ledger cost event for `run_id`.
    #[allow(clippy::too_many_arguments)]
    async fn seed_receipt(
        store: &paperclip_db::Store,
        cid: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
        amount_sub_cents: i64,
        reported: Option<i64>,
        tokens: (i64, i64, i64),
        idem_suffix: &str,
        billing_type: &str,
        cost_status: &str,
    ) -> Uuid {
        let id = new_id();
        sqlx::query(
            "INSERT INTO cost_events \
                 (id, company_id, agent_id, heartbeat_run_id, usage_kind, provider, biller, \
                  billing_type, cost_status, model, input_tokens, cached_input_tokens, \
                  output_tokens, amount_sub_cents, reported_amount_sub_cents, \
                  idempotency_key, occurred_at, created_at) \
             VALUES (?, ?, ?, ?, 'agent', 'acme-provider', 'acme', ?, ?, 'm-1', \
                     ?, ?, ?, ?, ?, ?, '2026-01-15T10:00:00.000Z', '2026-01-15T10:00:00.000Z')",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent_id.to_string())
        .bind(run_id.to_string())
        .bind(billing_type)
        .bind(cost_status)
        .bind(tokens.0)
        .bind(tokens.1)
        .bind(tokens.2)
        .bind(amount_sub_cents)
        .bind(reported)
        .bind(format!("heartbeat:{run_id}:{idem_suffix}"))
        .execute(store.pool())
        .await
        .expect("seed receipt");
        id
    }

    async fn seed_policy(store: &paperclip_db::Store, cid: Uuid, enforcement: i64, delivered: i64) {
        sqlx::query(
            "INSERT INTO budget_policies \
                 (id, company_id, scope_type, scope_id, window_kind, \
                  enforcement_version, enforcement_delivered_version, created_at, updated_at) \
             VALUES (?, ?, 'company', ?, 'monthly', ?, ?, \
                     '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(cid.to_string())
        .bind(new_id().to_string())
        .bind(enforcement)
        .bind(delivered)
        .execute(store.pool())
        .await
        .expect("seed policy");
    }

    async fn seed_reservation(
        store: &paperclip_db::Store,
        cid: Uuid,
        agent_id: Uuid,
        tag: &str,
        amount_sub_cents: i64,
        state: &str,
    ) {
        sqlx::query(
            "INSERT INTO budget_reservations \
                 (id, company_id, decision_invocation_id, agent_id, amount_sub_cents, \
                  state, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, '2026-01-15T10:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(cid.to_string())
        .bind(format!("dec-{tag}"))
        .bind(agent_id.to_string())
        .bind(amount_sub_cents)
        .bind(state)
        .execute(store.pool())
        .await
        .expect("seed reservation");
    }

    async fn audit_count(store: &paperclip_db::Store, cid: Uuid) -> i64 {
        sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE company_id = ? AND action = 'accounting.projections_repaired'",
        )
        .bind(cid.to_string())
        .fetch_one(store.pool())
        .await
        .expect("audit count")
    }

    fn health_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/accounting/health")
    }

    fn inspect_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/accounting/inspect")
    }

    fn repair_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/accounting/repair")
    }

    fn minute_stamp(minute: i64) -> String {
        format!(
            "2026-01-15T{:02}:{:02}:00.000Z",
            10 + minute / 60,
            minute % 60
        )
    }

    #[tokio::test]
    async fn health_counts_pending_and_unpriced_independently() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "AHA")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Worker").await;

        let (status, health, headers) = send(
            router.clone(),
            board_json_request(Method::GET, &health_uri(cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{health}");
        assert_eq!(
            headers
                .get(axum::http::header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        assert_eq!(health["pendingRunCount"], 0);
        assert_eq!(health["unpricedEventCount"], 0);
        assert!(health["oldestPendingAt"].is_null());
        assert_eq!(health["pendingCancellationCount"], 0);
        assert_eq!(health["heldReservationCents"], "0.0000000");
        assert_eq!(health["items"], json!([]));

        let mut first_run = None;
        for i in 0..105 {
            let stamp = minute_stamp(i);
            let mut patch = json!({
                "pending": 1,
                "finishedAt": stamp,
                "createdAt": stamp,
            });
            if i == 0 {
                patch["usage"] = json!({ "accountingReceiptReady": false });
                patch["lastError"] = json!("boom token=supersecretvalue");
                patch["attempts"] = json!(3);
                patch["lastAttemptAt"] = json!("2026-01-15T09:00:00.000Z");
            } else if i == 1 {
                patch["usage"] = json!({
                    "accountingReceiptReady": false,
                    "accountingProviderWorkStarted": false,
                });
            }
            let run_id = seed_run(&store, cid, agent_id, patch).await;
            if i == 0 {
                first_run = Some(run_id);
            }
        }
        let anchor = seed_run(&store, cid, agent_id, json!({})).await;
        for i in 0..105 {
            seed_receipt(
                &store,
                cid,
                agent_id,
                anchor,
                1_000_000,
                None,
                (0, 0, 0),
                &format!("unp-{i}"),
                "standard",
                "unpriced",
            )
            .await;
        }
        for i in 0..3 {
            seed_receipt(
                &store,
                cid,
                agent_id,
                anchor,
                1_000_000,
                None,
                (0, 0, 0),
                &format!("sub-{i}"),
                "subscription_included",
                "unpriced",
            )
            .await;
        }
        seed_policy(&store, cid, 1, 1).await;
        seed_policy(&store, cid, 2, 1).await;
        seed_reservation(&store, cid, agent_id, "h1", 15_000_000, "held").await;
        seed_reservation(&store, cid, agent_id, "h2", 25_500_000, "held").await;
        seed_reservation(&store, cid, agent_id, "r1", 99_000_000, "released").await;

        let (status, health, _) = send(
            router.clone(),
            board_json_request(Method::GET, &health_uri(cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{health}");
        assert_eq!(health["pendingRunCount"], 105);
        assert_eq!(health["unpricedEventCount"], 105);
        assert_eq!(health["oldestPendingAt"], minute_stamp(0));
        assert_eq!(health["pendingCancellationCount"], 1);
        assert_eq!(health["heldReservationCents"], "4.0500000");
        let items = health["items"].as_array().expect("items");
        assert_eq!(items.len(), 200);
        let run_items: Vec<&Value> = items
            .iter()
            .filter(|item| item["costEventId"].is_null())
            .collect();
        let event_items: Vec<&Value> = items
            .iter()
            .filter(|item| !item["costEventId"].is_null())
            .collect();
        assert_eq!(run_items.len(), 100);
        assert_eq!(event_items.len(), 100);
        assert!(event_items.iter().all(|item| item["state"] == "unpriced"));
        let first = run_items[0];
        assert_eq!(first["runId"], first_run.expect("first run").to_string());
        assert_eq!(first["state"], "waiting_for_receipt");
        assert_eq!(first["attempts"], 3);
        assert_eq!(first["lastAttemptAt"], "2026-01-15T09:00:00.000Z");
        let first_error = first["lastError"].as_str().expect("lastError");
        assert!(!first_error.contains("supersecretvalue"), "{first_error}");
        assert_eq!(run_items[1]["state"], "retryable");
    }

    #[tokio::test]
    async fn inspect_checks_receipt_baselines_and_amounts() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "AHB")
            .await
            .expect("company")
            .id;
        let agent1 = make_agent(&store, cid, "Legacy").await;
        let agent2 = make_agent(&store, cid, "Modern").await;
        sqlx::query(
            "INSERT INTO accounting_runtime_baselines \
                 (agent_id, company_id, amount_sub_cents, input_tokens, \
                  cached_input_tokens, output_tokens, created_at) \
             VALUES (?, ?, 0, 0, 0, 0, '2026-01-01T00:00:00.000Z')",
        )
        .bind(agent2.to_string())
        .bind(cid.to_string())
        .execute(store.pool())
        .await
        .expect("seed baseline");

        let acked = "2026-01-15T11:00:00.000Z";
        // R1: acknowledged v2, receipts match usage, no baseline.
        let r1 = seed_run(
            &store,
            cid,
            agent1,
            json!({
                "version": "v2", "accountedAt": acked,
                "usage": { "costUsd": "0.0100", "inputTokens": 100, "cachedInputTokens": 10, "outputTokens": 50 },
            }),
        )
        .await;
        seed_receipt(
            &store,
            cid,
            agent1,
            r1,
            10_000_000,
            None,
            (100, 10, 50),
            "r1-1",
            "standard",
            "reported",
        )
        .await;
        // R2: pending acknowledgement.
        let r2 = seed_run(
            &store,
            cid,
            agent2,
            json!({ "version": "v2", "pending": 1 }),
        )
        .await;
        // R3: acknowledged but no receipts.
        let r3 = seed_run(
            &store,
            cid,
            agent2,
            json!({
                "version": "v2", "accountedAt": acked,
                "usage": { "costUsd": "0.0200" },
            }),
        )
        .await;
        // R4: late receipt pending, amounts otherwise match.
        let r4 = seed_run(
            &store,
            cid,
            agent2,
            json!({
                "version": "v2", "accountedAt": acked,
                "lastError": "late boom token=supersecretvalue",
                "usage": { "accountingLateReceiptPending": true, "costUsd": "0.0300", "inputTokens": 1, "cachedInputTokens": 2, "outputTokens": 3 },
            }),
        )
        .await;
        seed_receipt(
            &store,
            cid,
            agent2,
            r4,
            30_000_000,
            None,
            (1, 2, 3),
            "r4-1",
            "standard",
            "reported",
        )
        .await;
        // R5: token mismatch.
        let r5 = seed_run(
            &store,
            cid,
            agent2,
            json!({
                "version": "v2", "accountedAt": acked,
                "usage": { "costUsd": "0.0100", "inputTokens": 999, "cachedInputTokens": 10, "outputTokens": 50 },
            }),
        )
        .await;
        seed_receipt(
            &store,
            cid,
            agent2,
            r5,
            10_000_000,
            None,
            (100, 10, 50),
            "r5-1",
            "standard",
            "reported",
        )
        .await;
        // R6: corrected price reported cents match usage cents.
        let r6 = seed_run(
            &store,
            cid,
            agent2,
            json!({
                "version": "v2", "accountedAt": acked,
                "usage": { "costUsd": "0.0500", "inputTokens": 7, "cachedInputTokens": 0, "outputTokens": 8 },
            }),
        )
        .await;
        seed_receipt(
            &store,
            cid,
            agent2,
            r6,
            99_000_000,
            Some(50_000_000),
            (7, 0, 8),
            "r6-1",
            "standard",
            "reported",
        )
        .await;

        let (status, inspected, _) = send(
            router.clone(),
            board_json_request(Method::GET, &inspect_uri(cid), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inspected}");
        let fingerprint = inspected["fingerprint"].as_str().expect("fingerprint");
        assert_eq!(fingerprint.len(), 64);
        assert!(
            fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let findings = inspected["findings"].as_array().expect("findings");
        assert_eq!(findings.len(), 5, "{findings:?}");
        assert!(findings.iter().all(|f| f["repairable"] == false));
        let by_kind_entity = |kind: &str, entity: &str| {
            findings
                .iter()
                .find(|f| f["kind"] == kind && f["entityId"] == entity)
                .cloned()
        };
        let legacy = by_kind_entity("legacy_runtime", &agent1.to_string()).expect("legacy");
        assert_eq!(legacy["actual"], json!({ "baseline": "missing" }));
        assert_eq!(legacy["expected"], json!({ "baseline": "reconciled" }));
        let missing_ack =
            by_kind_entity("missing_acknowledgement", &r2.to_string()).expect("missing ack");
        assert_eq!(
            missing_ack["actual"],
            json!({ "acknowledged": "false", "events": "0" })
        );
        assert_eq!(
            missing_ack["expected"],
            json!({ "acknowledged": "true", "events": ">=1" })
        );
        let missing_receipt =
            by_kind_entity("missing_receipt", &r3.to_string()).expect("missing receipt");
        assert_eq!(
            missing_receipt["actual"],
            json!({ "acknowledged": "true", "events": "0" })
        );
        let late = by_kind_entity("receipt_mismatch", &r4.to_string()).expect("late");
        assert_eq!(late["expected"], json!({ "lateReceipt": "reconciled" }));
        let late_error = late["actual"]["error"].as_str().expect("late error");
        assert!(!late_error.contains("supersecretvalue"), "{late_error}");
        assert!(!late_error.is_empty());
        let mismatch = by_kind_entity("receipt_mismatch", &r5.to_string()).expect("mismatch");
        assert_eq!(
            mismatch["actual"],
            json!({ "cents": "1.0000000", "input": "100", "cached": "10", "output": "50" })
        );
        assert_eq!(
            mismatch["expected"],
            json!({ "cents": "1.0000000", "input": "999", "cached": "10", "output": "50" })
        );
        assert!(
            by_kind_entity("receipt_mismatch", &r6.to_string()).is_none(),
            "corrected reported cents must not mismatch"
        );
        assert!(
            by_kind_entity("receipt_mismatch", &r1.to_string()).is_none(),
            "matching receipts must not mismatch"
        );
    }

    #[tokio::test]
    async fn inspect_repeats_with_stable_fingerprint() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "AHC")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Worker").await;
        seed_run(
            &store,
            cid,
            agent_id,
            json!({ "version": "v2", "pending": 1 }),
        )
        .await;
        let (user1, key1) = seed_board_user(&store, "One", "one@example.com").await;
        let (user2, key2) = seed_board_user(&store, "Two", "two@example.com").await;
        seed_member(&store, cid, user1, "member").await;
        seed_member(&store, cid, user2, "member").await;

        let (status, first, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &inspect_uri(cid), &key1, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{first}");
        let fingerprint = first["fingerprint"].clone();
        assert_eq!(audit_count(&store, cid).await, 0);
        let runs_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(store.pool())
                .await
                .expect("runs before");

        let (status, repaired, _) = send(
            auth.clone(),
            key_json_request(
                Method::POST,
                &repair_uri(cid),
                &key1,
                Some(json!({ "fingerprint": fingerprint, "reason": "reviewed" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{repaired}");
        assert_eq!(audit_count(&store, cid).await, 1);

        let (status, second, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &inspect_uri(cid), &key2, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{second}");
        assert_eq!(second["fingerprint"], fingerprint);
        assert_eq!(second["findings"], first["findings"]);
        assert_eq!(audit_count(&store, cid).await, 1);
        let runs_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM heartbeat_runs WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(store.pool())
                .await
                .expect("runs after");
        assert_eq!(runs_before, runs_after);
    }

    #[tokio::test]
    async fn repair_uses_fingerprint_and_appends_one_audit_per_request() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "AHD")
            .await
            .expect("company")
            .id;
        let agent_id = make_agent(&store, cid, "Worker").await;
        let run_id = seed_run(
            &store,
            cid,
            agent_id,
            json!({ "version": "v2", "pending": 1, "attempts": 2 }),
        )
        .await;
        let (user1, key1) = seed_board_user(&store, "One", "one@example.com").await;
        let (user2, key2) = seed_board_user(&store, "Two", "two@example.com").await;
        seed_member(&store, cid, user1, "member").await;
        seed_member(&store, cid, user2, "member").await;

        let (status, inspected, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &inspect_uri(cid), &key1, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inspected}");
        let old_fingerprint = inspected["fingerprint"].clone();

        // Change the evidence: acknowledge the run.
        sqlx::query(
            "UPDATE heartbeat_runs SET cost_accounted_at = '2026-01-15T11:00:00.000Z', \
             cost_accounting_pending = 0 WHERE id = ?",
        )
        .bind(run_id.to_string())
        .execute(store.pool())
        .await
        .expect("acknowledge run");
        let (status, body, _) = send(
            auth.clone(),
            key_json_request(
                Method::POST,
                &repair_uri(cid),
                &key1,
                Some(json!({ "fingerprint": old_fingerprint, "reason": "stale review" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Accounting changed since inspection; inspect again before repairing"
        );
        assert_eq!(audit_count(&store, cid).await, 0);

        let (status, inspected, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &inspect_uri(cid), &key1, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inspected}");
        let fingerprint = inspected["fingerprint"].clone();
        assert_ne!(fingerprint, old_fingerprint);

        for (key, reason) in [(&key1, "  reviewed receipts  "), (&key2, "second review")] {
            let (status, body, _) = send(
                auth.clone(),
                key_json_request(
                    Method::POST,
                    &repair_uri(cid),
                    key,
                    Some(json!({ "fingerprint": fingerprint, "reason": reason })),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["fingerprint"], fingerprint);
        }
        assert_eq!(audit_count(&store, cid).await, 2);

        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT actor_id, details FROM activity_log \
             WHERE company_id = ? AND action = 'accounting.projections_repaired' \
             ORDER BY created_at ASC, id ASC",
        )
        .bind(cid.to_string())
        .fetch_all(store.pool())
        .await
        .expect("audit rows");
        assert_eq!(rows.len(), 2);
        let actor_ids: Vec<&str> = rows.iter().map(|(actor, _)| actor.as_str()).collect();
        assert!(actor_ids.contains(&user1.to_string().as_str()));
        assert!(actor_ids.contains(&user2.to_string().as_str()));
        let details: Vec<Value> = rows
            .iter()
            .map(|(_, raw)| serde_json::from_str(raw).expect("details json"))
            .collect();
        let reasons: Vec<&str> = details
            .iter()
            .map(|d| d["reason"].as_str().expect("reason"))
            .collect();
        assert!(reasons.contains(&"reviewed receipts"));
        assert!(reasons.contains(&"second review"));
        assert!(
            details
                .iter()
                .all(|d| d["repairs"] == json!([]) && d["fingerprint"] == fingerprint)
        );

        // Ledger values are unchanged by the audit-only repair.
        let attempts: i64 =
            sqlx::query_scalar("SELECT accounting_attempt_count FROM heartbeat_runs WHERE id = ?")
                .bind(run_id.to_string())
                .fetch_one(store.pool())
                .await
                .expect("attempts after");
        assert_eq!(attempts, 2);
        let events: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM cost_events WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(store.pool())
                .await
                .expect("events after");
        assert_eq!(events, 0);
    }

    #[tokio::test]
    async fn accounting_rejects_bad_body_and_callers() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "AHE")
            .await
            .expect("company")
            .id;
        let cid_b = store
            .create_company("Beta", "AHG")
            .await
            .expect("company b")
            .id;
        let (viewer, viewer_key) = seed_board_user(&store, "Viewer", "viewer@example.com").await;
        let (member, member_key) = seed_board_user(&store, "Member", "member@example.com").await;
        let (_outsider, outsider_key) =
            seed_board_user(&store, "Outsider", "outsider@example.com").await;
        seed_member(&store, cid, viewer, "viewer").await;
        seed_member(&store, cid, member, "member").await;

        let valid_fingerprint = "a".repeat(64);
        let repair = |fingerprint: Value, reason: Value| json!({ "fingerprint": fingerprint, "reason": reason });
        let bad_cases: Vec<(Value, &str)> = vec![
            (json!({ "reason": "ok" }), "Invalid repair fingerprint"),
            (
                repair(json!("A".repeat(64)), json!("ok")),
                "Invalid repair fingerprint",
            ),
            (
                repair(json!("xyz"), json!("ok")),
                "Invalid repair fingerprint",
            ),
            (
                repair(json!(valid_fingerprint.clone()), json!("")),
                "A repair reason is required",
            ),
            (
                repair(json!(valid_fingerprint.clone()), json!("   ")),
                "A repair reason is required",
            ),
            (
                repair(json!(valid_fingerprint.clone()), json!("x".repeat(1001))),
                "A repair reason is required",
            ),
            (
                repair(json!(valid_fingerprint.clone()), json!(42)),
                "A repair reason is required",
            ),
        ];
        for (payload, want_error) in bad_cases {
            let (status, body, _) = send(
                auth.clone(),
                key_json_request(Method::POST, &repair_uri(cid), &member_key, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], want_error);
        }

        // Malformed JSON body from an authorized member.
        let mut req = Request::builder()
            .method(Method::POST)
            .uri(repair_uri(cid))
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header(
                axum::http::header::AUTHORIZATION,
                format!("Bearer {member_key}"),
            )
            .body(Body::from("{broken"))
            .expect("raw request");
        req.extensions_mut().insert(ConnectInfo(peer(44)));
        let (status, body, _) = send(auth.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid repair body");

        // Malformed company path.
        let (status, body, _) = send(
            auth.clone(),
            key_json_request(
                Method::POST,
                "/api/companies/not-a-uuid/accounting/repair",
                &member_key,
                Some(repair(json!(valid_fingerprint.clone()), json!("ok"))),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "resource not found");

        // Anonymous: 401 on reads and writes.
        for (method, uri, body) in [
            (Method::GET, health_uri(cid), None),
            (
                Method::POST,
                repair_uri(cid),
                Some(repair(json!(valid_fingerprint.clone()), json!("ok"))),
            ),
        ] {
            let (status, resp, _) = send(auth.clone(), anonymous_request(method, &uri, body)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{resp}");
            assert_eq!(resp["error"], "authentication required");
        }

        // Agents of either company: 403 board access required.
        let agent_a_key = agent_key(&local, cid).await;
        let agent_b_key = agent_key(&local, cid_b).await;
        for key in [&agent_a_key, &agent_b_key] {
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(Method::GET, &health_uri(cid), key, None),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
            assert_eq!(resp["error"], "board access required");
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(
                    Method::POST,
                    &repair_uri(cid),
                    key,
                    Some(repair(json!(valid_fingerprint.clone()), json!("ok"))),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
            assert_eq!(resp["error"], "board access required");
        }

        // Viewer: reads 200, repair 403 read-only.
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &health_uri(cid), &viewer_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(
                Method::POST,
                &repair_uri(cid),
                &viewer_key,
                Some(repair(json!(valid_fingerprint.clone()), json!("ok"))),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
        assert_eq!(resp["error"], "Viewer access is read-only");

        // Board user without company access: concealed 404.
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &health_uri(cid), &outsider_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
        assert_eq!(resp["error"], "resource not found");

        assert_eq!(audit_count(&store, cid).await, 0);
    }

    #[tokio::test]
    async fn accounting_never_counts_foreign_evidence() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let auth = auth_router(&store);
        let cid_a = store
            .create_company("Alpha", "AHF")
            .await
            .expect("company a")
            .id;
        let cid_b = store
            .create_company("Beta", "AHI")
            .await
            .expect("company b")
            .id;
        let agent_a = make_agent(&store, cid_a, "AgentA").await;
        let agent_b = make_agent(&store, cid_b, "AgentB").await;
        let run_a = seed_run(
            &store,
            cid_a,
            agent_a,
            json!({ "version": "v2", "pending": 1 }),
        )
        .await;
        let run_b = seed_run(
            &store,
            cid_b,
            agent_b,
            json!({ "version": "v2", "pending": 1 }),
        )
        .await;
        seed_receipt(
            &store,
            cid_a,
            agent_a,
            run_a,
            1_000_000,
            None,
            (0, 0, 0),
            "a-unp",
            "standard",
            "unpriced",
        )
        .await;
        seed_receipt(
            &store,
            cid_b,
            agent_b,
            run_b,
            2_000_000,
            None,
            (0, 0, 0),
            "b-unp",
            "standard",
            "unpriced",
        )
        .await;
        seed_receipt(
            &store,
            cid_b,
            agent_b,
            run_b,
            3_000_000,
            None,
            (0, 0, 0),
            "b-unp2",
            "standard",
            "unpriced",
        )
        .await;
        // Cross-company association fixture: an A event pointing at
        // B's run is A's own ledger row, but B's run is never
        // scanned as A's run evidence.
        seed_receipt(
            &store,
            cid_a,
            agent_b,
            run_b,
            9_000_000,
            None,
            (0, 0, 0),
            "x-1",
            "standard",
            "unpriced",
        )
        .await;
        seed_policy(&store, cid_a, 2, 1).await;
        seed_policy(&store, cid_b, 5, 1).await;
        seed_policy(&store, cid_b, 5, 1).await;
        seed_reservation(&store, cid_a, agent_a, "fa", 10_000_000, "held").await;
        seed_reservation(&store, cid_b, agent_b, "fb", 77_000_000, "held").await;

        let (status, health_a, _) = send(
            router.clone(),
            board_json_request(Method::GET, &health_uri(cid_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{health_a}");
        assert_eq!(health_a["pendingRunCount"], 1);
        assert_eq!(health_a["unpricedEventCount"], 2);
        assert_eq!(health_a["pendingCancellationCount"], 1);
        assert_eq!(health_a["heldReservationCents"], "1.0000000");

        let (status, inspect_a, _) = send(
            router.clone(),
            board_json_request(Method::GET, &inspect_uri(cid_a), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inspect_a}");
        let (status, inspect_b, _) = send(
            router.clone(),
            board_json_request(Method::GET, &inspect_uri(cid_b), None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{inspect_b}");
        assert_ne!(inspect_a["fingerprint"], inspect_b["fingerprint"]);
        let findings_a = inspect_a["findings"].as_array().expect("findings a");
        assert_eq!(findings_a.len(), 1, "{findings_a:?}");
        assert_eq!(findings_a[0]["entityId"], run_a.to_string());
        assert_eq!(findings_a[0]["kind"], "missing_acknowledgement");

        // A board user of B only is denied A's surface entirely.
        let (user_b, key_b) = seed_board_user(&store, "Bee", "bee@example.com").await;
        seed_member(&store, cid_b, user_b, "member").await;
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &health_uri(cid_a), &key_b, None),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
        assert_eq!(resp["error"], "resource not found");
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &health_uri(cid_b), &key_b, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp["pendingRunCount"], 1);
        assert_eq!(resp["unpricedEventCount"], 2);
        assert_eq!(resp["pendingCancellationCount"], 2);
        assert_eq!(resp["heldReservationCents"], "7.7000000");
    }
}
