//! Browser/session auth routes (Phase 1.5): sign-up, sign-in, sign-out,
//! current session, board profile, and the one-time board-claim flow.
//!
//! Passwords are Argon2 PHC hashes; session/board tokens are 32 random
//! bytes (base64url) with only their SHA-256 hex digest stored. The
//! `pc_session` cookie is `HttpOnly; Path=/; SameSite=Lax`, 30 days, and
//! `Secure` under public exposure. Sign-in/sign-up (and claim
//! redemption) are rate-limited per client IP: 10 attempts per 60s.
//!
//! The board-claim flow exists for the operator who still runs the
//! implicit local board: a local-board actor (or any board actor while
//! no instance-admin user exists) mints a one-time token + 6-digit code;
//! redeeming it creates the first real admin user with owner membership
//! in every existing company.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use argon2::password_hash::phc::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use axum::Json;
use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use paperclip_db::{StoreError, User};
use paperclip_domain::now;
use serde::Deserialize;
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, session_token_from_headers, sha256_hex};
use crate::error::ApiError;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/auth/sign-up", post(sign_up))
        .route("/api/auth/sign-in", post(sign_in))
        .route("/api/auth/sign-out", post(sign_out))
        .route("/api/auth/get-session", get(get_session))
        .route("/api/auth/profile", get(get_profile).patch(patch_profile))
        .route("/api/auth/board-claim", post(create_board_claim))
        .route("/api/board-claim/{token}", get(get_board_claim))
        .route("/api/board-claim/{token}/claim", post(claim_board_claim))
}

// -- client IP + rate limiting ---------------------------------------------

/// Client IP for rate-limit buckets: the `ConnectInfo` peer when the
/// server wired it, else a shared `unknown` bucket (fail-closed-ish:
/// unidentifiable clients share one budget).
struct ClientIp(String);

impl<S> FromRequestParts<S> for ClientIp
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Infallible> {
        Ok(ClientIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(peer)| peer.ip().to_string())
                .unwrap_or_else(|| "unknown".to_owned()),
        ))
    }
}

type RateLimitMap = Mutex<HashMap<(String, String), VecDeque<Instant>>>;

static RATE_LIMITS: OnceLock<RateLimitMap> = OnceLock::new();

/// True when this (ip, bucket) already used its 10 attempts in 60s.
fn rate_limited(ip: &str, bucket: &str) -> bool {
    let map = RATE_LIMITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let window = Duration::from_secs(60);
    let entry = guard.entry((ip.to_owned(), bucket.to_owned())).or_default();
    while entry
        .front()
        .is_some_and(|at| now.duration_since(*at) > window)
    {
        entry.pop_front();
    }
    if entry.len() >= 10 {
        true
    } else {
        entry.push_back(now);
        false
    }
}

fn too_many_attempts() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        Json(json!({ "error": "too many attempts" })),
    )
        .into_response()
}

// -- token, password, and time helpers --------------------------------------

fn fmt_ts(value: OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn random_token() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn random_code() -> Result<String, ApiError> {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).map_err(|e| ApiError::internal(e.to_string()))?;
    Ok(format!("{:06}", u32::from_le_bytes(bytes) % 1_000_000))
}

fn hash_password(password: &str) -> Result<String, ApiError> {
    // argon2 0.6: `hash_password` generates a random salt internally
    // (the 0.5-era `SaltString::generate` API is gone in password-hash 0.6).
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|e| ApiError::internal(e.to_string()))
}

