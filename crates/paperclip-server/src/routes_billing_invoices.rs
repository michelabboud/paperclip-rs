//! Billing invoice import and reconciliation reads (W2-27):
//! list/import invoices under a company, and read one invoice
//! with line-level reconciliation against recorded costs.

use axum::Json;
use axum::extract::DefaultBodyLimit;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::StatusCode;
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
            "/api/companies/{cid}/accounting/invoices",
            get(list_billing_invoices).post(import_billing_invoice),
        )
        .route(
            "/api/companies/{cid}/accounting/invoices/{invoiceId}",
            get(get_billing_invoice),
        )
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
}

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Invoice-route error mapping (W2-27): validation tokens become
/// `Invalid invoice <field>` 400s, store `NotFound` texts are
/// preserved (invoice/cost-event/run 404s), conflicts stay 409,
/// everything else is a 500.
fn invoice_error(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(what, message) => {
            if what == "lines" && message == "must be unique" {
                ApiError::bad_request("Invoice line identifiers must be unique")
            } else {
                ApiError::bad_request(format!("Invalid invoice {what}"))
            }
        }
        StoreError::NotFound(message) => ApiError::not_found(message),
        StoreError::Conflict(message) => ApiError::conflict(message),
        other => ApiError::from(other),
    }
}

/// Board + company gate (W2-27): board first, then company UUID,
/// access, and existence — absence concealed as one 404 text.
async fn require_invoice_company(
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

async fn list_billing_invoices(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = require_invoice_company(&state, &actor, &cid).await?;
    let invoices = state
        .store
        .list_billing_invoices(cid)
        .await
        .map_err(invoice_error)?;
    json_response(StatusCode::OK, Value::Array(invoices))
}

async fn get_billing_invoice(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, invoice_id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = require_invoice_company(&state, &actor, &cid).await?;
    let invoice_id =
        Uuid::parse_str(&invoice_id).map_err(|_| ApiError::not_found("Invoice not found"))?;
    let detail = state
        .store
        .reconcile_billing_invoice(cid, invoice_id)
        .await
        .map_err(invoice_error)?
        .ok_or_else(|| ApiError::not_found("Invoice not found"))?;
    json_response(StatusCode::OK, detail)
}

async fn import_billing_invoice(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> HandlerResult {
    let cid = require_invoice_company(&state, &actor, &cid).await?;
    actor.require_company(cid)?;
    let Json(input) = match body {
        Ok(parts) => parts,
        Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Ok((
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(serde_json::json!({ "error": "Invoice body is too large" })),
            )
                .into_response());
        }
        Err(_) => return Err(ApiError::bad_request("Invalid invoice body")),
    };
    let actor_id = crate::routes_issues::board_user_id(&actor);
    let header = state
        .store
        .import_billing_invoice(cid, &input, &actor_id)
        .await
        .map_err(invoice_error)?;
    json_response(StatusCode::CREATED, header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_domain::new_id;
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
        let home = temp_home("billing-invoices");
        Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            _ => None,
        })
        .expect("local config")
    }

    fn auth_config() -> Config {
        let home = temp_home("billing-invoices-auth");
        Config::from_getter(move |key| match key {
            "PAPERCLIP_HOME" => Some(home.clone()),
            "PAPERCLIP_DEPLOYMENT_MODE" => Some("authenticated".to_owned()),
            "PAPERCLIP_SIGNING_SECRET" => Some("billing-test-signing-secret-0123456789".to_owned()),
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
    fn anonymous_request(method: Method, uri: &str) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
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
        let raw_key = format!("billing-test-key-{email}");
        sqlx::query(
            "INSERT INTO board_api_keys (id, user_id, company_id, name, key_hash, created_at) \
             VALUES (?, ?, NULL, 'billing-test', ?, '2026-01-01T00:00:00.000Z')",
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

    /// Minimal cost event seed (usage_kind 'decision' needs no agent).
    async fn seed_cost(
        store: &paperclip_db::Store,
        cid: Uuid,
        biller: &str,
        amount_sub_cents: i64,
        provider_request_id: Option<&str>,
        cost_status: &str,
    ) -> Uuid {
        let id = new_id();
        sqlx::query(
            "INSERT INTO cost_events \
                 (id, company_id, usage_kind, provider, biller, model, \
                  amount_sub_cents, provider_request_id, cost_status, occurred_at, created_at) \
             VALUES (?, ?, 'decision', 'acme-provider', ?, 'm-1', ?, ?, ?, \
                     '2026-01-15T10:00:00.000Z', '2026-01-15T10:00:00.000Z')",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(biller)
        .bind(amount_sub_cents)
        .bind(provider_request_id)
        .bind(cost_status)
        .execute(store.pool())
        .await
        .expect("seed cost event");
        id
    }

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

    async fn count_rows(store: &paperclip_db::Store, table: &str, cid: Uuid) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE company_id = ?");
        sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
            .bind(cid.to_string())
            .fetch_one(store.pool())
            .await
            .expect("count rows")
    }

    async fn invoice_counts(store: &paperclip_db::Store, cid: Uuid) -> (i64, i64, i64, i64) {
        let invoice_activities: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log \
             WHERE company_id = ? AND action = 'accounting.invoice_imported'",
        )
        .bind(cid.to_string())
        .fetch_one(store.pool())
        .await
        .expect("count invoice activities");
        (
            count_rows(store, "billing_invoices", cid).await,
            count_rows(store, "billing_invoice_lines", cid).await,
            count_rows(store, "finance_events", cid).await,
            invoice_activities,
        )
    }

    fn collection_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/accounting/invoices")
    }

    fn invoice_line(external_id: &str, amount: &str, patch: Value) -> Value {
        let mut line = json!({
            "externalId": external_id,
            "amountCents": amount,
            "occurredAt": "2026-01-15T10:00:00Z",
        });
        if let (Some(dst), Some(src)) = (line.as_object_mut(), patch.as_object()) {
            for (key, value) in src {
                dst.insert(key.clone(), value.clone());
            }
        }
        line
    }

    #[tokio::test]
    async fn invoice_import_posts_atomic_ledger_and_audit() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "BIA")
            .await
            .expect("company")
            .id;
        let ev_inf = seed_cost(&store, cid, "acme", 10_000_000, None, "reported").await;
        let ev_fee = seed_cost(&store, cid, "acme", 2_500_000, None, "reported").await;
        let ev_cr = seed_cost(&store, cid, "acme", 5_000_000, None, "reported").await;
        let payload = json!({
            "biller": "acme",
            "externalId": "INV-1",
            "currency": "usd",
            "lines": [
                invoice_line("L-inf", "1.0000000", json!({ "costEventId": ev_inf })),
                invoice_line("L-fee", "0.2500000", json!({ "kind": "fee", "costEventId": ev_fee })),
                invoice_line("L-cr", "0.5000000", json!({ "kind": "credit", "costEventId": ev_cr })),
            ],
        });
        let (status, header, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header}");
        assert_eq!(header["biller"], "acme");
        assert_eq!(header["externalId"], "INV-1");
        assert_eq!(header["currency"], "USD");
        assert_eq!(header["importedBy"], "local-board");
        assert!(
            header["receiptHash"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert_eq!(count_rows(&store, "billing_invoice_lines", cid).await, 3);
        assert_eq!(count_rows(&store, "finance_events", cid).await, 3);
        assert_eq!(invoice_counts(&store, cid).await.3, 1);

        let kinds: Vec<(String, String, i64)> = sqlx::query_as(
            "SELECT event_kind, direction, amount_sub_cents FROM finance_events \
             WHERE company_id = ? ORDER BY event_kind, direction",
        )
        .bind(cid.to_string())
        .fetch_all(store.pool())
        .await
        .expect("finance rows");
        assert_eq!(
            kinds,
            vec![
                ("credit_refund".to_owned(), "credit".to_owned(), 5_000_000),
                (
                    "inference_charge".to_owned(),
                    "debit".to_owned(),
                    10_000_000
                ),
                ("platform_fee".to_owned(), "debit".to_owned(), 2_500_000),
            ]
        );
        let action: String =
            sqlx::query_scalar("SELECT action FROM activity_log WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(store.pool())
                .await
                .expect("activity action");
        assert_eq!(action, "accounting.invoice_imported");

        let invoice_id = header["id"].as_str().expect("invoice id").to_owned();
        let (status, detail, _) = send(
            router.clone(),
            board_json_request(
                Method::GET,
                &format!("{}/{invoice_id}", collection_uri(cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let lines = detail["lines"].as_array().expect("lines");
        assert_eq!(lines.len(), 3);
        let amounts: Vec<&str> = lines
            .iter()
            .map(|l| l["amountCents"].as_str().expect("amount"))
            .collect();
        assert_eq!(amounts, vec!["0.5000000", "0.2500000", "1.0000000"]);
        let by_external = |id: &str| {
            lines
                .iter()
                .find(|l| l["externalId"] == id)
                .expect("line by external id")
                .clone()
        };
        assert_eq!(by_external("L-inf")["status"], "matched");
        assert_eq!(by_external("L-inf")["costEventId"], ev_inf.to_string());
        assert_eq!(by_external("L-fee")["status"], "non_inference");
        assert_eq!(by_external("L-cr")["status"], "non_inference");
    }

    #[tokio::test]
    async fn invoice_replay_ignores_line_order_and_keeps_original_importer() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let auth = auth_router(&store);
        let cid = store
            .create_company("Alpha", "BIB")
            .await
            .expect("company")
            .id;
        let (user1, key1) = seed_board_user(&store, "One", "one@example.com").await;
        let (user2, key2) = seed_board_user(&store, "Two", "two@example.com").await;
        seed_member(&store, cid, user1, "member").await;
        seed_member(&store, cid, user2, "member").await;
        let ev = seed_cost(&store, cid, "acme", 10_000_000, None, "reported").await;
        let line_a = invoice_line("A", "1.0000000", json!({ "costEventId": ev }));
        let line_b = invoice_line("B", "0.1000000", json!({ "kind": "fee" }));
        let payload_ab = json!({
            "biller": "acme", "externalId": "INV-R", "currency": "USD",
            "lines": [line_a.clone(), line_b.clone()],
        });
        let payload_ba = json!({
            "biller": "acme", "externalId": "INV-R", "currency": "USD",
            "lines": [line_b, line_a],
        });
        let uri = collection_uri(cid);
        let first = send(
            auth.clone(),
            key_json_request(Method::POST, &uri, &key1, Some(payload_ab)),
        );
        let second = send(
            auth.clone(),
            key_json_request(Method::POST, &uri, &key2, Some(payload_ba.clone())),
        );
        let (first, second) = tokio::join!(first, second);
        assert_eq!(first.0, StatusCode::CREATED, "{}", first.1);
        assert_eq!(second.0, StatusCode::CREATED, "{}", second.1);
        assert_eq!(first.1["id"], second.1["id"]);
        assert_eq!(first.1["receiptHash"], second.1["receiptHash"]);
        assert!(
            [
                first.1["importedBy"].clone(),
                second.1["importedBy"].clone()
            ]
            .contains(&json!(user1.to_string()))
                || [
                    first.1["importedBy"].clone(),
                    second.1["importedBy"].clone()
                ]
                .contains(&json!(user2.to_string()))
        );

        let (status, replay, _) = send(
            auth.clone(),
            key_json_request(Method::POST, &uri, &key2, Some(payload_ba)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{replay}");
        assert_eq!(replay["id"], first.1["id"]);
        assert_eq!(replay["importedBy"], first.1["importedBy"]);
        assert_eq!(count_rows(&store, "billing_invoices", cid).await, 1);
        assert_eq!(count_rows(&store, "billing_invoice_lines", cid).await, 2);
        assert_eq!(count_rows(&store, "finance_events", cid).await, 1);
        assert_eq!(invoice_counts(&store, cid).await.3, 1);
    }

    #[tokio::test]
    async fn invoice_rejects_changed_receipt_and_rolls_back_invalid_reference() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "BIC")
            .await
            .expect("company")
            .id;
        let ev = seed_cost(&store, cid, "acme", 10_000_000, None, "reported").await;
        let base = json!({
            "biller": "acme", "externalId": "INV-C", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({ "costEventId": ev }))],
        });
        let (status, header, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(base)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header}");
        let before = invoice_counts(&store, cid).await;
        assert_eq!(before, (1, 1, 1, 1));

        let changed = json!({
            "biller": "acme", "externalId": "INV-C", "currency": "USD",
            "lines": [invoice_line("L1", "2.0000000", json!({ "costEventId": ev }))],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(changed)),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Invoice identifier already has different contents"
        );
        assert_eq!(invoice_counts(&store, cid).await, before);

        let foreign_event = json!({
            "biller": "acme", "externalId": "INV-D", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({ "costEventId": new_id() }))],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(foreign_event)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Invoice cost event not found");
        assert_eq!(invoice_counts(&store, cid).await, before);

        let foreign_run = json!({
            "biller": "acme", "externalId": "INV-E", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({ "runId": new_id() }))],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(foreign_run)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Invoice run not found");
        assert_eq!(invoice_counts(&store, cid).await, before);
    }

    #[tokio::test]
    async fn invoice_rejects_bad_body_and_duplicate_lines() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "BID")
            .await
            .expect("company")
            .id;
        let uri = collection_uri(cid);
        let good_line = invoice_line("L1", "1.0000000", json!({}));
        let cases: Vec<(Value, &str)> = vec![
            (
                json!({
                    "biller": "acme", "externalId": "X1", "currency": "USD",
                    "lines": [invoice_line("L1", "1.0000000", json!({ "occurredAt": "not-a-time" }))],
                }),
                "Invalid invoice lines.occurredAt",
            ),
            (
                json!({
                    "biller": "acme", "externalId": "X2", "currency": "US",
                    "lines": [good_line.clone()],
                }),
                "Invalid invoice currency",
            ),
            (
                json!({
                    "biller": "acme", "externalId": "X3", "currency": "USD",
                    "lines": [invoice_line("L1", "-1.0000000", json!({}))],
                }),
                "Invalid invoice lines.amountCents",
            ),
            (
                json!({
                    "biller": "acme", "externalId": "X4", "currency": "USD",
                    "lines": [invoice_line("L1", "99999999999999999999.0000000", json!({}))],
                }),
                "Invalid invoice lines.amountCents",
            ),
            (
                json!({ "biller": "acme", "externalId": "X5", "currency": "USD" }),
                "Invalid invoice lines",
            ),
            (
                json!({
                    "biller": "acme", "externalId": "X6", "currency": "USD",
                    "lines": [
                        invoice_line(" L1 ", "1.0000000", json!({})),
                        invoice_line("L1", "2.0000000", json!({})),
                    ],
                }),
                "Invoice line identifiers must be unique",
            ),
        ];
        for (payload, want_error) in cases {
            let (status, body, _) = send(
                router.clone(),
                board_json_request(Method::POST, &uri, Some(payload)),
            )
            .await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(body["error"], want_error);
        }
        assert_eq!(count_rows(&store, "billing_invoices", cid).await, 0);
        assert_eq!(count_rows(&store, "billing_invoice_lines", cid).await, 0);
        assert_eq!(count_rows(&store, "finance_events", cid).await, 0);
    }

    #[tokio::test]
    async fn invoice_reconciliation_reports_all_match_states() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "BIE")
            .await
            .expect("company")
            .id;
        let ev_equal = seed_cost(&store, cid, "acme", 10_000_000, Some("req-eq"), "reported").await;
        let ev_diff = seed_cost(
            &store,
            cid,
            "acme",
            20_000_000,
            Some("req-diff"),
            "reported",
        )
        .await;
        let ev_unpriced =
            seed_cost(&store, cid, "acme", 30_000_000, Some("req-unp"), "unpriced").await;
        let ev_amb1 = seed_cost(&store, cid, "acme", 40_000_000, Some("req-amb"), "reported").await;
        let _ev_amb2 =
            seed_cost(&store, cid, "acme", 40_000_000, Some("req-amb"), "reported").await;
        let ev_shared =
            seed_cost(&store, cid, "acme", 50_000_000, Some("req-sh"), "reported").await;
        let payload = json!({
            "biller": "acme", "externalId": "INV-M", "currency": "USD",
            "lines": [
                invoice_line("L01-eq", "1.0000000", json!({ "providerRequestId": "req-eq" })),
                invoice_line("L02-diff", "1.5000000", json!({ "providerRequestId": "req-diff" })),
                invoice_line("L03-unp", "3.0000000", json!({ "providerRequestId": "req-unp" })),
                invoice_line("L04-none", "9.0000000", json!({ "providerRequestId": "req-missing" })),
                invoice_line("L05-amb", "4.0000000", json!({ "providerRequestId": "req-amb" })),
                invoice_line("L06-sh1", "5.0000000", json!({ "providerRequestId": "req-sh" })),
                invoice_line("L07-sh2", "5.0000000", json!({ "providerRequestId": "req-sh" })),
                invoice_line("L08-fee", "0.1000000", json!({ "kind": "fee" })),
            ],
        });
        let (status, header, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(payload)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header}");
        let invoice_id = header["id"].as_str().expect("invoice id");
        let detail_uri = format!("{}/{invoice_id}", collection_uri(cid));
        let (status, detail, _) = send(
            router.clone(),
            board_json_request(Method::GET, &detail_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        let lines = detail["lines"].as_array().expect("lines");
        let ids: Vec<&str> = lines
            .iter()
            .map(|l| l["externalId"].as_str().expect("external id"))
            .collect();
        assert_eq!(
            ids,
            vec![
                "L01-eq", "L02-diff", "L03-unp", "L04-none", "L05-amb", "L06-sh1", "L07-sh2",
                "L08-fee"
            ]
        );
        let by_external = |id: &str| {
            lines
                .iter()
                .find(|l| l["externalId"] == id)
                .expect("line by external id")
                .clone()
        };
        let eq = by_external("L01-eq");
        assert_eq!(eq["status"], "matched");
        assert_eq!(eq["matchedEventId"], ev_equal.to_string());
        assert_eq!(eq["recordedCents"], "1.0000000");
        assert_eq!(eq["differenceCents"], "0.0000000");
        let diff = by_external("L02-diff");
        assert_eq!(diff["status"], "difference");
        assert_eq!(diff["matchedEventId"], ev_diff.to_string());
        assert_eq!(diff["recordedCents"], "2.0000000");
        assert_eq!(diff["differenceCents"], "-0.5000000");
        let unp = by_external("L03-unp");
        assert_eq!(unp["status"], "difference");
        assert_eq!(unp["matchedEventId"], ev_unpriced.to_string());
        assert_eq!(unp["differenceCents"], "0.0000000");
        let none = by_external("L04-none");
        assert_eq!(none["status"], "unmatched");
        assert!(none["matchedEventId"].is_null());
        assert!(none["recordedCents"].is_null());
        assert!(none["differenceCents"].is_null());
        let amb = by_external("L05-amb");
        assert_eq!(amb["status"], "ambiguous");
        assert!(amb["matchedEventId"].is_null());
        assert_eq!(amb["pricing"], json!({}));
        for shared_id in ["L06-sh1", "L07-sh2"] {
            let shared = by_external(shared_id);
            assert_eq!(shared["status"], "ambiguous");
            assert_eq!(shared["matchedEventId"], ev_shared.to_string());
            assert_eq!(shared["recordedCents"], "5.0000000");
            assert_eq!(shared["differenceCents"], "0.0000000");
        }
        let fee = by_external("L08-fee");
        assert_eq!(fee["status"], "non_inference");
        assert!(fee["matchedEventId"].is_null());
        let _ = ev_amb1;

        let (status, again, _) = send(
            router.clone(),
            board_json_request(Method::GET, &detail_uri, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again, detail);

        let eur = json!({
            "biller": "acme", "externalId": "INV-EUR", "currency": "EUR",
            "lines": [invoice_line("E1", "1.0000000", json!({ "providerRequestId": "req-eq" }))],
        });
        let (status, header, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(eur)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header}");
        let eur_id = header["id"].as_str().expect("eur invoice id");
        let (status, detail, _) = send(
            router.clone(),
            board_json_request(
                Method::GET,
                &format!("{}/{eur_id}", collection_uri(cid)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{detail}");
        assert_eq!(detail["lines"][0]["status"], "unsupported_currency");
        assert!(detail["lines"][0]["matchedEventId"].is_null());
    }

    #[tokio::test]
    async fn invoice_does_not_duplicate_verified_debit() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let router = local_router(&store);
        let cid = store
            .create_company("Alpha", "BIG2")
            .await
            .expect("company")
            .id;
        let ev1 = seed_cost(&store, cid, "acme", 10_000_000, None, "reported").await;
        store
            .record_finance_event(
                cid,
                &json!({
                    "idempotencyKey": "seed-debit-1",
                    "eventKind": "inference_charge",
                    "direction": "debit",
                    "biller": "acme",
                    "amountCents": "1.0000000",
                    "occurredAt": "2026-01-15T10:00:00Z",
                    "costEventId": ev1,
                }),
            )
            .await
            .expect("seed verified debit");
        assert_eq!(count_rows(&store, "finance_events", cid).await, 1);

        // Existing verified debit suppresses the invoice charge.
        let inv1 = json!({
            "biller": "acme", "externalId": "INV-S1", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({ "costEventId": ev1 }))],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(inv1)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(count_rows(&store, "finance_events", cid).await, 1);

        // One candidate shared by two lines charges neither line.
        let _ev2 = seed_cost(
            &store,
            cid,
            "acme",
            20_000_000,
            Some("req-shared6"),
            "reported",
        )
        .await;
        let inv2 = json!({
            "biller": "acme", "externalId": "INV-S2", "currency": "USD",
            "lines": [
                invoice_line("L1", "2.0000000", json!({ "providerRequestId": "req-shared6" })),
                invoice_line("L2", "2.0000000", json!({ "providerRequestId": "req-shared6" })),
            ],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(inv2)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(count_rows(&store, "finance_events", cid).await, 1);

        // A provider_cost_report debit alone does not suppress. The
        // public finance recorder rejects that server-forced source,
        // so seed the row directly (provider-report writer's shape).
        let ev3 = seed_cost(&store, cid, "acme", 30_000_000, Some("req-rep"), "reported").await;
        sqlx::query(
            "INSERT INTO finance_events \
                 (id, company_id, cost_event_id, idempotency_key, event_kind, direction, \
                  biller, amount_sub_cents, currency, metadata_json, occurred_at, created_at) \
             VALUES (?, ?, ?, 'seed-report-1', 'inference_charge', 'debit', \
                     'acme', 30000000, 'USD', ?, '2026-01-15T10:00:00.000Z', '2026-01-15T10:00:00.000Z')",
        )
        .bind(new_id().to_string())
        .bind(cid.to_string())
        .bind(ev3.to_string())
        .bind(json!({ "source": "provider_cost_report" }).to_string())
        .execute(store.pool())
        .await
        .expect("seed provider report debit");
        assert_eq!(count_rows(&store, "finance_events", cid).await, 2);
        let inv3 = json!({
            "biller": "acme", "externalId": "INV-S3", "currency": "USD",
            "lines": [invoice_line("L1", "3.0000000", json!({ "providerRequestId": "req-rep" }))],
        });
        let (status, body, _) = send(
            router.clone(),
            board_json_request(Method::POST, &collection_uri(cid), Some(inv3)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(count_rows(&store, "finance_events", cid).await, 3);
        assert_eq!(count_rows(&store, "billing_invoices", cid).await, 3);
    }

    #[tokio::test]
    async fn invoice_reads_and_writes_enforce_caller_scope() {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let local = local_router(&store);
        let auth = auth_router(&store);
        let cid_a = store
            .create_company("Alpha", "BIF")
            .await
            .expect("company a")
            .id;
        let cid_b = store
            .create_company("Beta", "BIG")
            .await
            .expect("company b")
            .id;
        let (viewer, viewer_key) = seed_board_user(&store, "Viewer", "viewer@example.com").await;
        let (member, member_key) = seed_board_user(&store, "Member", "member@example.com").await;
        let (admin, admin_key) = seed_board_user(&store, "Admin", "admin@example.com").await;
        let (_outsider, outsider_key) =
            seed_board_user(&store, "Outsider", "outsider@example.com").await;
        seed_member(&store, cid_a, viewer, "viewer").await;
        seed_member(&store, cid_a, member, "member").await;
        seed_member(&store, cid_a, admin, "admin").await;

        let base = json!({
            "biller": "acme", "externalId": "INV-A1", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({}))]
        });
        let (status, header_a, _) = send(
            local.clone(),
            board_json_request(Method::POST, &collection_uri(cid_a), Some(base)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header_a}");
        assert_eq!(header_a["importedBy"], "local-board");
        let invoice_a = header_a["id"].as_str().expect("invoice a id").to_owned();
        let base_b = json!({
            "biller": "acme", "externalId": "INV-B1", "currency": "USD",
            "lines": [invoice_line("L1", "1.0000000", json!({}))]
        });
        let (status, header_b, _) = send(
            local.clone(),
            board_json_request(Method::POST, &collection_uri(cid_b), Some(base_b)),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{header_b}");
        let invoice_b = header_b["id"].as_str().expect("invoice b id").to_owned();

        let post_payload = |external_id: &str| {
            json!({
                "biller": "acme", "externalId": external_id, "currency": "USD",
                "lines": [invoice_line("L1", "1.0000000", json!({}))]
            })
        };
        let list_a = collection_uri(cid_a);
        let detail_a = format!("{list_a}/{invoice_a}");

        // Anonymous: 401 on reads and writes.
        for (method, uri, _) in [
            (Method::GET, list_a.clone(), None),
            (Method::POST, list_a.clone(), Some(post_payload("INV-ANON"))),
        ] {
            let (status, resp, _) = send(auth.clone(), anonymous_request(method, &uri)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{resp}");
            assert_eq!(resp["error"], "authentication required");
        }

        // Agents (own and foreign company agents): 403 before lookup.
        let agent_a_key = agent_key(&local, cid_a).await;
        let agent_b_key = agent_key(&local, cid_b).await;
        for key in [&agent_a_key, &agent_b_key] {
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(Method::GET, &list_a, key, None),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
            assert_eq!(resp["error"], "board access required");
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(Method::POST, &list_a, key, Some(post_payload("INV-AGENT"))),
            )
            .await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
            assert_eq!(resp["error"], "board access required");
        }

        // Viewer: reads 200, write 403.
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &list_a, &viewer_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        assert_eq!(resp.as_array().expect("list").len(), 1);
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(Method::GET, &detail_a, &viewer_key, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(
                Method::POST,
                &list_a,
                &viewer_key,
                Some(post_payload("INV-VIEWER")),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{resp}");
        assert_eq!(resp["error"], "Viewer access is read-only");

        // Member and administrator: reads 200, writes 201.
        for (key, external_id) in [(&member_key, "INV-MEMBER"), (&admin_key, "INV-ADMIN")] {
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(Method::GET, &list_a, key, None),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{resp}");
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(Method::POST, &list_a, key, Some(post_payload(external_id))),
            )
            .await;
            assert_eq!(status, StatusCode::CREATED, "{resp}");
        }

        // Board user without company access: concealed 404.
        for (method, uri, body) in [
            (Method::GET, list_a.clone(), None),
            (
                Method::POST,
                list_a.clone(),
                Some(post_payload("INV-OUTSIDER")),
            ),
        ] {
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(method, &uri, &outsider_key, body),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
            assert_eq!(resp["error"], "resource not found");
        }

        // Malformed company id: same concealed 404.
        let (status, resp, _) = send(
            auth.clone(),
            key_json_request(
                Method::GET,
                "/api/companies/not-a-uuid/accounting/invoices",
                &member_key,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
        assert_eq!(resp["error"], "resource not found");

        // Foreign or absent invoice under own company path: invoice 404.
        for target in [invoice_b.clone(), new_id().to_string()] {
            let (status, resp, _) = send(
                auth.clone(),
                key_json_request(
                    Method::GET,
                    &format!("{list_a}/{target}"),
                    &member_key,
                    None,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{resp}");
            assert_eq!(resp["error"], "Invoice not found");
        }

        // Local board: reads 200, writes 201.
        let (status, resp, _) = send(
            local.clone(),
            board_json_request(Method::GET, &list_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{resp}");
        let (status, resp, _) = send(
            local.clone(),
            board_json_request(Method::POST, &list_a, Some(post_payload("INV-LOCAL"))),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{resp}");
        assert_eq!(resp["importedBy"], "local-board");
    }
}
