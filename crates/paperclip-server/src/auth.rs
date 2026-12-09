//! Actor authentication: one extractor, then thin guards.
//!
//! Semantics (ARCHITECTURE.md "API and auth"):
//! - No credentials: `pc_session` cookie (SHA-256 hex lookup, browser
//!   session) yields a board actor; otherwise `local_trusted` yields
//!   implicit board only when the peer is provably loopback: the bind is
//!   loopback-validated at startup AND `ConnectInfo` (inserted by `main`
//!   via `into_make_service_with_connect_info`) names a loopback peer. No
//!   peer information means no implicit board (fail closed), and any
//!   `X-Forwarded-For` / `Forwarded` header also denies it: a proxy in
//!   front makes the TCP peer meaningless. In `authenticated` mode the
//!   actor is `Actor::None` and guards / `/api/auth/me` answer 401.
//! - `Authorization: Bearer <key>` with two dots is a run-token JWT:
//!   verified against the signing secret, then bound to its
//!   `heartbeat_runs` row (company/agent match, live status, hash and
//!   expiry) before it can act as that agent.
//! - Other bearer keys: SHA-256 hex hash lookup against `agent_api_keys`
//!   first, then `board_api_keys` (company-scoped when the key carries a
//!   company). Unknown/revoked/expired keys answer 401.
//!   `pending_approval` and `terminated` agents answer 403 even with a
//!   live key.
//! - Cross-tenant company access answers 404, never 403: no existence
//!   oracle across companies.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
use axum::http::request::Parts;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;

/// SHA-256 hex digest of a raw agent API key: the only form stored.
pub fn hash_agent_key(raw_key: &str) -> String {
    sha256_hex(raw_key)
}