fn verify_password(password: &str, stored: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(stored) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

// -- user / session response helpers ----------------------------------------

fn user_json(user: &User) -> Value {
    json!({
        "id": user.id,
        "name": user.name,
        "email": user.email,
        "image": user.image,
        "isInstanceAdmin": user.is_instance_admin,
    })
}

/// The synthesized profile of the implicit local board (no DB user).
fn local_board_user() -> Value {
    json!({
        "id": "local-board",
        "name": "Local Board",
        "email": "local@board",
        "image": null,
        "isInstanceAdmin": true,
    })
}

fn session_cookie(token: &str, state: &AppState, max_age_secs: i64) -> String {
    let secure = if state.config.deployment_exposure == "public" {
        "; Secure"
    } else {
        ""
    };
    format!("pc_session={token}; HttpOnly; Path=/; SameSite=Lax; Max-Age={max_age_secs}{secure}")
}

const SESSION_MAX_AGE_SECS: i64 = 30 * 24 * 60 * 60;

/// Create a stored session for `user_id`; returns the raw cookie token.
async fn issue_session(state: &AppState, user_id: Uuid) -> Result<String, ApiError> {
    let token = random_token()?;
    let expires = now() + time::Duration::seconds(SESSION_MAX_AGE_SECS);
    state
        .store
        .create_session(user_id, &sha256_hex(&token), expires)
        .await
        .map_err(ApiError::from)?;
    Ok(token)
}

fn user_response(
    status: StatusCode,
    user: &User,
    cookie_token: Option<&str>,
    state: &AppState,
) -> Response {
    let mut response = (status, Json(json!({ "user": user_json(user) }))).into_response();
    if let Some(token) = cookie_token
        && let Ok(value) =
            axum::http::HeaderValue::from_str(&session_cookie(token, state, SESSION_MAX_AGE_SECS))
    {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    response
}

/// Create a user, claiming instance-admin when none exists yet (the
/// first real user). Losing that race leaves a plain user.
async fn create_user_claiming_first(
    state: &AppState,
    name: &str,
    email: &str,
    password_hash: &str,
) -> Result<User, ApiError> {
    let is_first = state
        .store
        .count_instance_admins()
        .await
        .map_err(ApiError::from)?
        == 0;
    let user = state
        .store
        .create_user(name, email, Some(password_hash))
        .await
        .map_err(ApiError::from)?;
    if is_first
        && state
            .store
            .claim_first_admin(user.id)
            .await
            .map_err(ApiError::from)?
    {
        return state.store.get_user(user.id).await.map_err(ApiError::from);
    }
    Ok(user)
}

fn validate_signup(name: &str, email: &str, password: &str) -> Result<(), ApiError> {
    if name.trim().is_empty() {
        return Err(ApiError::validation("name is required"));
    }
    if !email.contains('@') {
        return Err(ApiError::validation("a valid email is required"));
    }
    if password.chars().count() < 8 {
        return Err(ApiError::validation(
            "password must be at least 8 characters",
        ));
    }
    Ok(())
}

#[derive(Deserialize)]
struct CredentialsBody {
    email: String,
    password: String,
}

#[derive(Deserialize)]
struct SignUpBody {
    name: String,
    email: String,
    password: String,
}

// -- sign-up / sign-in / sign-out / session ---------------------------------

async fn sign_up(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Json(body): Json<SignUpBody>,
) -> Result<Response, ApiError> {
    if rate_limited(&ip, "sign-up") {
        return Ok(too_many_attempts());
    }
    if state.config.auth_disable_sign_up {
        return Err(ApiError::forbidden("sign-up is disabled"));
    }
    validate_signup(&body.name, &body.email, &body.password)?;
    let existing = state
        .store
        .get_user_by_email(&body.email)
        .await
        .map_err(ApiError::from)?;
    if existing.is_some() {
        return Err(ApiError::conflict("email is already registered"));
    }
    let password_hash = hash_password(&body.password)?;
    let user = create_user_claiming_first(&state, &body.name, &body.email, &password_hash).await?;
    let token = issue_session(&state, user.id).await?;
    Ok(user_response(
        StatusCode::CREATED,
        &user,
        Some(&token),
        &state,
    ))
}

async fn sign_in(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    Json(body): Json<CredentialsBody>,
) -> Result<Response, ApiError> {
    if rate_limited(&ip, "sign-in") {
        return Ok(too_many_attempts());
    }
    let invalid = || ApiError::unauthorized("invalid email or password");
    let user = state
        .store
        .get_user_by_email(&body.email)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(invalid)?;
    let stored_hash = state
        .store
        .get_user_password_hash_by_email(&body.email)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(invalid)?;
    if !verify_password(&body.password, &stored_hash) {
        return Err(invalid());
    }
    let token = issue_session(&state, user.id).await?;
    Ok(user_response(StatusCode::OK, &user, Some(&token), &state))
}

async fn sign_out(State(state): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    if let Some(token) = session_token_from_headers(&headers) {
        let _ = state.store.delete_session(&sha256_hex(&token)).await;
    }
    let mut response = Json(json!({ "ok": true })).into_response();
    if let Ok(value) = axum::http::HeaderValue::from_str(&session_cookie("", &state, 0)) {
        response.headers_mut().insert(header::SET_COOKIE, value);
    }
    Ok(response)
}

async fn get_session(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let Some(token) = session_token_from_headers(&headers) else {
        return Ok(Json(Value::Null));
    };
    let found = state
        .store
        .get_session_user(&sha256_hex(&token))
        .await
        .map_err(ApiError::from)?;
    match found {
        Some((session_id, user, expires_at)) => Ok(Json(json!({
            "session": {
                "id": session_id,
                "userId": user.id,
                "expiresAt": fmt_ts(expires_at),
            },
            "user": user_json(&user),
        }))),
        None => Ok(Json(Value::Null)),
    }
}

// -- board profile -----------------------------------------------------------

async fn actor_user(state: &AppState, actor: &Actor) -> Result<User, ApiError> {
    actor.require_board()?;
    let Actor::Board {
        user_id: Some(user_id),
        ..
    } = actor
    else {
        return Err(ApiError::unauthorized("authentication required"));
    };
    let user_uuid =
        Uuid::parse_str(user_id).map_err(|_| ApiError::unauthorized("authentication required"))?;
    match state.store.get_user(user_uuid).await {
        Ok(user) => Ok(user),
        Err(StoreError::NotFound(_)) => Err(ApiError::unauthorized("authentication required")),
        Err(other) => Err(ApiError::from(other)),
    }
}

async fn get_profile(State(state): State<AppState>, actor: Actor) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    if matches!(
        actor,
        Actor::Board {
            user_id: None,
            source: BoardSource::LocalImplicit,
            ..
        }
    ) {
        return Ok(Json(json!({ "user": local_board_user() })));
    }
    let user = actor_user(&state, &actor).await?;
    Ok(Json(json!({ "user": user_json(&user) })))
}

#[derive(Deserialize)]
struct PatchProfileBody {
    name: Option<String>,
    image: Option<String>,
}

async fn patch_profile(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<PatchProfileBody>,
) -> Result<Json<Value>, ApiError> {
    actor.require_board()?;
    if let Some(name) = body.name.as_deref()
        && name.trim().is_empty()
    {
        return Err(ApiError::validation("name must not be empty"));
    }
    // The implicit local board has no DB user to persist to: echo the
    // synthesized profile with the requested fields applied.
    if matches!(actor, Actor::Board { user_id: None, .. }) {
        let mut user = local_board_user();
        if let Some(name) = body.name.as_deref() {
            user["name"] = json!(name);
        }
        if let Some(image) = &body.image {
            user["image"] = json!(image);
        }
        return Ok(Json(json!({ "user": user })));
    }
    let current = actor_user(&state, &actor).await?;
    let updated = state
        .store
        .update_user_profile(
            current.id,
            body.name.as_deref(),
            body.image.as_deref().map(Some),
        )
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "user": user_json(&updated) })))
}

