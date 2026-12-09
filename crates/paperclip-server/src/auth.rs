//! Actor authentication: one extractor, then thin guards.
//!
//! Semantics (ARCHITECTURE.md "API and auth"):
//! - No credentials: `local_trusted` yields implicit board only when the
//!   peer is provably loopback: the bind is loopback-validated at startup
//!   AND `ConnectInfo` (inserted by `main` via
//!   `into_make_service_with_connect_info`) names a loopback peer. No
//!   peer information means no implicit board (fail closed), and any
//!   `X-Forwarded-For` / `Forwarded` header also denies it: a proxy in
//!   front makes the TCP peer meaningless. In `authenticated` mode the
//!   actor is `Actor::None` and guards / `/api/auth/me` answer 401.
//! - `Authorization: Bearer <key>`: SHA-256 hex hash lookup against
//!   `agent_api_keys`. Unknown/revoked/expired keys answer 401.
//!   `pending_approval` and `terminated` agents answer 403 even with a
//!   live key.
//! - Cross-tenant company access answers 404, never 403: no existence
//!   oracle across companies.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
use axum::http::request::Parts;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;

/// SHA-256 hex digest of a raw agent API key: the only form stored.
pub fn hash_agent_key(raw_key: &str) -> String {
    let digest = Sha256::digest(raw_key.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardSource {
    /// Loopback `local_trusted` implicit board. Session and board-key
    /// sources arrive with Phase 1.5 authenticated mode.
    LocalImplicit,
}

impl BoardSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LocalImplicit => "local_implicit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Actor {
    Board {
        user_id: Option<String>,
        source: BoardSource,
    },
    Agent {
        agent_id: Uuid,
        company_id: Uuid,
        responsible_user_id: String,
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

    /// Company-scope gate. Board reaches any company in Phase 1 (instance
    /// admin grants no company access is a Phase 1.5 membership rule);
    /// agents only their own company, and cross-tenant answers 404.
    pub fn require_company(&self, company_id: Uuid) -> Result<(), ApiError> {
        match self {
            Self::Board { .. } => Ok(()),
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

        let header = match parts.headers.get(axum::http::header::AUTHORIZATION) {
            None => return Ok(no_credentials_actor(&app, parts)),
            Some(value) => value
                .to_str()
                .map_err(|_| ApiError::unauthorized("invalid authorization header"))?,
        };

        let raw_key = header
            .strip_prefix("Bearer ")
            .or_else(|| header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .ok_or_else(|| ApiError::unauthorized("invalid authorization header"))?;

        let key_hash = hash_agent_key(raw_key);
        let (agent_id, company_id, responsible_user_id) = app
            .store
            .agent_by_key_hash(&key_hash)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(|| ApiError::unauthorized("invalid agent key"))?;

        let agent = app
            .store
            .get_agent(agent_id)
            .await
            .map_err(|err| match err {
                paperclip_db::StoreError::NotFound(_) => {
                    ApiError::unauthorized("invalid agent key")
                }
                other => ApiError::from(other),
            })?;

        if matches!(
            agent.status,
            paperclip_domain::AgentStatus::PendingApproval
                | paperclip_domain::AgentStatus::Terminated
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

        Ok(Self::Agent {
            agent_id,
            company_id,
            responsible_user_id,
        })
    }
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
            user_id: None,
            source: BoardSource::LocalImplicit,
        },
        _ => Actor::None,
    }
}