/// SHA-256 hex digest of any raw bearer/session token: the only form
/// stored for agent keys, board keys, run tokens, and web sessions.
pub fn sha256_hex(raw: &str) -> String {
    let digest = Sha256::digest(raw.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// The `pc_session` cookie value, when a request carries one.
pub fn session_token_from_headers(headers: &axum::http::HeaderMap) -> Option<String> {
    let cookie = headers.get(axum::http::header::COOKIE)?.to_str().ok()?;
    parse_session_cookie(cookie)
}

fn parse_session_cookie(cookie: &str) -> Option<String> {
    cookie.split(';').find_map(|pair| {
        let (name, value) = pair.trim().split_once('=')?;
        (name.trim() == "pc_session" && !value.trim().is_empty()).then(|| value.trim().to_owned())
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardSource {
    /// Loopback `local_trusted` implicit board.
    LocalImplicit,
    /// Browser session (`pc_session` cookie).
    Session,
    /// Long-lived board API key (optionally company-scoped).
    BoardKey,
}

impl BoardSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalImplicit => "local_implicit",
            Self::Session => "session",
            Self::BoardKey => "board_key",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Board {
        /// Session/board-key user id; `Uuid::nil()` for the implicit
        /// local board, which has no DB user.
        user_id: Uuid,
        source: BoardSource,
        /// `Some(cid)` for a company-scoped board API key: the actor may
        /// only reach that company (anything else answers 404). `None`
        /// is unscoped (session, local implicit, unscoped board key).
        company_scope: Option<Uuid>,
        /// Instance-admin (session user flag, or local implicit). Being
        /// a signed-in board user alone no longer reaches every company.
        instance_admin: bool,
        /// Companies the session user belongs to (board keys and the
        /// local implicit board carry none; their scope/admin governs).
        memberships: Vec<Uuid>,
        /// Read-only board key (scopes present, none granting write):
        /// mutating methods are refused at extraction.
        read_only: bool,
    },
    Agent {
        agent_id: Uuid,
        company_id: Uuid,
        responsible_user_id: String,
        /// `Some` ONLY via the verified run-token path (Phase 8
        /// contract 4.1): the authenticated heartbeat run id.
        /// API-key agents carry `None` and therefore cannot resolve
        /// issue-thread interactions.
        run_id: Option<Uuid>,
        /// Verified relayed human user id (Phase 9 contract 4.2):
        /// set only by a future confirmation-comment flow. The
        /// extractor ALWAYS sets `None` this phase; the evaluator
        /// branch consuming it is inert over HTTP.
        relayed_human_user_id: Option<String>,
    },
    None,
}

impl Actor {
    pub fn is_board(&self) -> bool {
        matches!(self, Self::Board { .. })
    }

    pub fn company_id(&self) -> Option<Uuid> {
        match self {
            Self::Agent { company_id, .. } => Some(*company_id),
            _ => None,
        }
    }

    /// Board-only gate (e.g. approvals decide). `None` is unauthenticated;
    /// an authenticated agent is forbidden.
    pub fn require_board(&self) -> Result<(), ApiError> {
        match self {
            Self::Board { .. } => Ok(()),
            Self::Agent { .. } => Err(ApiError::forbidden("board access required")),
            Self::None => Err(ApiError::unauthorized("authentication required")),
        }
    }

    /// Company-scope gate. A company-scoped board key reaches only its
    /// company (else 404); an instance admin reaches any company; a
    /// session board reaches companies it is a member of; an unscoped
    /// board key (no scope, no memberships minted for keys) reaches any
    /// company. Everyone else answers 404 (no existence oracle);
    /// agents only their own company.
    pub fn require_company(&self, company_id: Uuid) -> Result<(), ApiError> {
        match self {
            Self::Board {
                company_scope: Some(scope),
                ..
            } if *scope != company_id => Err(ApiError::not_found(format!(
                "company {company_id} not found"
            ))),
            Self::Board {
                company_scope: Some(_),
                ..
            } => Ok(()),
            Self::Board {
                instance_admin: true,
                ..
            } => Ok(()),
            Self::Board { memberships, .. } if memberships.contains(&company_id) => Ok(()),
            Self::Board {
                source: BoardSource::BoardKey,
                company_scope: None,
                ..
            } => Ok(()),
            Self::Board { .. } => Err(ApiError::not_found(format!(
                "company {company_id} not found"
            ))),
            Self::Agent {
                company_id: own, ..
            } if *own == company_id => Ok(()),
            Self::Agent { .. } => Err(ApiError::not_found(format!(
                "company {company_id} not found"
            ))),
            Self::None => Err(ApiError::unauthorized("authentication required")),
        }
    }
}

impl<S> FromRequestParts<S> for Actor
where
    S: Send + Sync,
    AppState: FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let app = AppState::from_ref(state);

        let Some(header) = parts.headers.get(axum::http::header::AUTHORIZATION) else {
            return session_or_local_actor(&app, parts).await;
        };
        let header = header
            .to_str()
            .map_err(|_| ApiError::unauthorized("invalid authorization header"))?;

        let raw_key = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| ApiError::unauthorized("invalid authorization header"))?;

        // Run-token JWTs are the only three-segment bearer tokens.
        if raw_key.matches('.').count() == 2 {
            return run_token_actor(&app, parts, raw_key).await;
        }

        let key_hash = sha256_hex(raw_key);
        if let Some((agent_id, company_id, responsible_user_id)) = app
            .store
            .agent_by_key_hash(&key_hash)
            .await
            .map_err(ApiError::from)?
        {
            return agent_actor(&app, parts, agent_id, company_id, responsible_user_id, None).await;
        }

        if let Some((user_id, company_id, scopes)) = app
            .store
            .get_board_key_by_hash(&key_hash)
            .await
            .map_err(ApiError::from)?
        {
            let scope_list = parse_board_scopes(scopes.as_deref());
            let read_only = !scope_list.is_empty()
                && !scope_list
                    .iter()
                    .any(|s| matches!(s.as_str(), "write" | "admin" | "*"));
            if read_only && is_mutating(&parts.method) {
                return Err(ApiError::forbidden("read-only board key"));
            }
            return Ok(Self::Board {
                user_id,
                source: BoardSource::BoardKey,
                company_scope: company_id,
                instance_admin: false,
                memberships: Vec::new(),
                read_only,
            });
        }

        Err(ApiError::unauthorized("invalid key"))
    }
}

fn is_mutating(method: &axum::http::Method) -> bool {
    !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS")
}

/// Board-key scopes column: a JSON array (`["read"]`) in practice, but
/// tolerate a comma-separated list. Entries are trimmed/lowercased.
fn parse_board_scopes(raw: Option<&str>) -> Vec<String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    let normalize = |s: &str| s.trim().trim_matches('"').trim().to_ascii_lowercase();
    if let Ok(values) = serde_json::from_str::<Vec<String>>(raw) {
        return values
            .iter()
            .map(|s| normalize(s))
            .filter(|s| !s.is_empty())
            .collect();
    }
    raw.trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(normalize)
        .filter(|s| !s.is_empty())
        .collect()
}

/// No `Authorization` header: a valid session cookie wins; otherwise the
/// Phase-1 loopback `local_trusted` rule decides.
async fn session_or_local_actor(app: &AppState, parts: &Parts) -> Result<Actor, ApiError> {
    if let Some(token) = session_token_from_headers(&parts.headers) {
        let session_user = app
            .store
            .get_session_user(&sha256_hex(&token))
            .await
            .map_err(ApiError::from)?;
        if let Some((_session_id, user, _expires_at)) = session_user {
            // Fail closed: without a membership load we cannot prove
            // which companies this user may reach, so 500 rather than
            // widening to every company.
            let memberships = app
                .store
                .list_user_company_ids(user.id)
                .await
                .map_err(|e| ApiError::internal(e.to_string()))?;
            return Ok(Actor::Board {
                user_id: user.id,
                source: BoardSource::Session,
                company_scope: None,
                instance_admin: user.is_instance_admin,
                memberships,
                read_only: false,
            });
        }
    }
    Ok(no_credentials_actor(app, parts))
}

