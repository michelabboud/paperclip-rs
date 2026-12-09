//! Routine routes: CRUD-lite, manual fire, trigger creation, run list.
//!
//! Phase 1 honesty notes:
//! - The store has no routine field-update method, so PATCH supports
//!   `status` only; a present `title` or `assigneeAgentId` answers 422
//!   instead of silently ignoring the field.
//! - Schedule triggers store their `timezone` but next-fire math is
//!   UTC (see `services::routines`).
//! - The public webhook fire endpoint (Phase 8 contract section 9)
//!   verifies a timestamped HMAC-SHA256 over the raw body against
//!   the trigger's company secret, with a replay window; unknown
//!   `publicId` answers 404, any authentication failure answers
//!   401 and never fires. Upstream signingModes beyond this
//!   timestamped-HMAC default (none / bearer / app-webhook) and
//!   delivery receipts stay deferred — triggers without a secret
//!   fail closed.
//! - Mutations beyond reads require board or the routine's assigned
//!   agent (self); cross-company access answers 404.

use std::str::FromStr;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use hmac::{Hmac, KeyInit, Mac};
use paperclip_domain::IssuePriority;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::routines::{RoutineError, fire_routine, next_fire_after};
use crate::services::secrets::global_provider;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{cid}/routines",
            get(list_routines).post(create_routine),
        )
        .route("/api/routines/{id}", get(get_routine).patch(patch_routine))
        .route("/api/routines/{id}/run", post(run_routine))
        .route("/api/routines/{id}/triggers", post(create_trigger))
        .route("/api/routines/{id}/runs", get(list_runs))
        // Public webhook fire (no Actor): HMAC-authenticated by the
        // handler itself (contract section 9). Unknown publicId
        // answers 404; every authentication failure answers 401.
        .route(
            "/api/routine-triggers/public/{publicId}/fire",
            post(fire_webhook_trigger),
        )
}

fn map_routine_error(err: RoutineError) -> ApiError {
    match err {
        RoutineError::Store(store_err) => ApiError::from(store_err),
        RoutineError::InvalidRoutine(msg) => ApiError::validation(msg),
        RoutineError::NoAssignee(_) => ApiError::validation("routine has no assignee agent"),
    }
}

/// Load a routine and check the actor's company scope. Cross-company
/// access answers 404 via `require_company`; a missing routine is 404.
async fn load_routine(state: &AppState, actor: &Actor, id: Uuid) -> Result<Value, ApiError> {
    let routine = state.store.get_routine(id).await?;
    let company_id = routine
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine row missing companyId"))?;
    actor.require_company(company_id)?;
    Ok(routine)
}

