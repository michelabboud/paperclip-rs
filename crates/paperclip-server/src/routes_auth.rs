//! Browser/session auth routes (Phase 1.5): sign-up, sign-in, sign-out,
//! current session, board profile, and the one-time board-claim flow.
//!
//! Passwords are Argon2 PHC hashes; session/board tokens are 32 random
//! bytes (base64url) with only their SHA-256 hex digest stored. The
//! `pc_session` cookie is `HttpOnly; Path=/; SameSite=Lax`, 30 days, and
//! `Secure` in authenticated mode or under public exposure. Sign-in/
//! sign-up (and claim redemption) are rate-limited per client IP and,
//! for sign-in/sign-up, per normalized email: 10 attempts per 60s.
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
use axum::http::{Extensions, HeaderMap, StatusCode, header};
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
use crate::auth::{Actor, BoardSource, may_sign_up, session_token_from_headers, sha256_hex};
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

/// Upper bound on tracked rate-limit keys; past it, empty/stale
/// deques are swept so the map cannot grow without bound.
const MAX_RATE_LIMIT_KEYS: usize = 4096;

fn prune_stale(entry: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while entry
        .front()
        .is_some_and(|at| now.duration_since(*at) > window)
    {
        entry.pop_front();
    }
}

/// True when this (key, bucket) already used its 10 attempts in 60s.
/// The key is a client IP for the IP bucket, or `email:<addr>` for the
/// per-email bucket checked alongside it.
fn rate_limited(key: &str, bucket: &str) -> bool {
    let map = RATE_LIMITS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = map.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    let window = Duration::from_secs(60);
    if guard.len() > MAX_RATE_LIMIT_KEYS {
        guard.retain(|_k, deque| {
            prune_stale(deque, now, window);
            !deque.is_empty()
        });
    }
    let entry = guard
        .entry((key.to_owned(), bucket.to_owned()))
        .or_default();
    prune_stale(entry, now, window);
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

/// Dummy PHC hash verified on sign-in paths with no stored hash, so
/// unknown-email / password-less accounts take the same time as a
/// real verification (no account-existence timing oracle).
static DUMMY_PASSWORD_HASH: OnceLock<String> = OnceLock::new();

fn dummy_password_hash() -> &'static str {
    DUMMY_PASSWORD_HASH.get_or_init(|| {
        hash_password("dummy-password-for-sign-in-timing").unwrap_or_else(|_| {
            "$argon2id$v=19$m=19456,t=2,p=1$c29tZXNhbHQ$RdescudvJCsgt3ub+b+dWRWJTmaaJObG".to_owned()
        })
    })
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
    let secure = if state.config.deployment_mode == crate::config::DeploymentMode::Authenticated
        || state.config.deployment_exposure == "public"
    {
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

/// Canonical email form used for storage and every lookup: trimmed
/// and lowercased, so `Ada@Example.COM ` and `ada@example.com` are one
/// account.
fn normalize_email(email: &str) -> String {
    email.trim().to_lowercase()
}

fn validate_signup(name: &str, email: &str, password: &str) -> Result<(), ApiError> {
    if name.trim().is_empty() {
        return Err(ApiError::validation("name is required"));
    }
    let (local, domain) = email
        .split_once('@')
        .ok_or_else(|| ApiError::validation("a valid email is required"))?;
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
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
    headers: HeaderMap,
    extensions: Extensions,
    Json(body): Json<SignUpBody>,
) -> Result<Response, ApiError> {
    if !may_sign_up(&state, &headers, &extensions).await {
        return Err(ApiError::forbidden(
            "Only the person at the computer can make accounts here",
        ));
    }
    let email = normalize_email(&body.email);
    if rate_limited(&ip, "sign-up") || rate_limited(&format!("email:{email}"), "sign-up") {
        return Ok(too_many_attempts());
    }
    // Disabled sign-up still allows bootstrap: the first user ever
    // created may always sign up, so a fresh instance is never locked
    // out of creating its first admin.
    if state.config.auth_disable_sign_up
        && state
            .store
            .count_users()
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?
            > 0
    {
        return Err(ApiError::forbidden("sign-up is disabled"));
    }
    validate_signup(&body.name, &email, &body.password)?;
    let existing = state
        .store
        .get_user_by_email(&email)
        .await
        .map_err(ApiError::from)?;
    if existing.is_some() {
        return Err(ApiError::conflict("email is already registered"));
    }
    let password_hash = hash_password(&body.password)?;
    let user = create_user_claiming_first(&state, &body.name, &email, &password_hash).await?;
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
    let email = normalize_email(&body.email);
    if rate_limited(&ip, "sign-in") || rate_limited(&format!("email:{email}"), "sign-in") {
        return Ok(too_many_attempts());
    }
    let invalid = || ApiError::unauthorized("invalid email or password");
    let Some(user) = state
        .store
        .get_user_by_email(&email)
        .await
        .map_err(ApiError::from)?
    else {
        // Unknown email: burn a real verification so timing does not
        // reveal whether the account exists.
        let _ = verify_password(&body.password, dummy_password_hash());
        return Err(invalid());
    };
    let stored_hash = state
        .store
        .get_user_password_hash_by_email(&email)
        .await
        .map_err(ApiError::from)?;
    let Some(stored_hash) = stored_hash else {
        let _ = verify_password(&body.password, dummy_password_hash());
        return Err(invalid());
    };
    if !verify_password(&body.password, &stored_hash) {
        return Err(invalid());
    }
    // Opportunistic housekeeping, best-effort (never fails sign-in).
    let _ = state.store.delete_expired_sessions().await;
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
    let Actor::Board { user_id, .. } = actor else {
        return Err(ApiError::unauthorized("authentication required"));
    };
    if *user_id == Uuid::nil() {
        return Err(ApiError::unauthorized("authentication required"));
    }
    match state.store.get_user(*user_id).await {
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
            source: BoardSource::LocalImplicit,
            ..
        }
    ) {
        return Ok(Json(json!({ "user": local_board_user() })));
    }
    let user = actor_user(&state, &actor).await?;
    Ok(Json(json!({ "user": user_json(&user) })))
}

/// Double-option field: absent = keep current image, explicit `null`
/// = clear it, a string = set it. Plain `Option<String>` cannot tell
/// absent from `null`.
fn de_opt_opt_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct OptOptVisitor;
    impl<'de> serde::de::Visitor<'de> for OptOptVisitor {
        type Value = Option<Option<String>>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("an optional string value")
        }

        fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Some(None))
        }

        fn visit_some<D2>(self, deserializer: D2) -> Result<Self::Value, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            String::deserialize(deserializer).map(Some).map(Some)
        }
    }
    deserializer.deserialize_option(OptOptVisitor)
}

