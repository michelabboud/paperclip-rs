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
//!   front makes the TCP peer meaningless. A program of an agent is on the
//!   same computer and gets none either (`services::local_callers`). In `authenticated` mode the
//!   actor is `Actor::None` and guards / `/api/auth/me` answer 401.
//! - `Authorization: Bearer <key>` with two dots is a run-token JWT:
//!   verified against the signing secret, then bound to its
//!   `heartbeat_runs` row (company/agent match, live status, hash and
//!   expiry) before it can act as that agent.
//! - Other bearer keys: SHA-256 hex hash lookup against `agent_api_keys`
//!   first, then `board_api_keys`. Board keys use the owner's active
//!   memberships, narrowed by any company scope. Unknown, revoked,
//!   expired or orphaned keys answer 401.
//!   `pending_approval` and `terminated` agents answer 403 even with a
//!   live key.
//! - Cross-tenant company access answers 404, never 403: no existence
//!   oracle across companies.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRef, FromRequestParts};
use axum::http::{Method, request::Parts};
use paperclip_db::{Store, User};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::error::ApiError;
use crate::services::local_callers::is_operator;
use crate::services::program_scopes::Scopes;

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
        /// Effective administrator flag after applying key restrictions.
        instance_admin: bool,
        /// The user's active memberships, narrowed to the key's company
        /// when it has one. The local implicit board has no memberships.
        memberships: Vec<Uuid>,
        /// Companies where this request is a mutation by a viewer.
        read_only_companies: Vec<Uuid>,
        /// Read-only board key (scopes present, none granting write):
        /// mutating methods are refused at extraction.
        read_only: bool,
        /// The board key has a profile lock or explicit action scopes.
        restricted_key: bool,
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

    /// The run an agent calls from, when its token names one. What is filed
    /// in the feed carries it, so that readers can tell whose work it was.
    pub fn run_id(&self) -> Option<Uuid> {
        match self {
            Self::Agent { run_id, .. } => *run_id,
            _ => None,
        }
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

    pub fn browser_user_id(&self) -> Option<Uuid> {
        match self {
            Self::Board {
                user_id,
                source: BoardSource::Session,
                ..
            } if !user_id.is_nil() => Some(*user_id),
            _ => None,
        }
    }

    /// The trusted local board or an effective instance administrator.
    pub fn require_instance_admin(&self) -> Result<(), ApiError> {
        self.require_board()?;
        match self {
            Self::Board {
                source: BoardSource::LocalImplicit,
                ..
            }
            | Self::Board {
                instance_admin: true,
                ..
            } => Ok(()),
            _ => Err(ApiError::forbidden("Instance admin required")),
        }
    }

    pub fn require_board_org_access(&self) -> Result<(), ApiError> {
        self.require_board()?;
        if self.require_instance_admin().is_ok()
            || matches!(self, Self::Board { memberships, .. } if !memberships.is_empty())
        {
            Ok(())
        } else {
            Err(ApiError::forbidden(
                "Company membership or instance admin access required",
            ))
        }
    }

    /// Directory navigation and company-scoped issuance require membership,
    /// even for an instance administrator. The implicit local board remains trusted.
    pub fn has_company_membership(&self, company_id: Uuid) -> bool {
        match self {
            Self::Board {
                source: BoardSource::LocalImplicit,
                ..
            } => true,
            Self::Board { memberships, .. } => memberships.contains(&company_id),
            _ => false,
        }
    }

    /// Company visibility without a method-specific write restriction.
    pub fn can_access_company(&self, company_id: Uuid) -> bool {
        match self {
            Self::Board {
                source,
                company_scope,
                instance_admin,
                memberships,
                ..
            } => match company_scope {
                Some(scope) => *scope == company_id && memberships.contains(&company_id),
                None => {
                    *source == BoardSource::LocalImplicit
                        || *instance_admin
                        || memberships.contains(&company_id)
                }
            },
            Self::Agent {
                company_id: own, ..
            } => *own == company_id,
            Self::None => false,
        }
    }

    /// Hide inaccessible companies before checking write permissions.
    pub fn require_company(&self, company_id: Uuid) -> Result<(), ApiError> {
        if matches!(self, Self::None) {
            return Err(ApiError::unauthorized("authentication required"));
        }
        if !self.can_access_company(company_id) {
            return Err(ApiError::resource_not_found());
        }
        if let Self::Board {
            read_only_companies,
            ..
        } = self
            && read_only_companies.contains(&company_id)
        {
            return Err(ApiError::forbidden("Viewer access is read-only"));
        }
        Ok(())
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

        let Some(raw_key) = bearer(parts)? else {
            return session_or_local_actor(&app, parts).await;
        };

        if is_run_token(raw_key) {
            return run_token_actor(&app, parts, raw_key).await;
        }

        let key_hash = sha256_hex(raw_key);
        if let Some((agent_id, company_id, responsible_user_id)) = app
            .store
            .agent_by_key_hash(&key_hash)
            .await
            .map_err(ApiError::from)?
        {
            require_agent_key_delegation(
                &app.store,
                company_id,
                &responsible_user_id,
                &parts.method,
            )
            .await?;
            return agent_actor(
                &app,
                &parts.method,
                agent_id,
                company_id,
                responsible_user_id,
                None,
            )
            .await;
        }

        board_key_actor(&app.store, &key_hash, &parts.method)
            .await?
            .ok_or_else(|| ApiError::unauthorized("invalid key"))
    }
}

