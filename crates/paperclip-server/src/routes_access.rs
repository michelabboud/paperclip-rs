//! Access management bounded subset — Phase 12 contract S2,
//! Tier A (26 routes, inventory slice `access`, 40 routes).
//!
//! Store ops are the L-DB lane's migration-0035 surface
//! (`crates/paperclip-db/src/lib.rs` access section): invites
//! read by token hash and acted on by id, join requests with
//! CAS status transitions, memberships + principal grants.
//! This module owns only HTTP: the permission gate, the role
//! clamp hardening, projections (never a raw row — `tokenHash`
//! and `claimSecretHash` are never serialized), and activity.
//!
//! Gate (contract pin, scoped to these routes only; the rest of
//! the server keeps presence semantics): LocalImplicit |
//! instance-admin | role-default grants (port of upstream
//! `grantsForHumanRole`, `company-member-roles.ts`) | explicit
//! grant row with null scope. A grant row with a non-null scope
//! denies loud (403) in the bounded core — scoped grants are
//! stored (agent join defaults mint two upstream) but never
//! honored here. Agents pass only via explicit null-scope rows.
//!
//! Recorded divergences from upstream `server/src/routes/access.ts`:
//! - Role clamp added where upstream omits it (contract
//!   hardening): a granted role must rank strictly below the
//!   actor's role, and member-grant writes may only grant keys
//!   the actor effectively holds (all keys for LocalImplicit /
//!   instance-admin actors).
//! - No client-host `inviteUrl`: responses carry paths only
//!   (`invitePath`, onboarding paths); absolute URLs are never
//!   built from Host/forwarded headers.
//! - Agent claim secrets are minted at join APPROVAL (the
//!   store attaches hash+expiry in the approve CAS) and
//!   returned once in the approve response; upstream mints at
//!   accept time. Accept answers carry no `claimSecret`.
//! - Consumed invites answer 404 on the token GET (upstream
//!   replays a summary for the accepter); accept replays stay
//!   idempotent for the same human / any agent join request.
//! - OpenClaw gateway join normalization (adapter defaults)
//!   is deferred loud: the `adapterType` string is stored
//!   verbatim. The invite onboarding manifest/text builders
//!   (Phase 13 T4) are ported path-only: diagnostics and
//!   connection candidates derive from `Config` only (no
//!   Host-derived base URL, no interface enumeration).
//! - Board-key management denies BoardKey-sourced actors
//!   outright (upstream allows unrestricted keys to manage;
//!   Rust actors carry no restriction profile — contract
//!   D12-5 defers child-key narrowing). Board key `scopes`
//!   stay the Rust flat token list, not upstream
//!   `{channels, actions}` jsonb.
//! - `POST /api/bootstrap/claim` drops upstream's deployment
//!   mode/exposure gate (no Rust substrate); the
//!   `claim_first_admin` count-guard CAS still serializes.
//! - Member archive reassignment moves assignee fields only
//!   (not atomic with the archive tx); upstream also resets
//!   in-progress assignments and sweeps connection access
//!   (no substrate here).
//! - Invite `defaultsPayload.agent.grants` are clamped to the
//!   creator's effective keys at creation (403 loud beyond
//!   them), and agent-join approval re-filters null-scope
//!   minted grants to keys the approver effectively holds, so
//!   a smuggled defaults section cannot mint keys neither the
//!   creator nor the approver holds. Human defaults are
//!   overwritten with role defaults at merge; the granted role
//!   itself is rank-clamped at creation.
//! - `POST /api/cli-auth/revoke-current` resolves the caller's
//!   key id by hash (`get_board_key_id_by_hash`, user-checked)
//!   and revokes exactly that key.
//! - Phase 13 T4 adds onboarding (2 routes) and cli-auth
//!   challenges (5) + `/cli-auth/me`. `agent_key` challenges
//!   answer a loud 422 at create (no headless-agent substrate);
//!   approval mints the pending board key inside the store
//!   approve transaction (L-DB refinement). LocalImplicit
//!   approvers/`/cli-auth/me` callers answer 403/401 loud: the
//!   implicit board has no DB user row to own a minted key or
//!   snapshot (house `require_board_key_manager` precedent).
//! - Tier C stays absent 404: TOOLACCESS-OAUTH-AS, full
//!   `decide()`. What a guest reads besides is in
//!   `routes_invite_skills.rs`.
//!
//! Auth exemptions for the public token routes
//! (`GET /api/invites/{token}`, `POST .../accept`,
//! `POST /api/join-requests/{id}/claim-api-key`) are INT-lane
//! `is_auth_exempt` entries in `lib.rs`; handlers here never
//! require an actor on those paths (human accept re-checks
//! for a board actor itself). Token routes are rate-limited
//! per socket peer (never forwarded headers), mirroring
//! upstream `invite-rate-limit.ts` (20/min sliding).

use std::collections::{HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::routing::{delete, get, post};
use base64::Engine;
use paperclip_db::{AgentUpdate, User};
use paperclip_domain::{AdapterType, AgentRole, AgentStatus};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{
    Actor, BoardSource, forbid_restricted_agent_key_manager, require_agent_key_delegation,
    sha256_hex,
};
use crate::config::Config;
use crate::error::ApiError;
use crate::routes_adapter_switches::require_offered;
use crate::routes_agent_instructions::require_host_right;
use crate::routes_core::check_settings_secrets;
use crate::services::agent_instructions::{Owner, synced};
use crate::services::programs::Caller;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/bootstrap/claim", post(bootstrap_claim))
        .route(
            "/api/companies/{cid}/invites",
            get(list_invites).post(create_invite),
        )
        .route("/api/invites/{inviteId}/revoke", post(revoke_invite))
        .route("/api/invites/{token}", get(get_invite_by_token))
        .route("/api/invites/{token}/accept", post(accept_invite))
        .route("/api/invites/{token}/logo", get(get_invite_logo))
        .route(
            "/api/companies/{cid}/openclaw/invite-prompt",
            post(create_openclaw_invite_prompt),
        )
        .route(
            "/api/companies/{cid}/join-requests",
            get(list_join_requests),
        )
        .route(
            "/api/companies/{cid}/join-requests/{requestId}/approve",
            post(approve_join_request),
        )
        .route(
            "/api/companies/{cid}/join-requests/{requestId}/reject",
            post(reject_join_request),
        )
        .route(
            "/api/join-requests/{requestId}/claim-api-key",
            post(claim_join_request_api_key),
        )
        .route("/api/companies/{cid}/members", get(list_members))
        .route("/api/companies/{cid}/user-directory", get(user_directory))
        .route(
            "/api/companies/{cid}/members/{memberId}",
            axum::routing::patch(patch_member),
        )
        .route(
            "/api/companies/{cid}/members/{memberId}/role-and-grants",
            axum::routing::patch(patch_member_role_and_grants),
        )
        .route(
            "/api/companies/{cid}/members/{memberId}/permissions",
            axum::routing::patch(patch_member_permissions),
        )
        .route(
            "/api/companies/{cid}/members/{memberId}/archive",
            post(archive_member),
        )
        .route("/api/admin/users", get(list_admin_users))
        .route(
            "/api/admin/users/{userId}/promote-instance-admin",
            post(promote_instance_admin),
        )
        .route(
            "/api/admin/users/{userId}/demote-instance-admin",
            post(demote_instance_admin),
        )
        .route(
            "/api/admin/users/{userId}/company-access",
            get(get_user_company_access).put(put_user_company_access),
        )
        .route(
            "/api/board-api-keys",
            get(list_board_keys).post(create_board_key),
        )
        .route("/api/board-api-keys/{keyId}", delete(delete_board_key))
        .route("/api/cli-auth/revoke-current", post(revoke_current_key))
        .route(
            "/api/invites/{token}/onboarding",
            get(get_invite_onboarding),
        )
        .route(
            "/api/invites/{token}/onboarding.txt",
            get(get_invite_onboarding_text),
        )
        .route("/api/cli-auth/challenges", post(create_cli_challenge))
        .route("/api/cli-auth/challenges/{id}", get(poll_cli_challenge))
        .route(
            "/api/cli-auth/challenges/{id}/approve",
            post(approve_cli_challenge),
        )
        .route(
            "/api/cli-auth/challenges/{id}/cancel",
            post(cancel_cli_challenge),
        )
        .route("/api/cli-auth/me", get(cli_auth_me))
}

/// Upstream `PERMISSION_KEYS` (`packages/shared/src/constants.ts`).
pub(crate) const PERMISSION_KEYS: [&str; 23] = [
    "agents:create",
    "agents:read",
    "agents:configure",
    "agents:suggest-changes",
    "skills:create",
    "skills:suggest-changes",
    "environments:manage",
    "tools:admin",
    "tools:manage_connections",
    "tools:manage_profiles",
    "tools:view_audit",
    "audit:view_agent_actions",
    "commentary:view",
    "tools:use",
    "tools:manage_runtime",
    "inbox:manage",
    "users:invite",
    "users:manage_permissions",
    "tasks:assign",
    "tasks:assign_scope",
    "tasks:manage_active_checkouts",
    "tasks:retry",
    "joins:approve",
];

/// Whether somebody manages connections (TS `hasPermission` for
/// `tools:manage_connections`). What was saved for them decides, so that the
/// right can be taken away. Their role does when nothing was ever saved.
pub(crate) async fn manages_connections(
    store: &paperclip_db::Store,
    company_id: Uuid,
    user_id: &str,
    role: Option<&str>,
) -> Result<bool, ApiError> {
    const RIGHT: &str = "tools:manage_connections";
    if matches!(role, Some("owner" | "admin")) {
        return Ok(true);
    }
    if role == Some("viewer") {
        return Ok(false);
    }
    let grants = store
        .list_principal_grants(company_id, "user", user_id)
        .await?;
    if grants.is_empty() {
        return Ok(role.is_some_and(|role| grants_for_human_role(role).contains(&RIGHT)));
    }
    let here = company_id.to_string();
    Ok(grants.iter().any(|grant| {
        let only_in = grant["scope"]["companyId"].as_str();
        grant["permissionKey"] == RIGHT && only_in.is_none_or(|only_in| only_in == here)
    }))
}

/// Verbatim port of upstream `grantsForHumanRole`
/// (`server/src/services/company-member-roles.ts`): null-scope
/// permission keys per human membership role.
pub(crate) fn grants_for_human_role(role: &str) -> Vec<&'static str> {
    match role {
        "owner" => vec![
            "agents:create",
            "agents:configure",
            "skills:create",
            "environments:manage",
            "users:invite",
            "users:manage_permissions",
            "tasks:assign",
            "joins:approve",
            "tools:manage_connections",
            "tools:manage_runtime",
            "tools:use",
            "tools:admin",
            "commentary:view",
        ],
        "admin" => vec![
            "agents:create",
            "agents:configure",
            "skills:create",
            "environments:manage",
            "users:invite",
            "tasks:assign",
            "joins:approve",
            "tools:manage_connections",
            "tools:manage_runtime",
            "tools:use",
            "tools:admin",
            "commentary:view",
        ],
        "operator" => vec![
            "agents:create",
            "agents:configure",
            "skills:create",
            "environments:manage",
            "users:invite",
            "tasks:assign",
            "tools:manage_connections",
            "tools:manage_profiles",
            "tools:manage_runtime",
            "tools:use",
            "tools:admin",
            "tools:view_audit",
            "audit:view_agent_actions",
            "commentary:view",
        ],
        _ => vec!["commentary:view"],
    }
}

/// New-agent default grant keys minted at agent join approval
/// (upstream `NEW_STANDARD_AGENT_DEFAULT_GRANT_KEYS`).
const NEW_AGENT_DEFAULT_GRANT_KEYS: [&str; 15] = [
    "agents:read",
    "agents:configure",
    "agents:suggest-changes",
    "skills:create",
    "skills:suggest-changes",
    "tools:manage_connections",
    "tools:manage_profiles",
    "tools:view_audit",
    "audit:view_agent_actions",
    "tools:use",
    "tools:manage_runtime",
    "inbox:manage",
    "tasks:assign",
    "tasks:assign_scope",
    "tasks:manage_active_checkouts",
];

fn human_role_rank(role: &str) -> i64 {
    match role {
        "viewer" => 1,
        "operator" => 2,
        "admin" => 3,
        "owner" => 4,
        _ => 0,
    }
}

/// Upstream `normalizeHumanRole`: `member` -> `operator`,
/// unknown values fall back (default `operator`).
pub(crate) fn normalize_human_role(value: &str) -> String {
    match value {
        "member" => "operator".to_owned(),
        "owner" | "admin" | "operator" | "viewer" => value.to_owned(),
        _ => "operator".to_owned(),
    }
}

fn validation(message: impl Into<String>) -> ApiError {
    ApiError::validation(message)
}

/// Malformed path UUIDs answer 404 (routines/chat precedent).
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn obj(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| validation("request body must be a JSON object"))
}

fn reject_unknown_keys(map: &Map<String, Value>, allowed: &[&str]) -> Result<(), ApiError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(validation(format!("unknown field {key:?}")));
        }
    }
    Ok(())
}

fn required_string(map: &Map<String, Value>, key: &str) -> Result<String, ApiError> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| validation(format!("{key} is required")))
}

fn fmt_ts(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn parse_ts(text: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
}

fn invite_expired(invite: &Value) -> bool {
    match invite.get("expiresAt").and_then(Value::as_str) {
        Some(text) => parse_ts(text).is_some_and(|at| at <= paperclip_domain::now()),
        None => true,
    }
}

/// Computed invite state (upstream `inviteState`).
fn invite_state(invite: &Value) -> &'static str {
    if invite.get("revokedAt").is_some_and(Value::is_string) {
        "revoked"
    } else if invite.get("acceptedAt").is_some_and(Value::is_string) {
        "accepted"
    } else if invite_expired(invite) {
        "expired"
    } else {
        "active"
    }
}

// -- token minting (upstream `access.ts` shapes) -------------------------

/// `pcp_invite_` + base64url(32 random bytes), upstream
/// `createInviteToken` (256-bit, stored only as sha256 hex).
fn create_invite_token() -> Result<String, ApiError> {
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    Ok(format!(
        "pcp_invite_{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
    ))
}

/// `pcp_claim_` + hex(24 random bytes), upstream `createClaimSecret`.
fn create_claim_secret() -> Result<String, ApiError> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("pcp_claim_{hex}"))
}

/// `pcp_board_` + hex(24 random bytes), upstream `createBoardApiToken`.
fn create_board_token() -> Result<String, ApiError> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("pcp_board_{hex}"))
}

pub(crate) fn hash_token(raw: &str) -> String {
    sha256_hex(raw)
}

/// Timing-safe equality for secret hashes (upstream
/// `tokenHashesMatch`: length-gated constant-time compare).
fn token_hashes_match(left: &str, right: &str) -> bool {
    left.len() == right.len() && bool::from(left.as_bytes().ct_eq(right.as_bytes()))
}

// -- per-peer rate limiting for public token routes ----------------------

/// Client IP for limiter buckets: the `ConnectInfo` peer when
/// wired, else `unknown` (chat precedent; forwarded headers
/// are never trusted for this bucket).
pub(crate) struct ClientIp(String);

#[cfg(test)]
impl ClientIp {
    pub(crate) fn of(address: &str) -> Self {
        Self(address.to_owned())
    }
}

impl<S> axum::extract::FromRequestParts<S> for ClientIp
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(ClientIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(peer)| peer.ip().to_string())
                .unwrap_or_else(|| "unknown".to_owned()),
        ))
    }
}

/// Upstream invite limiter: 20 requests / 60 s sliding window
/// per IP (`invite-rate-limit.ts`). Process-global (house
/// precedent); multi-process deploys get per-process budgets.
const TOKEN_RATE_LIMIT_MAX: usize = 20;
const TOKEN_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

fn token_limiter() -> &'static Mutex<std::collections::HashMap<String, VecDeque<Instant>>> {
    static LIMITER: OnceLock<Mutex<std::collections::HashMap<String, VecDeque<Instant>>>> =
        OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn consume_token_limit(
    buckets: &mut std::collections::HashMap<String, VecDeque<Instant>>,
    key: &str,
    now: Instant,
    max: usize,
    window: Duration,
) -> bool {
    let hits = buckets.entry(key.to_owned()).or_default();
    while hits
        .front()
        .is_some_and(|at| now.duration_since(*at) >= window)
    {
        hits.pop_front();
    }
    if hits.len() >= max {
        return false;
    }
    hits.push_back(now);
    true
}

pub(crate) fn rate_limit_token_route(peer: &ClientIp) -> Result<(), ApiError> {
    let allowed = {
        let mut buckets = token_limiter().lock().expect("token limiter mutex");
        consume_token_limit(
            &mut buckets,
            &peer.0,
            Instant::now(),
            TOKEN_RATE_LIMIT_MAX,
            TOKEN_RATE_LIMIT_WINDOW,
        )
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiError::too_many_requests(
            "too many invite token requests",
        ))
    }
}

// -- actor helpers + permission gate -------------------------------------

/// Board user id when the actor carries a real user (session
/// or board key); `None` for LocalImplicit and agents.
fn board_user_id(actor: &Actor) -> Option<Uuid> {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Some(*user_id),
        _ => None,
    }
}

fn is_local_implicit(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        }
    )
}

fn is_instance_admin_actor(actor: &Actor) -> bool {
    is_local_implicit(actor)
        || matches!(
            actor,
            Actor::Board {
                instance_admin: true,
                ..
            }
        )
}

/// Stamp string for `approvedBy`/`grantedBy`-style columns
/// (upstream: user id, `local-board` for implicit board).
fn actor_stamp(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => user_id.to_string(),
        Actor::Board { .. } => "local-board".to_owned(),
        Actor::Agent { agent_id, .. } => agent_id.to_string(),
        Actor::None => "board".to_owned(),
    }
}

/// Principal (type, id) grant rows attach to for this actor.
fn actor_principal(actor: &Actor) -> Option<(&'static str, String)> {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => {
            Some(("user", user_id.to_string()))
        }
        Actor::Agent { agent_id, .. } => Some(("agent", agent_id.to_string())),
        _ => None,
    }
}