#[derive(Deserialize)]
struct PatchProfileBody {
    name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_opt_string")]
    image: Option<Option<String>>,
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
    if matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    ) {
        let mut user = local_board_user();
        if let Some(name) = body.name.as_deref() {
            user["name"] = json!(name);
        }
        match &body.image {
            Some(Some(image)) => user["image"] = json!(image),
            Some(None) => user["image"] = Value::Null,
            None => {}
        }
        return Ok(Json(json!({ "user": user })));
    }
    let current = actor_user(&state, &actor).await?;
    let image_arg = body.image.as_ref().map(|inner| inner.as_deref());
    let updated = state
        .store
        .update_user_profile(current.id, body.name.as_deref(), image_arg)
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

/// Failed redemption attempts recorded on the claim (0 on rows minted
/// before the column existed).
fn claim_attempts(claim: &Value) -> i64 {
    claim.get("attempts").and_then(Value::as_i64).unwrap_or(0)
}

const MAX_CLAIM_ATTEMPTS: i64 = 10;

async fn board_claim_allowed(store: &paperclip_db::Store, actor: &Actor) -> Result<bool, ApiError> {
    // Minting a claim creates a future instance admin. A browser
    // session can bootstrap only while the instance has no admins.
    Ok(match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => true,
        Actor::Board {
            source: BoardSource::Session,
            user_id,
            instance_admin,
            ..
        } if !user_id.is_nil() => *instance_admin || store.count_instance_admins().await? == 0,
        _ => false,
    })
}