// -- board claim --------------------------------------------------------------

#[derive(Deserialize)]
struct CreateClaimBody {
    #[serde(rename = "expiresHours")]
    expires_hours: Option<i64>,
}

fn claim_expires(claim: &Value) -> Option<OffsetDateTime> {
    claim
        .get("expiresAt")?
        .as_str()
        .and_then(|text| OffsetDateTime::parse(text, &Rfc3339).ok())
}

fn claim_live(claim: &Value) -> bool {
    matches!(claim.get("usedAt"), None | Some(Value::Null))
        && claim_expires(claim).is_some_and(|expires| expires > now())
}

async fn create_board_claim(
    State(state): State<AppState>,
    actor: Actor,
    body: Option<Json<CreateClaimBody>>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let is_local = matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    );
    if !is_local
        && state
            .store
            .count_instance_admins()
            .await
            .map_err(ApiError::from)?
            > 0
    {
        return Err(ApiError::conflict("board claim unavailable"));
    }
    let hours = body
        .and_then(|Json(b)| b.expires_hours)
        .unwrap_or(24)
        .clamp(1, 168);
    let expires = now() + time::Duration::hours(hours);
    let token = random_token()?;
    let code = random_code()?;
    state
        .store
        .create_board_claim(&sha256_hex(&token), &sha256_hex(&code), expires)
        .await
        .map_err(ApiError::from)?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "token": token,
            "code": code,
            "expiresAt": fmt_ts(expires),
        })),
    )
        .into_response())
}