/// Normalized human role for a board actor in a company:
/// owner for LocalImplicit / instance-admin, else the active
/// membership role (upstream `resolveActorHumanRole`).
pub(crate) async fn resolve_actor_role(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<Option<String>, ApiError> {
    if is_instance_admin_actor(actor) {
        return Ok(Some("owner".to_owned()));
    }
    let Some(user_id) = board_user_id(actor) else {
        return Ok(None);
    };
    let membership = state
        .store
        .find_membership(company_id, "user", &user_id.to_string())
        .await?;
    match membership {
        Some(row) if row.get("status").and_then(Value::as_str) == Some("active") => {
            match row.get("membershipRole").and_then(Value::as_str) {
                Some(role) => Ok(Some(normalize_human_role(role))),
                None => Ok(None),
            }
        }
        _ => Ok(None),
    }
}

/// Explicit grant rows for the actor principal (empty when the
/// actor has no principal identity).
async fn explicit_grants(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<Vec<Value>, ApiError> {
    let Some((principal_type, principal_id)) = actor_principal(actor) else {
        return Ok(Vec::new());
    };
    state
        .store
        .list_principal_grants(company_id, principal_type, &principal_id)
        .await
        .map_err(ApiError::from)
}

/// Effective null-scope permission keys: role defaults for the
/// actor role, plus explicit rows with a null scope. Actors
/// that bypass the gate (LocalImplicit / instance-admin)
/// effectively hold every key for clamp purposes.
pub(crate) async fn effective_grant_keys(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<HashSet<String>, ApiError> {
    if is_instance_admin_actor(actor) {
        return Ok(PERMISSION_KEYS.iter().map(|k| (*k).to_owned()).collect());
    }
    let mut keys = HashSet::new();
    if let Some(role) = resolve_actor_role(state, actor, company_id).await? {
        // Role defaults apply to human principals only; agents
        // carry no human role (`resolve_actor_role` is None).
        if matches!(actor, Actor::Board { .. }) {
            keys.extend(grants_for_human_role(&role).iter().map(|k| (*k).to_owned()));
        }
    }
    for row in explicit_grants(state, actor, company_id).await? {
        if row.get("scope").is_some_and(Value::is_null)
            && let Some(key) = row.get("permissionKey").and_then(Value::as_str)
        {
            keys.insert(key.to_owned());
        }
    }
    Ok(keys)
}

/// Whether this person holds a permission in the company, by role or by a
/// grant without a scope. For an agent acting for them (TS
/// `access.canUser`).
pub(crate) async fn person_may(
    store: &paperclip_db::Store,
    company_id: Uuid,
    user_id: &str,
    permission_key: &str,
) -> Result<bool, ApiError> {
    let member = store.find_membership(company_id, "user", user_id).await?;
    let Some(member) = member.filter(|row| row["status"] == "active") else {
        return Ok(false);
    };
    if let Some(role) = member["membershipRole"].as_str()
        && grants_for_human_role(&normalize_human_role(role)).contains(&permission_key)
    {
        return Ok(true);
    }
    let grants = store
        .list_principal_grants(company_id, "user", user_id)
        .await?;
    Ok(grants
        .iter()
        .any(|row| row["permissionKey"] == permission_key && row["scope"].is_null()))
}

/// Bounded-core permission gate (contract S2): company access
/// first (404 fence), then LocalImplicit | instance-admin |
/// role-default grants | explicit null-scope grant row. A key
/// held only via a non-null-scope row denies loud.
pub(crate) async fn assert_company_permission(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    permission_key: &str,
) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    if is_instance_admin_actor(actor) {
        return Ok(());
    }
    let mut scoped_only = false;
    if matches!(actor, Actor::Board { .. })
        && let Some(role) = resolve_actor_role(state, actor, company_id).await?
        && grants_for_human_role(&role).contains(&permission_key)
    {
        return Ok(());
    }
    for row in explicit_grants(state, actor, company_id).await? {
        if row.get("permissionKey").and_then(Value::as_str) != Some(permission_key) {
            continue;
        }
        if row.get("scope").is_some_and(Value::is_null) {
            return Ok(());
        }
        scoped_only = true;
    }
    if scoped_only {
        return Err(ApiError::forbidden(
            "permission grant with a scope is not honored by the bounded access core",
        ));
    }
    Err(ApiError::forbidden("Permission denied"))
}

/// Scoped `tasks:assign` decide (W3-23 U3): can `actor` assign
/// work to `target_agent_id` in this company? Mirrors TS
/// `assertCanTestAsAgent` decide half (tool-access.ts:870):
/// instance-admin bypass, human role default (`tasks:assign`
/// in owner/admin grants), then explicit grants — broad
/// `tasks:assign` (null/empty scope allows; structured scope
/// must cover the target) and `tasks:assign_scope` (structured
/// scope required). Scope dimensions honored: assignee agent
/// id lists and subtree roots (reports_to chain, depth ≤ 50);
/// grants constraining project/user/connection/profile/
/// gateway/provider/purpose/operation do not cover an
/// assignee-only request and deny. Agent actors evaluate
/// their own principal grants (responsible-user nuance of TS
/// decide is not ported — recorded divergence).
pub(crate) async fn can_assign_agent(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    target_agent_id: Uuid,
) -> Result<bool, ApiError> {
    if is_instance_admin_actor(actor) {
        return Ok(true);
    }
    if matches!(actor, Actor::Board { .. })
        && let Some(role) = resolve_actor_role(state, actor, company_id).await?
        && grants_for_human_role(&role).contains(&"tasks:assign")
    {
        return Ok(true);
    }
    let grants = explicit_grants(state, actor, company_id).await?;
    let mut hierarchy: Option<std::collections::HashMap<Uuid, Option<Uuid>>> = None;
    for row in &grants {
        let key = row.get("permissionKey").and_then(Value::as_str);
        let require_structured = match key {
            Some("tasks:assign") => false,
            Some("tasks:assign_scope") => true,
            _ => continue,
        };
        let scope = row.get("scope").cloned().unwrap_or(Value::Null);
        if scope_allows_assign_target(
            state,
            company_id,
            &scope,
            target_agent_id,
            require_structured,
            &mut hierarchy,
        )
        .await?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn scope_string_values(scope: &serde_json::Map<String, Value>, keys: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for key in keys {
        match scope.get(*key) {
            Some(Value::String(text)) if !text.is_empty() => out.push(text.clone()),
            Some(Value::Array(items)) => {
                for item in items {
                    if let Some(text) = item.as_str().filter(|t| !t.is_empty()) {
                        out.push(text.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn scope_prefixed_values(scope: &serde_json::Map<String, Value>, prefix: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (key, value) in scope {
        if !key.starts_with(prefix) {
            continue;
        }
        match value {
            Value::String(text) if !text.is_empty() => out.push(text.clone()),
            Value::Array(items) => {
                for item in items {
                    if let Some(text) = item.as_str().filter(|t| !t.is_empty()) {
                        out.push(text.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn agent_in_subtree(
    hierarchy: &std::collections::HashMap<Uuid, Option<Uuid>>,
    root_agent_id: Uuid,
    target_agent_id: Uuid,
) -> bool {
    if root_agent_id == target_agent_id {
        return true;
    }
    let mut cursor = Some(target_agent_id);
    for _ in 0..50 {
        let Some(current_id) = cursor else {
            return false;
        };
        let Some(parent) = hierarchy.get(&current_id) else {
            return false;
        };
        if *parent == Some(root_agent_id) {
            return true;
        }
        cursor = *parent;
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn scope_allows_assign_target(
    state: &AppState,
    company_id: Uuid,
    grant_scope: &Value,
    target_agent_id: Uuid,
    require_structured: bool,
    hierarchy: &mut Option<std::collections::HashMap<Uuid, Option<Uuid>>>,
) -> Result<bool, ApiError> {
    let Some(scope) = grant_scope.as_object() else {
        return Ok(!require_structured);
    };
    if scope.is_empty() {
        return Ok(!require_structured);
    }
    // Dimensions an assignee-only request cannot satisfy.
    const OTHER_DIM_KEYS: [&str; 16] = [
        "projectId",
        "projectIds",
        "userId",
        "userIds",
        "connectionId",
        "connectionIds",
        "profileId",
        "profileIds",
        "gatewayId",
        "gatewayIds",
        "provider",
        "providers",
        "purpose",
        "purposes",
        "operation",
        "operations",
    ];
    for key in OTHER_DIM_KEYS {
        if scope.contains_key(key) {
            return Ok(false);
        }
    }
    for key in scope.keys() {
        if key.starts_with("project:") {
            return Ok(false);
        }
    }
    let target_raw = target_agent_id.to_string();
    let mut agent_ids = scope_string_values(
        scope,
        &[
            "agentId",
            "agentIds",
            "assigneeAgentId",
            "assigneeAgentIds",
            "targetAgentId",
            "targetAgentIds",
        ],
    );
    agent_ids.extend(scope_prefixed_values(scope, "agent:"));
    if !agent_ids.is_empty() && !agent_ids.contains(&target_raw) {
        return Ok(false);
    }
    let mut subtree_roots = scope_string_values(
        scope,
        &[
            "managerAgentId",
            "managerAgentIds",
            "managedSubtreeAgentId",
            "managedSubtreeAgentIds",
            "subtreeAgentId",
            "subtreeAgentIds",
            "subtreeRootAgentId",
            "subtreeRootAgentIds",
        ],
    );
    subtree_roots.extend(scope_prefixed_values(scope, "subtree:"));
    if !subtree_roots.is_empty() {
        if hierarchy.is_none() {
            let agents = state
                .store
                .list_agents(company_id)
                .await
                .map_err(ApiError::from)?;
            *hierarchy = Some(
                agents
                    .into_iter()
                    .map(|agent| (agent.id, agent.reports_to))
                    .collect(),
            );
        }
        let map = hierarchy.as_ref().expect("loaded above");
        let matched = subtree_roots.iter().any(|root| {
            Uuid::parse_str(root)
                .is_ok_and(|root_id| agent_in_subtree(map, root_id, target_agent_id))
        });
        if !matched {
            return Ok(false);
        }
    }
    Ok(true)
}

fn assert_instance_admin(actor: &Actor) -> Result<(), ApiError> {
    if is_instance_admin_actor(actor) {
        return Ok(());
    }
    match actor {
        Actor::None => Err(ApiError::unauthorized("authentication required")),
        _ => Err(ApiError::forbidden(
            "Instance administrator access required",
        )),
    }
}

/// Contract clamp (1/2): a granted human role must rank
/// strictly below the actor's role (LocalImplicit /
/// instance-admin actors resolve to owner).
async fn clamp_role(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    new_role: &str,
) -> Result<(), ApiError> {
    let actor_role = resolve_actor_role(state, actor, company_id).await?;
    let actor_rank = actor_role.as_deref().map(human_role_rank).unwrap_or(0);
    if human_role_rank(new_role) >= actor_rank {
        return Err(ApiError::forbidden(
            "granted role must rank below the actor role",
        ));
    }
    Ok(())
}

/// Contract clamp (2/2): member grant writes may only grant
/// null-scope keys the actor effectively holds. Invalid keys
/// are a 422; scoped or unheld keys deny loud (403).
async fn clamp_grants(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    grants: &[(String, Option<Value>)],
) -> Result<(), ApiError> {
    for (key, scope) in grants {
        if !PERMISSION_KEYS.contains(&key.as_str()) {
            return Err(validation(format!("unknown permission key {key:?}")));
        }
        if scope.as_ref().is_some_and(|s| !s.is_null()) {
            return Err(ApiError::forbidden(
                "scoped grants are denied loud in the bounded access core",
            ));
        }
    }
    if grants.is_empty() {
        return Ok(());
    }
    let held = effective_grant_keys(state, actor, company_id).await?;
    for (key, _) in grants {
        if !held.contains(key) {
            return Err(ApiError::forbidden(
                "granted permissions exceed the actor's own permissions",
            ));
        }
    }
    Ok(())
}

/// Parse a grants array (`[{permissionKey, scope?}]`) into
/// store rows. Unknown keys / non-object scopes are 422 here;
/// scope nullability is the caller's clamp decision.
fn parse_grants(value: &Value) -> Result<Vec<(String, Option<Value>)>, ApiError> {
    let items = value
        .as_array()
        .ok_or_else(|| validation("grants must be an array"))?;
    let mut grants = Vec::with_capacity(items.len());
    for item in items {
        let map = item
            .as_object()
            .ok_or_else(|| validation("grants entries must be objects"))?;
        reject_unknown_keys(map, &["permissionKey", "scope"])?;
        let key = required_string(map, "permissionKey")?;
        if !PERMISSION_KEYS.contains(&key.as_str()) {
            return Err(validation(format!("unknown permission key {key:?}")));
        }
        let scope = match map.get("scope") {
            None | Some(Value::Null) => None,
            Some(other @ Value::Object(_)) => Some(other.clone()),
            Some(_) => return Err(validation("grant scope must be an object or null")),
        };
        grants.push((key, scope));
    }
    Ok(grants)
}

/// Grants read from an invite `defaultsPayload` section
/// (upstream `grantsFromDefaults`: valid keys only, scope kept
/// when a plain object). Bounded core drops non-null-scope
/// rows it cannot honor (recorded in the module header).
fn grants_from_defaults(defaults: Option<&Value>, section: &str) -> Vec<(String, Option<Value>)> {
    let Some(scoped) = defaults.and_then(|d| d.get(section)) else {
        return Vec::new();
    };
    let Some(items) = scoped.get("grants").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut grants = Vec::new();
    for item in items {
        let Some(key) = item.get("permissionKey").and_then(Value::as_str) else {
            continue;
        };
        if !PERMISSION_KEYS.contains(&key) {
            continue;
        }
        let scope = match item.get("scope") {
            Some(other @ Value::Object(_)) => Some(other.clone()),
            _ => None,
        };
        if scope.is_some() {
            continue;
        }
        if !grants
            .iter()
            .any(|(k, _): &(String, Option<Value>)| k == key)
        {
            grants.push((key.to_owned(), None));
        }
    }
    grants
}

/// Human join grants (upstream `humanJoinGrantsFromDefaults`):
/// defaults grants, else role defaults; `commentary:view` is
/// always ensured.
fn human_join_grants(defaults: Option<&Value>, role: &str) -> Vec<(String, Option<Value>)> {
    let mut grants = grants_from_defaults(defaults, "human");
    if grants.is_empty() {
        grants = grants_for_human_role(role)
            .into_iter()
            .map(|k| (k.to_owned(), None))
            .collect();
    }
    if !grants.iter().any(|(k, _)| k == "commentary:view") {
        grants.push(("commentary:view".to_owned(), None));
    }
    grants
}

/// Agent join grants (upstream `agentJoinGrantsFromDefaults`):
/// defaults grants plus missing new-agent defaults, whose two
/// upstream scopes are minted verbatim.
fn agent_join_grants(defaults: Option<&Value>, agent_id: Uuid) -> Vec<(String, Option<Value>)> {
    let mut grants = grants_from_defaults(defaults, "agent");
    for key in NEW_AGENT_DEFAULT_GRANT_KEYS {
        if grants.iter().any(|(k, _)| k == key) {
            continue;
        }
        let scope = match key {
            "tasks:assign_scope" => Some(json!({ "subtreeRootAgentId": agent_id.to_string() })),
            "inbox:manage" => Some(json!({ "responsibleUserOnly": true })),
            _ => None,
        };
        grants.push((key.to_owned(), scope));
    }
    grants
}

/// Human role carried by an invite's defaults payload
/// (upstream `resolveHumanInviteRole`; agent-only invites
/// have no human role). Reads the store projection value.
fn invite_human_role(invite: &Value) -> Option<String> {
    if invite.get("allowedJoinTypes").and_then(Value::as_str) == Some("agent") {
        return None;
    }
    let role = invite
        .get("defaultsPayload")
        .and_then(|d| d.get("human"))
        .and_then(|h| h.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("operator");
    Some(normalize_human_role(role))
}

fn invite_message(invite: &Value) -> Option<String> {
    invite
        .get("defaultsPayload")
        .and_then(|d| d.get("agentMessage"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

// -- projections (explicit fields; token material never spread) ----------

/// Invite row projection for list/revoke responses: every
/// stored field except hash material, plus computed state.
fn invite_json(invite: &Value) -> Value {
    json!({
        "id": invite.get("id").cloned().unwrap_or(Value::Null),
        "companyId": invite.get("companyId").cloned().unwrap_or(Value::Null),
        "inviteType": invite.get("inviteType").cloned().unwrap_or(Value::Null),
        "allowedJoinTypes": invite.get("allowedJoinTypes").cloned().unwrap_or(Value::Null),
        "defaultsPayload": invite.get("defaultsPayload").cloned().unwrap_or(Value::Null),
        "expiresAt": invite.get("expiresAt").cloned().unwrap_or(Value::Null),
        "invitedByUserId": invite.get("invitedByUserId").cloned().unwrap_or(Value::Null),
        "revokedAt": invite.get("revokedAt").cloned().unwrap_or(Value::Null),
        "acceptedAt": invite.get("acceptedAt").cloned().unwrap_or(Value::Null),
        "createdAt": invite.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": invite.get("updatedAt").cloned().unwrap_or(Value::Null),
        "state": invite_state(invite),
        "humanRole": invite_human_role(invite),
        "inviteMessage": invite_message(invite),
    })
}

/// Join-request projection (upstream `toJoinRequestResponse`):
/// every field except `claimSecretHash`, named explicitly.
fn join_request_json(row: &Value) -> Value {
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "inviteId": row.get("inviteId").cloned().unwrap_or(Value::Null),
        "companyId": row.get("companyId").cloned().unwrap_or(Value::Null),
        "requestType": row.get("requestType").cloned().unwrap_or(Value::Null),
        "status": row.get("status").cloned().unwrap_or(Value::Null),
        "requestIp": row.get("requestIp").cloned().unwrap_or(Value::Null),
        "requestingUserId": row.get("requestingUserId").cloned().unwrap_or(Value::Null),
        "requestEmailSnapshot": row.get("requestEmailSnapshot").cloned().unwrap_or(Value::Null),
        "agentName": row.get("agentName").cloned().unwrap_or(Value::Null),
        "adapterType": row.get("adapterType").cloned().unwrap_or(Value::Null),
        "capabilities": row.get("capabilities").cloned().unwrap_or(Value::Null),
        "agentDefaultsPayload": crate::services::agent_config::masked(&row["agentDefaultsPayload"]),
        "claimSecretExpiresAt": row.get("claimSecretExpiresAt").cloned().unwrap_or(Value::Null),
        "claimSecretConsumedAt": row.get("claimSecretConsumedAt").cloned().unwrap_or(Value::Null),
        "createdAgentId": row.get("createdAgentId").cloned().unwrap_or(Value::Null),
        "approvedByUserId": row.get("approvedByUserId").cloned().unwrap_or(Value::Null),
        "approvedAt": row.get("approvedAt").cloned().unwrap_or(Value::Null),
        "rejectedByUserId": row.get("rejectedByUserId").cloned().unwrap_or(Value::Null),
        "rejectedAt": row.get("rejectedAt").cloned().unwrap_or(Value::Null),
        "createdAt": row.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": row.get("updatedAt").cloned().unwrap_or(Value::Null),
    })
}

fn user_profile(user: &User) -> Value {
    json!({
        "id": user.id.to_string(),
        "email": user.email,
        "name": user.name,
        "image": user.image,
    })
}

/// Enriched member projection (upstream member records):
/// membership fields, normalized role, nested user (or null),
/// grant rows, and (list responses only) the removal verdict.
async fn member_json(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &Value,
    operation: &str,
    actor_role: Option<&str>,
    include_removal: bool,
) -> Result<Value, ApiError> {
    let principal_type = row
        .get("principalType")
        .and_then(Value::as_str)
        .unwrap_or("user")
        .to_owned();
    let principal_id = row
        .get("principalId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let role_text = row.get("membershipRole").and_then(Value::as_str);
    let grants: Vec<Value> = if principal_id.is_empty() {
        Vec::new()
    } else {
        state
            .store
            .list_principal_grants(company_id, &principal_type, &principal_id)
            .await?
    };
    let user = if principal_type == "user" {
        match Uuid::parse_str(&principal_id) {
            Ok(uid) => match state.store.get_user(uid).await {
                Ok(user) => Some(user_profile(&user)),
                Err(paperclip_db::StoreError::NotFound(_)) => None,
                Err(err) => return Err(ApiError::from(err)),
            },
            Err(_) => None,
        }
    } else {
        None
    };
    let mut out = json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "companyId": row.get("companyId").cloned().unwrap_or(Value::Null),
        "principalType": principal_type,
        "principalId": principal_id,
        "status": row.get("status").cloned().unwrap_or(Value::Null),
        "membershipRole": role_text.map(normalize_human_role),
        "user": user.unwrap_or(Value::Null),
        "agentName": row.get("agentName").cloned().unwrap_or(Value::Null),
        "grants": grants,
        "createdAt": row.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": row.get("updatedAt").cloned().unwrap_or(Value::Null),
    });
    if include_removal {
        let reason = protected_member_reason(state, actor, row, operation, actor_role).await?;
        out["removal"] = json!({
            "canArchive": reason.is_none(),
            "reason": reason,
        });
    }
    Ok(out)
}

/// Port of upstream `getProtectedMemberReason`: the first
/// matching protection reason, or `None` when manageable.
async fn protected_member_reason(
    state: &AppState,
    actor: &Actor,
    member: &Value,
    operation: &str,
    actor_role: Option<&str>,
) -> Result<Option<String>, ApiError> {
    let principal_type = member
        .get("principalType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if principal_type != "user" {
        return Ok(Some(
            "Only human company members can be removed.".to_owned(),
        ));
    }
    if !matches!(actor, Actor::Board { .. }) {
        return Ok(Some(
            "Board access is required to remove members.".to_owned(),
        ));
    }
    let principal_id = member
        .get("principalId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if let Some(actor_user) = board_user_id(actor)
        && principal_id == actor_user.to_string()
    {
        return Ok(Some("You cannot remove yourself.".to_owned()));
    }
    if let Ok(uid) = Uuid::parse_str(principal_id)
        && let Ok(user) = state.store.get_user(uid).await
        && user.is_instance_admin
    {
        return Ok(Some(
            "Instance admins cannot be removed from company access.".to_owned(),
        ));
    }
    let target_role = member
        .get("membershipRole")
        .and_then(Value::as_str)
        .map(normalize_human_role)
        .unwrap_or_else(|| "operator".to_owned());
    if operation == "archive" {
        if target_role == "owner" {
            return Ok(Some(
                "Board owners cannot be removed from company access.".to_owned(),
            ));
        }
        if target_role == "admin" {
            return Ok(Some(
                "Company admins cannot be removed from company access.".to_owned(),
            ));
        }
    }
    let Some(role) = actor_role else {
        return Ok(Some(
            "Only active company members can remove users.".to_owned(),
        ));
    };
    if human_role_rank(&target_role) >= human_role_rank(role) {
        return Ok(Some(
            "You can only remove users below your company role.".to_owned(),
        ));
    }
    Ok(None)
}

async fn assert_can_manage_member(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    member: &Value,
    operation: &str,
) -> Result<(), ApiError> {
    let actor_role = resolve_actor_role(state, actor, company_id).await?;
    match protected_member_reason(state, actor, member, operation, actor_role.as_deref()).await? {
        Some(reason) => Err(ApiError::forbidden(reason)),
        None => Ok(()),
    }
}

async fn log_activity_best_effort(
    state: &AppState,
    company_id: Uuid,
    actor: &Actor,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    details: Value,
) {
    let (actor_type, actor_id) = match actor {
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => ("user", user_id.to_string()),
        Actor::Board { .. } => ("user", "board".to_owned()),
        Actor::None => ("user", "board".to_owned()),
    };
    let _ = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            entity_type,
            entity_id,
            None,
            actor.run_id(),
            &details,
        )
        .await;
}

// -- invites ---------------------------------------------------------------

/// Upstream `mergeInviteDefaults`: client payload base, human
/// role + role-default grants overwritten in, trimmed agent
/// message set. Null when the merged object is empty.
fn merge_invite_defaults(
    base: Option<&Value>,
    agent_message: Option<&str>,
    human_role: Option<&str>,
) -> Option<Value> {
    let mut merged: Map<String, Value> = match base {
        Some(Value::Object(map)) => map.clone(),
        _ => Map::new(),
    };
    if let Some(role) = human_role {
        let mut human: Map<String, Value> = match merged.get("human") {
            Some(Value::Object(map)) => map.clone(),
            _ => Map::new(),
        };
        human.insert("role".to_owned(), Value::String(role.to_owned()));
        human.insert(
            "grants".to_owned(),
            Value::Array(
                grants_for_human_role(role)
                    .into_iter()
                    .map(|key| json!({ "permissionKey": key, "scope": null }))
                    .collect(),
            ),
        );
        merged.insert("human".to_owned(), Value::Object(human));
    }
    if let Some(message) = agent_message {
        merged.insert("agentMessage".to_owned(), Value::String(message.to_owned()));
    }
    if merged.is_empty() {
        None
    } else {
        Some(Value::Object(merged))
    }
}

/// Shared invite creation (upstream `createCompanyInviteForCompany`):
/// delegation assert (role powers the creator must hold), the
/// contract role clamp, collision-retried token insert, and
/// the 201 body with the plaintext token exactly once.
#[allow(clippy::too_many_arguments)]
async fn create_company_invite(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    allowed_join_types: &str,
    human_role: Option<&str>,
    defaults_payload: Option<&Value>,
    agent_message: Option<&str>,
    activity_action: &str,
) -> Result<Value, ApiError> {
    let normalized_message = agent_message
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let effective_role: Option<&str> = if allowed_join_types == "agent" {
        None
    } else {
        Some(human_role.unwrap_or("operator"))
    };
    if let Some(role) = effective_role {
        // Upstream delegation assert: powers the role carries
        // must be powers the creator holds.
        for key in ["joins:approve", "users:manage_permissions"] {
            if grants_for_human_role(role).contains(&key) {
                assert_company_permission(state, actor, company_id, key).await?;
            }
        }
        // Contract clamp (hardening over upstream).
        clamp_role(state, actor, company_id, role).await?;
    }
    // Agent defaults survive the merge verbatim (only the human
    // section is overwritten), so client-supplied agent grants
    // are clamped to keys the creator effectively holds here.
    // Scoped or unheld keys deny loud, mirroring member writes.
    if let Some(agent_grants) = defaults_payload
        .and_then(|payload| payload.get("agent"))
        .and_then(|agent| agent.get("grants"))
    {
        let parsed = parse_grants(agent_grants)?;
        clamp_grants(state, actor, company_id, &parsed).await?;
    }
    let merged = merge_invite_defaults(
        defaults_payload,
        normalized_message.as_deref(),
        effective_role,
    );
    let expires_at = paperclip_domain::now() + Duration::from_secs(72 * 60 * 60);
    let invited_by = board_user_id(actor).map(|id| id.to_string());
    let mut created: Option<Value> = None;
    let mut token: Option<String> = None;
    for _attempt in 0..5 {
        let candidate = create_invite_token()?;
        let hash = hash_token(&candidate);
        match state
            .store
            .create_invite(
                Some(company_id),
                "company_join",
                &hash,
                allowed_join_types,
                merged.as_ref(),
                expires_at,
                invited_by.as_deref(),
            )
            .await
        {
            Ok(row) => {
                created = Some(row);
                token = Some(candidate);
                break;
            }
            Err(paperclip_db::StoreError::Conflict(_)) => continue,
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let (Some(created), Some(token)) = (created, token) else {
        return Err(ApiError::conflict(
            "Failed to generate a unique invite token. Please retry.",
        ));
    };
    let invite_id = created
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    log_activity_best_effort(
        state,
        company_id,
        actor,
        activity_action,
        "invite",
        &invite_id,
        json!({
            "inviteType": "company_join",
            "allowedJoinTypes": allowed_join_types,
            "expiresAt": fmt_ts(expires_at),
            "humanRole": effective_role,
            "hasAgentMessage": normalized_message.is_some(),
        }),
    )
    .await;
    let company_name = state
        .store
        .get_company(company_id)
        .await
        .map(|c| c.name)
        .unwrap_or_default();
    let invite_path = format!("/invite/{token}");
    Ok(json!({
        "id": created.get("id").cloned().unwrap_or(Value::Null),
        "companyId": created.get("companyId").cloned().unwrap_or(Value::Null),
        "companyName": company_name,
        "inviteType": created.get("inviteType").cloned().unwrap_or(Value::Null),
        "allowedJoinTypes": created.get("allowedJoinTypes").cloned().unwrap_or(Value::Null),
        "defaultsPayload": created.get("defaultsPayload").cloned().unwrap_or(Value::Null),
        "expiresAt": created.get("expiresAt").cloned().unwrap_or(Value::Null),
        "invitedByUserId": created.get("invitedByUserId").cloned().unwrap_or(Value::Null),
        "createdAt": created.get("createdAt").cloned().unwrap_or(Value::Null),
        "updatedAt": created.get("updatedAt").cloned().unwrap_or(Value::Null),
        "humanRole": effective_role,
        "inviteMessage": created.get("defaultsPayload").and_then(|d| d.get("agentMessage")).cloned().unwrap_or(Value::Null),
        "token": token,
        "invitePath": invite_path,
        "onboardingPath": format!("/api/invites/{token}/onboarding"),
        "onboardingTextPath": format!("/api/invites/{token}/onboarding.txt"),
    }))
}

async fn create_invite(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:invite").await?;
    let map = obj(&body)?;
    reject_unknown_keys(
        map,
        &[
            "allowedJoinTypes",
            "humanRole",
            "defaultsPayload",
            "agentMessage",
        ],
    )?;
    let allowed_join_types = match map.get("allowedJoinTypes") {
        None | Some(Value::Null) => "both",
        Some(Value::String(text)) if ["human", "agent", "both"].contains(&text.as_str()) => {
            // Leak-free: match arms hold &'static alternatives.
            if text == "human" {
                "human"
            } else if text == "agent" {
                "agent"
            } else {
                "both"
            }
        }
        Some(_) => {
            return Err(validation(
                "allowedJoinTypes must be one of human, agent, both",
            ));
        }
    };
    let human_role: Option<String> = match map.get("humanRole") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(normalize_human_role(text)),
        Some(_) => return Err(validation("humanRole must be a string or null")),
    };
    let defaults_payload = match map.get("defaultsPayload") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v),
        Some(_) => return Err(validation("defaultsPayload must be an object or null")),
    };
    let agent_message = match map.get("agentMessage") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        Some(_) => {
            return Err(validation(
                "agentMessage must be a string of at most 4000 characters",
            ));
        }
    };
    let created = create_company_invite(
        &state,
        &actor,
        company_id,
        allowed_join_types,
        human_role.as_deref(),
        defaults_payload,
        agent_message.as_deref(),
        "invite.created",
    )
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

#[derive(serde::Deserialize)]
struct ListInvitesQuery {
    state: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list_invites(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<ListInvitesQuery>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:invite").await?;
    // Upstream query enum `active` maps to the store's `pending`.
    let state_filter: Option<&str> = match query.state.as_deref() {
        None => None,
        Some("active") => Some("pending"),
        Some("pending") | Some("accepted") | Some("revoked") | Some("expired") => {
            // Map user input to the static store atoms.
            match query.state.as_deref() {
                Some("pending") => Some("pending"),
                Some("accepted") => Some("accepted"),
                Some("revoked") => Some("revoked"),
                _ => Some("expired"),
            }
        }
        Some(other) => {
            return Err(validation(format!(
                "invalid invite state {other:?}; expected active, accepted, revoked or expired"
            )));
        }
    };
    let limit = query.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(validation("limit must be between 1 and 100"));
    }
    let offset = query.offset.unwrap_or(0);
    if offset < 0 {
        return Err(validation("offset must not be negative"));
    }
    let rows = state
        .store
        .list_company_invites(company_id, state_filter, limit, offset)
        .await?;
    Ok(Json(Value::Array(rows.iter().map(invite_json).collect())))
}

async fn revoke_invite(
    State(state): State<AppState>,
    actor: Actor,
    Path(invite_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let id = path_uuid(&invite_id)?;
    let invite = state
        .store
        .get_invite_by_id(id)
        .await?
        .ok_or_else(ApiError::resource_not_found)?;
    let company_id_text = invite.get("companyId").cloned().unwrap_or(Value::Null);
    let company_id = company_id_text
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok());
    if invite.get("inviteType").and_then(Value::as_str) == Some("bootstrap_ceo") {
        assert_instance_admin(&actor).map_err(|err| match err {
            ApiError::Forbidden(_) => ApiError::resource_not_found(),
            other => other,
        })?;
    } else {
        let Some(company_id) = company_id else {
            return Err(ApiError::conflict("Invite is missing company scope"));
        };
        assert_company_permission(&state, &actor, company_id, "users:invite").await?;
    }
    // Store: accepted -> Conflict, already revoked -> row, live -> stamped.
    let revoked = state
        .store
        .revoke_invite(id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::Conflict(_) => ApiError::conflict("Invite already consumed"),
            other => ApiError::from(other),
        })?;
    if let Some(company_id) = company_id {
        log_activity_best_effort(
            &state,
            company_id,
            &actor,
            "invite.revoked",
            "invite",
            &id.to_string(),
            json!({}),
        )
        .await;
    }
    Ok(Json(invite_json(&revoked)))
}

/// The invite of a token that can still be used.
async fn live_invite(state: &AppState, token: &str) -> Result<Value, ApiError> {
    let missing = || ApiError::not_found("Invite not found");
    if token.is_empty() {
        return Err(missing());
    }
    let invite = state
        .store
        .get_invite_by_token_hash(&hash_token(token))
        .await?
        .ok_or_else(missing)?;
    if invite.get("revokedAt").is_some_and(Value::is_string)
        || invite.get("acceptedAt").is_some_and(Value::is_string)
        || invite_expired(&invite)
    {
        return Err(missing());
    }
    Ok(invite)
}

fn invite_company(invite: &Value) -> Option<Uuid> {
    let company = invite.get("companyId").and_then(Value::as_str)?;
    Uuid::parse_str(company).ok()
}

/// The logo of the company, for who has the token of an invite to it.
async fn get_invite_logo(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    rate_limit_token_route(&peer)?;
    let invite = live_invite(&state, token.trim()).await?;
    let company = invite_company(&invite);
    let company = company.ok_or_else(|| ApiError::not_found("Invite logo not found"))?;
    crate::routes_assets::logo_for_invite(&state, company).await
}

/// Public token lookup (no actor required; INT exempts the
/// path). Expired/revoked/consumed tokens answer 404.
async fn get_invite_by_token(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<Json<Value>, ApiError> {
    rate_limit_token_route(&peer)?;
    let token = token.trim();
    let invite = live_invite(&state, token).await?;
    let logo = match invite_company(&invite) {
        Some(company) => state.store.company_logo(company).await?,
        None => None,
    };
    let company_name = match invite
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
    {
        Some(cid) => state
            .store
            .get_company(cid)
            .await
            .map(|c| c.name)
            .unwrap_or_default(),
        None => String::new(),
    };
    let inviter_name = match invite
        .get("invitedByUserId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
    {
        Some(uid) => state.store.get_user(uid).await.ok().map(|u| u.name),
        None => None,
    };
    Ok(Json(json!({
        "id": invite.get("id").cloned().unwrap_or(Value::Null),
        "companyId": invite.get("companyId").cloned().unwrap_or(Value::Null),
        "companyName": company_name,
        "companyLogoUrl": logo.map(|_| format!("/api/invites/{token}/logo")),
        "inviteType": invite.get("inviteType").cloned().unwrap_or(Value::Null),
        "allowedJoinTypes": invite.get("allowedJoinTypes").cloned().unwrap_or(Value::Null),
        "humanRole": invite_human_role(&invite),
        "expiresAt": invite.get("expiresAt").cloned().unwrap_or(Value::Null),
        "invitePath": format!("/invite/{token}"),
        "onboardingPath": format!("/api/invites/{token}/onboarding"),
        "onboardingTextPath": format!("/api/invites/{token}/onboarding.txt"),
        "skillIndexPath": format!("/api/invites/{token}/skills/index"),
        "inviteMessage": invite_message(&invite),
        "invitedByUserName": inviter_name,
        "joinRequestStatus": Value::Null,
        "joinRequestType": Value::Null,
    })))
}

/// OpenClaw invite prompt: CEO agents or board users with
/// `users:invite` (upstream `assertCanGenerateOpenClawInvitePrompt`).
/// Shares the invite-create path with agent-only joins.
async fn create_openclaw_invite_prompt(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company_id = path_uuid(&cid)?;
    actor.require_company(company_id)?;
    match &actor {
        Actor::Agent { agent_id, .. } => {
            let agent = state.store.get_agent(*agent_id).await?;
            if agent.role != AgentRole::Ceo {
                return Err(ApiError::forbidden(
                    "Only CEO agents can generate OpenClaw invite prompts",
                ));
            }
        }
        Actor::Board { .. } => {
            assert_company_permission(&state, &actor, company_id, "users:invite").await?;
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    let map = obj(&body)?;
    reject_unknown_keys(map, &["agentMessage"])?;
    let agent_message = match map.get("agentMessage") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        Some(_) => {
            return Err(validation(
                "agentMessage must be a string of at most 4000 characters",
            ));
        }
    };
    let created = create_company_invite(
        &state,
        &actor,
        company_id,
        "agent",
        None,
        None,
        agent_message.as_deref(),
        "invite.openclaw_prompt_created",
    )
    .await?;
    Ok((StatusCode::CREATED, Json(created)))
}

/// Browser first-admin claim (upstream `POST /bootstrap/claim`):
/// session board actors only; the count-guard CAS in
/// `claim_first_admin` serializes competing claims.
async fn bootstrap_claim(
    State(state): State<AppState>,
    actor: Actor,
) -> Result<Json<Value>, ApiError> {
    let user_id = match &actor {
        Actor::Board {
            source: BoardSource::Session,
            user_id,
            ..
        } if *user_id != Uuid::nil() => *user_id,
        Actor::None => {
            return Err(ApiError::unauthorized(
                "Sign in from a browser session before claiming first admin",
            ));
        }
        Actor::Board { .. } | Actor::Agent { .. } => {
            return Err(ApiError::unauthorized(
                "Sign in from a browser session before claiming first admin",
            ));
        }
    };
    let claimed = state.store.claim_first_admin(user_id).await?;
    if !claimed {
        return Err(ApiError::conflict(
            "Someone else has already claimed this instance",
        ));
    }
    Ok(Json(
        json!({ "claimed": true, "userId": user_id.to_string() }),
    ))
}

// -- invite accept + join requests -----------------------------------------

/// Find the (unique) join request for an invite via the
/// company list op (no by-invite reader in the store pin).
async fn join_request_for_invite(
    state: &AppState,
    company_id: Uuid,
    invite_id: Uuid,
) -> Result<Option<Value>, ApiError> {
    let rows = state
        .store
        .list_join_requests(company_id, None, None, 10_000, 0)
        .await?;
    Ok(rows
        .into_iter()
        .find(|row| row.get("inviteId").and_then(Value::as_str) == Some(&invite_id.to_string())))
}

/// Approve-from-invite for humans (upstream
/// `approveHumanJoinRequestFromInvite`): ensure membership,
/// replace grants with invite-derived grants, CAS the join
/// row to approved. Returns the reloaded join projection.
async fn approve_human_join_from_invite(
    state: &AppState,
    invite: &Value,
    join: &Value,
    company_id: Uuid,
) -> Result<Value, ApiError> {
    let requesting_user_id = join
        .get("requestingUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::conflict("Join request missing user identity"))?
        .to_owned();
    let role = invite_human_role(invite).unwrap_or_else(|| "operator".to_owned());
    state
        .store
        .ensure_membership(company_id, "user", &requesting_user_id, Some(&role))
        .await?;
    let grants = human_join_grants(invite.get("defaultsPayload"), &role);
    let granted_by = invite
        .get("invitedByUserId")
        .and_then(Value::as_str)
        .map(str::to_owned);
    state
        .store
        .set_principal_grants(
            company_id,
            "user",
            &requesting_user_id,
            &grants,
            granted_by.as_deref(),
        )
        .await?;
    let join_id = path_uuid(join.get("id").and_then(Value::as_str).unwrap_or_default())?;
    let approved_by = invite
        .get("invitedByUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| "local-board".to_owned());
    let won = state
        .store
        .update_join_request_status_cas(
            join_id,
            "pending_approval",
            "approved",
            Some(&approved_by),
            None,
            None,
            None,
        )
        .await?;
    let current = state
        .store
        .get_join_request(join_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Join request not found"))?;
    if !won && current.get("status").and_then(Value::as_str) != Some("approved") {
        return Err(ApiError::conflict("Join request is not pending"));
    }
    Ok(current)
}

/// Public invite accept (no actor gate at extraction; the
/// handler enforces board-session for humans). Single-consume
/// CAS on the invite; human accepts auto-approve the join,
/// agent accepts land pending for board approval.
async fn accept_invite(
    State(state): State<AppState>,
    actor: Actor,
    peer: ClientIp,
    Path(token): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    rate_limit_token_route(&peer)?;
    let map = obj(&body)?;
    reject_unknown_keys(
        map,
        &[
            "requestType",
            "agentName",
            "adapterType",
            "capabilities",
            "agentDefaultsPayload",
        ],
    )?;
    let request_type = required_string(map, "requestType")?;
    if !["human", "agent"].contains(&request_type.as_str()) {
        return Err(validation("requestType must be one of human, agent"));
    }
    if request_type == "human" && actor.browser_user_id().is_none() && !is_local_implicit(&actor) {
        return Err(ApiError::unauthorized(
            "Human invite acceptance requires a browser session",
        ));
    }
    let token = token.trim();
    if token.is_empty() {
        return Err(ApiError::not_found("Invite not found"));
    }
    let invite = state
        .store
        .get_invite_by_token_hash(&hash_token(token))
        .await?;
    let Some(invite) = invite else {
        return Err(ApiError::not_found("Invite not found"));
    };
    if invite.get("revokedAt").is_some_and(Value::is_string) || invite_expired(&invite) {
        return Err(ApiError::not_found("Invite not found"));
    }
    let invite_id = path_uuid(invite.get("id").and_then(Value::as_str).unwrap_or_default())?;
    let already_accepted = invite.get("acceptedAt").is_some_and(Value::is_string);

    // Bootstrap CEO invites: board session + first-admin CAS.
    if invite.get("inviteType").and_then(Value::as_str) == Some("bootstrap_ceo") {
        if already_accepted {
            return Err(ApiError::not_found("Invite not found"));
        }
        if request_type != "human" {
            return Err(validation("Bootstrap invite requires human request type"));
        }
        let Some(user_id) = actor.browser_user_id() else {
            if is_local_implicit(&actor) {
                return Err(ApiError::conflict(
                    "Someone else has already claimed this instance",
                ));
            }
            return Err(ApiError::unauthorized(
                "Authenticated user required for bootstrap acceptance",
            ));
        };
        if !state.store.claim_first_admin(user_id).await? {
            return Err(ApiError::conflict(
                "Someone else has already claimed this instance",
            ));
        }
        if !state.store.accept_invite_cas(invite_id).await? {
            return Err(ApiError::conflict(
                "Bootstrap invite is no longer available",
            ));
        }
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({
                "inviteId": invite_id.to_string(),
                "inviteType": "bootstrap_ceo",
                "bootstrapAccepted": true,
                "userId": user_id.to_string(),
            })),
        ));
    }

    let company_id = invite
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::conflict("Invite is missing company scope"))?;
    let allowed = invite
        .get("allowedJoinTypes")
        .and_then(Value::as_str)
        .unwrap_or("both")
        .to_owned();
    if allowed != "both" && allowed != request_type {
        return Err(validation(format!(
            "Invite does not allow {request_type} joins"
        )));
    }

    if request_type == "human" {
        let stamp = actor
            .browser_user_id()
            .map_or_else(|| "local-board".to_owned(), |id| id.to_string());
        // Replay precedes the already-member conflict: Rust
        // actors resolve memberships fresh per request, so the
        // upstream order would kill its own replay path after
        // the first accept ensured the membership.
        if already_accepted {
            // Idempotent replay for the same human accepter.
            if let Some(existing) = join_request_for_invite(&state, company_id, invite_id).await?
                && existing.get("requestType").and_then(Value::as_str) == Some("human")
                && existing.get("requestingUserId").and_then(Value::as_str) == Some(stamp.as_str())
            {
                return Ok((StatusCode::ACCEPTED, Json(join_request_json(&existing))));
            }
            return Err(ApiError::not_found("Invite not found"));
        }
        if state
            .store
            .find_membership(company_id, "user", &stamp)
            .await?
            .is_some_and(|row| row.get("status").and_then(Value::as_str) == Some("active"))
        {
            return Err(ApiError::conflict("You already belong to this company"));
        }
        if !state.store.accept_invite_cas(invite_id).await? {
            return Err(ApiError::not_found("Invite not found"));
        }
        let email_snapshot = match board_user_id(&actor) {
            Some(uid) => state.store.get_user(uid).await.ok().map(|u| u.email),
            None => Some("local@paperclip.local".to_owned()),
        };
        let join = match state
            .store
            .create_join_request(
                invite_id,
                company_id,
                "human",
                &peer.0,
                Some(&stamp),
                email_snapshot.as_deref(),
                None,
                None,
                None,
                None,
            )
            .await
        {
            Ok(row) => row,
            Err(paperclip_db::StoreError::Conflict(_)) => {
                // Reuse the accepter's existing pending human join.
                let rows = state
                    .store
                    .list_join_requests(
                        company_id,
                        Some("pending_approval"),
                        Some("human"),
                        10_000,
                        0,
                    )
                    .await?;
                let Some(existing) = rows.into_iter().find(|row| {
                    row.get("requestingUserId").and_then(Value::as_str) == Some(stamp.as_str())
                }) else {
                    return Err(ApiError::conflict(
                        "Join request conflicts with an existing request",
                    ));
                };
                existing
            }
            Err(err) => return Err(ApiError::from(err)),
        };
        let approved = approve_human_join_from_invite(&state, &invite, &join, company_id).await?;
        log_activity_best_effort(
            &state,
            company_id,
            &actor,
            "join.requested",
            "join_request",
            approved
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            json!({ "requestType": "human", "inviteId": invite_id.to_string() }),
        )
        .await;
        return Ok((StatusCode::ACCEPTED, Json(join_request_json(&approved))));
    }

    // Agent accept.
    let agent_name = match map.get("agentName") {
        Some(Value::String(text)) if !text.trim().is_empty() && text.chars().count() <= 120 => {
            text.trim().to_owned()
        }
        _ => {
            return Err(validation("agentName is required for agent join requests"));
        }
    };
    if already_accepted {
        if let Some(existing) = join_request_for_invite(&state, company_id, invite_id).await?
            && existing.get("requestType").and_then(Value::as_str) == Some("agent")
        {
            return Ok((StatusCode::ACCEPTED, Json(join_request_json(&existing))));
        }
        return Err(ApiError::not_found("Invite not found"));
    }
    let adapter_type = match map.get("adapterType") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() && text.chars().count() <= 120 => {
            Some(text.clone())
        }
        Some(_) => return Err(validation("adapterType must be a string")),
    };
    let capabilities = match map.get("capabilities") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        Some(_) => return Err(validation("capabilities must be a string")),
    };
    let agent_defaults = match map.get("agentDefaultsPayload") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(_)) => Some(v.clone()),
        Some(_) => return Err(validation("agentDefaultsPayload must be an object or null")),
    };
    if !state.store.accept_invite_cas(invite_id).await? {
        return Err(ApiError::not_found("Invite not found"));
    }
    let join = match state
        .store
        .create_join_request(
            invite_id,
            company_id,
            "agent",
            &peer.0,
            None,
            None,
            Some(&agent_name),
            adapter_type.as_deref(),
            capabilities.as_deref(),
            agent_defaults.as_ref(),
        )
        .await
    {
        Ok(row) => row,
        Err(paperclip_db::StoreError::Conflict(_)) => {
            match join_request_for_invite(&state, company_id, invite_id).await? {
                Some(existing) => existing,
                None => {
                    return Err(ApiError::conflict(
                        "Join request conflicts with an existing request",
                    ));
                }
            }
        }
        Err(err) => return Err(ApiError::from(err)),
    };
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "join.requested",
        "join_request",
        join.get("id").and_then(Value::as_str).unwrap_or_default(),
        json!({ "requestType": "agent", "inviteId": invite_id.to_string() }),
    )
    .await;
    Ok((StatusCode::ACCEPTED, Json(join_request_json(&join))))
}

#[derive(serde::Deserialize)]
struct ListJoinsQuery {
    status: Option<String>,
    #[serde(rename = "requestType")]
    request_type: Option<String>,
}

async fn list_join_requests(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<ListJoinsQuery>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "joins:approve").await?;
    let status = match query.status.as_deref() {
        None => None,
        Some(s @ ("pending_approval" | "approved" | "rejected")) => Some(s),
        Some(other) => {
            return Err(validation(format!("invalid join request status {other:?}")));
        }
    };
    let request_type = match query.request_type.as_deref() {
        None => None,
        Some(t @ ("human" | "agent")) => Some(t),
        Some(other) => {
            return Err(validation(format!("invalid join request type {other:?}")));
        }
    };
    let rows = state
        .store
        .list_join_requests(company_id, status, request_type, 10_000, 0)
        .await?;
    Ok(Json(Value::Array(
        rows.iter().map(join_request_json).collect(),
    )))
}

async fn load_company_join(
    state: &AppState,
    company_id: Uuid,
    request_id: Uuid,
) -> Result<Value, ApiError> {
    let join = state
        .store
        .get_join_request(request_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Join request not found"))?;
    if join.get("companyId").and_then(Value::as_str) != Some(&company_id.to_string()) {
        return Err(ApiError::not_found("Join request not found"));
    }
    Ok(join)
}

async fn approve_join_request(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, request_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "joins:approve").await?;
    let request_uuid = path_uuid(&request_id)?;
    let join = load_company_join(&state, company_id, request_uuid).await?;
    if join.get("status").and_then(Value::as_str) != Some("pending_approval") {
        return Err(ApiError::conflict("Join request is not pending"));
    }
    let invite_id = path_uuid(
        join.get("inviteId")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    let invite = state
        .store
        .get_invite_by_id(invite_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Invite not found"))?;
    let granted_by = board_user_id(&actor).map(|id| id.to_string());
    let approved = if join.get("requestType").and_then(Value::as_str) == Some("human") {
        approve_human_join_from_invite(&state, &invite, &join, company_id).await?
    } else {
        forbid_restricted_agent_key_manager(&actor)?;
        // Run-identity step 1 (D3): an agent approver stamps NULL
        // approved_by (only a board approver is recorded);
        // the run's person is never the approver and no
        // delegation is required to approve. Claim-time
        // delegation (D5) still applies at key claim.
        let stamp: Option<String> = match &actor {
            Actor::Agent { .. } => None,
            _ => Some(actor_stamp(&actor)),
        };

        // Agent join: hire under the active CEO, membership +
        // grants, then the approve CAS mints the claim secret.
        let agents = state.store.list_agents(company_id).await?;
        let manager_id = agents
            .iter()
            .filter(|a| {
                a.role == AgentRole::Ceo
                    && !matches!(
                        a.status,
                        AgentStatus::Terminated | AgentStatus::PendingApproval
                    )
            })
            .map(|a| a.id)
            .next()
            .ok_or_else(|| {
                ApiError::conflict(
                    "Join request cannot be approved because this company has no active CEO",
                )
            })?;
        let base_name = join
            .get("agentName")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("New Agent")
            .to_owned();
        let mut agent_name = base_name.clone();
        let mut suffix = 2i64;
        while agents.iter().any(|a| a.name == agent_name) {
            agent_name = format!("{base_name} ({suffix})");
            suffix += 1;
        }
        let adapter_text = join
            .get("adapterType")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("process");
        let adapter = AdapterType::new(adapter_text).map_err(|_| {
            ApiError::conflict("Join request adapter type is not supported in the bounded core")
        })?;
        require_offered(&state, adapter.as_str()).await?;
        let config = match join.get("agentDefaultsPayload") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => json!({}),
        };
        // Whoever approves answers for what whoever joins asked for.
        let nobody = Owner::new(&state.config.paperclip_home, company_id, Uuid::new_v4());
        let config = synced(&nobody, &json!({}), &config)?;
        require_host_right(&actor, &nobody, &config)?;
        check_settings_secrets(&state, &actor, company_id, &json!({}), &config).await?;
        let created = state
            .store
            .create_agent(
                company_id,
                &agent_name,
                AgentRole::General,
                &adapter,
                &config,
                granted_by.as_deref(),
                false,
            )
            .await?;
        let mut upd = AgentUpdate {
            reports_to: Some(Some(manager_id)),
            ..AgentUpdate::default()
        };
        if let Some(capabilities) = join.get("capabilities").and_then(Value::as_str) {
            upd.capabilities = Some(Some(capabilities.to_owned()));
        }
        state.store.update_agent(created.id, upd).await?;
        state
            .store
            .ensure_membership(company_id, "agent", &created.id.to_string(), Some("member"))
            .await?;
        // Re-clamp at mint time: null-scope grants (defaults or
        // new-agent defaults) are kept only when the approver
        // effectively holds the key, so an invite minted before
        // the creation clamp — or by a stronger creator — cannot
        // hand the new agent keys this approver lacks. Scoped
        // rows are kept verbatim (never honored by the gate).
        let held = effective_grant_keys(&state, &actor, company_id).await?;
        let grants: Vec<(String, Option<Value>)> =
            agent_join_grants(invite.get("defaultsPayload"), created.id)
                .into_iter()
                .filter(|(key, scope)| scope.is_some() || held.contains(key))
                .collect();
        state
            .store
            .set_principal_grants(
                company_id,
                "agent",
                &created.id.to_string(),
                &grants,
                granted_by.as_deref(),
            )
            .await?;
        let claim_secret = create_claim_secret()?;
        let claim_hash = hash_token(&claim_secret);
        let claim_expires = paperclip_domain::now() + Duration::from_secs(7 * 24 * 60 * 60);
        // The claim falls back approved_by ?? requesting user;
        // the activity entry below records the authenticated approver.
        let won = state
            .store
            .update_join_request_status_cas(
                request_uuid,
                "pending_approval",
                "approved",
                stamp.as_deref(),
                Some(&claim_hash),
                Some(claim_expires),
                Some(created.id),
            )
            .await?;
        if !won {
            return Err(ApiError::conflict("Join request is not pending"));
        }
        let current = state
            .store
            .get_join_request(request_uuid)
            .await?
            .ok_or_else(|| ApiError::not_found("Join request not found"))?;
        let mut out = join_request_json(&current);
        // Bounded-core flow: the claim secret is minted at
        // approval and returned once to the approver.
        out["claimSecret"] = Value::String(claim_secret);
        out
    };
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "join.approved",
        "join_request",
        &request_uuid.to_string(),
        json!({
            "requestType": join.get("requestType").cloned().unwrap_or(Value::Null),
            "createdAgentId": approved.get("createdAgentId").cloned().unwrap_or(Value::Null),
        }),
    )
    .await;
    Ok(Json(approved))
}

async fn reject_join_request(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, request_id)): Path<(String, String)>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "joins:approve").await?;
    let request_uuid = path_uuid(&request_id)?;
    let join = load_company_join(&state, company_id, request_uuid).await?;
    if join.get("status").and_then(Value::as_str) != Some("pending_approval") {
        return Err(ApiError::conflict("Join request is not pending"));
    }
    // Run-identity step 1 (D4): agent rejecters stamp NULL.
    let stamp: Option<String> = match &actor {
        Actor::Agent { .. } => None,
        _ => Some(actor_stamp(&actor)),
    };
    let won = state
        .store
        .update_join_request_status_cas(
            request_uuid,
            "pending_approval",
            "rejected",
            stamp.as_deref(),
            None,
            None,
            None,
        )
        .await?;
    if !won {
        return Err(ApiError::conflict("Join request is not pending"));
    }
    let current = state
        .store
        .get_join_request(request_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Join request not found"))?;
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "join.rejected",
        "join_request",
        &request_uuid.to_string(),
        json!({ "requestType": join.get("requestType").cloned().unwrap_or(Value::Null) }),
    )
    .await;
    Ok(Json(join_request_json(&current)))
}

/// Agent API-key claim (public; INT exempts the path): the
/// presented claim secret is hash-compared timing-safe, then
/// consumed by CAS before the house agent key is minted.
async fn claim_join_request_api_key(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(request_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    rate_limit_token_route(&peer)?;
    let not_found = || ApiError::not_found("Join request not found");
    let request_uuid = Uuid::parse_str(&request_id).map_err(|_| not_found())?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["claimSecret"])?;
    let claim_secret = required_string(map, "claimSecret")?;
    if claim_secret.chars().count() < 16 || claim_secret.chars().count() > 256 {
        return Err(validation(
            "claimSecret must be between 16 and 256 characters",
        ));
    }
    let presented_hash = hash_token(&claim_secret);
    let join = state
        .store
        .get_join_request(request_uuid)
        .await?
        .filter(|join| {
            join.get("claimSecretHash")
                .and_then(Value::as_str)
                .is_some_and(|stored_hash| token_hashes_match(stored_hash, &presented_hash))
        })
        .ok_or_else(not_found)?;
    if join.get("requestType").and_then(Value::as_str) != Some("agent") {
        return Err(validation("Only agent join requests can claim API keys"));
    }
    if join.get("status").and_then(Value::as_str) != Some("approved") {
        return Err(ApiError::conflict(
            "Join request must be approved before key claim",
        ));
    }
    let created_agent_id = join
        .get("createdAgentId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::conflict("Join request has no created agent"))?;
    if let Some(expires) = join
        .get("claimSecretExpiresAt")
        .and_then(Value::as_str)
        .and_then(parse_ts)
        && expires <= paperclip_domain::now()
    {
        return Err(ApiError::conflict("Claim secret expired"));
    }
    if join
        .get("claimSecretConsumedAt")
        .is_some_and(Value::is_string)
    {
        return Err(ApiError::conflict("Claim secret already used"));
    }
    let company_id = path_uuid(
        join.get("companyId")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    // Run-identity step 1 (D5): approved_by ?? requesting user
    // ?? NULL (trimmed non-empty). Claim-time delegation is
    // KEPT for a named person; both-null claims store NULL.
    let person = |key: &str| {
        join.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let responsible: Option<String> =
        person("approvedByUserId").or_else(|| person("requestingUserId"));
    if let Some(person_id) = &responsible {
        require_agent_key_delegation(&state.store, company_id, person_id, &Method::POST).await?;
    }
    if !state
        .store
        .claim_join_request_cas(request_uuid, &presented_hash)
        .await?
    {
        return Err(ApiError::conflict("Claim secret already used"));
    }
    // House agent-key format (routes_core precedent); only the
    // SHA-256 hash is stored, plaintext returns exactly once.
    let raw_key = format!("pc_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let key_hash = crate::auth::hash_agent_key(&raw_key);
    let key_id = state
        .store
        .insert_agent_key_opt(
            created_agent_id,
            company_id,
            "initial-join-key",
            &key_hash,
            responsible.as_deref(),
        )
        .await?;
    log_activity_best_effort(
        &state,
        company_id,
        &Actor::None,
        "agent_api_key.claimed",
        "agent_api_key",
        &key_id.to_string(),
        json!({
            "agentId": created_agent_id.to_string(),
            "joinRequestId": request_uuid.to_string(),
            "responsibleUserId": responsible.as_deref(),
        }),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "keyId": key_id.to_string(),
            "token": raw_key,
            "agentId": created_agent_id.to_string(),
            "createdAt": fmt_ts(paperclip_domain::now()),
        })),
    ))
}

// -- members -----------------------------------------------------------------

/// Boolean form of the permission gate (for access summaries).
pub(crate) async fn permission_held(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    permission_key: &str,
) -> Result<bool, ApiError> {
    if is_instance_admin_actor(actor) {
        return Ok(true);
    }
    if matches!(actor, Actor::Board { .. })
        && let Some(role) = resolve_actor_role(state, actor, company_id).await?
        && grants_for_human_role(&role).contains(&permission_key)
    {
        return Ok(true);
    }
    for row in explicit_grants(state, actor, company_id).await? {
        if row.get("permissionKey").and_then(Value::as_str) == Some(permission_key)
            && row.get("scope").is_some_and(Value::is_null)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sort_members_newest_first(rows: &mut [Value]) {
    rows.sort_by(|a, b| {
        let ua = a.get("updatedAt").and_then(Value::as_str).unwrap_or("");
        let ub = b.get("updatedAt").and_then(Value::as_str).unwrap_or("");
        let ia = a.get("id").and_then(Value::as_str).unwrap_or("");
        let ib = b.get("id").and_then(Value::as_str).unwrap_or("");
        ub.cmp(ua).then_with(|| ib.cmp(ia))
    });
}

async fn load_member(
    state: &AppState,
    company_id: Uuid,
    member_id: Uuid,
) -> Result<Value, ApiError> {
    state
        .store
        .get_membership(company_id, member_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Member not found"))
}

async fn list_members(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:manage_permissions").await?;
    let mut rows = state
        .store
        .list_company_members(company_id, None, 10_000, 0)
        .await?;
    rows.retain(|row| row.get("status").and_then(Value::as_str) != Some("archived"));
    sort_members_newest_first(&mut rows);
    let actor_role = resolve_actor_role(&state, &actor, company_id).await?;
    let is_board = matches!(actor, Actor::Board { .. });
    let mut members = Vec::with_capacity(rows.len());
    for row in &rows {
        members.push(
            member_json(
                &state,
                &actor,
                company_id,
                row,
                "archive",
                actor_role.as_deref(),
                true,
            )
            .await?,
        );
    }
    let access = if is_board {
        json!({
            "currentUserRole": actor_role,
            "canManageMembers": permission_held(&state, &actor, company_id, "users:manage_permissions").await?,
            "canInviteUsers": permission_held(&state, &actor, company_id, "users:invite").await?,
            "canApproveJoinRequests": permission_held(&state, &actor, company_id, "joins:approve").await?,
        })
    } else {
        json!({
            "currentUserRole": null,
            "canManageMembers": false,
            "canInviteUsers": false,
            "canApproveJoinRequests": false,
        })
    };
    Ok(Json(json!({ "members": members, "access": access })))
}

async fn user_directory(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    actor.require_company(company_id)?;
    let mut rows = state
        .store
        .list_company_members(company_id, Some("active"), 10_000, 0)
        .await?;
    rows.retain(|row| row.get("principalType").and_then(Value::as_str) == Some("user"));
    sort_members_newest_first(&mut rows);
    let mut users = Vec::with_capacity(rows.len());
    for row in &rows {
        let principal_id = row
            .get("principalId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let user = match Uuid::parse_str(&principal_id) {
            Ok(uid) => match state.store.get_user(uid).await {
                Ok(user) => Some(user_profile(&user)),
                Err(paperclip_db::StoreError::NotFound(_)) => None,
                Err(err) => return Err(ApiError::from(err)),
            },
            Err(_) => None,
        };
        users.push(json!({
            "principalId": principal_id,
            "status": "active",
            "membershipRole": row.get("membershipRole").and_then(Value::as_str).map(normalize_human_role),
            "user": user.unwrap_or(Value::Null),
        }));
    }
    Ok(Json(json!({ "users": users })))
}

/// Parse membership patch fields. Returns the store patch
/// object plus the role to clamp (`None` when absent or
/// explicitly cleared).
fn parse_member_patch(map: &Map<String, Value>) -> Result<(Value, Option<String>), ApiError> {
    let mut patch = Map::new();
    let mut clamp_role_value: Option<String> = None;
    if let Some(value) = map.get("membershipRole") {
        match value {
            Value::Null => {
                patch.insert("membershipRole".to_owned(), Value::Null);
            }
            Value::String(text)
                if ["owner", "admin", "operator", "viewer"].contains(&text.as_str()) =>
            {
                patch.insert("membershipRole".to_owned(), Value::String(text.clone()));
                clamp_role_value = Some(text.clone());
            }
            _ => {
                return Err(validation(
                    "membershipRole must be one of owner, admin, operator, viewer or null",
                ));
            }
        }
    }
    if let Some(value) = map.get("status") {
        match value {
            Value::String(text) if ["pending", "active", "suspended"].contains(&text.as_str()) => {
                patch.insert("status".to_owned(), Value::String(text.clone()));
            }
            _ => {
                return Err(validation(
                    "status must be one of pending, active, suspended",
                ));
            }
        }
    }
    Ok((Value::Object(patch), clamp_role_value))
}

async fn patch_member(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, member_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:manage_permissions").await?;
    let member_uuid = path_uuid(&member_id)?;
    let member = load_member(&state, company_id, member_uuid).await?;
    assert_can_manage_member(&state, &actor, company_id, &member, "update").await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["membershipRole", "status"])?;
    if !map.contains_key("membershipRole") && !map.contains_key("status") {
        return Err(validation("membershipRole or status is required"));
    }
    let (patch, role_to_clamp) = parse_member_patch(map)?;
    if let Some(role) = &role_to_clamp {
        clamp_role(&state, &actor, company_id, role).await?;
    }
    let actor_user = board_user_id(&actor).map(|id| id.to_string());
    state
        .store
        .update_member_tx(company_id, member_uuid, &patch, None, actor_user.as_deref())
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Member not found"),
            other => ApiError::from(other),
        })?;
    let updated = load_member(&state, company_id, member_uuid).await?;
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "company_member.updated",
        "company_membership",
        &member_uuid.to_string(),
        json!({
            "membershipRole": updated.get("membershipRole").cloned().unwrap_or(Value::Null),
            "status": updated.get("status").cloned().unwrap_or(Value::Null),
        }),
    )
    .await;
    Ok(Json(
        member_json(&state, &actor, company_id, &updated, "update", None, false).await?,
    ))
}

async fn patch_member_role_and_grants(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, member_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:manage_permissions").await?;
    let member_uuid = path_uuid(&member_id)?;
    let member = load_member(&state, company_id, member_uuid).await?;
    assert_can_manage_member(&state, &actor, company_id, &member, "update").await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["membershipRole", "status", "grants"])?;
    if !map.contains_key("membershipRole") && !map.contains_key("status") {
        return Err(validation("membershipRole or status is required"));
    }
    let (patch, role_to_clamp) = parse_member_patch(map)?;
    if let Some(role) = &role_to_clamp {
        clamp_role(&state, &actor, company_id, role).await?;
    }
    // Upstream schema defaults grants to [] (omitted clears).
    let grants = match map.get("grants") {
        None | Some(Value::Null) => Vec::new(),
        Some(value) => parse_grants(value)?,
    };
    clamp_grants(&state, &actor, company_id, &grants).await?;
    let grant_count = grants.len();
    let actor_user = board_user_id(&actor).map(|id| id.to_string());
    state
        .store
        .update_member_tx(
            company_id,
            member_uuid,
            &patch,
            Some(&grants),
            actor_user.as_deref(),
        )
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Member not found"),
            other => ApiError::from(other),
        })?;
    let updated = load_member(&state, company_id, member_uuid).await?;
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "company_member.access_updated",
        "company_membership",
        &member_uuid.to_string(),
        json!({
            "membershipRole": updated.get("membershipRole").cloned().unwrap_or(Value::Null),
            "status": updated.get("status").cloned().unwrap_or(Value::Null),
            "grantCount": grant_count,
        }),
    )
    .await;
    Ok(Json(
        member_json(&state, &actor, company_id, &updated, "update", None, false).await?,
    ))
}

async fn patch_member_permissions(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, member_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:manage_permissions").await?;
    let member_uuid = path_uuid(&member_id)?;
    let member = load_member(&state, company_id, member_uuid).await?;
    assert_can_manage_member(&state, &actor, company_id, &member, "update").await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["grants"])?;
    let grants_value = map
        .get("grants")
        .ok_or_else(|| validation("grants is required"))?;
    let grants = parse_grants(grants_value)?;
    clamp_grants(&state, &actor, company_id, &grants).await?;
    let grant_count = grants.len();
    let actor_user = board_user_id(&actor).map(|id| id.to_string());
    state
        .store
        .update_member_tx(
            company_id,
            member_uuid,
            &json!({}),
            Some(&grants),
            actor_user.as_deref(),
        )
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Member not found"),
            other => ApiError::from(other),
        })?;
    let updated = load_member(&state, company_id, member_uuid).await?;
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "company_member.permissions_updated",
        "company_membership",
        &member_uuid.to_string(),
        json!({ "grantCount": grant_count }),
    )
    .await;
    Ok(Json(
        member_json(&state, &actor, company_id, &updated, "update", None, false).await?,
    ))
}

/// Do a removal from the company, with which their own GitHub sign-ins end,
/// there as well.
async fn leave_company<T: Send + 'static>(
    state: &AppState,
    company_id: Uuid,
    person: &str,
    removal: impl Future<Output = Result<T, paperclip_db::StoreError>> + Send + 'static,
) -> Result<T, ApiError> {
    let connections = state.store.list_tool_connections(company_id).await?;
    let person = person.to_owned();
    let own = move |grant: &paperclip_db::ConnectionGrantRow| {
        grant.subject_user_id.as_deref() == Some(person.as_str())
    };
    let removed = crate::routes_github_oauth::remove_with_sign_ins(
        state,
        company_id,
        connections,
        own,
        removal,
    );
    Ok(removed.await?.0)
}

pub(crate) async fn archive_member(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, member_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    assert_company_permission(&state, &actor, company_id, "users:manage_permissions").await?;
    let member_uuid = path_uuid(&member_id)?;
    let member = load_member(&state, company_id, member_uuid).await?;
    assert_can_manage_member(&state, &actor, company_id, &member, "archive").await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["reassignment"])?;
    let mut reassignment_agent: Option<Uuid> = None;
    let mut reassignment_user: Option<String> = None;
    if let Some(value) = map.get("reassignment")
        && !value.is_null()
    {
        let rmap = value
            .as_object()
            .ok_or_else(|| validation("reassignment must be an object or null"))?;
        reject_unknown_keys(rmap, &["assigneeAgentId", "assigneeUserId"])?;
        let agent_raw = rmap.get("assigneeAgentId").and_then(Value::as_str);
        let user_raw = rmap.get("assigneeUserId").and_then(Value::as_str);
        if agent_raw.is_some() && user_raw.is_some() {
            return Err(validation(
                "Choose either an agent or user reassignment target",
            ));
        }
        if let Some(text) = agent_raw {
            let target = Uuid::parse_str(text)
                .map_err(|_| validation("reassignment.assigneeAgentId must be a UUID"))?;
            let agent = state
                .store
                .get_agent(target)
                .await
                .map_err(|err| match err {
                    paperclip_db::StoreError::NotFound(_) => {
                        validation("reassignment target agent not found in this company")
                    }
                    other => ApiError::from(other),
                })?;
            if agent.company_id != company_id {
                return Err(validation(
                    "reassignment target agent not found in this company",
                ));
            }
            reassignment_agent = Some(target);
        }
        if let Some(text) = user_raw {
            let target = Uuid::parse_str(text)
                .map_err(|_| validation("reassignment.assigneeUserId must be a UUID"))?;
            match state.store.get_user(target).await {
                Ok(_) => {}
                Err(paperclip_db::StoreError::NotFound(_)) => {
                    return Err(validation("reassignment target user not found"));
                }
                Err(other) => return Err(ApiError::from(other)),
            }
            reassignment_user = Some(target.to_string());
        }
    }
    let principal_id = member
        .get("principalId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Assignee moves first (bounded divergence: not atomic
    // with the archive tx; counts only successful moves).
    let mut reassigned: i64 = 0;
    if reassignment_agent.is_some() || reassignment_user.is_some() {
        let issues = state.store.list_issues(company_id, None, None).await?;
        for issue in issues {
            // Finished work stays with whoever did it, as in TS.
            if issue.assignee_user_id.as_deref() != Some(principal_id.as_str())
                || issue.status.is_terminal()
            {
                continue;
            }
            let mut upd = paperclip_db::IssueUpdate {
                by: crate::services::authorization::issue_creator(&actor),
                ..Default::default()
            };
            if let Some(agent) = reassignment_agent {
                upd.assignee_agent_id = Some(Some(agent));
                upd.assignee_user_id = Some(None);
            } else if let Some(user) = &reassignment_user {
                upd.assignee_user_id = Some(Some(user.clone()));
                upd.assignee_agent_id = Some(None);
            }
            if let Ok(updated) = state.store.update_issue(issue.id, upd).await {
                reassigned += 1;
                let mut details = crate::routes_issues::issue_change(&issue, &updated);
                details["source"] = json!("member_archived");
                let entity = ("issue", issue.id);
                let action = "issue.updated";
                crate::routes_privacy::note_change(
                    &state, &actor, company_id, action, entity, &details,
                )
                .await;
            }
        }
    }
    let details = json!({
        "principalId": principal_id,
        "reassignedIssueCount": reassigned,
        "reassignment": map.get("reassignment").cloned().unwrap_or(Value::Null),
    });
    // It is filed also when whoever asked does not wait.
    let (filing, by) = (state.clone(), actor.clone());
    let removal = async move {
        let archived = filing
            .store
            .archive_member_tx(company_id, member_uuid)
            .await?;
        let (action, id) = ("company_member.archived", member_uuid.to_string());
        let on = "company_membership";
        log_activity_best_effort(&filing, company_id, &by, action, on, &id, details).await;
        Ok(archived)
    };
    let archived = leave_company(&state, company_id, &principal_id, removal).await;
    let archived = archived.map_err(|err| match err {
        ApiError::NotFound(_) => ApiError::not_found("Member not found"),
        other => other,
    })?;
    let member_out = member_json(
        &state, &actor, company_id, &archived, "archive", None, false,
    )
    .await?;
    Ok(Json(json!({
        "member": member_out,
        "reassignedIssueCount": reassigned,
    })))
}

// -- instance admin ------------------------------------------------------------

#[derive(serde::Deserialize)]
struct AdminUsersQuery {
    query: Option<String>,
}

async fn list_admin_users(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<AdminUsersQuery>,
) -> Result<Json<Value>, ApiError> {
    assert_instance_admin(&actor)?;
    let needle = query.query.unwrap_or_default();
    if needle.chars().count() > 120 {
        return Err(validation("query must be at most 120 characters"));
    }
    let users = state.store.list_users_search(needle.trim(), 50).await?;
    let mut out = Vec::with_capacity(users.len());
    for user in &users {
        let active_count = state
            .store
            .list_user_company_ids(user.id)
            .await
            .map(|ids| ids.len() as i64)
            .map_err(|err| ApiError::internal(err.to_string()))?;
        let mut profile = user_profile(user);
        profile["isInstanceAdmin"] = Value::Bool(user.is_instance_admin);
        profile["activeCompanyMembershipCount"] = json!(active_count);
        out.push(profile);
    }
    Ok(Json(Value::Array(out)))
}

async fn promote_instance_admin(
    State(state): State<AppState>,
    actor: Actor,
    Path(user_id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    assert_instance_admin(&actor)?;
    let target = path_uuid(&user_id)?;
    let user = state
        .store
        .set_user_instance_admin(target, true)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("User not found"),
            other => ApiError::from(other),
        })?;
    let mut profile = user_profile(&user);
    profile["isInstanceAdmin"] = Value::Bool(true);
    Ok((StatusCode::CREATED, Json(profile)))
}

async fn demote_instance_admin(
    State(state): State<AppState>,
    actor: Actor,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    assert_instance_admin(&actor)?;
    let target = path_uuid(&user_id)?;
    let current = match state.store.get_user(target).await {
        Ok(user) => user,
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::not_found("Instance admin role not found"));
        }
        Err(err) => return Err(ApiError::from(err)),
    };
    if !current.is_instance_admin {
        return Err(ApiError::not_found("Instance admin role not found"));
    }
    let user = state.store.set_user_instance_admin(target, false).await?;
    let mut profile = user_profile(&user);
    profile["isInstanceAdmin"] = Value::Bool(false);
    Ok(Json(profile))
}