async fn create_board_claim(
    State(state): State<AppState>,
    actor: Actor,
    body: Option<Json<CreateClaimBody>>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    if !board_claim_allowed(&state.store, &actor).await? {
        return Err(ApiError::forbidden("board claim unavailable"));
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
        .filter(|claim| claim_attempts(claim) < MAX_CLAIM_ATTEMPTS)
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
    let email = normalize_email(&body.email);
    validate_signup(&body.name, &email, &body.password)?;
    let claim = state
        .store
        .get_board_claim(&sha256_hex(&token))
        .await
        .map_err(ApiError::from)?
        .filter(claim_live)
        .ok_or_else(|| ApiError::not_found("board claim not found"))?;
    // Exhausted claims are indistinguishable from missing ones.
    if claim_attempts(&claim) >= MAX_CLAIM_ATTEMPTS {
        return Err(ApiError::not_found("board claim not found"));
    }
    let claim_id = claim
        .get("id")
        .and_then(Value::as_str)
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| ApiError::internal("board claim missing id"))?;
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
        state
            .store
            .bump_board_claim_attempts(claim_id)
            .await
            .map_err(|e| ApiError::internal(e.to_string()))?;
        return Err(ApiError::not_found("board claim not found"));
    }
    let existing = state
        .store
        .get_user_by_email(&email)
        .await
        .map_err(ApiError::from)?;
    if existing.is_some() {
        return Err(ApiError::conflict("email is already registered"));
    }
    // Atomic one-time consume BEFORE creating the user: a replay or a
    // racing second redemption loses the CAS and learns nothing.
    let consumed = state
        .store
        .consume_board_claim(claim_id)
        .await
        .map_err(|e| ApiError::internal(e.to_string()))?;
    if !consumed {
        return Err(ApiError::not_found("board claim not found"));
    }
    let password_hash = hash_password(&body.password)?;
    // The claim promotes its user to instance admin when no admin user
    // exists yet (the local-board-only migration path). If another
    // admin already claimed that slot, the user still joins as owner
    // of every company via memberships below.
    let user = create_user_claiming_first(&state, &body.name, &email, &password_hash).await?;
    grant_owner_memberships(&state, user.id).await?;
    let cookie = issue_session(&state, user.id).await?;
    Ok(user_response(
        StatusCode::CREATED,
        &user,
        Some(&cookie),
        &state,
    ))
}

#[cfg(test)]
mod board_claim_tests {
    use super::*;

    #[tokio::test]
    async fn claim_bootstrap_accepts_a_browser_or_trusted_local_board() {
        let store = paperclip_db::Store::connect_memory().await.unwrap();
        for (source, allowed) in [
            (BoardSource::BoardKey, false),
            (BoardSource::Session, true),
            (BoardSource::LocalImplicit, true),
        ] {
            let actor = Actor::Board {
                user_id: if source == BoardSource::LocalImplicit {
                    Uuid::nil()
                } else {
                    Uuid::new_v4()
                },
                source,
                company_scope: None,
                instance_admin: false,
                memberships: Vec::new(),
                read_only_companies: Vec::new(),
                read_only: false,
                restricted_key: source == BoardSource::BoardKey,
            };
            assert_eq!(
                board_claim_allowed(&store, &actor).await.unwrap(),
                allowed,
                "{source:?}"
            );
        }
    }
}