/// G: malformed path UUIDs answer 404, never axum's default 400.
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn routine_assignee(routine: &Value) -> Option<Uuid> {
    routine
        .get("assigneeAgentId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

/// Board, or the routine's own assignee agent, may fire and add
/// triggers. Call only after the company check has passed.
fn require_board_or_assignee(actor: &Actor, routine: &Value) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } if routine_assignee(routine) == Some(*agent_id) => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "only the board or the assigned agent may do this",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn parse_optional_uuid(value: &Option<String>, field: &str) -> Result<Option<Uuid>, ApiError> {
    match value {
        None => Ok(None),
        Some(text) => Uuid::parse_str(text)
            .map(Some)
            .map_err(|_| ApiError::validation(format!("invalid {field} uuid"))),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateRoutineBody {
    title: String,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    goal_id: Option<String>,
    #[serde(default)]
    assignee_agent_id: Option<String>,
    #[serde(default)]
    priority: Option<String>,
}

async fn list_routines(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let routines = state.store.list_routines(cid).await?;
    Ok(Json(json!(routines)))
}

async fn create_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<CreateRoutineBody>,
) -> Result<impl IntoResponse, ApiError> {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    if body.title.trim().is_empty() {
        return Err(ApiError::validation("title must not be empty"));
    }
    let priority = match &body.priority {
        None => IssuePriority::Medium,
        Some(text) => IssuePriority::from_str(text)
            .map_err(|_| ApiError::validation(format!("invalid priority {text:?}")))?,
    };
    let assignee_agent_id = parse_optional_uuid(&body.assignee_agent_id, "assigneeAgentId")?;
    // M1: the assignee must belong to this company.
    if let Some(target) = assignee_agent_id {
        match state.store.get_agent(target).await {
            Ok(found) if found.company_id == cid => {}
            Ok(_) => {
                return Err(ApiError::validation(
                    "assigneeAgentId belongs to another company",
                ));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("assigneeAgentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let routine = state
        .store
        .create_routine(
            cid,
            body.title.trim(),
            parse_optional_uuid(&body.project_id, "projectId")?,
            parse_optional_uuid(&body.goal_id, "goalId")?,
            assignee_agent_id,
            priority,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(routine)))
}
async fn get_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    Ok(Json(load_routine(&state, &actor, id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PatchRoutineBody {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    assignee_agent_id: Option<String>,
}

async fn patch_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<PatchRoutineBody>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    // M1: board-or-assignee only (cross-company already 404 above).
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    // The Phase-1 store can only change status; refuse the rest
    // loudly instead of pretending the update landed.
    if body.title.is_some() {
        return Err(ApiError::validation("title update not in Phase-1 store"));
    }
    if body.assignee_agent_id.is_some() {
        return Err(ApiError::validation(
            "assigneeAgentId update not in Phase-1 store",
        ));
    }
    match &body.status {
        Some(status) => {
            let status = status.trim();
            if status.is_empty() {
                return Err(ApiError::validation("status must not be empty"));
            }
            if !matches!(status, "active" | "paused" | "archived") {
                return Err(ApiError::validation(format!(
                    "invalid status {status:?}; expected active, paused, or archived"
                )));
            }
            Ok(Json(state.store.set_routine_status(id, status).await?))
        }
        // No updatable field supplied: return the routine unchanged.
        None => Ok(Json(routine)),
    }
}

async fn run_routine(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<impl IntoResponse, ApiError> {
    let id = path_uuid(&id)?;
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    let (issue_id, run_id) = fire_routine(&state.store, &routine, None, "manual")
        .await
        .map_err(map_routine_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "issueId": issue_id.to_string(),
            "routineRunId": run_id.to_string(),
        })),
    ))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateTriggerBody {
    kind: String,
    #[serde(default)]
    cron_expression: Option<String>,
    #[serde(default)]
    timezone: Option<String>,
    /// Webhook only: company secret the HMAC fire route verifies
    /// against. Absent → the trigger fails closed (401) at fire.
    #[serde(default)]
    secret_id: Option<String>,
    /// Webhook only: replay window in seconds (default 300 at fire).
    #[serde(default)]
    replay_window_sec: Option<i64>,
}

async fn create_trigger(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<CreateTriggerBody>,
) -> Result<impl IntoResponse, ApiError> {
    let id = path_uuid(&id)?;
    let routine = load_routine(&state, &actor, id).await?;
    require_board_or_assignee(&actor, &routine)?;
    let company_id = routine
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine row missing companyId"))?;

    match body.kind.as_str() {
        "schedule" => {
            let expression = body
                .cron_expression
                .as_deref()
                .filter(|text| !text.trim().is_empty())
                .ok_or_else(|| ApiError::validation("cronExpression is required"))?;
            if let Some(tz) = &body.timezone
                && tz.trim().is_empty()
            {
                return Err(ApiError::validation("timezone must not be empty"));
            }
            let next_run_at =
                next_fire_after(expression, paperclip_domain::now()).ok_or_else(|| {
                    ApiError::validation("invalid cron expression or no upcoming fire time")
                })?;
            let trigger_id = state
                .store
                .create_routine_trigger(
                    company_id,
                    id,
                    "schedule",
                    Some(expression),
                    body.timezone.as_deref(),
                    Some(next_run_at),
                    None,
                )
                .await?;
            Ok((
                StatusCode::CREATED,
                Json(json!({
                    "id": trigger_id.to_string(),
                    "kind": "schedule",
                    "nextRunAt": next_run_at
                        .format(&time::format_description::well_known::Rfc3339)
                        .map_err(|_| ApiError::internal("nextRunAt format failed"))?,
                })),
            ))
        }
        "webhook" => {
            // Optional HMAC secret (contract section 9): when
            // supplied it must exist in this company. Absent keeps
            // the Phase-1 creation shape; such triggers fail closed
            // at fire time (401, never an unauthenticated fire).
            let secret_uuid = parse_optional_uuid(&body.secret_id, "secretId")?;
            if let Some(secret_id) = secret_uuid {
                match state.store.get_secret(secret_id).await? {
                    Some(secret) if secret.company_id == company_id => {}
                    Some(_) => {
                        return Err(ApiError::validation("secretId belongs to another company"));
                    }
                    None => {
                        return Err(ApiError::validation("secretId not found"));
                    }
                }
            }
            if let Some(window) = body.replay_window_sec
                && window < 0
            {
                return Err(ApiError::validation("replayWindowSec must not be negative"));
            }
            let public_id = format!("rt_{}", Uuid::new_v4().simple());
            let trigger_id = state
                .store
                .create_routine_trigger(
                    company_id,
                    id,
                    "webhook",
                    None,
                    None,
                    None,
                    Some(&public_id),
                )
                .await?;
            if secret_uuid.is_some() || body.replay_window_sec.is_some() {
                state
                    .store
                    .set_routine_trigger_webhook_secret(
                        trigger_id,
                        secret_uuid,
                        body.replay_window_sec,
                    )
                    .await?;
            }
            let mut response = json!({
                "id": trigger_id.to_string(),
                "kind": "webhook",
                "publicId": public_id,
            });
            if let Some(secret_id) = secret_uuid {
                response["secretId"] = json!(secret_id.to_string());
            }
            if let Some(window) = body.replay_window_sec {
                response["replayWindowSec"] = json!(window);
            }
            Ok((StatusCode::CREATED, Json(response)))
        }
        other => Err(ApiError::validation(format!(
            "unknown trigger kind {other:?}; expected schedule or webhook"
        ))),
    }
}

async fn list_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&id)?;
    load_routine(&state, &actor, id).await?;
    let runs = state.store.list_routine_runs(id).await?;
    Ok(Json(json!(runs)))
}

// -- public webhook fire (Phase 8 contract section 9, S7) -------------------

/// Default replay window when the trigger row carries none
/// (upstream `replayWindowSec ?? 300`).
const DEFAULT_WEBHOOK_REPLAY_WINDOW_SEC: i64 = 300;

/// Parse an `x-paperclip-timestamp` header to epoch milliseconds.
/// Mirrors upstream `normalizeWebhookTimestampMs`: a finite number
/// above 1e12 is already milliseconds, anything smaller is seconds.
fn webhook_timestamp_ms(raw: &str) -> Option<i64> {
    let parsed: f64 = raw.trim().parse().ok()?;
    if !parsed.is_finite() {
        return None;
    }
    Some(if parsed > 1e12 {
        parsed as i64
    } else {
        (parsed * 1000.0) as i64
    })
}

/// Expected signature: lowercase hex HMAC-SHA256 of
/// `{timestampHeader}.{rawBody}` under the secret (upstream
/// timestamped-HMAC default signing mode).
fn expected_webhook_signature(secret: &str, timestamp_header: &str, raw_body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp_header.as_bytes());
    mac.update(b".");
    mac.update(raw_body);
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// Constant-time signature + replay-window verification. Any
/// malformed input is simply `false` — the caller answers one
/// uniform 401 so stages stay indistinguishable.
fn verify_webhook_signature(
    secret: &str,
    timestamp_header: &str,
    raw_body: &[u8],
    provided: &str,
    now_ms: i64,
    window_sec: i64,
) -> bool {
    let Some(ts_ms) = webhook_timestamp_ms(timestamp_header) else {
        return false;
    };
    if (now_ms - ts_ms).abs() > window_sec.saturating_mul(1000) {
        return false;
    }
    let trimmed = provided.trim();
    let normalized = match trimmed
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("sha256="))
    {
        true => &trimmed[7..],
        false => trimmed,
    };
    let expected = expected_webhook_signature(secret, timestamp_header, raw_body);
    let provided_lower = normalized.to_ascii_lowercase();
    provided_lower.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn invalid_webhook_signature() -> ApiError {
    ApiError::unauthorized("invalid webhook signature")
}

/// Public fire endpoint: unauthenticated by actor, authenticated
/// by HMAC. This spends budget, so every failure before a verified
/// signature fails closed and fires nothing.
async fn fire_webhook_trigger(
    State(state): State<AppState>,
    Path(public_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<impl IntoResponse, ApiError> {
    let trigger = state
        .store
        .trigger_by_public_id(&public_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::not_found("routine trigger not found")
            }
            other => ApiError::from(other),
        })?;
    if trigger.get("kind").and_then(Value::as_str) != Some("webhook")
        || trigger.get("archived").and_then(Value::as_bool) == Some(true)
    {
        return Err(ApiError::not_found("routine trigger not found"));
    }
    if trigger.get("enabled").and_then(Value::as_bool) != Some(true) {
        return Err(ApiError::conflict("routine trigger is not active"));
    }
    let company_id = trigger
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine trigger row missing companyId"))?;

    // Secret resolution failures are the same uniform 401: no
    // oracle for which stage refused, and never a fire.
    let secret_id = trigger
        .get("secretId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(invalid_webhook_signature)?;
    let secret = state
        .store
        .get_secret(secret_id)
        .await?
        .filter(|row| row.company_id == company_id)
        .ok_or_else(invalid_webhook_signature)?;
    let plaintext = global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?
        .decrypt(&company_id.to_string(), &secret.ciphertext)
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let signature_header = headers
        .get("x-paperclip-signature")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid_webhook_signature)?;
    let timestamp_header = headers
        .get("x-paperclip-timestamp")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(invalid_webhook_signature)?;
    let window_sec = trigger
        .get("replayWindowSec")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_WEBHOOK_REPLAY_WINDOW_SEC);
    let now_ms = (paperclip_domain::now().unix_timestamp_nanos() / 1_000_000) as i64;
    if !verify_webhook_signature(
        &plaintext,
        timestamp_header,
        &body,
        signature_header,
        now_ms,
        window_sec,
    ) {
        return Err(invalid_webhook_signature());
    }

    // Authenticated: the payload must be a JSON object (upstream
    // parity), checked only after verification passes.
    let payload: Value = serde_json::from_slice(&body)
        .map_err(|_| ApiError::validation("webhook payload must be a JSON object"))?;
    if !payload.is_object() {
        return Err(ApiError::validation(
            "webhook payload must be a JSON object",
        ));
    }

    let routine_id = trigger
        .get("routineId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine trigger row missing routineId"))?;
    let trigger_id = trigger
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine trigger row missing id"))?;
    let routine = state.store.get_routine(routine_id).await?;
    let (issue_id, run_id) = fire_routine(&state.store, &routine, Some(trigger_id), "webhook")
        .await
        .map_err(map_routine_error)?;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({
            "issueId": issue_id.to_string(),
            "routineRunId": run_id.to_string(),
        })),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::Request;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};
    use tower::ServiceExt as _;

    const WEBHOOK_SECRET: &str = "whsec-test-value";

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    async fn send(router: axum::Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn peered(mut req: Request<Body>) -> Request<Body> {
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn fire_request(public_id: &str, raw_body: &str, headers: &[(&str, String)]) -> Request<Body> {
        let mut req = Request::builder()
            .method("POST")
            .uri(format!("/api/routine-triggers/public/{public_id}/fire"))
            .header("host", "localhost")
            .header("content-type", "application/json");
        for (name, value) in headers {
            req = req.header(*name, value.clone());
        }
        req.body(Body::from(raw_body.to_owned())).expect("request")
    }

    #[test]
    fn verify_webhook_signature_window_prefix_and_tamper() {
        let now_ms = 1_800_000_000_000;
        let ts = (now_ms / 1000).to_string();
        let sig = expected_webhook_signature(WEBHOOK_SECRET, &ts, br#"{"a":1}"#);
        assert!(verify_webhook_signature(
            WEBHOOK_SECRET,
            &ts,
            br#"{"a":1}"#,
            &sig,
            now_ms,
            300
        ));
        // sha256= prefix and uppercase hex are accepted spellings.
        assert!(verify_webhook_signature(
            WEBHOOK_SECRET,
            &ts,
            br#"{"a":1}"#,
            &format!("sha256={}", sig.to_uppercase()),
            now_ms,
            300
        ));
        // Tampered body, stale timestamp, garbage timestamp: refuse.
        assert!(!verify_webhook_signature(
            WEBHOOK_SECRET,
            &ts,
            br#"{"a":2}"#,
            &sig,
            now_ms,
            300
        ));
        let stale = (now_ms / 1000 - 3600).to_string();
        let stale_sig = expected_webhook_signature(WEBHOOK_SECRET, &stale, br#"{"a":1}"#);
        assert!(!verify_webhook_signature(
            WEBHOOK_SECRET,
            &stale,
            br#"{"a":1}"#,
            &stale_sig,
            now_ms,
            300
        ));
        assert!(!verify_webhook_signature(
            WEBHOOK_SECRET,
            "not-a-number",
            br#"{"a":1}"#,
            &sig,
            now_ms,
            300
        ));
    }

    #[tokio::test]
    async fn webhook_fire_hmac_gate_and_fire() {
        // S7 webhook (contract section 9): unknown publicId 404;
        // missing/bad/stale authentication 401 with no run recorded;
        // a valid timestamped HMAC fires exactly one run.
        let store = Store::connect_memory().await.expect("memory store");
        let company = store.create_company("Acme", "WHK").await.expect("company");
        let agent = store
            .create_agent(
                company.id,
                "Echo",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent");
        let config = crate::config::Config::from_getter(|_| None).expect("local config");
        let ciphertext = global_provider(&config)
            .expect("provider")
            .encrypt(&company.id.to_string(), WEBHOOK_SECRET)
            .expect("encrypt");
        let secret_id = store
            .create_secret(company.id, "wh", "company", &ciphertext, Some("user-1"))
            .await
            .expect("secret");
        let routine = store
            .create_routine(
                company.id,
                "Daily",
                None,
                None,
                Some(agent.id),
                IssuePriority::Medium,
            )
            .await
            .expect("routine");
        let routine_id = routine["id"].as_str().expect("routine id").to_owned();
        let state = AppState::new(store.clone(), config);
        let router = routes().with_state(state);

        // Webhook trigger with secret attached at creation.
        let (status, created) = send(
            router.clone(),
            peered(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/routines/{routine_id}/triggers"))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "kind": "webhook",
                            "secretId": secret_id.to_string(),
                            "replayWindowSec": 300,
                        })
                        .to_string(),
                    ))
                    .expect("request"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let public_id = created["publicId"].as_str().expect("publicId").to_owned();
        assert_eq!(created["secretId"], json!(secret_id.to_string()));

        let raw = r#"{"hello":"world"}"#;
        let ts = paperclip_domain::now().unix_timestamp().to_string();
        let good_sig = expected_webhook_signature(WEBHOOK_SECRET, &ts, raw.as_bytes());

        // Unknown publicId -> 404 even with well-formed headers.
        let (status, _) = send(
            router.clone(),
            fire_request(
                "rt_does-not-exist",
                raw,
                &[
                    ("x-paperclip-signature", good_sig.clone()),
                    ("x-paperclip-timestamp", ts.clone()),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // No signature headers -> 401, nothing fired.
        let (status, _) = send(router.clone(), fire_request(&public_id, raw, &[])).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Bad signature -> 401.
        let (status, _) = send(
            router.clone(),
            fire_request(
                &public_id,
                raw,
                &[
                    ("x-paperclip-signature", "00".repeat(32)),
                    ("x-paperclip-timestamp", ts.clone()),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Stale timestamp with an otherwise valid signature -> 401.
        let stale_ts = (paperclip_domain::now().unix_timestamp() - 3600).to_string();
        let stale_sig = expected_webhook_signature(WEBHOOK_SECRET, &stale_ts, raw.as_bytes());
        let (status, _) = send(
            router.clone(),
            fire_request(
                &public_id,
                raw,
                &[
                    ("x-paperclip-signature", stale_sig),
                    ("x-paperclip-timestamp", stale_ts),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        let runs = store
            .list_routine_runs(Uuid::parse_str(&routine_id).unwrap())
            .await
            .expect("runs");
        assert!(
            runs.is_empty(),
            "refused fires must not record runs: {runs:?}"
        );

        // Valid fire -> 202, one run sourced from the webhook.
        let (status, body) = send(
            router.clone(),
            fire_request(
                &public_id,
                raw,
                &[
                    ("x-paperclip-signature", good_sig),
                    ("x-paperclip-timestamp", ts),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert!(body["issueId"].as_str().is_some());
        let runs = store
            .list_routine_runs(Uuid::parse_str(&routine_id).unwrap())
            .await
            .expect("runs");
        assert_eq!(runs.len(), 1, "{runs:?}");
        assert_eq!(runs[0]["source"], "webhook");

        // Secret-less trigger (Phase-1 creation shape) fails closed.
        let (status, created) = send(
            router.clone(),
            peered(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/routines/{routine_id}/triggers"))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "kind": "webhook" }).to_string()))
                    .expect("request"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let bare_public = created["publicId"].as_str().expect("publicId").to_owned();
        let now_ts = paperclip_domain::now().unix_timestamp().to_string();
        let (status, _) = send(
            router,
            fire_request(
                &bare_public,
                raw,
                &[
                    ("x-paperclip-signature", "ab".repeat(32)),
                    ("x-paperclip-timestamp", now_ts),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }
}
