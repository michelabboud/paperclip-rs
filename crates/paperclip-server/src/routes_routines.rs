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
//!   fail closed. (Superseded by Phase 9 section 6.3: modes
//!   bearer/github_hmac/app_webhook landed, delivery receipts
//!   landed; none/fireflies_hmac stay deferred loud.)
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
    /// Webhook only: company secret the fire route verifies
    /// against. Required at create for every accepted mode
    /// (Phase 9 section 6.2).
    #[serde(default)]
    secret_id: Option<String>,
    /// Webhook only: replay window in seconds (default 300 at fire;
    /// when present must be 30..=86400, Phase 9 section 6.2).
    #[serde(default)]
    replay_window_sec: Option<i64>,
    /// Webhook only: signing mode (Phase 9 section 6.2). Absent
    /// stores `hmac_sha256` (legacy NULL rows dispatch the same).
    #[serde(default)]
    signing_mode: Option<String>,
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
            // Phase 9 section 6.2: signingMode enum. Absent stores
            // `hmac_sha256` (recorded divergence from upstream's
            // `bearer` default — legacy NULL-mode triggers must
            // keep firing the timestamped-HMAC branch). `none`
            // and `fireflies_hmac` are deferred loud, never
            // shipped unauthenticated this phase.
            let signing_mode = match body.signing_mode.as_deref() {
                None => "hmac_sha256",
                Some(mode @ ("bearer" | "app_webhook" | "hmac_sha256" | "github_hmac")) => mode,
                Some("none") => {
                    return Err(ApiError::validation("signingMode none not supported"));
                }
                Some("fireflies_hmac") => {
                    return Err(ApiError::validation(
                        "signingMode fireflies_hmac not supported",
                    ));
                }
                Some(other) => {
                    return Err(ApiError::validation(format!(
                        "unknown signingMode {other:?}"
                    )));
                }
            };
            // Every accepted mode requires a secret at create
            // (stricter-at-create than upstream, recorded);
            // the secret must exist in this company.
            let secret_id = parse_optional_uuid(&body.secret_id, "secretId")?
                .ok_or_else(|| ApiError::validation("secretId is required for webhook triggers"))?;
            match state.store.get_secret(secret_id).await? {
                Some(secret) if secret.company_id == company_id => {}
                Some(_) => {
                    return Err(ApiError::validation("secretId belongs to another company"));
                }
                None => {
                    return Err(ApiError::validation("secretId not found"));
                }
            }
            if let Some(window) = body.replay_window_sec
                && !(30..=86_400).contains(&window)
            {
                return Err(ApiError::validation(
                    "replayWindowSec must be between 30 and 86400",
                ));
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
            state
                .store
                .set_routine_trigger_webhook_secret(
                    trigger_id,
                    Some(secret_id),
                    body.replay_window_sec,
                    Some(signing_mode),
                )
                .await?;
            let mut response = json!({
                "id": trigger_id.to_string(),
                "kind": "webhook",
                "publicId": public_id,
                "signingMode": signing_mode,
                "secretId": secret_id.to_string(),
            });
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

/// Raw-body HMAC-SHA256 hex (`github_hmac` / `app_webhook`):
/// lowercase hex over the body only, no timestamp prefix.
fn expected_raw_hmac_hex(secret: &str, raw_body: &[u8]) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(raw_body);
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

/// `Authorization` exactly `Bearer {secret}` (trimmed,
/// constant-time); anything else is simply `false`.
fn verify_bearer_secret(secret: &str, provided: &str) -> bool {
    let expected = format!("Bearer {secret}");
    let provided = provided.trim();
    provided.len() == expected.len() && provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// GitHub-style signature: `sha256=` prefix stripped (exact,
/// lowercase), then constant-time compare against the raw-body
/// HMAC hex. No replay window in this mode.
fn verify_github_signature(secret: &str, raw_body: &[u8], provided: &str) -> bool {
    let trimmed = provided.trim();
    let normalized = trimmed.strip_prefix("sha256=").unwrap_or(trimmed);
    normalized
        .as_bytes()
        .ct_eq(expected_raw_hmac_hex(secret, raw_body).as_bytes())
        .into()
}

/// App-webhook supplied signature: MUST be
/// `^sha256=[0-9a-fA-F]{64}$` and match the raw-body HMAC hex
/// (case-insensitive hex, constant-time). No trim, no fallback.
fn verify_app_signature(secret: &str, raw_body: &[u8], provided: &str) -> bool {
    let Some(hex) = provided.strip_prefix("sha256=") else {
        return false;
    };
    if hex.len() != 64 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }
    let provided_lower = hex.to_ascii_lowercase();
    provided_lower
        .as_bytes()
        .ct_eq(expected_raw_hmac_hex(secret, raw_body).as_bytes())
        .into()
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Current instant as RFC3339 with exactly millisecond
/// precision and a `Z` suffix (delivery-receipt stamp).
fn rfc3339_ms_z() -> String {
    let now_ms = paperclip_domain::now().unix_timestamp_nanos() / 1_000_000;
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(now_ms * 1_000_000)
        .unwrap_or_else(|_| paperclip_domain::now());
    format!(
        "{}T{:02}:{:02}:{:02}.{:03}Z",
        dt.date(),
        dt.hour(),
        dt.minute(),
        dt.second(),
        dt.nanosecond() / 1_000_000,
    )
}

/// Persist one delivery receipt (Phase 9 section 6.3):
/// `{status, receivedAt, test:false}` on the trigger row.
async fn record_webhook_delivery(
    state: &AppState,
    trigger_id: Uuid,
    status: &str,
) -> Result<(), ApiError> {
    let delivery = json!({
        "status": status,
        "receivedAt": rfc3339_ms_z(),
        "test": false,
    });
    state
        .store
        .set_trigger_last_webhook_delivery(trigger_id, &delivery)
        .await?;
    Ok(())
}

/// Post-load authentication refusal (Phase 9 section 6.3):
/// best-effort `rejected` receipt (write failure ignored so the
/// uniform 401 answer never changes), then the one 401.
async fn reject_webhook(state: &AppState, trigger_id: Uuid) -> ApiError {
    let _ = record_webhook_delivery(state, trigger_id, "rejected").await;
    invalid_webhook_signature()
}

/// Public fire endpoint: unauthenticated by actor, authenticated
/// by the trigger's signing mode (Phase 9 section 6.3). This
/// spends budget, so every failure before verification fails
/// closed and fires nothing; post-load 401s record a `rejected`
/// receipt, a 202 records `received` BEFORE the routine fires
/// (receipt failure there is a loud 500, nothing fires).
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
    let trigger_id = trigger
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("routine trigger row missing id"))?;

    // Mode dispatch (Phase 9 section 6.3): absent/`hmac_sha256`
    // is the timestamped-HMAC branch (legacy NULL rows keep
    // firing); any other stored mode (incl. legacy `none` /
    // `fireflies_hmac` rows) is one uniform 401 — those modes
    // are deferred loud, never unauthenticated.
    let mode = trigger
        .get("signingMode")
        .and_then(Value::as_str)
        .unwrap_or("hmac_sha256");
    if !matches!(
        mode,
        "hmac_sha256" | "github_hmac" | "bearer" | "app_webhook"
    ) {
        return Err(reject_webhook(&state, trigger_id).await);
    }

    // Secret resolution failures are the same uniform 401: no
    // oracle for which stage refused, and never a fire.
    let Some(secret_id) = trigger
        .get("secretId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
    else {
        return Err(reject_webhook(&state, trigger_id).await);
    };
    let Some(secret) = state
        .store
        .get_secret(secret_id)
        .await?
        .filter(|row| row.company_id == company_id)
    else {
        return Err(reject_webhook(&state, trigger_id).await);
    };
    let plaintext = global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?
        .decrypt(&company_id.to_string(), &secret.ciphertext)
        .map_err(|err| ApiError::internal(err.to_string()))?;

    let verified = match mode {
        "bearer" => {
            let provided = header_value(&headers, "authorization").unwrap_or_default();
            verify_bearer_secret(&plaintext, &provided)
        }
        "github_hmac" => {
            let provided = header_value(&headers, "x-hub-signature-256")
                .or_else(|| header_value(&headers, "x-paperclip-signature"));
            match provided {
                Some(provided) => verify_github_signature(&plaintext, &body, &provided),
                None => false,
            }
        }
        "app_webhook" => {
            // Upstream `verifyAppWebhook`: a supplied signature
            // header (`x-hub-signature-256`, else
            // `x-hub-signature`) MUST verify — no bearer
            // fallback on failure; absent ⇒ Bearer check.
            match headers
                .get("x-hub-signature-256")
                .or_else(|| headers.get("x-hub-signature"))
            {
                Some(value) => {
                    verify_app_signature(&plaintext, &body, value.to_str().unwrap_or_default())
                }
                None => {
                    let provided = header_value(&headers, "authorization").unwrap_or_default();
                    verify_bearer_secret(&plaintext, &provided)
                }
            }
        }
        _ => {
            let signature_header = header_value(&headers, "x-paperclip-signature");
            let timestamp_header = header_value(&headers, "x-paperclip-timestamp");
            match (signature_header, timestamp_header) {
                (Some(signature_header), Some(timestamp_header)) => {
                    let window_sec = trigger
                        .get("replayWindowSec")
                        .and_then(Value::as_i64)
                        .unwrap_or(DEFAULT_WEBHOOK_REPLAY_WINDOW_SEC);
                    let now_ms =
                        (paperclip_domain::now().unix_timestamp_nanos() / 1_000_000) as i64;
                    verify_webhook_signature(
                        &plaintext,
                        &timestamp_header,
                        &body,
                        &signature_header,
                        now_ms,
                        window_sec,
                    )
                }
                _ => false,
            }
        }
    };
    if !verified {
        return Err(reject_webhook(&state, trigger_id).await);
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
    // Receipt BEFORE firing (Phase 9 section 6.3): write failure
    // is a loud 500 and nothing fires.
    record_webhook_delivery(&state, trigger_id, "received").await?;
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
        // Absent signingMode stores and echoes hmac_sha256
        // (Phase 9 section 6.2 recorded divergence).
        assert_eq!(created["signingMode"], json!("hmac_sha256"));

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

        // Phase 9 flip (contract 11.1): secret-less webhook
        // create for a secret mode now answers 422 at create.
        let (status, _) = send(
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
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Legacy NULL-mode row (created store-direct, mode never
        // written) still dispatches the timestamped-HMAC branch
        // and fires (contract 6.2/11.1 unchanged-green).
        let routine_uuid = Uuid::parse_str(&routine_id).unwrap();
        let legacy_public = format!("rt_legacy{}", Uuid::new_v4().simple());
        let legacy_trigger_id = store
            .create_routine_trigger(
                company.id,
                routine_uuid,
                "webhook",
                None,
                None,
                None,
                Some(&legacy_public),
            )
            .await
            .expect("legacy trigger");
        store
            .set_routine_trigger_webhook_secret(legacy_trigger_id, Some(secret_id), Some(300), None)
            .await
            .expect("legacy secret");
        let legacy_ts = paperclip_domain::now().unix_timestamp().to_string();
        let legacy_sig = expected_webhook_signature(WEBHOOK_SECRET, &legacy_ts, raw.as_bytes());
        let (status, body) = send(
            router,
            fire_request(
                &legacy_public,
                raw,
                &[
                    ("x-paperclip-signature", legacy_sig),
                    ("x-paperclip-timestamp", legacy_ts),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let runs = store.list_routine_runs(routine_uuid).await.expect("runs");
        assert_eq!(runs.len(), 2, "{runs:?}");
    }

    // -- Phase 9 section 6.2/6.3: signing modes + receipts --------

    struct ModeFixture {
        store: Store,
        state: AppState,
        routine_id: Uuid,
        company_id: Uuid,
        secret_id: Uuid,
    }

    async fn mode_fixture() -> ModeFixture {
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
        let routine_id =
            Uuid::parse_str(routine["id"].as_str().expect("routine id")).expect("uuid");
        let state = AppState::new(store.clone(), config);
        ModeFixture {
            store,
            state,
            routine_id,
            company_id: company.id,
            secret_id,
        }
    }

    async fn create_webhook(
        router: axum::Router,
        fx: &ModeFixture,
        body: Value,
    ) -> (StatusCode, Value) {
        send(
            router,
            peered(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/routines/{}/triggers", fx.routine_id))
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .expect("request"),
            ),
        )
        .await
    }

    async fn delivery_of(store: &Store, public_id: &str) -> Value {
        let row = store
            .trigger_by_public_id(public_id)
            .await
            .expect("trigger row");
        let text = row["lastWebhookDelivery"]
            .as_str()
            .expect("delivery receipt text");
        serde_json::from_str(text).expect("delivery receipt json")
    }

    fn assert_receipt(delivery: &Value, status: &str) {
        assert_eq!(delivery["status"], json!(status), "{delivery}");
        assert_eq!(delivery["test"], json!(false), "{delivery}");
        let received_at = delivery["receivedAt"].as_str().expect("receivedAt");
        assert!(
            received_at.ends_with('Z') && received_at.len() == 24,
            "receipt stamp must be RFC3339 ms Z: {received_at}"
        );
    }

    /// Phase 9 section 6.2 create schema: deferred modes loud
    /// 422, unknown mode 422, secret required for every accepted
    /// mode, replay window tightened to 30..=86400.
    #[tokio::test]
    async fn webhook_create_mode_validation() {
        let fx = mode_fixture().await;
        let router = routes().with_state(fx.state.clone());
        let secret = fx.secret_id.to_string();

        for (body, needle) in [
            (
                json!({ "kind": "webhook", "secretId": secret, "signingMode": "none" }),
                "signingMode none not supported",
            ),
            (
                json!({ "kind": "webhook", "secretId": secret, "signingMode": "fireflies_hmac" }),
                "signingMode fireflies_hmac not supported",
            ),
            (
                json!({ "kind": "webhook", "secretId": secret, "signingMode": "bogus" }),
                "unknown signingMode",
            ),
        ] {
            let (status, body) = create_webhook(router.clone(), &fx, body).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert!(
                body["error"].as_str().is_some_and(|m| m.contains(needle)),
                "expected {needle:?} in {body}"
            );
        }

        // Secret required at create for accepted modes.
        let (status, _) = create_webhook(
            router.clone(),
            &fx,
            json!({ "kind": "webhook", "signingMode": "bearer" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Replay window bounds (flip: was >= 0).
        for window in [0_i64, 29, 86_401] {
            let (status, _) = create_webhook(
                router.clone(),
                &fx,
                json!({ "kind": "webhook", "secretId": secret, "replayWindowSec": window }),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "window {window}");
        }

        // Boundary 30 accepted; mode echoes.
        let (status, created) = create_webhook(
            router.clone(),
            &fx,
            json!({
                "kind": "webhook",
                "secretId": secret,
                "signingMode": "bearer",
                "replayWindowSec": 30,
            }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["signingMode"], json!("bearer"));
        assert_eq!(created["replayWindowSec"], json!(30));
    }

    /// Phase 9 section 6.3 fire dispatch: bearer / github_hmac /
    /// app_webhook verify per mode, failures are one uniform 401
    /// with a `rejected` receipt and no run; successes record a
    /// `received` receipt and fire exactly once each.
    #[tokio::test]
    async fn webhook_modes_fire_and_receipts() {
        let fx = mode_fixture().await;
        let router = routes().with_state(fx.state.clone());
        let secret = fx.secret_id.to_string();
        let raw = r#"{"hello":"world"}"#;
        let raw_hex = expected_raw_hmac_hex(WEBHOOK_SECRET, raw.as_bytes());

        // Unknown stored mode (direct row): uniform 401, loud.
        let none_public = format!("rt_none{}", Uuid::new_v4().simple());
        let none_trigger = fx
            .store
            .create_routine_trigger(
                fx.company_id,
                fx.routine_id,
                "webhook",
                None,
                None,
                None,
                Some(&none_public),
            )
            .await
            .expect("none trigger");
        fx.store
            .set_routine_trigger_webhook_secret(
                none_trigger,
                Some(fx.secret_id),
                None,
                Some("none"),
            )
            .await
            .expect("none mode write");
        let (status, body) = send(
            router.clone(),
            fire_request(
                &none_public,
                raw,
                &[("authorization", format!("Bearer {WEBHOOK_SECRET}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], json!("invalid webhook signature"), "{body}");
        assert_receipt(&delivery_of(&fx.store, &none_public).await, "rejected");

        // bearer mode.
        let (status, created) = create_webhook(
            router.clone(),
            &fx,
            json!({ "kind": "webhook", "secretId": secret, "signingMode": "bearer" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let bearer_public = created["publicId"].as_str().expect("publicId").to_owned();
        let (status, _) = send(
            router.clone(),
            fire_request(
                &bearer_public,
                raw,
                &[("authorization", "Bearer wrong".to_owned())],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_receipt(&delivery_of(&fx.store, &bearer_public).await, "rejected");
        let (status, body) = send(
            router.clone(),
            fire_request(
                &bearer_public,
                raw,
                &[("authorization", format!("Bearer {WEBHOOK_SECRET}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_receipt(&delivery_of(&fx.store, &bearer_public).await, "received");

        // github_hmac: hub header with prefix, then generic
        // fallback without prefix; tampered body refused.
        let (status, created) = create_webhook(
            router.clone(),
            &fx,
            json!({ "kind": "webhook", "secretId": secret, "signingMode": "github_hmac" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let github_public = created["publicId"].as_str().expect("publicId").to_owned();
        let (status, body) = send(
            router.clone(),
            fire_request(
                &github_public,
                raw,
                &[("x-hub-signature-256", format!("sha256={raw_hex}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        let (status, _) = send(
            router.clone(),
            fire_request(&github_public, r#"{"tampered":true}"#, &[]),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_receipt(&delivery_of(&fx.store, &github_public).await, "rejected");
        let (status, body) = send(
            router.clone(),
            fire_request(
                &github_public,
                raw,
                &[("x-paperclip-signature", raw_hex.clone())],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");

        // app_webhook: supplied signature must verify (no
        // bearer fallback); absent signature uses Bearer.
        let (status, created) = create_webhook(
            router.clone(),
            &fx,
            json!({ "kind": "webhook", "secretId": secret, "signingMode": "app_webhook" }),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let app_public = created["publicId"].as_str().expect("publicId").to_owned();
        // Bare hex (no sha256=) is not a valid app signature,
        // refused even alongside a valid Bearer header.
        let (status, _) = send(
            router.clone(),
            fire_request(
                &app_public,
                raw,
                &[
                    ("x-hub-signature-256", raw_hex.clone()),
                    ("authorization", format!("Bearer {WEBHOOK_SECRET}")),
                ],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_receipt(&delivery_of(&fx.store, &app_public).await, "rejected");
        // Valid supplied signature fires.
        let (status, body) = send(
            router.clone(),
            fire_request(
                &app_public,
                raw,
                &[("x-hub-signature-256", format!("sha256={raw_hex}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        // No signature header: Bearer check fires.
        let (status, body) = send(
            router.clone(),
            fire_request(
                &app_public,
                raw,
                &[("authorization", format!("Bearer {WEBHOOK_SECRET}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_receipt(&delivery_of(&fx.store, &app_public).await, "received");

        // Exactly the five verified fires recorded runs; every
        // refusal fired nothing.
        let runs = fx
            .store
            .list_routine_runs(fx.routine_id)
            .await
            .expect("runs");
        assert_eq!(runs.len(), 5, "{runs:?}");
    }

    /// Phase 9 gate 11.6 (needs the INT `is_auth_exempt`
    /// addition, contract 6.4): anonymous fire through the FULL
    /// `app()` reaches the handler — bad credential answers the
    /// handler's uniform 401 (not the auth middleware's), valid
    /// bearer fires 202.
    #[tokio::test]
    async fn full_app_anonymous_fire_reaches_handler() {
        let fx = mode_fixture().await;
        let public_id = format!("rt_full{}", Uuid::new_v4().simple());
        let trigger_id = fx
            .store
            .create_routine_trigger(
                fx.company_id,
                fx.routine_id,
                "webhook",
                None,
                None,
                None,
                Some(&public_id),
            )
            .await
            .expect("trigger");
        fx.store
            .set_routine_trigger_webhook_secret(
                trigger_id,
                Some(fx.secret_id),
                None,
                Some("bearer"),
            )
            .await
            .expect("mode write");
        let app = crate::app(fx.state.clone());

        let (status, body) = send(
            app.clone(),
            fire_request(
                &public_id,
                r#"{"hello":"world"}"#,
                &[("authorization", "Bearer wrong".to_owned())],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(
            body["error"],
            json!("invalid webhook signature"),
            "refusal must come from the handler, not require_auth: {body}"
        );

        let (status, body) = send(
            app,
            fire_request(
                &public_id,
                r#"{"hello":"world"}"#,
                &[("authorization", format!("Bearer {WEBHOOK_SECRET}"))],
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    }
}