/// The key that a request comes with, if any.
fn bearer(parts: &Parts) -> Result<Option<&str>, ApiError> {
    let invalid = || ApiError::unauthorized("invalid authorization header");
    let Some(header) = parts.headers.get(axum::http::header::AUTHORIZATION) else {
        return Ok(None);
    };
    let header = header.to_str().map_err(|_| invalid())?;
    let key = header
        .strip_prefix("Bearer ")
        .or_else(|| header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|key| !key.is_empty());
    key.map(Some).ok_or_else(invalid)
}

/// Run-token JWTs are the only three-segment bearer tokens.
fn is_run_token(key: &str) -> bool {
    key.matches('.').count() == 2
}

/// What a board key is limited to, besides its company.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct KeyLimits {
    /// The only name that may be used with it.
    pub(crate) profile: Option<String>,
    /// What a program may do with it.
    pub(crate) scopes: Option<Scopes>,
    /// It has the plain list instead (`read`, `write`).
    pub(crate) has_plain_scopes: bool,
}

/// Who asks at an address for programs, by a key that may be limited to some
/// of these.
pub(crate) async fn actor_of_program(
    app: &AppState,
    parts: &mut Parts,
) -> Result<(Actor, KeyLimits), ApiError> {
    let hash = bearer(parts)?
        .filter(|key| !is_run_token(key))
        .map(sha256_hex);
    if let Some(hash) = hash
        && let Some(found) = limited_board_key(&app.store, &hash, &parts.method).await?
    {
        return Ok(found);
    }
    let actor = Actor::from_request_parts(parts, app).await?;
    Ok((actor, KeyLimits::default()))
}