/// `{user, companyAccess}` response (upstream
/// `loadUserCompanyAccessResponse`): active memberships with
/// company name/status resolved. Bounded: archived rows are
/// not listed (store reader surface is active-only).
async fn user_company_access_payload(state: &AppState, user_id: Uuid) -> Result<Value, ApiError> {
    let user_value = match state.store.get_user(user_id).await {
        Ok(user) => {
            let mut profile = user_profile(&user);
            profile["isInstanceAdmin"] = Value::Bool(user.is_instance_admin);
            profile
        }
        Err(paperclip_db::StoreError::NotFound(_)) => Value::Null,
        Err(err) => return Err(ApiError::from(err)),
    };
    let company_ids = state
        .store
        .list_user_company_ids(user_id)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let mut access = Vec::new();
    for cid in company_ids {
        let Some(row) = state
            .store
            .find_membership(cid, "user", &user_id.to_string())
            .await?
        else {
            continue;
        };
        let (company_name, company_status) = match state.store.get_company(cid).await {
            Ok(company) => (
                Value::String(company.name),
                Value::String(company.status.as_str().to_owned()),
            ),
            Err(_) => (Value::Null, Value::Null),
        };
        access.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "companyId": row.get("companyId").cloned().unwrap_or(Value::Null),
            "principalType": "user",
            "principalId": row.get("principalId").cloned().unwrap_or(Value::Null),
            "status": row.get("status").cloned().unwrap_or(Value::Null),
            "membershipRole": row.get("membershipRole").cloned().unwrap_or(Value::Null),
            "createdAt": row.get("createdAt").cloned().unwrap_or(Value::Null),
            "updatedAt": row.get("updatedAt").cloned().unwrap_or(Value::Null),
            "companyName": company_name,
            "companyStatus": company_status,
        }));
    }
    Ok(json!({ "user": user_value, "companyAccess": access }))
}