async fn get_board_claim(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let claim = state
        .store
        .get_board_claim(&sha256_hex(&token))
        .await
        .map_err(ApiError::from)?
        .filter(claim_live)
        .ok_or_else(|| ApiError::not_found("board claim not found"))?;
    Ok(Json(json!({
        "valid": true,
        "expiresAt": claim_expires(&claim).map_or(Value::Null, |e| json!(fmt_ts(e))),
    })))
}

#[derive(Deserialize)]
struct ClaimBody {
    name: String,
    email: String,
    password: String,
    code: String,
}

/// Owner membership in every existing company for a freshly claimed
/// board user. Already-a-member (unique violation) is skipped.
async fn grant_owner_memberships(state: &AppState, user_id: Uuid) -> Result<(), ApiError> {
    let companies = state.store.list_companies().await.map_err(ApiError::from)?;
    for company in companies {
        let stamp = fmt_ts(now());
        let result = sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, membership_role, created_at, updated_at) \
             VALUES (?, ?, 'user', ?, 'active', 'owner', ?, ?)",
        )
        .bind(paperclip_domain::new_id().to_string())
        .bind(company.id.to_string())
        .bind(user_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(state.store.pool())
        .await;
        match result {
            Ok(_) => {}
            Err(sqlx::Error::Database(ref db)) if db.is_unique_violation() => {}
            Err(other) => return Err(ApiError::from(StoreError::Database(other))),
        }
    }
    Ok(())
}

async fn claim_board_claim(
    State(state): State<AppState>,
    Path(token): Path<String>,
    ClientIp(ip): ClientIp,
    Json(body): Json<ClaimBody>,
) -> Result<Response, ApiError> {
    if rate_limited(&ip, "board-claim-claim") {
        return Ok(too_many_attempts());
    }
    validate_signup(&body.name, &body.email, &body.password)?;
    let claim = state
        .store
        .get_board_claim(&sha256_hex(&token))
        .await
        .map_err(ApiError::from)?
        .filter(claim_live)
        .ok_or_else(|| ApiError::not_found("board claim not found"))?;
    let presented_code_hash = sha256_hex(&body.code);
    let stored_code_hash = claim
        .get("codeHash")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !bool::from(
        presented_code_hash
            .as_bytes()
            .ct_eq(stored_code_hash.as_bytes()),
    ) {
        return Err(ApiError::unauthorized("invalid claim code"));
    }
    let existing = state
        .store
        .get_user_by_email(&body.email)
        .await
        .map_err(ApiError::from)?;
    if existing.is_some() {
        return Err(ApiError::conflict("email is already registered"));
    }
    let password_hash = hash_password(&body.password)?;
    // The claim promotes its user to instance admin when no admin user
    // exists yet (the local-board-only migration path). If another
    // admin already claimed that slot, the user still joins as owner
    // of every company via memberships below.
    let user = create_user_claiming_first(&state, &body.name, &body.email, &password_hash).await?;
    let claim_id = claim
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| ApiError::internal("board claim missing id"))?;
    state
        .store
        .mark_board_claim_used(claim_id)
        .await
        .map_err(ApiError::from)?;
    grant_owner_memberships(&state, user.id).await?;
    let cookie = issue_session(&state, user.id).await?;
    Ok(user_response(
        StatusCode::CREATED,
        &user,
        Some(&cookie),
        &state,
    ))
}