fn is_mutating(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// Who has this key. One that is limited to some of what programs do is
/// refused, as only the addresses for programs know these limits.
pub(crate) async fn board_key_actor(
    store: &Store,
    key_hash: &str,
    method: &Method,
) -> Result<Option<Actor>, ApiError> {
    let Some((actor, limits)) = limited_board_key(store, key_hash, method).await? else {
        return Ok(None);
    };
    if limits.scopes.as_ref().is_some_and(Scopes::is_narrow) {
        return Err(ApiError::detailed(
            axum::http::StatusCode::FORBIDDEN,
            "Scoped board API key cannot access unrestricted company routes",
            "scope_denied",
            serde_json::json!({}),
        ));
    }
    Ok(Some(actor))
}

async fn limited_board_key(
    store: &Store,
    key_hash: &str,
    method: &Method,
) -> Result<Option<(Actor, KeyLimits)>, ApiError> {
    let Some(key) = store.get_board_key_by_hash(key_hash).await? else {
        return Ok(None);
    };
    let owner_is_admin = key
        .owner_is_instance_admin
        .ok_or_else(|| ApiError::unauthorized("invalid key"))?;
    let restricted_key = key.locked_profile.is_some() || key.scopes.is_some();
    let instance_admin = owner_is_admin && key.company_id.is_none() && !restricted_key;

    let for_programs = match key.scopes.as_deref().map(Scopes::stored) {
        Some(Err(())) => return Err(ApiError::unauthorized("invalid key")),
        Some(Ok(scopes)) => scopes,
        None => None,
    };
    let limits = KeyLimits {
        profile: key.locked_profile.clone(),
        has_plain_scopes: key.scopes.is_some() && for_programs.is_none(),
        scopes: for_programs,
    };
    let scopes = match limits.scopes {
        Some(_) => Vec::new(),
        None => parse_board_scopes(key.scopes.as_deref()),
    };
    let read_only = !scopes.is_empty()
        && !scopes
            .iter()
            .any(|s| matches!(s.as_str(), "write" | "admin" | "*"));
    if read_only && is_mutating(method) {
        return Err(ApiError::forbidden("read-only board key"));
    }

    let (memberships, read_only_companies) =
        board_memberships(store, key.user_id, key.company_id, instance_admin, method).await?;
    let actor = Actor::Board {
        user_id: key.user_id,
        source: BoardSource::BoardKey,
        company_scope: key.company_id,
        instance_admin,
        memberships,
        read_only_companies,
        read_only,
        restricted_key,
    };
    Ok(Some((actor, limits)))
}

pub(crate) async fn session_board_actor(
    store: &Store,
    user: &User,
    method: &Method,
) -> Result<Actor, ApiError> {
    let (memberships, read_only_companies) =
        board_memberships(store, user.id, None, user.is_instance_admin, method).await?;
    Ok(Actor::Board {
        user_id: user.id,
        source: BoardSource::Session,
        company_scope: None,
        instance_admin: user.is_instance_admin,
        memberships,
        read_only_companies,
        read_only: false,
        restricted_key: false,
    })
}

async fn board_memberships(
    store: &Store,
    user_id: Uuid,
    company_scope: Option<Uuid>,
    instance_admin: bool,
    method: &Method,
) -> Result<(Vec<Uuid>, Vec<Uuid>), ApiError> {
    let roles = store.list_user_company_roles(user_id).await?;
    let check_viewer = !instance_admin && is_mutating(method);
    let mut memberships = Vec::with_capacity(roles.len());
    let mut read_only_companies = Vec::new();
    for (company_id, role) in roles {
        if company_scope.is_none_or(|scope| scope == company_id) {
            memberships.push(company_id);
            if check_viewer && role.as_deref() == Some("viewer") {
                read_only_companies.push(company_id);
            }
        }
    }
    Ok((memberships, read_only_companies))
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
            return session_board_actor(&app.store, &user, &parts.method).await;
        }
    }
    Ok(no_credentials_actor(app, parts).await)
}

/// Whether whoever sent this can make an account by themselves. Where nobody
/// has to sign in, that is for the person at the computer: the first account is
/// one of an admin.
pub(crate) async fn may_sign_up(
    app: &AppState,
    headers: &axum::http::HeaderMap,
    extensions: &axum::http::Extensions,
) -> bool {
    !app.config.is_local_trusted() || (!is_forwarded(headers) && is_operator(extensions).await)
}

/// A proxy header means that the TCP peer is not the client.
fn is_forwarded(headers: &axum::http::HeaderMap) -> bool {
    headers.contains_key("x-forwarded-for") || headers.contains_key("forwarded")
}

async fn no_credentials_actor(app: &AppState, parts: &Parts) -> Actor {
    if !app.config.is_local_trusted() {
        return Actor::None;
    }
    // Never trust the peer address as the origin in that case.
    if is_forwarded(&parts.headers) {
        return Actor::None;
    }
    // Implicit board requires a provably loopback peer. Missing
    // ConnectInfo (environments that did not wire it) fails closed to
    // unauthenticated instead of assuming the startup bind check held.
    match parts.extensions.get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(peer)) if peer.ip().is_loopback() => {}
        _ => return Actor::None,
    }
    // Programs of agents are on this computer too.
    match is_operator(&parts.extensions).await {
        true => local_operator(),
        false => Actor::None,
    }
}

/// Whoever is at the computer, where that is enough.
fn local_operator() -> Actor {
    Actor::Board {
        user_id: Uuid::nil(),
        source: BoardSource::LocalImplicit,
        company_scope: None,
        instance_admin: true,
        memberships: Vec::new(),
        read_only_companies: Vec::new(),
        read_only: false,
        restricted_key: false,
    }
}