async fn get_user_company_access(
    State(state): State<AppState>,
    actor: Actor,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    assert_instance_admin(&actor)?;
    let target = path_uuid(&user_id)?;
    Ok(Json(user_company_access_payload(&state, target).await?))
}

async fn put_user_company_access(
    State(state): State<AppState>,
    actor: Actor,
    Path(user_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    assert_instance_admin(&actor)?;
    let target = path_uuid(&user_id)?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["companyIds"])?;
    let mut wanted: Vec<Uuid> = Vec::new();
    match map.get("companyIds") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| validation("companyIds must be UUID strings"))?;
                let cid = Uuid::parse_str(text)
                    .map_err(|_| validation("companyIds must be UUID strings"))?;
                if !wanted.contains(&cid) {
                    wanted.push(cid);
                }
            }
        }
        Some(_) => return Err(validation("companyIds must be an array")),
    }
    for cid in &wanted {
        state
            .store
            .get_company(*cid)
            .await
            .map_err(|err| match err {
                paperclip_db::StoreError::NotFound(_) => {
                    validation("companyIds must reference existing companies")
                }
                other => ApiError::from(other),
            })?;
    }
    let active = state
        .store
        .list_user_company_ids(target)
        .await
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let to_archive: Vec<Uuid> = active
        .iter()
        .copied()
        .filter(|c| !wanted.contains(c))
        .collect();
    if !to_archive.is_empty() {
        if board_user_id(&actor) == Some(target) {
            return Err(ApiError::conflict("You cannot remove yourself"));
        }
        let target_user = state.store.get_user(target).await?;
        if target_user.is_instance_admin {
            return Err(ApiError::conflict(
                "Instance admins cannot be removed from company access",
            ));
        }
        for cid in &to_archive {
            let membership = state
                .store
                .find_membership(*cid, "user", &target.to_string())
                .await?;
            let role = membership
                .as_ref()
                .and_then(|row| row.get("membershipRole"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let role = role.as_deref().map(normalize_human_role);
            if matches!(role.as_deref(), Some("owner") | Some("admin")) {
                return Err(ApiError::conflict(
                    "Owners and admins cannot be removed from company access",
                ));
            }
            if role.as_deref() == Some("owner") {
                let members = state
                    .store
                    .list_company_members(*cid, Some("active"), 10_000, 0)
                    .await?;
                let owners = members
                    .iter()
                    .filter(|row| {
                        row.get("principalType").and_then(Value::as_str) == Some("user")
                            && row
                                .get("membershipRole")
                                .and_then(Value::as_str)
                                .map(normalize_human_role)
                                .as_deref()
                                == Some("owner")
                    })
                    .count();
                if owners <= 1 {
                    return Err(ApiError::conflict("Cannot remove the last active owner"));
                }
            }
        }
    }
    for cid in &to_archive {
        let (filing, by, company) = (state.clone(), actor.clone(), *cid);
        let removal = async move {
            let store = &filing.store;
            let done = store.set_user_company_access_tx(target, company, false);
            let done = done.await?;
            let (action, id) = ("company_member.access_removed", target.to_string());
            let details = json!({ "principalId": id });
            log_activity_best_effort(&filing, company, &by, action, "user", &id, details).await;
            Ok(done)
        };
        leave_company(&state, company, &target.to_string(), removal).await?;
    }
    for cid in &wanted {
        if !active.contains(cid) {
            state
                .store
                .set_user_company_access_tx(target, *cid, true)
                .await?;
        }
    }
    Ok(Json(user_company_access_payload(&state, target).await?))
}

// -- board API keys ------------------------------------------------------------

/// Management gate for board keys: board actor with a real
/// user id. BoardKey-sourced actors are denied outright
/// (bounded divergence recorded in the module header).
fn require_board_key_manager(actor: &Actor) -> Result<Uuid, ApiError> {
    match actor {
        Actor::Board {
            source: BoardSource::BoardKey,
            ..
        } => Err(ApiError::forbidden(
            "Restricted board API keys cannot manage other board API keys",
        )),
        Actor::Board { .. } => board_user_id(actor)
            .ok_or_else(|| ApiError::unauthorized("Board authentication required")),
        Actor::Agent { .. } => Err(ApiError::unauthorized("Board authentication required")),
        Actor::None => Err(ApiError::unauthorized("Board authentication required")),
    }
}

#[derive(serde::Deserialize)]
struct BoardKeysQuery {
    #[serde(rename = "includeInactive")]
    include_inactive: Option<String>,
}

fn board_key_list_json(row: &Value) -> Value {
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "name": row.get("name").cloned().unwrap_or(Value::Null),
        "createdAt": row.get("createdAt").cloned().unwrap_or(Value::Null),
        "lastUsedAt": row.get("lastUsedAt").cloned().unwrap_or(Value::Null),
        "revokedAt": row.get("revokedAt").cloned().unwrap_or(Value::Null),
        "expiresAt": row.get("expiresAt").cloned().unwrap_or(Value::Null),
    })
}