fn no_credentials_actor(app: &AppState, parts: &Parts) -> Actor {
    if !app.config.is_local_trusted() {
        return Actor::None;
    }
    // A proxy header means the TCP peer is not the client: never trust
    // the peer address as the origin in that case.
    if parts.headers.contains_key("x-forwarded-for") || parts.headers.contains_key("forwarded") {
        return Actor::None;
    }
    // Implicit board requires a provably loopback peer. Missing
    // ConnectInfo (environments that did not wire it) fails closed to
    // unauthenticated instead of assuming the startup bind check held.
    match parts.extensions.get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(peer)) if peer.ip().is_loopback() => Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: Vec::new(),
            read_only: false,
        },
        _ => Actor::None,
    }
}

/// Agent status gates shared by API keys and run tokens: pending /
/// terminated agents answer 403 even with a live credential; paused /
/// error agents may read but never mutate.
async fn agent_actor(
    app: &AppState,
    parts: &Parts,
    agent_id: Uuid,
    company_id: Uuid,
    responsible_user_id: String,
    run_id: Option<Uuid>,
) -> Result<Actor, ApiError> {
    let agent = app
        .store
        .get_agent(agent_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::unauthorized("invalid agent key"),
            other => ApiError::from(other),
        })?;

    if matches!(
        agent.status,
        paperclip_domain::AgentStatus::PendingApproval | paperclip_domain::AgentStatus::Terminated
    ) {
        return Err(ApiError::forbidden("agent is not active"));
    }

    // Paused / error agents may read but never mutate: a mutating
    // request is refused here, at extraction, before any handler.
    if matches!(
        agent.status,
        paperclip_domain::AgentStatus::Paused | paperclip_domain::AgentStatus::Error
    ) && !matches!(
        parts.method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) {
        return Err(ApiError::forbidden("agent is not active"));
    }

    Ok(Actor::Agent {
        agent_id,
        company_id,
        responsible_user_id,
        run_id,
        relayed_human_user_id: None,
    })
}

/// Run-token JWT: verify the signature, then bind the token to its live
/// heartbeat-run row before granting the agent actor.
async fn run_token_actor(
    app: &AppState,
    parts: &Parts,
    raw_token: &str,
) -> Result<Actor, ApiError> {
    let invalid = || ApiError::unauthorized("invalid run token");

    let master: &[u8] = match app.config.signing_secret.as_deref() {
        Some(secret) if !secret.is_empty() => secret.as_bytes(),
        _ => return Err(invalid()),
    };
    // Peek first: a company claim disagreement is rejected before the
    // (comparatively expensive) signature verification runs.
    let peeked_company = crate::services::run_token::peek_company_id(raw_token);

    let claims = match crate::services::run_token::verify_run_token(
        raw_token,
        master,
        &app.config.instance_id,
    ) {
        Ok(claims) => claims,
        Err(_) => return Err(invalid()),
    };
    if let Some(peeked) = peeked_company
        && peeked.to_string() != claims.company_id
    {
        return Err(invalid());
    }

    let run_id = Uuid::parse_str(&claims.run_id).map_err(|_| invalid())?;
    let (row_company, row_agent, row_status, row_token_hash, row_expires_at) = app
        .store
        .get_run_token_row(run_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(invalid)?;

    if row_company.to_string() != claims.company_id || row_agent.to_string() != claims.sub {
        return Err(invalid());
    }
    if !matches!(
        row_status.as_str(),
        "queued" | "running" | "scheduled_retry"
    ) {
        return Err(invalid());
    }
    let presented_hash = sha256_hex(raw_token);
    if !bool::from(presented_hash.as_bytes().ct_eq(row_token_hash.as_bytes())) {
        return Err(invalid());
    }
    let expires_at = time::OffsetDateTime::parse(
        &row_expires_at,
        &time::format_description::well_known::Rfc3339,
    )
    .map_err(|_| invalid())?;
    if expires_at <= paperclip_domain::now() {
        return Err(invalid());
    }

    // A caller that names a different run in the header is signalling a
    // replay/mix-up: record it, then refuse with 422.
    if let Some(header) = parts.headers.get("x-paperclip-run-id") {
        let header_run = header.to_str().unwrap_or_default();
        if header_run != claims.run_id {
            let _ = app
                .store
                .log_activity(
                    row_company,
                    "agent",
                    &claims.sub,
                    "auth.run_header_mismatch",
                    "heartbeat_run",
                    &claims.run_id,
                    Some(row_agent),
                    Some(run_id),
                    &serde_json::json!({
                        "headerRunId": header_run,
                        "claimRunId": claims.run_id,
                    }),
                )
                .await;
            return Err(ApiError::validation("run id header mismatch"));
        }
    }

    agent_actor(
        app,
        parts,
        row_agent,
        row_company,
        claims.responsible_user_id.clone(),
        Some(run_id),
    )
    .await
}