/// With what somebody came, kept for what is done for them later. They can do
/// it then only if they still could themselves: a key that was taken back does
/// not go on in what was asked for with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "with", rename_all = "snake_case")]
pub(crate) enum CameWith {
    /// The hash of a key of a person or an agent.
    Key {
        hash: String,
    },
    /// Signed in.
    Person {
        user: Uuid,
    },
    Operator,
    /// An agent in a run, which is over by then, and whom it worked for.
    Run {
        agent: Uuid,
        company: Uuid,
        person: String,
    },
}

impl CameWith {
    pub(crate) fn of(parts: &Parts, actor: &Actor) -> Result<Self, ApiError> {
        if let Some(key) = bearer(parts)?.filter(|key| !is_run_token(key)) {
            return Ok(Self::Key {
                hash: sha256_hex(key),
            });
        }
        match actor {
            Actor::Agent {
                agent_id,
                company_id,
                responsible_user_id,
                ..
            } => Ok(Self::Run {
                agent: *agent_id,
                company: *company_id,
                person: responsible_user_id.clone(),
            }),
            Actor::Board {
                source: BoardSource::LocalImplicit,
                ..
            } => Ok(Self::Operator),
            Actor::Board { user_id, .. } => Ok(Self::Person { user: *user_id }),
            Actor::None => Err(ApiError::unauthorized("authentication required")),
        }
    }

    /// Who that is now, to do something.
    pub(crate) async fn now(&self, app: &AppState) -> Result<(Actor, KeyLimits), ApiError> {
        let (store, method) = (&app.store, &Method::POST);
        let gone = || ApiError::unauthorized("The key was taken back or has expired");
        let agent = match self {
            Self::Key { hash } => {
                if let Some(found) = limited_board_key(store, hash, method).await? {
                    return Ok(found);
                }
                store.agent_by_key_hash(hash).await?.ok_or_else(gone)?
            }
            Self::Run {
                agent,
                company,
                person,
            } => (*agent, *company, person.clone()),
            Self::Person { user } => {
                let user = store.get_user(*user).await?;
                let actor = session_board_actor(store, &user, method).await?;
                return Ok((actor, KeyLimits::default()));
            }
            Self::Operator if app.config.is_local_trusted() => {
                return Ok((local_operator(), KeyLimits::default()));
            }
            Self::Operator => {
                return Err(ApiError::unauthorized(
                    "Nobody is trusted without signing in any more",
                ));
            }
        };
        let (agent, company, person) = agent;
        require_agent_key_delegation(store, company, &person, method).await?;
        let actor = agent_actor(app, method, agent, company, person, None).await?;
        Ok((actor, KeyLimits::default()))
    }
}

/// Restricted board keys cannot dispense or manage agent keys.
pub(crate) fn forbid_restricted_agent_key_manager(actor: &Actor) -> Result<(), ApiError> {
    if matches!(
        actor,
        Actor::Board {
            restricted_key: true,
            ..
        }
    ) {
        return Err(ApiError::forbidden(
            "Scoped or profile-locked board API keys cannot manage agent API keys",
        ));
    }
    Ok(())
}

/// What a run token carries when its run names no responsible user.
pub(crate) const UNKNOWN_RESPONSIBLE_USER: &str = "unknown";

/// Whom a run stands for whose task has it read only what is open to
/// everybody, whatever its agent and its person may read elsewhere.
pub(crate) const EVERYBODY: &str = "everybody";

/// The port's human principals are UUID users. Older keys may carry a
/// free-form attribution label, including the trusted "local-board" identity.
pub(crate) async fn require_agent_key_delegation(
    store: &Store,
    company_id: Uuid,
    responsible_user_id: &str,
    method: &Method,
) -> Result<(), ApiError> {
    let Ok(user_id) = Uuid::parse_str(responsible_user_id.trim()) else {
        return Ok(());
    };
    match store
        .get_active_user_company_role(company_id, user_id)
        .await?
    {
        None => Err(ApiError::forbidden(
            "Responsible user is unavailable for this company",
        )),
        Some(role) if is_mutating(method) && role.as_deref() == Some("viewer") => Err(
            ApiError::forbidden("Responsible user is not authorized for write access"),
        ),
        Some(_) => Ok(()),
    }
}