fn board_key_created_json(row: &Value, token: &str) -> Value {
    json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "companyId": row.get("companyId").cloned().unwrap_or(Value::Null),
        "lockedProfile": row.get("lockedProfile").cloned().unwrap_or(Value::Null),
        "scopes": row.get("scopes").cloned().unwrap_or(Value::Null),
        "name": row.get("name").cloned().unwrap_or(Value::Null),
        "token": token,
        "createdAt": row.get("createdAt").cloned().unwrap_or(Value::Null),
        "lastUsedAt": row.get("lastUsedAt").cloned().unwrap_or(Value::Null),
        "revokedAt": row.get("revokedAt").cloned().unwrap_or(Value::Null),
        "expiresAt": row.get("expiresAt").cloned().unwrap_or(Value::Null),
    })
}

async fn list_board_keys(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<BoardKeysQuery>,
) -> Result<Json<Value>, ApiError> {
    let user_id = require_board_key_manager(&actor)?;
    let include_inactive = query.include_inactive.as_deref() == Some("true");
    let rows = state
        .store
        .list_board_keys(Some(user_id), None, include_inactive)
        .await?;
    let now = paperclip_domain::now();
    let mut out = Vec::new();
    for row in &rows {
        if !include_inactive
            && let Some(exp) = row
                .get("expiresAt")
                .and_then(Value::as_str)
                .and_then(parse_ts)
            && exp <= now
        {
            continue;
        }
        out.push(board_key_list_json(row));
    }
    Ok(Json(Value::Array(out)))
}

