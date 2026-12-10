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
//! - OpenClaw gateway join normalization (adapter defaults,
//!   onboarding manifest/diagnostics) is deferred loud: the
//!   `adapterType` string is stored verbatim and no manifest
//!   is fabricated.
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
//! - Tier B/C stay absent 404: cli-auth challenges (5) +
//!   `/cli-auth/me`, invite logo/onboarding/skills/
//!   test-resolution, TOOLACCESS-OAUTH-AS, full `decide()`.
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
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{delete, get, post};
use base64::Engine;
use paperclip_db::{AgentUpdate, User};
use paperclip_domain::{AdapterType, AgentRole, AgentStatus};
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, sha256_hex};
use crate::error::ApiError;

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
}

/// Upstream `PERMISSION_KEYS` (`packages/shared/src/constants.ts`).
const PERMISSION_KEYS: [&str; 23] = [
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

/// Verbatim port of upstream `grantsForHumanRole`
/// (`server/src/services/company-member-roles.ts`): null-scope
/// permission keys per human membership role.
fn grants_for_human_role(role: &str) -> Vec<&'static str> {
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
fn normalize_human_role(value: &str) -> String {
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

fn hash_token(raw: &str) -> String {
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
struct ClientIp(String);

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

fn rate_limit_token_route(peer: &ClientIp) -> Result<(), ApiError> {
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
async fn resolve_actor_role(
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
async fn effective_grant_keys(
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

/// Bounded-core permission gate (contract S2): company access
/// first (404 fence), then LocalImplicit | instance-admin |
/// role-default grants | explicit null-scope grant row. A key
/// held only via a non-null-scope row denies loud.
async fn assert_company_permission(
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
        "agentDefaultsPayload": row.get("agentDefaultsPayload").cloned().unwrap_or(Value::Null),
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
            None,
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
        .ok_or_else(|| ApiError::not_found("Invite not found"))?;
    let company_id_text = invite.get("companyId").cloned().unwrap_or(Value::Null);
    let company_id = company_id_text
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok());
    if invite.get("inviteType").and_then(Value::as_str) == Some("bootstrap_ceo") {
        assert_instance_admin(&actor)?;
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

/// Public token lookup (no actor required; INT exempts the
/// path). Expired/revoked/consumed tokens answer 404.
async fn get_invite_by_token(
    State(state): State<AppState>,
    peer: ClientIp,
    Path(token): Path<String>,
) -> Result<Json<Value>, ApiError> {
    rate_limit_token_route(&peer)?;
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
    if invite.get("revokedAt").is_some_and(Value::is_string)
        || invite.get("acceptedAt").is_some_and(Value::is_string)
        || invite_expired(&invite)
    {
        return Err(ApiError::not_found("Invite not found"));
    }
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
        "companyLogoUrl": Value::Null,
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
            &approved_by,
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
        let Some(user_id) = board_user_id(&actor) else {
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
        let stamp = match &actor {
            Actor::Board { user_id, .. } if *user_id != Uuid::nil() => user_id.to_string(),
            Actor::Board { .. } => "local-board".to_owned(),
            Actor::Agent { .. } | Actor::None => {
                return Err(ApiError::unauthorized(
                    "Human invite acceptance requires authenticated user",
                ));
            }
        };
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
        let config = match join.get("agentDefaultsPayload") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => json!({}),
        };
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
        let stamp = actor_stamp(&actor);
        let won = state
            .store
            .update_join_request_status_cas(
                request_uuid,
                "pending_approval",
                "approved",
                &stamp,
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
    let stamp = actor_stamp(&actor);
    let won = state
        .store
        .update_join_request_status_cas(
            request_uuid,
            "pending_approval",
            "rejected",
            &stamp,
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
    let request_uuid = path_uuid(&request_id)?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["claimSecret"])?;
    let claim_secret = required_string(map, "claimSecret")?;
    if claim_secret.chars().count() < 16 || claim_secret.chars().count() > 256 {
        return Err(validation(
            "claimSecret must be between 16 and 256 characters",
        ));
    }
    let join = state
        .store
        .get_join_request(request_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Join request not found"))?;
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
    let stored_hash = join
        .get("claimSecretHash")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::conflict("Join request is missing claim secret metadata"))?
        .to_owned();
    let presented_hash = hash_token(&claim_secret);
    if !token_hashes_match(&stored_hash, &presented_hash) {
        return Err(ApiError::forbidden("Invalid claim secret"));
    }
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
    if !state
        .store
        .claim_join_request_cas(request_uuid, &presented_hash)
        .await?
    {
        return Err(ApiError::conflict("Claim secret already used"));
    }
    let company_id = path_uuid(
        join.get("companyId")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    )?;
    // House agent-key format (routes_core precedent); only the
    // SHA-256 hash is stored, plaintext returns exactly once.
    let raw_key = format!("pc_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let key_hash = crate::auth::hash_agent_key(&raw_key);
    let responsible = join
        .get("approvedByUserId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| join.get("requestingUserId").and_then(Value::as_str))
        .unwrap_or("");
    let key_id = state
        .store
        .insert_agent_key(
            created_agent_id,
            company_id,
            "initial-join-key",
            &key_hash,
            responsible,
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
            "responsibleUserId": responsible,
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
async fn permission_held(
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

async fn archive_member(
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
            if issue.assignee_user_id.as_deref() != Some(principal_id.as_str()) {
                continue;
            }
            let mut upd = paperclip_db::IssueUpdate::default();
            if let Some(agent) = reassignment_agent {
                upd.assignee_agent_id = Some(Some(agent));
                upd.assignee_user_id = Some(None);
            } else if let Some(user) = &reassignment_user {
                upd.assignee_user_id = Some(Some(user.clone()));
                upd.assignee_agent_id = Some(None);
            }
            if state.store.update_issue(issue.id, upd).await.is_ok() {
                reassigned += 1;
            }
        }
    }
    let archived = state
        .store
        .archive_member_tx(company_id, member_uuid)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Member not found"),
            other => ApiError::from(other),
        })?;
    log_activity_best_effort(
        &state,
        company_id,
        &actor,
        "company_member.archived",
        "company_membership",
        &member_uuid.to_string(),
        json!({
            "principalId": principal_id,
            "reassignedIssueCount": reassigned,
            "reassignment": map.get("reassignment").cloned().unwrap_or(Value::Null),
        }),
    )
    .await;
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
        state
            .store
            .set_user_company_access_tx(target, *cid, false)
            .await?;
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
        Some(_) => {
            return Err(validation(
                "scopes must be an array of read/write/admin/* or null (bounded flat list)",
            ));
        }
    };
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
    actor: Actor,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    let actor_user = match &actor {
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