/// Agent status gates shared by API keys and run tokens: pending /
/// terminated agents answer 403 even with a live credential; paused /
/// error agents may read but never mutate.
async fn agent_actor(
    app: &AppState,
    method: &Method,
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

    if agent.company_id != company_id {
        return Err(ApiError::unauthorized("invalid agent credential"));
    }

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
    ) && is_mutating(method)
    {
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
    let row = app
        .store
        .get_run_token_row(run_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(invalid)?;

    if row.company_id.to_string() != claims.company_id || row.agent_id.to_string() != claims.sub {
        return Err(invalid());
    }
    if !matches!(
        row.status.as_str(),
        "queued" | "running" | "scheduled_retry"
    ) {
        return Err(invalid());
    }
    let presented_hash = sha256_hex(raw_token);
    if !bool::from(presented_hash.as_bytes().ct_eq(row.token_hash.as_bytes())) {
        return Err(invalid());
    }
    let expires_at = time::OffsetDateTime::parse(
        &row.expires_at,
        &time::format_description::well_known::Rfc3339,
    )
    .map_err(|_| invalid())?;
    if expires_at <= paperclip_domain::now() {
        return Err(invalid());
    }
    // Production does not yet populate heartbeat_runs.responsible_user_id.
    // Runs without a named user retain their existing token behavior.
    if let Some(responsible_user_id) = &row.responsible_user_id {
        require_agent_key_delegation(
            &app.store,
            row.company_id,
            responsible_user_id,
            &parts.method,
        )
        .await?;
    }

    // A caller that names a different run in the header is signalling a
    // replay/mix-up: record it, then refuse with 422.
    if let Some(header) = parts.headers.get("x-paperclip-run-id") {
        let header_run = header.to_str().unwrap_or_default();
        if header_run != claims.run_id {
            let _ = app
                .store
                .log_activity(
                    row.company_id,
                    "agent",
                    &claims.sub,
                    "auth.run_header_mismatch",
                    "heartbeat_run",
                    &claims.run_id,
                    Some(row.agent_id),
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
    let path = parts.uri.path();
    crate::services::task_watchdogs::may_ask(app, run_id, &parts.method, path).await?;
    crate::services::case_handoffs::may_ask(app, run_id, &parts.method, path).await?;

    let person = match row.reads_open_only {
        true => EVERYBODY.to_owned(),
        false => row
            .responsible_user_id
            .unwrap_or(claims.responsible_user_id),
    };
    agent_actor(
        app,
        &parts.method,
        row.agent_id,
        row.company_id,
        person,
        Some(run_id),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use axum::response::IntoResponse;

    #[tokio::test]
    async fn delegated_agent_key_access_tracks_the_responsible_users_membership() {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Delegation", "DEL").await.unwrap();
        let user = store
            .create_user("Issuer", "issuer@example.test", None)
            .await
            .unwrap();
        let responsible = user.id.to_string();
        store
            .ensure_membership(company.id, "user", &responsible, Some("operator"))
            .await
            .unwrap();
        assert!(
            require_agent_key_delegation(&store, company.id, &responsible, &Method::POST)
                .await
                .is_ok()
        );

        store
            .ensure_membership(company.id, "user", &responsible, Some("viewer"))
            .await
            .unwrap();
        assert!(
            require_agent_key_delegation(&store, company.id, &responsible, &Method::GET)
                .await
                .is_ok()
        );
        assert_eq!(
            require_agent_key_delegation(&store, company.id, &responsible, &Method::POST)
                .await
                .unwrap_err()
                .status(),
            axum::http::StatusCode::FORBIDDEN
        );

        store
            .set_user_company_access_tx(user.id, company.id, false)
            .await
            .unwrap();
        assert_eq!(
            require_agent_key_delegation(&store, company.id, &responsible, &Method::GET)
                .await
                .unwrap_err()
                .status(),
            axum::http::StatusCode::FORBIDDEN
        );
        assert!(
            require_agent_key_delegation(&store, company.id, "local-board", &Method::POST)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn company_denial_has_the_same_public_shape_as_a_store_miss() {
        let actor = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let denial = actor.require_company(Uuid::new_v4()).unwrap_err();
        let missing = ApiError::from(paperclip_db::StoreError::NotFound("issue".to_owned()));
        for error in [denial, missing] {
            let response = error.into_response();
            assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
            let body = to_bytes(response.into_body(), 1024).await.unwrap();
            assert_eq!(body, r#"{"error":"resource not found"}"#);
        }
    }
}