const BOARD_SCOPE_TOKENS: [&str; 4] = ["read", "write", "admin", "*"];

async fn require_scoped_key_issuer(
    store: &paperclip_db::Store,
    user_id: Uuid,
    company_id: Uuid,
) -> Result<(), ApiError> {
    let roles = store.list_user_company_roles(user_id).await?;
    match roles.iter().find(|(id, _)| *id == company_id) {
        Some((_, role)) if role.as_deref() != Some("viewer") => Ok(()),
        Some(_) => Err(ApiError::forbidden("Viewer access is read-only")),
        None => Err(ApiError::forbidden(
            "Access to the requested organization is required",
        )),
    }
}

async fn create_board_key(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let user_id = require_board_key_manager(&actor)?;
    let map = obj(&body)?;
    reject_unknown_keys(
        map,
        &[
            "name",
            "expiresAt",
            "companyId",
            "requestedCompanyId",
            "lockedProfile",
            "scopes",
        ],
    )?;
    let name = match map.get("name") {
        None | Some(Value::Null) => "paperclipai cli".to_owned(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 120 {
                return Err(validation("name must be 1..=120 characters"));
            }
            trimmed.to_owned()
        }
        Some(_) => return Err(validation("name must be a string")),
    };
    let expires_at: Option<OffsetDateTime> = match map.get("expiresAt") {
        None => Some(paperclip_domain::now() + Duration::from_secs(30 * 24 * 60 * 60)),
        Some(Value::Null) => None,
        Some(Value::String(text)) => match parse_ts(text) {
            Some(at) => Some(at),
            None => return Err(validation("expiresAt must be an RFC3339 timestamp")),
        },
        Some(_) => return Err(validation("expiresAt must be a timestamp or null")),
    };
    let company_raw = match map.get("companyId") {
        Some(v @ Value::String(_)) => Some(v),
        _ => map.get("requestedCompanyId"),
    };
    let target_company: Option<Uuid> = match company_raw {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let cid = Uuid::parse_str(text).map_err(|_| validation("companyId must be a UUID"))?;
            actor.require_company(cid)?;
            Some(cid)
        }
        Some(_) => return Err(validation("companyId must be a UUID or null")),
    };
    let locked_profile: Option<String> = match map.get("lockedProfile") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 120 {
                return Err(validation("lockedProfile must be 1..=120 characters"));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(validation("lockedProfile must be a string or null")),
    };
    let scopes_json: Option<String> = match map.get("scopes") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => {
            let mut tokens: Vec<String> = Vec::new();
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| validation("scopes must be strings"))?;
                let normalized = text.trim().trim_matches('"').trim().to_ascii_lowercase();
                if !BOARD_SCOPE_TOKENS.contains(&normalized.as_str()) {
                    return Err(validation(format!(
                        "unknown board key scope {text:?}; expected read, write, admin or *"
                    )));
                }
                if !tokens.contains(&normalized) {
                    tokens.push(normalized);
                }
            }
            Some(
                serde_json::to_string(&tokens)
                    .map_err(|err| ApiError::internal(err.to_string()))?,
            )
        }
        // What a program may do with it, as in TS.
        Some(Value::Object(said)) => Some(
            crate::services::program_scopes::Scopes::said(said)
                .map_err(validation)?
                .to_string(),
        ),
        Some(_) => {
            return Err(validation(
                "scopes must be an array of read/write/admin/*, {channels, actions} or null",
            ));
        }
    };
    if let Some(company_id) = target_company {
        require_scoped_key_issuer(&state.store, user_id, company_id).await?;
    }
    let raw_token = create_board_token()?;
    let key_hash = hash_token(&raw_token);
    let created = state
        .store
        .create_board_key(
            user_id,
            target_company,
            &name,
            &key_hash,
            scopes_json.as_deref(),
            locked_profile.as_deref(),
            expires_at,
        )
        .await?;
    if let Some(cid) = target_company {
        log_activity_best_effort(
            &state,
            cid,
            &actor,
            "board_api_key.created",
            "user",
            &user_id.to_string(),
            json!({
                "boardApiKeyId": created.get("id").cloned().unwrap_or(Value::Null),
                "name": name,
                "companyId": target_company,
                "lockedProfile": locked_profile,
                "expiresAt": expires_at.map(fmt_ts),
            }),
        )
        .await;
    }
    Ok((
        StatusCode::CREATED,
        Json(board_key_created_json(&created, &raw_token)),
    ))
}

async fn delete_board_key(
    State(state): State<AppState>,
    actor: Actor,
    Path(key_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let user_id = require_board_key_manager(&actor)?;
    let key_uuid = path_uuid(&key_id)?;
    let owned = state
        .store
        .list_board_keys(Some(user_id), None, true)
        .await?;
    if !owned
        .iter()
        .any(|row| row.get("id").and_then(Value::as_str) == Some(&key_uuid.to_string()))
    {
        return Err(ApiError::not_found("Board API key not found"));
    }
    let revoked = state
        .store
        .revoke_board_key(key_uuid)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Board API key not found"),
            other => ApiError::from(other),
        })?;
    let _ = revoked;
    Ok(Json(json!({ "ok": true, "keyId": key_uuid.to_string() })))
}

/// `POST /api/cli-auth/revoke-current`: resolve the caller's
/// own key id from the presented bearer token's hash (live-key
/// filter, user-checked against the actor) and revoke exactly
/// that key. Session/local actors have no current key (422);
/// a key that no longer resolves live answers the same 422.
async fn revoke_current_key(
    State(state): State<AppState>,
    caller: Caller,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    // A key that may change something can be given up, a limited one too.
    let actor_user = match &caller.actor {
        Actor::Board {
            user_id,
            source: BoardSource::BoardKey,
            ..
        } => *user_id,
        _ => {
            return Err(validation("Current board API key context is required"));
        }
    };
    let raw_key = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|header| {
            header
                .strip_prefix("Bearer ")
                .or_else(|| header.strip_prefix("bearer "))
                .map(str::trim)
                .filter(|key| !key.is_empty())
        })
        .ok_or_else(|| validation("Current board API key context is required"))?;
    let resolved = state
        .store
        .get_board_key_id_by_hash(&sha256_hex(raw_key))
        .await
        .map_err(ApiError::from)?;
    let Some((key_id, owner_user)) = resolved else {
        return Err(validation("Current board API key context is required"));
    };
    if owner_user != actor_user {
        return Err(ApiError::forbidden("board API key context mismatch"));
    }
    state
        .store
        .revoke_board_key(key_id)
        .await
        .map_err(ApiError::from)?;
    Ok(Json(json!({ "ok": true, "keyId": key_id.to_string() })))
}

// -- invite onboarding (Phase 13 T4) ---------------------------------------
//
// Pure builders ported from upstream `server/src/routes/access.ts`
// (`buildInviteOnboardingManifest` :1740-1838,
// `buildInviteOnboardingTextDocument` :1840-2071, discovery
// diagnostics :1623-1693, connection candidates :1695-1738),
// path-only per the module divergence: every `*Url` is its path
// and candidates come from `Config` (bind host, port, allowed
// hostnames) — never Host headers or interface enumeration.

/// Verbatim `EXTERNAL_AGENT_TOOL_GUIDANCE`
/// (`packages/shared/src/external-agent-guidance.ts:2`).
const EXTERNAL_AGENT_TOOL_GUIDANCE: &str = "When you receive a Paperclip assignment or message, use your own available tools, apps, plugins, skills, and capabilities to complete the requested work, then return the result to Paperclip. For example, use your existing Slack connection when the task calls for Slack. Paperclip's app catalog describes what this connection exposes; it is not a list of everything you can use in your own runtime. A missing Paperclip app connection does not make your own connection unavailable. Respect each tool's existing permissions, approvals, and the user's current instructions. Keep Paperclip data and actions within this connection's authorized company, agent, and task. Never use another Paperclip connection or identity to bypass a denial. Setup or test restrictions apply only to their stated scope; do not carry them into later requests unless the user explicitly says they continue.";

/// First paragraph of the upstream onboarding instructions
/// (`access.ts:1787`), before the guidance append.
const ONBOARDING_INSTRUCTIONS_PREFIX: &str = "Join as an external Paperclip agent, save your one-time claim secret, wait for board approval, then claim your Paperclip API key through the standard claim endpoint. Use requestType='agent', include your agentName and capabilities, and set adapterType plus agentDefaultsPayload for your runtime when applicable. Hermes Gateway agents must use adapterType='hermes_gateway', start a clean Hermes install with API_SERVER_ENABLED=true and a fresh API_SERVER_KEY, then run `hermes gateway run --replace --accept-hooks`. Put the Hermes gateway URL in agentDefaultsPayload.apiBaseUrl, put the exact API_SERVER_KEY value in agentDefaultsPayload.apiKey, and put the reachable Paperclip base URL in agentDefaultsPayload.paperclipApiUrl. If you use the default Hermes dashboard root or /chat URL on port 9119, Paperclip maps it to /api automatically. OpenClaw Gateway agents must use adapterType='openclaw_gateway', set agentDefaultsPayload.url to a ws:// or wss:// gateway endpoint, and include agentDefaultsPayload.headers.x-openclaw-token.";

/// Upstream `normalizeHostname` (`access.ts:367-380`).
fn normalize_hostname(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        return Some(match rest.find(']') {
            Some(end) if end > 0 => rest[..end].to_lowercase(),
            _ => trimmed.to_lowercase(),
        });
    }
    Some(match trimmed.find(':') {
        Some(at) => trimmed[..at].to_lowercase(),
        None => trimmed.to_lowercase(),
    })
}

/// Upstream `isLoopbackHost` (`access.ts:336-345`); the input
/// is expected normalized already.
fn is_loopback_host(host: &str) -> bool {
    host == "localhost"
        || host == "::1"
        || host == "0:0:0:0:0:0:0:1"
        || host == "127.0.0.1"
        || host.strip_prefix("127.").is_some_and(|rest| {
            rest.split('.').count() == 3
                && rest
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        })
}

/// Discovery diagnostics (upstream `access.ts:1623-1693`) with
/// the path-only divergence: `api_host` is always `None` (no
/// request base URL is ever resolved), so the api-host
/// branches cannot fire; the authenticated/private bind
/// branch reads `Config` only.
fn onboarding_diagnostics(config: &Config) -> Vec<Value> {
    let api_host: Option<String> = None;
    let bind_host = normalize_hostname(&config.host);
    let allow_set: HashSet<String> = config
        .allowed_hostnames
        .iter()
        .filter_map(|entry| normalize_hostname(entry))
        .collect();
    let authenticated_private = config.deployment_mode
        == crate::config::DeploymentMode::Authenticated
        && config.deployment_exposure == "private";
    let mut diagnostics = Vec::new();
    if let Some(host) = &api_host
        && is_loopback_host(host)
    {
        diagnostics.push(json!({
            "code": "openclaw_onboarding_api_loopback",
            "level": "warn",
            "message": "Onboarding URL resolves to loopback hostname. Remote OpenClaw agents cannot reach localhost on your Paperclip host.",
            "hint": "Use a reachable hostname/IP (for example Tailscale hostname, Docker host alias, or public domain).",
        }));
    }
    if authenticated_private && bind_host.as_deref().is_none_or(is_loopback_host) {
        diagnostics.push(json!({
            "code": "openclaw_onboarding_private_loopback_bind",
            "level": "warn",
            "message": "Paperclip is bound to loopback in authenticated/private mode.",
            "hint": "Use a reachable private bind mode such as `pnpm dev --bind lan` or `pnpm dev --bind tailnet` for private-network onboarding.",
        }));
    }
    if authenticated_private
        && let Some(host) = &api_host
        && !is_loopback_host(host)
        && !allow_set.is_empty()
        && !allow_set.contains(host)
    {
        diagnostics.push(json!({
            "code": "openclaw_onboarding_private_host_not_allowed",
            "level": "warn",
            "message": format!("Onboarding host \"{host}\" is not in allowed hostnames for authenticated/private mode."),
            "hint": "Run npx paperclipai allowed-hostname <host>",
        }));
    }
    diagnostics
}

/// Connection candidates from `Config` only (upstream
/// `access.ts:1695-1738` minus base-URL origin and interface
/// enumeration): non-loopback bind host, then each allowed
/// hostname, on the configured port. IPv6 hosts bracket.
fn onboarding_candidates(config: &Config) -> Vec<String> {
    fn origin(host: &str, port: u16) -> String {
        if host.contains(':') {
            format!("http://[{host}]:{port}")
        } else {
            format!("http://{host}:{port}")
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut candidates = Vec::new();
    let mut push = |host: &str| {
        let candidate = origin(host, config.port);
        if seen.insert(candidate.clone()) {
            candidates.push(candidate);
        }
    };
    if let Some(bind) = normalize_hostname(&config.host)
        && !is_loopback_host(&bind)
    {
        push(&bind);
    }
    for raw in &config.allowed_hostnames {
        if let Some(host) = normalize_hostname(raw) {
            push(&host);
        }
    }
    candidates
}

/// Path-only invite summary (upstream
/// `toInviteSummaryResponse`, `access.ts:1112-1157`, with every
/// `*Url` collapsed to its path per the module divergence).
fn invite_summary_json(token: &str, invite: &Value, company_name: Option<&str>) -> Value {
    json!({
        "id": invite.get("id").cloned().unwrap_or(Value::Null),
        "companyId": invite.get("companyId").cloned().unwrap_or(Value::Null),
        "companyName": company_name,
        "companyLogoUrl": Value::Null,
        "inviteType": invite.get("inviteType").cloned().unwrap_or(Value::Null),
        "allowedJoinTypes": invite.get("allowedJoinTypes").cloned().unwrap_or(Value::Null),
        "humanRole": invite_human_role(invite),
        "expiresAt": invite.get("expiresAt").cloned().unwrap_or(Value::Null),
        "invitePath": format!("/invite/{token}"),
        "onboardingPath": format!("/api/invites/{token}/onboarding"),
        "onboardingTextPath": format!("/api/invites/{token}/onboarding.txt"),
        "skillIndexPath": format!("/api/invites/{token}/skills/index"),
        "inviteMessage": invite_message(invite),
    })
}

/// Onboarding manifest (upstream `buildInviteOnboardingManifest`).
fn onboarding_manifest(
    token: &str,
    invite: &Value,
    company_name: Option<&str>,
    config: &Config,
) -> Value {
    let authenticated_private = config.deployment_mode
        == crate::config::DeploymentMode::Authenticated
        && config.deployment_exposure == "private";
    let skill_path = format!("/api/invites/{token}/skills/paperclip");
    let registration_path = format!("/api/invites/{token}/accept");
    let text_path = format!("/api/invites/{token}/onboarding.txt");
    json!({
        "invite": invite_summary_json(token, invite, company_name),
        "onboarding": {
            "instructions": format!("{ONBOARDING_INSTRUCTIONS_PREFIX}\n\n{EXTERNAL_AGENT_TOOL_GUIDANCE}"),
            "inviteMessage": invite_message(invite),
            "recommendedAdapterType": Value::Null,
            "requiredFields": {
                "requestType": "agent",
                "agentName": "Display name for this agent",
                "adapterType": "Adapter type for this runtime. Use 'openclaw_gateway' only for OpenClaw Gateway agents. Use 'hermes_gateway' only for Hermes Gateway agents.",
                "capabilities": "Optional capability summary",
                "agentDefaultsPayload": "Runtime-specific adapter config. OpenClaw Gateway agents must include url (ws:// or wss://) and headers.x-openclaw-token. Hermes Gateway agents must include apiBaseUrl, apiKey set to the Hermes API_SERVER_KEY, and paperclipApiUrl. A default Hermes dashboard root or /chat URL such as http://127.0.0.1:9119/chat is accepted and maps to /api. Other runtimes should include the config their adapter expects.",
            },
            "registrationEndpoint": {
                "method": "POST",
                "path": registration_path,
                "url": registration_path,
            },
            "claimEndpointTemplate": {
                "method": "POST",
                "path": "/api/join-requests/{requestId}/claim-api-key",
                "body": { "claimSecret": "one-time claim secret returned when the join request is created" },
            },
            "connectivity": {
                "deploymentMode": config.deployment_mode.as_str(),
                "deploymentExposure": config.deployment_exposure,
                "bindHost": config.host,
                "allowedHostnames": config.allowed_hostnames,
                "connectionCandidates": onboarding_candidates(config),
                "diagnostics": onboarding_diagnostics(config),
                "guidance": if authenticated_private {
                    "If OpenClaw runs on another machine, ensure the Paperclip hostname is reachable and allowed via `npx paperclipai allowed-hostname <host>`."
                } else {
                    "Ensure OpenClaw can reach this Paperclip API base URL for invite, claim, and skill bootstrap calls."
                },
            },
            "textInstructions": {
                "path": text_path,
                "url": text_path,
                "contentType": "text/plain",
            },
            "skill": {
                "name": "paperclip",
                "path": skill_path,
                "url": skill_path,
                "installPath": "runtime-specific Paperclip skill location",
            },
        },
    })
}

/// Upstream `appendBlock` dedent (`access.ts:1872-1883`): strip
/// one leading newline and the trailing newline run, remove
/// the common indent of non-empty lines, append each line.
fn append_onboarding_block(lines: &mut Vec<String>, block: &str) {
    let mut trimmed = block.strip_prefix('\n').unwrap_or(block);
    if let Some(at) = trimmed.rfind('\n')
        && trimmed[at + 1..].trim().is_empty()
    {
        trimmed = &trimmed[..at];
    }
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    let min_indent = trimmed
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(indent_of)
        .min()
        .unwrap_or(0);
    for line in trimmed.lines() {
        lines.push(line.get(min_indent..).unwrap_or("").to_owned());
    }
}

/// Text onboarding document (upstream
/// `buildInviteOnboardingTextDocument`, `access.ts:1840-2071`),
/// with every URL collapsed to its path.
fn onboarding_text_document(
    token: &str,
    invite: &Value,
    company_name: Option<&str>,
    config: &Config,
) -> String {
    let manifest = onboarding_manifest(token, invite, company_name, config);
    let onboarding = manifest.get("onboarding").expect("manifest onboarding");
    let registration_path = onboarding["registrationEndpoint"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let skill_path = onboarding["skill"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let skill_install_path = onboarding["skill"]["installPath"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let text_path = onboarding["textInstructions"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let claim_path = onboarding["claimEndpointTemplate"]["path"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let guidance = onboarding["connectivity"]["guidance"]
        .as_str()
        .unwrap_or("Ensure Paperclip is reachable from your OpenClaw runtime.")
        .to_owned();
    let candidates: Vec<String> = onboarding["connectivity"]["connectionCandidates"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let diagnostics: Vec<Value> = onboarding["connectivity"]["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let invite_type = invite
        .get("inviteType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let allowed = match invite.get("allowedJoinTypes") {
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
        None => String::new(),
    };
    let expires_at = invite
        .get("expiresAt")
        .and_then(Value::as_str)
        .unwrap_or_default();

    let mut lines: Vec<String> = Vec::new();
    append_onboarding_block(
        &mut lines,
        &format!(
            r##"
    # Paperclip Agent Onboarding

    This document is meant to be readable by both humans and agents.

    ## Invite
    - inviteType: {invite_type}
    - allowedJoinTypes: {allowed}
    - expiresAt: {expires_at}
    "##
        ),
    );
    if let Some(name) = company_name {
        lines.push(format!("- companyName: {name}"));
    }
    if let Some(message) = invite_message(invite) {
        append_onboarding_block(
            &mut lines,
            &format!("    ## Message from inviter\n    {message}"),
        );
    }
    append_onboarding_block(
        &mut lines,
        &format!(
            r##"
    ## Step 0

    Decide which Paperclip adapter type matches your runtime.

    Use adapterType only when there is a matching Paperclip adapter. Put runtime-specific settings in agentDefaultsPayload.

    ## Step 1: Submit agent join request
    POST {registration_path}

    Body (JSON):
    {{
      "requestType": "agent",
      "agentName": "My Agent",
      "adapterType": "adapter_type_for_this_runtime",
      "capabilities": "Short summary of what this agent can do",
      "agentDefaultsPayload": {{}}
    }}

    OpenClaw Gateway payload example:
    {{
      "requestType": "agent",
      "agentName": "My OpenClaw Gateway Agent",
      "adapterType": "openclaw_gateway",
      "capabilities": "OpenClaw gateway agent",
      "agentDefaultsPayload": {{
        "url": "wss://your-openclaw-gateway.example",
        "paperclipApiUrl": "https://paperclip-hostname-your-agent-can-reach:3100",
        "headers": {{ "x-openclaw-token": "replace-me" }},
        "waitTimeoutMs": 120000,
        "sessionKeyStrategy": "issue",
        "role": "operator",
        "scopes": ["operator.admin"]
      }}
    }}

    For OpenClaw Gateway, include agentDefaultsPayload.headers.x-openclaw-token with your gateway token. Legacy x-openclaw-auth is also accepted, but x-openclaw-token is preferred. Do NOT use /v1/responses or /hooks/* in this gateway join flow.

    Hermes Gateway setup:
    - adapterType: "hermes_gateway"
    - For a clean Hermes install, generate a fresh random gateway key and start Hermes with API_SERVER_ENABLED=true and API_SERVER_KEY=<random-gateway-key>.
    - Run: hermes gateway run --replace --accept-hooks
    - Default Hermes API server port: 8642.
    - Set agentDefaultsPayload.apiBaseUrl to the Hermes gateway URL Paperclip can reach.
    - Set agentDefaultsPayload.apiKey to the exact same value as API_SERVER_KEY. This is the Hermes gateway key, not the Paperclip key.
    - If you only have the default Hermes dashboard or chat URL, http://127.0.0.1:9119 and http://127.0.0.1:9119/chat are accepted and map to /api automatically.
    - Watch out: /chat and the dashboard root are browser UI routes. Paperclip tests /api/health and starts runs with /api/v1/runs after mapping them to the API base.
    - Set agentDefaultsPayload.paperclipApiUrl to the Paperclip base URL Hermes can reach.
    - Use hermes_local when Paperclip should start Hermes on the Paperclip host.
    - Use hermes_gateway when Paperclip should call an already-running Hermes API server.
    - After board approval, claim the Paperclip API key once with the claim endpoint below and save it as PAPERCLIP_API_KEY. Store the parsed token field from the raw HTTP JSON response before printing or summarizing it; do not copy token values from chat, transcript, or tool-output previews. A token value containing literal ... or [redacted] is a masked display preview, not a valid key. Do not rotate or invent a Paperclip key manually.
    - Hermes-originated Paperclip API usage means Hermes calls Paperclip with PAPERCLIP_API_URL and PAPERCLIP_API_KEY after approval/key claim. Do not confuse that with agentDefaultsPayload.apiBaseUrl, which points Paperclip to Hermes.

    Hermes Gateway payload example:
    {{
      "requestType": "agent",
      "agentName": "My Hermes Gateway Agent",
      "adapterType": "hermes_gateway",
      "capabilities": "Hermes gateway agent",
      "agentDefaultsPayload": {{
        "apiBaseUrl": "http://127.0.0.1:8642",
        "apiKey": "<same-value-as-API_SERVER_KEY>",
        "paperclipApiUrl": "http://localhost:3100"
      }}
    }}

    Hermes Gateway network examples:
    - Local loopback API server: agentDefaultsPayload.apiBaseUrl = "http://127.0.0.1:8642" and agentDefaultsPayload.paperclipApiUrl = "http://127.0.0.1:3100".
    - Local loopback dashboard root or chat URL: agentDefaultsPayload.apiBaseUrl = "http://127.0.0.1:9119" or "http://127.0.0.1:9119/chat"; Paperclip maps either one to "http://127.0.0.1:9119/api".
    - LAN/private network: use reachable private addresses, for example agentDefaultsPayload.apiBaseUrl = "http://192.168.1.25:8642" and agentDefaultsPayload.paperclipApiUrl = "http://192.168.1.10:3100".
    - Private overlay: use overlay DNS names, for example agentDefaultsPayload.apiBaseUrl = "http://hermes-host.tailnet-name.ts.net:8642" and agentDefaultsPayload.paperclipApiUrl = "http://paperclip-host.tailnet-name.ts.net:3100".
    - Docker: if Paperclip runs in Docker and Hermes runs on the host, use agentDefaultsPayload.apiBaseUrl = "http://host.docker.internal:8642"; if both run in Compose, use the Hermes service name.
    - Reverse proxy/TLS: use HTTPS origins, for example agentDefaultsPayload.apiBaseUrl = "https://hermes-gateway.example" and agentDefaultsPayload.paperclipApiUrl = "https://paperclip.example".

    Expected response includes:
    - request id
    - one-time claimSecret
    - claimApiKeyPath

    ## Step 2: Wait for board approval
    The board approves the join request in Paperclip before key claim is allowed.

    ## Step 3: Claim API key (one-time)
    POST /api/join-requests/{{requestId}}/claim-api-key

    Body (JSON):
    {{
      "claimSecret": "<one-time-claim-secret>"
    }}

    On successful claim, save the full JSON response somewhere private for your runtime and set PAPERCLIP_API_KEY and PAPERCLIP_API_URL for future Paperclip API calls. The response body includes the full token exactly once, but runtime displays and tool summaries may mask or truncate it. Write the raw response token directly to private storage before logging anything, then verify it with an authenticated Paperclip API call. Do not persist displayed previews containing literal ... or [redacted].

    Important:
    - claim secrets expire
    - claim secrets are single-use
    - claim fails before board approval

    ## Step 4: Install Paperclip skill
    GET {skill_path}
    Install path: {skill_install_path}

    Use your runtime's normal skill or instruction installation path.

    ## Working through Paperclip
    {EXTERNAL_AGENT_TOOL_GUIDANCE}

    ## Text onboarding URL
    {text_path}

    ## Connectivity guidance
    {guidance}
    "##
        ),
    );
    if !candidates.is_empty() {
        lines.push("## Suggested Paperclip base URLs to try".to_owned());
        for candidate in &candidates {
            lines.push(format!("- {candidate}"));
        }
        lines.push(String::new());
        lines.push("Test each candidate with:".to_owned());
        lines.push("- GET <candidate>/api/health".to_owned());
        lines.push("- set the first reachable candidate as agentDefaultsPayload.paperclipApiUrl when submitting your join request".to_owned());
        lines.push(String::new());
        lines.push("If none are reachable: ask your human operator for a reachable hostname/address and help them update network configuration.".to_owned());
        lines.push("For authenticated/private mode, they may need:".to_owned());
        lines.push("- npx paperclipai allowed-hostname <host>".to_owned());
        lines.push("- then restart Paperclip and retry onboarding.".to_owned());
    }
    if !diagnostics.is_empty() {
        lines.push("## Connectivity diagnostics".to_owned());
        for diag in &diagnostics {
            let level = diag
                .get("level")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let message = diag
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default();
            lines.push(format!("- [{level}] {message}"));
            if let Some(hint) = diag.get("hint").and_then(Value::as_str) {
                lines.push(format!("  hint: {hint}"));
            }
        }
    }
    let onboarding_path = format!("/api/invites/{token}/onboarding");
    append_onboarding_block(
        &mut lines,
        &format!(
            "    ## Helpful endpoints\n    {registration_path}\n    {claim_path}\n    {skill_path}\n    {onboarding_path}"
        ),
    );
    format!("{}\n", lines.join("\n"))
}

/// Forked onboarding lookup (contract T4 pin): token-hash
/// lookup WITHOUT the accepted check that
/// `get_invite_by_token` applies — revoked/expired answer 404,
/// accepted invites still onboard (upstream `access.ts:3642`).
pub(crate) async fn onboarding_invite(state: &AppState, token: &str) -> Result<Value, ApiError> {
    let invite = state
        .store
        .get_invite_by_token_hash(&hash_token(token))
        .await?;
    let Some(invite) = invite else {
        return Err(ApiError::not_found("Invite not found"));
    };
    if invite.get("revokedAt").is_some_and(Value::is_string) || invite_expired(&invite) {
        return Err(ApiError::not_found("Invite not found"));
    }
    Ok(invite)
}

async fn onboarding_company_name(state: &AppState, invite: &Value) -> Option<String> {
    let cid = invite
        .get("companyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())?;
    state.store.get_company(cid).await.ok().map(|c| c.name)
}

/// `GET /api/invites/{token}/onboarding` (public; INT owns the
/// auth exemption — see the module header note in lib.rs).
async fn get_invite_onboarding(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<Json<Value>, ApiError> {
    rate_limit_token_route(&peer)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(ApiError::not_found("Invite not found"));
    }
    let invite = onboarding_invite(&state, token).await?;
    let company_name = onboarding_company_name(&state, &invite).await;
    Ok(Json(onboarding_manifest(
        token,
        &invite,
        company_name.as_deref(),
        &state.config,
    )))
}

/// `GET /api/invites/{token}/onboarding.txt`: same lookup,
/// `text/plain; charset=utf-8` document body.
async fn get_invite_onboarding_text(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    rate_limit_token_route(&peer)?;
    let token = token.trim();
    if token.is_empty() {
        return Err(ApiError::not_found("Invite not found"));
    }
    let invite = onboarding_invite(&state, token).await?;
    let company_name = onboarding_company_name(&state, &invite).await;
    let text = onboarding_text_document(token, &invite, company_name.as_deref(), &state.config);
    let mut response = axum::body::Body::from(text).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    Ok(response)
}

// -- CLI auth challenges (Phase 13 T4) ------------------------------------
//
// Device-flow port of upstream `routes/access.ts:2748-2931` +
// `services/board-auth.ts:328-432,434-700` over the L-DB store
// ops. Secrets are sha256-hex at rest; the challenge secret and
// pending board token are returned exactly once at create.
// Approval mints the board key inside the store approve tx
// using the pending pair stored at create (L-DB refinement), so
// the CLI token it already holds authenticates after approval.
// `agent_key` challenges answer a loud 422 at create.

/// CLI-auth challenge lifetime (upstream
/// `CLI_AUTH_CHALLENGE_TTL_MS`, `board-auth.ts:28`: 10 min).
const CLI_CHALLENGE_TTL: Duration = Duration::from_secs(10 * 60);
/// Minted board-key lifetime (upstream `BOARD_API_KEY_TTL_MS`,
/// `board-auth.ts:27`: 30 d).
const CLI_BOARD_KEY_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// `pcp_cli_auth_` + hex(24 random bytes), upstream
/// `createCliAuthSecret` (`board-auth.ts:52-54`).
fn create_cli_auth_secret() -> Result<String, ApiError> {
    let mut raw = [0u8; 24];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let hex: String = raw.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("pcp_cli_auth_{hex}"))
}

/// RFC3339 stamp in the store's canonical fixed-millisecond
/// UTC form, so the store's lexicographic CAS/expiry compares
/// against `fmt_time`-stored values stay chronological.
fn stamp_now() -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    paperclip_domain::now()
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .unwrap_or_default()
}

/// Derived challenge status (upstream `challengeStatusForRow`,
/// `board-auth.ts:72-82`): cancelled > expired > approved >
/// pending. Approved requires the minted key id (board kind).
fn cli_challenge_status(row: &Value) -> &'static str {
    if row.get("cancelledAt").is_some_and(Value::is_string) {
        "cancelled"
    } else if row
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(parse_ts)
        .is_some_and(|at| at <= paperclip_domain::now())
    {
        "expired"
    } else if row.get("approvedAt").is_some_and(Value::is_string)
        && row.get("boardApiKeyId").is_some_and(Value::is_string)
    {
        "approved"
    } else {
        "pending"
    }
}

/// Upstream sets `Cache-Control: no-store` +
/// `Referrer-Policy: no-referrer` on `/cli-auth/challenges`
/// (`access.ts:2640-2644`); applied to every challenge reply.
fn cli_no_store(mut response: axum::response::Response) -> axum::response::Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        "Referrer-Policy",
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response
}

/// Contract-pin 400 for a non-UUID challenge id (upstream
/// `badRequest`); `ApiError` has no 400 variant, so the reply
/// is built directly in the upstream `{"error": ...}` shape.
fn cli_bad_id_response() -> axum::response::Response {
    use axum::response::IntoResponse;
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "Invalid CLI auth challenge ID" })),
    )
        .into_response()
}

/// Per-peer cli-auth limiters (upstream `access.ts:2627-2639`
/// over `invite-rate-limit.ts`): create 20/60 s, poll 120/60 s.
/// Process-global static (house precedent), keyed by bucket so
/// create/poll budgets stay independent.
fn cli_limiter() -> &'static Mutex<std::collections::HashMap<String, VecDeque<Instant>>> {
    static LIMITER: OnceLock<Mutex<std::collections::HashMap<String, VecDeque<Instant>>>> =
        OnceLock::new();
    LIMITER.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn rate_limit_cli_auth(peer: &ClientIp, bucket: &str, max: usize) -> Result<(), ApiError> {
    let allowed = {
        let mut buckets = cli_limiter().lock().expect("cli-auth limiter mutex");
        consume_token_limit(
            &mut buckets,
            &format!("{bucket}:{}", peer.0),
            Instant::now(),
            max,
            Duration::from_secs(60),
        )
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiError::too_many_requests("Too many CLI auth requests"))
    }
}

/// Non-rejecting actor for PUBLIC poll: a bogus credential
/// degrades to signed-out enrichment instead of a 401 (the
/// poll identity gates live in the handler, upstream-style).
struct OptionalActor(Actor);

impl<S> axum::extract::FromRequestParts<S> for OptionalActor
where
    S: Send + Sync,
    AppState: axum::extract::FromRef<S>,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        state: &S,
    ) -> Result<Self, Self::Rejection> {
        let app = <AppState as axum::extract::FromRef<S>>::from_ref(state);
        Ok(OptionalActor(
            <Actor as axum::extract::FromRequestParts<AppState>>::from_request_parts(parts, &app)
                .await
                .unwrap_or(Actor::None),
        ))
    }
}

/// Signed-in board user for poll enrichment (upstream
/// `access.ts:2783-2786` mapped to Rust sources): Session with
/// a real user, or LocalImplicit (which counts signed-in);
/// BoardKey never counts.
fn cli_actor_signed_in(actor: &Actor) -> bool {
    match actor {
        Actor::Board {
            source: BoardSource::Session,
            user_id,
            ..
        } => *user_id != Uuid::nil(),
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => true,
        _ => false,
    }
}

/// Minimal `encodeURIComponent` (unreserved set only).
pub(crate) fn url_encode_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Resolve body (`token` 16..256, upstream
/// `resolveCliAuthChallengeSchema`, `validators/access.ts:82-84`).
fn parse_cli_token_body(body: &Value) -> Result<String, ApiError> {
    let map = obj(body)?;
    reject_unknown_keys(map, &["token"])?;
    let token = required_string(map, "token")?;
    let len = token.chars().count();
    if !(16..=256).contains(&len) {
        return Err(validation("token must be 16..=256 characters"));
    }
    Ok(token)
}

/// Load a challenge by id and verify its secret in constant
/// time; unknown id and wrong secret are indistinguishable
/// 404s (upstream `getCliAuthChallengeBySecret`).
async fn load_cli_challenge_verified(
    state: &AppState,
    id: Uuid,
    token: &str,
) -> Result<Value, ApiError> {
    let row = state.store.get_cli_auth_challenge(id).await?;
    let Some(row) = row else {
        return Err(ApiError::not_found("CLI auth challenge not found"));
    };
    let stored = row
        .get("secretHash")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !token_hashes_match(stored, &hash_token(token)) {
        return Err(ApiError::not_found("CLI auth challenge not found"));
    }
    Ok(row)
}

/// Approve/cancel reply shape (upstream `access.ts:2870-2878`).
fn cli_resolve_json(row: &Value, user_id: &str) -> Value {
    let status = cli_challenge_status(row);
    json!({
        "approved": status == "approved",
        "status": status,
        "userId": user_id,
        "keyId": row.get("boardApiKeyId").cloned().unwrap_or(Value::Null),
        "agentId": Value::Null,
        "companyId": row.get("requestedCompanyId").cloned().unwrap_or(Value::Null),
        "expiresAt": row.get("expiresAt").cloned().unwrap_or(Value::Null),
    })
}

#[derive(serde::Deserialize)]
struct CliAuthPollQuery {
    token: Option<String>,
}

/// `POST /api/cli-auth/challenges` (PUBLIC, 201): mint the
/// challenge secret + pending board token, store hashes only.
async fn create_cli_challenge(
    State(state): State<AppState>,
    peer: ClientIp,
    Json(body): Json<Value>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    rate_limit_cli_auth(&peer, "create", 20)?;
    let map = obj(&body)?;
    reject_unknown_keys(
        map,
        &[
            "command",
            "clientName",
            "requestedAccess",
            "requestedCompanyId",
            "challengeKind",
            "agentName",
            "agentRole",
        ],
    )?;
    let command = required_string(map, "command")?;
    let command = command.trim().to_owned();
    if command.is_empty() || command.chars().count() > 240 {
        return Err(validation("command must be 1..=240 characters"));
    }
    let client_name: Option<String> = match map.get("clientName") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 120 {
                return Err(validation("clientName must be at most 120 characters"));
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return Err(validation("clientName must be a string or null")),
    };
    let requested_access = match map.get("requestedAccess") {
        None | Some(Value::Null) => "board".to_owned(),
        Some(Value::String(text)) if text == "board" || text == "instance_admin_required" => {
            text.clone()
        }
        Some(_) => {
            return Err(validation(
                "requestedAccess must be 'board' or 'instance_admin_required'",
            ));
        }
    };
    let requested_company_id: Option<Uuid> = match map.get("requestedCompanyId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(
            Uuid::parse_str(text).map_err(|_| validation("requestedCompanyId must be a UUID"))?,
        ),
        Some(_) => return Err(validation("requestedCompanyId must be a UUID or null")),
    };
    let challenge_kind = match map.get("challengeKind") {
        None | Some(Value::Null) => "board".to_owned(),
        Some(Value::String(text)) if text == "board" || text == "agent_key" => text.clone(),
        Some(_) => return Err(validation("challengeKind must be 'board' or 'agent_key'")),
    };
    let agent_name: Option<String> = match map.get("agentName") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > 120 {
                return Err(validation("agentName must be at most 120 characters"));
            }
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Some(_) => return Err(validation("agentName must be a string or null")),
    };
    match map.get("agentRole") {
        None | Some(Value::Null) | Some(Value::String(_)) => {}
        Some(_) => return Err(validation("agentRole must be a string or null")),
    }
    if challenge_kind == "agent_key" {
        // Loud deferred (contract T4): the agent branch needs
        // decide() + the headless-agent substrate — never
        // half-mint a challenge that cannot be approved.
        return Err(validation(
            "agent_key CLI auth challenges are deferred in the bounded core",
        ));
    }
    let challenge_secret = create_cli_auth_secret()?;
    let pending_token = create_board_token()?;
    let label_base = client_name.as_deref().unwrap_or("paperclipai cli");
    let pending_key_name = if requested_access == "instance_admin_required" {
        format!("{label_base} (instance admin)")
    } else {
        format!("{label_base} (board)")
    };
    let expires_at = paperclip_domain::now() + CLI_CHALLENGE_TTL;
    let created = state
        .store
        .create_cli_auth_challenge(paperclip_db::NewCliAuthChallenge {
            secret_hash: hash_token(&challenge_secret),
            command,
            client_name,
            requested_access,
            challenge_kind,
            requested_agent_name: agent_name,
            requested_agent_role: None,
            requested_company_id,
            pending_key_hash: hash_token(&pending_token),
            pending_key_name,
            expires_at,
        })
        .await?;
    let id = created
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let approval_path = format!(
        "/cli-auth/{id}?token={}",
        url_encode_component(&challenge_secret)
    );
    let response = (
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "token": challenge_secret,
            "boardApiToken": pending_token,
            "approvalPath": approval_path,
            "approvalUrl": Value::Null,
            "pollPath": format!("/cli-auth/challenges/{id}"),
            "expiresAt": created.get("expiresAt").cloned().unwrap_or(Value::Null),
            "suggestedPollIntervalMs": 1000,
        })),
    )
        .into_response();
    Ok(cli_no_store(response))
}

fn cli_requested_company(row: &Value) -> Option<Uuid> {
    row.get("requestedCompanyId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

async fn check_cli_approval_access(
    store: &paperclip_db::Store,
    actor: &Actor,
    row: &Value,
) -> Result<Uuid, ApiError> {
    let approver = actor
        .browser_user_id()
        .ok_or_else(|| ApiError::forbidden("Board user required"))?;
    let needs_admin =
        row.get("requestedAccess").and_then(Value::as_str) == Some("instance_admin_required");
    if needs_admin {
        actor.require_instance_admin()?;
    } else if let Some(company_id) = cli_requested_company(row) {
        require_scoped_key_issuer(store, approver, company_id).await?;
    }
    Ok(approver)
}

/// `GET /api/cli-auth/challenges/{id}?token=` (PUBLIC): poll
/// enrichment port (upstream `access.ts:2772-2801` +
/// `board-auth.ts:397-432`).
async fn poll_cli_challenge(
    State(state): State<AppState>,
    peer: ClientIp,
    OptionalActor(actor): OptionalActor,
    Path(id): Path<String>,
    Query(query): Query<CliAuthPollQuery>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    rate_limit_cli_auth(&peer, "poll", 120)?;
    let token = query.token.as_deref().map(str::trim).unwrap_or_default();
    if token.is_empty() {
        return Err(ApiError::not_found("CLI auth challenge not found"));
    }
    let Ok(id) = Uuid::parse_str(id.trim()) else {
        return Ok(cli_bad_id_response());
    };
    let row = load_cli_challenge_verified(&state, id, token).await?;
    let signed_in = cli_actor_signed_in(&actor);
    let requested_company = cli_requested_company(&row);
    let requested_company_name = match requested_company {
        Some(cid) if actor.is_board() && actor.can_access_company(cid) => {
            match state.store.get_company(cid).await {
                Ok(company) => Some(company.name),
                Err(paperclip_db::StoreError::NotFound(_)) => None,
                Err(err) => return Err(ApiError::from(err)),
            }
        }
        _ => None,
    };
    let status = cli_challenge_status(&row);
    let can_approve = if status == "pending" {
        match check_cli_approval_access(&state.store, &actor, &row).await {
            Ok(_) => true,
            Err(ApiError::Forbidden(_) | ApiError::Validation(_)) => false,
            Err(err) => return Err(err),
        }
    } else {
        false
    };
    let response = Json(json!({
        "id": row.get("id").cloned().unwrap_or(Value::Null),
        "status": status,
        "command": row.get("command").cloned().unwrap_or(Value::Null),
        "clientName": row.get("clientName").cloned().unwrap_or(Value::Null),
        "requestedAccess": row.get("requestedAccess").cloned().unwrap_or(Value::Null),
        "challengeKind": row.get("challengeKind").cloned().unwrap_or(Value::Null),
        "requestedAgentName": row.get("requestedAgentName").cloned().unwrap_or(Value::Null),
        "requestedAgentRole": row.get("requestedAgentRole").cloned().unwrap_or(Value::Null),
        "requestedCompanyId": row.get("requestedCompanyId").cloned().unwrap_or(Value::Null),
        "requestedCompanyName": requested_company_name,
        "approvedAt": row.get("approvedAt").cloned().unwrap_or(Value::Null),
        "cancelledAt": row.get("cancelledAt").cloned().unwrap_or(Value::Null),
        "expiresAt": row.get("expiresAt").cloned().unwrap_or(Value::Null),
        "approvedByUser": Value::Null,
        "requiresSignIn": !signed_in,
        "canApprove": can_approve,
        "currentUserId": board_user_id(&actor).map(|u| u.to_string()),
    }))
    .into_response();
    Ok(cli_no_store(response))
}

/// `POST /api/cli-auth/challenges/{id}/approve` (Board session
/// only): secret + status gates, membership/instance-admin
/// checks over `resolve_board_access`, then the store approve
/// tx mints the pending board key (30 d). Same-user replay is
/// idempotent; approved-by-other answers 409.
async fn approve_cli_challenge(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let token = parse_cli_token_body(&body)?;
    match &actor {
        Actor::Board {
            source: BoardSource::Session,
            user_id,
            ..
        } if *user_id != Uuid::nil() => {}
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => {}
        Actor::Board { .. } => {
            return Err(ApiError::forbidden(
                "Board API keys cannot approve CLI authentication challenges; sign in via browser",
            ));
        }
        Actor::Agent { .. } | Actor::None => {
            return Err(ApiError::unauthorized(
                "Sign in before approving CLI access",
            ));
        }
    }
    let Ok(id) = Uuid::parse_str(id.trim()) else {
        return Ok(cli_bad_id_response());
    };
    let row = load_cli_challenge_verified(&state, id, &token).await?;
    let approver_stamp = actor_stamp(&actor);
    let status = cli_challenge_status(&row);
    if status == "expired" || status == "cancelled" {
        let response = Json(cli_resolve_json(&row, &approver_stamp)).into_response();
        return Ok(cli_no_store(response));
    }
    if status == "approved" {
        let approved_by = row
            .get("approvedByUserId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if approved_by != approver_stamp {
            return Err(ApiError::conflict(
                "CLI auth challenge was approved by another user",
            ));
        }
        let response = Json(cli_resolve_json(&row, &approver_stamp)).into_response();
        return Ok(cli_no_store(response));
    }
    let approver = check_cli_approval_access(&state.store, &actor, &row).await?;
    let requested_company = cli_requested_company(&row);
    let access_companies = state.store.list_user_company_roles(approver).await?;
    let pending_key_name = row
        .get("pendingKeyName")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let pending_key_hash = row
        .get("pendingKeyHash")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let approved = state
        .store
        .approve_cli_auth_challenge(
            id,
            &approver.to_string(),
            &pending_key_name,
            &pending_key_hash,
            paperclip_domain::now() + CLI_BOARD_KEY_TTL,
            &stamp_now(),
        )
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::not_found("CLI auth challenge not found")
            }
            paperclip_db::StoreError::Conflict(msg) if msg == "Instance admin required" => {
                ApiError::forbidden(msg)
            }
            paperclip_db::StoreError::Conflict(msg) => ApiError::conflict(msg),
            other => ApiError::from(other),
        })?;
    // Activity follows the approver's active memberships.
    for (company_id, _) in access_companies {
        log_activity_best_effort(
            &state,
            company_id,
            &actor,
            "board_api_key.created",
            "user",
            &approver.to_string(),
            json!({
                "boardApiKeyId": approved.get("boardApiKeyId").cloned().unwrap_or(Value::Null),
                "requestedAccess": row.get("requestedAccess").cloned().unwrap_or(Value::Null),
                "requestedCompanyId": requested_company,
                "challengeId": id.to_string(),
            }),
        )
        .await;
    }
    let response = Json(cli_resolve_json(&approved, &approver_stamp)).into_response();
    Ok(cli_no_store(response))
}

/// `POST /api/cli-auth/challenges/{id}/cancel` (PUBLIC): token
/// body; pending cancels, every other status echoes.
async fn cancel_cli_challenge(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<axum::response::Response, ApiError> {
    use axum::response::IntoResponse;
    let token = parse_cli_token_body(&body)?;
    let Ok(id) = Uuid::parse_str(id.trim()) else {
        return Ok(cli_bad_id_response());
    };
    let row = load_cli_challenge_verified(&state, id, &token).await?;
    let status = cli_challenge_status(&row);
    if status != "pending" {
        let response = Json(json!({
            "status": status,
            "cancelled": status == "cancelled",
        }))
        .into_response();
        return Ok(cli_no_store(response));
    }
    let Some(cancelled) = state
        .store
        .cancel_cli_auth_challenge(id, &stamp_now())
        .await?
    else {
        return Err(ApiError::not_found("CLI auth challenge not found"));
    };
    let status = cli_challenge_status(&cancelled);
    let response = Json(json!({
        "status": status,
        "cancelled": status == "cancelled",
    }))
    .into_response();
    Ok(cli_no_store(response))
}

/// `GET /api/cli-auth/me`: project the current board actor's effective
/// authority, retaining detailed membership rows and the calling key ID.
async fn cli_auth_me(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let Some(user_id) = board_user_id(&actor) else {
        return Err(ApiError::unauthorized("Board authentication required"));
    };
    let user = match state.store.get_user(user_id).await {
        Ok(user) => user,
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::unauthorized("Board authentication required"));
        }
        Err(err) => return Err(ApiError::from(err)),
    };
    let access = match state.store.resolve_board_access(user_id).await {
        Ok(access) => access,
        Err(paperclip_db::StoreError::NotFound(_)) => {
            return Err(ApiError::unauthorized("Board authentication required"));
        }
        Err(err) => return Err(ApiError::from(err)),
    };
    let Actor::Board {
        source,
        instance_admin,
        memberships: actor_memberships,
        ..
    } = &actor
    else {
        unreachable!("board_user_id implies a board actor");
    };
    let mut company_ids = access
        .get("companyIds")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut memberships = access
        .get("memberships")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut key_id = None;
    if *source == BoardSource::BoardKey {
        let within_key_access = |value: &Value| {
            value
                .as_str()
                .and_then(|id| Uuid::parse_str(id).ok())
                .is_some_and(|id| actor_memberships.contains(&id))
        };
        company_ids.retain(within_key_access);
        memberships.retain(|row| row.get("companyId").is_some_and(within_key_access));

        if let Some(raw_key) = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|header| {
                header
                    .strip_prefix("Bearer ")
                    .or_else(|| header.strip_prefix("bearer "))
                    .map(str::trim)
            })
            && let Some((id, owner)) = state
                .store
                .get_board_key_id_by_hash(&sha256_hex(raw_key))
                .await?
            && owner == user_id
        {
            key_id = Some(id);
        }
    }
    Ok(Json(json!({
        "user": user_profile(&user),
        "userId": user_id.to_string(),
        "isInstanceAdmin": instance_admin,
        "companyIds": company_ids,
        "memberships": memberships,
        "source": source.as_str(),
        "keyId": key_id,
    })))
}
