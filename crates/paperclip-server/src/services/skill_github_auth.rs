//! Phase 41 SVC lane: per-connection grant resolution for
//! GitHub skill scans (contract
//! `docs/plans/2026-12-09-phase41-contract.md` E41-3..E41-11,
//! E41-14). Handler-local resolution (no `AppState` field):
//! `scan_caller` derives the true limiter keys (E41-3),
//! `resolve_candidate_descriptors` enumerates lazy candidate
//! descriptors (connection ids in upstream order, anonymous
//! last) WITHOUT decrypting, `resolve_descriptor` decrypts
//! one descriptor on demand over shared deps
//! (E41-1/E41-2/E41-6/E41-7/E41-9), and `scan_with_fallback`
//! runs the E41-8 fallthrough loop resolving each candidate
//! lazily per attempt (interim message-keyed predicate;
//! faithful status-keyed fallthrough stays BLOCKED on a
//! `ScanError` extension). GAP-FIX addendum: resolution is
//! lazy per candidate (upstream `headers()` shape), so a scan
//! decrypts only candidates it actually attempts and one
//! corrupt ciphertext skips to the next candidate instead of
//! aborting resolution. `resolve_github_readers` remains as
//! the eager Vec builder for direct callers/tests, now with
//! the same candidate-local skip semantics.
//!
//! Recorded lane choices (E41-11 "names may vary slightly"):
//! final names are `SkillScanCaller`/`scan_caller`,
//! `ResolvedReader`, `resolve_github_readers`,
//! `SkillScanFallback`/`scan_with_fallback`;
//! `resolve_github_readers` gains one explicit `provider`
//! parameter (the pinned draft omitted the decrypt channel;
//! tests inject a local provider instead of the process
//! global). Nil-user board limiter source spelling comes
//! from `BoardSource::as_str` (E41-3): `board:local_implicit`.
//! Secret audit attribution for a nil board user reuses the
//! `skill_publish` `local-board` precedent (audit only, not
//! the limiter key). Fence failures record `provider_error`;
//! a non-`latest` selector records `version_missing` (the
//! fixed subset of `routes_secrets` precedents).

use std::future::Future;
use std::sync::Arc;

use paperclip_db::{ConnectionGrantRow, NewSecretAccessEvent, SecretRow, Store, ToolConnectionRow};
use serde_json::Value;
use uuid::Uuid;

use super::github_renewal::{Renewal, SignIn};
use super::secrets::SecretProvider;
use super::skill_github_http::{
    ActiveScanGuard, HttpGitHubRead, MSG_DENIED, MSG_PROVIDER_FAILED, SharedGitHubDeps,
};
use super::skill_scan::{GitHubRead, ScanError, ScannedSkillSource};
use super::trust_preset::agent_has_standard_trust;
use crate::auth::Actor;
use crate::error::ApiError;

/// E41-8 exhaustion message (upstream `:90` verbatim).
pub const RECONNECT_MESSAGE: &str =
    "Reconnect an active GitHub authorization to read this repository.";
/// E41-9 agent pinned fail-closed message (upstream verbatim).
const PRIVATE_AGENT_MESSAGE: &str = "Private GitHub skills require an authenticated agent run.";

fn provider_abort() -> ScanError {
    ScanError::Provider(MSG_PROVIDER_FAILED.to_string())
}

fn reconnect_error() -> ScanError {
    ScanError::Unprocessable(RECONNECT_MESSAGE.to_string())
}

/// True limiter identity for one scan operation (E41-3):
/// `company_id` is the route-path company UUID string source,
/// `caller_id` is `agent:{id}` / `board:{user_id}` /
/// `board:{source}` per upstream `:119`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillScanCaller {
    pub company_id: Uuid,
    pub caller_id: String,
}

/// Derives [`SkillScanCaller`] from the authenticated actor
/// and the route company (E41-3). A nil board user falls back
/// to `board:{BoardSource::as_str}` (`board:local_implicit`,
/// `board:session`, `board:board_key`); `Actor::None` maps to
/// the honest `board:deployment` bucket but never resolves
/// (E41-9 rejects it in `resolve_github_readers`).
pub fn scan_caller(actor: &Actor, company_id: Uuid) -> SkillScanCaller {
    let caller_id = match actor {
        Actor::Agent { agent_id, .. } => format!("agent:{agent_id}"),
        Actor::Board {
            user_id, source, ..
        } => {
            if user_id.is_nil() {
                format!("board:{}", source.as_str())
            } else {
                format!("board:{user_id}")
            }
        }
        Actor::None => "board:deployment".to_string(),
    };
    SkillScanCaller {
        company_id,
        caller_id,
    }
}

/// One ready scan candidate (E41-11): a per-operation
/// `HttpGitHubRead` plus the ids it was resolved under.
/// The anonymous candidate has no connection ID. Grant IDs
/// are unavailable in this phase (E41-10/B1).
pub struct ResolvedReader {
    pub reader: Arc<dyn GitHubRead>,
    pub connection_id: Option<String>,
    pub grant_id: Option<String>,
    token: Option<String>,
}

impl ResolvedReader {
    /// What it reads with, for git.
    pub(crate) fn token(&self) -> Option<&str> {
        self.token.as_deref()
    }

    pub fn connection_id(&self) -> Option<&str> {
        self.connection_id.as_deref()
    }

    pub fn grant_id(&self) -> Option<&str> {
        self.grant_id.as_deref()
    }
}

impl std::fmt::Debug for ResolvedReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolvedReader")
            .field("connection_id", &self.connection_id)
            .field("grant_id", &self.grant_id)
            .field("reader", &"<dyn GitHubRead>")
            .finish()
    }
}

/// E41-6 GitHub gate: enabled + active + config
/// `sourceTemplateKey == "github"` (lenient parse;
/// malformed/missing fails the gate, never panics).
fn passes_github_gate(row: &ToolConnectionRow) -> bool {
    row.enabled && row.status == "active" && is_github(row)
}

fn is_github(row: &ToolConnectionRow) -> bool {
    serde_json::from_str::<Value>(&row.config)
        .ok()
        .and_then(|value| {
            value
                .get("sourceTemplateKey")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        == Some("github".to_string())
}

/// `(actor_type, actor_id)` for secret-access attribution:
/// publish-precedent derivation, never wire input.
fn event_actor(actor: &Actor) -> (String, Option<String>) {
    match actor {
        Actor::Board { user_id, .. } => {
            let id = if user_id.is_nil() {
                "local-board".to_string()
            } else {
                user_id.to_string()
            };
            ("user".to_string(), Some(id))
        }
        Actor::Agent { agent_id, .. } => ("agent".to_string(), Some(agent_id.to_string())),
        Actor::None => ("system".to_string(), None),
    }
}

/// Builds the one `tool_connection` access event for a
/// selected binding (E41-7). Only a secret that passes the
/// ownership and lifecycle fence can supply audit metadata.
/// A rejected binding is attributed to the connection alone.
/// Fixed audit outcome subset (E41-7; `routes_secrets`
/// precedents `provider_error` / `version_missing` only).
enum AuditFailure {
    ProviderError,
    VersionMissing,
}

impl AuditFailure {
    fn code(self) -> &'static str {
        match self {
            Self::ProviderError => "provider_error",
            Self::VersionMissing => "version_missing",
        }
    }
}

fn access_event(
    company_id: Uuid,
    secret: Option<&SecretRow>,
    actor: &Actor,
    connection_id: Uuid,
    config_path: &str,
    failure: AuditFailure,
) -> NewSecretAccessEvent {
    access_event_scoped(
        company_id,
        secret,
        actor,
        connection_id,
        config_path,
        failure,
        "company".to_string(),
        None,
        None,
        None,
        None,
        None,
    )
}

/// Scope-aware access-event builder (Phase 43 E43-6 audit
/// pin): the shared caller above keeps today's company-
/// scope attribution byte-identical; the grant arm passes
/// the fetched secret's scope plus subject attribution.
#[allow(clippy::too_many_arguments)]
fn access_event_scoped(
    company_id: Uuid,
    secret: Option<&SecretRow>,
    actor: &Actor,
    connection_id: Uuid,
    config_path: &str,
    failure: AuditFailure,
    secret_scope: String,
    responsible_user_id: Option<String>,
    credential_owner_user_id: Option<String>,
    credential_subject_type: Option<String>,
    credential_subject_id: Option<String>,
    user_secret_definition_id: Option<String>,
) -> NewSecretAccessEvent {
    let (actor_type, actor_id) = event_actor(actor);
    NewSecretAccessEvent {
        company_id,
        secret_id: secret.map(|row| row.id),
        user_secret_definition_id,
        secret_scope,
        version: secret.map(|row| row.version),
        provider: secret
            .map(|row| row.provider.clone())
            .unwrap_or_else(|| "local_encrypted".to_string()),
        responsible_user_id,
        credential_owner_user_id,
        credential_subject_type,
        credential_subject_id,
        actor_type,
        actor_id,
        consumer_type: "tool_connection".to_string(),
        consumer_id: connection_id.to_string(),
        config_path: Some(config_path.to_string()),
        issue_id: None,
        heartbeat_run_id: None,
        plugin_id: None,
        outcome: "failure".to_owned(),
        error_code: Some(failure.code().to_owned()),
    }
}

struct SelectedBinding {
    secret_id: Option<Uuid>,
    config_path: String,
    version_selector: Option<String>,
}

fn binding_projection(value: &Value) -> SelectedBinding {
    SelectedBinding {
        secret_id: value
            .get("secretId")
            .and_then(Value::as_str)
            .and_then(|text| Uuid::parse_str(text).ok()),
        config_path: value
            .get("configPath")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        // Only an absent or null selector means `latest`
        // (upstream `??`). Every other JSON type is kept
        // as text, so a numeric pin is refused as a version
        // the port cannot serve instead of reading as absent.
        version_selector: match value.get("versionSelector") {
            None | Some(Value::Null) => None,
            Some(Value::String(selector)) => Some(selector.clone()),
            Some(other) => Some(other.to_string()),
        },
    }
}

/// E41-7 selection (GAP-FIX upstream single-pass): the
/// first binding in DB order (newest-first) whose path is
/// exactly `oauth.access_token` OR matches the
/// case-insensitive `authorization|token|api_key` regex
/// class — upstream `tool-access.ts` `find(ref =>
/// ref.configPath === "oauth.access_token" ||
/// /authorization|token|api_key/i.test(...))`. The earlier
/// contract pin scanned the whole list for the exact path
/// first; the single pass is the upstream-faithful shape.
fn select_binding(bindings: &[Value]) -> Option<SelectedBinding> {
    bindings.iter().map(binding_projection).find(|b| {
        if b.config_path == "oauth.access_token" {
            return true;
        }
        let lower = b.config_path.to_lowercase();
        // These are for GitHub's sign-in alone.
        if lower.contains("refresh_token") || lower.contains("client_secret") {
            return false;
        }
        lower.contains("authorization") || lower.contains("token") || lower.contains("api_key")
    })
}

/// Strips one existing `Bearer `/`token ` prefix
/// (case-insensitive) and surrounding whitespace; empty
/// remainder rejects (E41-7). The RAW remainder is the
/// reader token: HTTP adds `Bearer` on the wire, git
/// receives it raw.
fn strip_credential_prefix(plaintext: &str) -> Option<String> {
    // Preserve the scheme's separating space until after splitting so
    // a header with an empty credential cannot be mistaken for a raw token.
    let trimmed = plaintext.trim_start();
    let stripped = match trimmed.split_once(char::is_whitespace) {
        Some((scheme, value))
            if scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("token") =>
        {
            value
        }
        _ => trimmed,
    };
    let value = stripped.trim();
    (!value.is_empty()).then(|| value.to_string())
}

#[allow(clippy::too_many_arguments)]
fn build_reader(
    base_url: &str,
    token: Option<String>,
    connection_id: Option<Uuid>,
    caller: &SkillScanCaller,
    shared: &SharedGitHubDeps,
    grant_id: Option<String>,
    refreshed_at: Option<String>,
) -> ResolvedReader {
    let reader = HttpGitHubRead::new_with_shared(
        base_url.to_string(),
        token.clone(),
        connection_id.map(|id| id.to_string()),
        grant_id.clone(),
        caller.company_id.to_string(),
        caller.caller_id.clone(),
        shared.clone(),
    )
    .renewed_at(refreshed_at);
    ResolvedReader {
        connection_id: reader.connection_id().map(str::to_string),
        grant_id,
        token,
        reader: Arc::new(reader),
    }
}

/// Board audience inputs for one resolve (Phase 43
/// E43-11): loaded ONCE per resolve and shared by the
/// credential gate and the grant audience check.
struct BoardAccess {
    can_use_credentials: bool,
    acting_user: Option<String>,
    active_member: bool,
    by_agent: bool,
}

/// Grant-arm access event (E43-6 audit pin): scope from
/// the fetched secret; user-kind grants attribute the
/// subject user, org grants keep responsible/subject
/// `None` (upstream `responsibleUserId: grant.subjectUserId`
/// is null for org grants).
fn grant_access_event(
    caller: &SkillScanCaller,
    secret: &SecretRow,
    actor: &Actor,
    connection_id: Uuid,
    config_path: &str,
    failure: AuditFailure,
    grant: &ConnectionGrantRow,
) -> NewSecretAccessEvent {
    let personal = grant.kind == "user";
    access_event_scoped(
        caller.company_id,
        Some(secret),
        actor,
        connection_id,
        config_path,
        failure,
        secret.scope.clone(),
        personal.then(|| grant.subject_user_id.clone()).flatten(),
        personal.then(|| secret.owner_user_id.clone()).flatten(),
        personal.then(|| "user".to_string()),
        personal.then(|| grant.subject_user_id.clone()).flatten(),
        personal
            .then(|| secret.user_secret_definition_id.clone())
            .flatten(),
    )
}

/// Where everybody signs in for themselves, one for all does not count.
fn fits_policy(grant: &ConnectionGrantRow, row: &ToolConnectionRow) -> bool {
    grant.kind != "organization"
        || !matches!(row.credential_policy.as_str(), "per_user" | "per_agent")
}

/// Whether they are among those a sign-in is for.
fn may_use(grant: &ConnectionGrantRow, audience: &[String], board: &BoardAccess) -> bool {
    match grant.kind.as_str() {
        "user" => {
            !board.by_agent
                && board.acting_user.is_some()
                && board.active_member
                && grant.subject_user_id == board.acting_user
        }
        "organization" => {
            // A non-member rejects even with an empty
            // audience (upstream `isConnectionGrantAudienceAllowed`
            // non-null-user hard reject), and a nil
            // NON-trusted board user (`acting_user` None with
            // `active_member` false — a nil Session board)
            // rejects too: upstream `gitHubReadGrantAccess`
            // throws for `!localTrusted && userId == null`
            // before audience evaluation. LocalImplicit nil
            // boards carry `active_member == true` (trusted)
            // and keep the empty-audience open.
            board.active_member
                && (audience.is_empty()
                    || board
                        .acting_user
                        .as_ref()
                        .is_some_and(|user| audience.contains(user)))
        }
        _ => false,
    }
}

/// Per-grant header minting (Phase 43 E43-6): steps 1–6
/// are candidate-local `Ok(None)` skips recording NOTHING
/// (upstream swallows `grant_credential_invalid` as
/// exclusion here because RS has no separate execution-
/// resolve surface); step 7 records exactly one access
/// event per attempt reaching the fence. A token GitHub
/// refuses is renewed when the fallback loop resolves it
/// again (step 4b).
#[allow(clippy::too_many_arguments)]
async fn resolve_grant_reader(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    shared: &SharedGitHubDeps,
    base_url: &str,
    caller: &SkillScanCaller,
    actor: &Actor,
    connection_id: Uuid,
    row: &ToolConnectionRow,
    grant_id: &str,
    board: &BoardAccess,
) -> Result<Option<ResolvedReader>, ScanError> {
    // Step 1: SQL `status='active'` fence, with the
    // audience read by the same statement so a grant
    // deleted mid-resolve never looks unrestricted.
    let grant = store
        .get_tool_connection_grant_with_audience(caller.company_id, connection_id, grant_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some((grant, audience)) = grant else {
        return Ok(None);
    };
    // Step 2: GitHub gate (replaces the shared conjuncts
    // for this arm only).
    if !passes_github_gate(row) {
        return Ok(None);
    }
    // Step 3: kind/policy compatibility (upstream
    // candidate filter, `tool-access.ts:725-727`): only
    // org grants exclude under per-user/per-agent policies.
    if !fits_policy(&grant, row) {
        return Ok(None);
    }
    // Step 4: audience (`canBrowseProjectRepositoryGrant`
    // + `isConnectionGrantAudienceAllowed`, E43-11).
    if !may_use(&grant, &audience, board) {
        return Ok(None);
    }
    // Step 4b: a sign-in that ends soon, or that GitHub refused,
    // is renewed first (sign-in contract, slice 3). What is
    // saved for it then is read again.
    let grant = if grant.access_token_expires_at.is_some() {
        let renewal = Renewal {
            store: store.clone(),
            provider: Arc::clone(provider),
            client: shared.client.clone(),
            web_base: shared.web_base.clone(),
            api_base: base_url.to_owned(),
            refused: shared.refused.clone(),
            may_be_private: false,
        };
        let kept = renewal.keep_usable(caller.company_id, grant_id).await;
        match kept.map_err(|_| provider_abort())? {
            SignIn::Usable => {}
            SignIn::Ended => return Ok(None),
            SignIn::Later(why) => return Err(ScanError::Provider(why.to_owned())),
        }
        let again = store
            .get_tool_connection_grant_with_audience(caller.company_id, connection_id, grant_id)
            .await
            .map_err(|_| provider_abort())?;
        match again {
            // It can be for others by now.
            Some((again, audience)) if may_use(&again, &audience, board) => again,
            _ => return Ok(None),
        }
    } else {
        grant
    };
    // Step 5: secret-ref selection — lenient JSON parse;
    // malformed/non-array/no-match/no-secretId all skip.
    let refs: Vec<Value> = match serde_json::from_str::<Value>(&grant.credential_secret_refs) {
        Ok(Value::Array(items)) => items,
        _ => Vec::new(),
    };
    let Some(binding) = select_binding(&refs) else {
        return Ok(None);
    };
    let Some(secret_id) = binding.secret_id else {
        return Ok(None);
    };
    // Step 6: ownership validation (port of
    // `connection-credentials.ts:134-145`); any failure
    // skips with no event.
    let secret = store
        .get_secret(secret_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(secret) = &secret else {
        return Ok(None);
    };
    let personal = grant.kind == "user";
    let ownership_ok = grant.company_id == row.company_id.to_string()
        && grant.connection_id == row.id.to_string()
        && secret.company_id == caller.company_id
        && if personal {
            grant.subject_user_id.is_some()
                && secret.scope == "user"
                && secret.owner_user_id == grant.subject_user_id
                && secret.user_secret_definition_id.is_some()
        } else {
            secret.scope == "company"
        };
    if !ownership_ok {
        return Ok(None);
    }
    // Step 6b: a user secret resolves only through an
    // active definition declared for this connection and
    // path, and only while its value exists (upstream
    // `resolveUserSecretValue`). `required: false` turns
    // upstream's refusal into a null that
    // `resolveConnectionGrantSecret` refuses anyway, so
    // both skip here; neither records an access event.
    if personal {
        let Some(definition_id) = &secret.user_secret_definition_id else {
            return Ok(None);
        };
        let declared = store
            .is_user_secret_declared(
                caller.company_id,
                definition_id,
                "tool_connection",
                &connection_id.to_string(),
                &binding.config_path,
            )
            .await
            .map_err(|_| provider_abort())?;
        if !declared || secret.status == "deleted" {
            return Ok(None);
        }
    }
    // Step 7: fence + version + decrypt (kind-conditional
    // scope; the single injected provider decrypts user
    // secrets too — no separate user-secret helper exists
    // in RS, E43-6 step 7 pick).
    let expected_scope = if personal { "user" } else { "company" };
    let fence_ok = secret.company_id == caller.company_id
        && secret.scope == expected_scope
        && secret.deleted_at.is_none()
        && secret.status == "active";
    if !fence_ok {
        // Fence failures carry NO secret attribution —
        // the shared arm's posture (`access_event` doc:
        // only a fence-passing secret supplies audit
        // metadata); the grant arm aligns instead of
        // leaking a deleted/revoked secret's ids.
        store
            .insert_secret_access_event(&access_event_scoped(
                caller.company_id,
                None,
                actor,
                connection_id,
                &binding.config_path,
                AuditFailure::ProviderError,
                expected_scope.to_string(),
                None,
                None,
                None,
                None,
                None,
            ))
            .await
            .map_err(|_| provider_abort())?;
        return Ok(None);
    }
    // An absent selector defaults to `latest` (upstream
    // `ref.versionSelector ?? "latest"`,
    // `connection-credentials.ts:169,174`); an explicit
    // non-`latest` selector still records `version_missing`
    // (RS resolves only the current row ciphertext).
    let version_mismatch = binding
        .version_selector
        .as_deref()
        .is_some_and(|selector| selector != "latest");
    let failure = if version_mismatch {
        AuditFailure::VersionMissing
    } else {
        AuditFailure::ProviderError
    };
    // Upstream secrets.ts records access after resolution, best-effort.
    // Write a failure first so a cancelled request or unavailable audit store
    // cannot produce an unaudited decrypt. Success updates this same event.
    let event_id = store
        .insert_secret_access_event(&grant_access_event(
            caller,
            secret,
            actor,
            connection_id,
            &binding.config_path,
            failure,
            &grant,
        ))
        .await
        .map_err(|_| provider_abort())?;
    if version_mismatch {
        return Ok(None);
    }
    let plaintext = provider
        .decrypt(&caller.company_id.to_string(), &secret.ciphertext)
        .map_err(|_| provider_abort())?;
    let Some(value) = strip_credential_prefix(&plaintext) else {
        return Ok(None);
    };
    store
        .complete_tool_connection_secret_access(caller.company_id, event_id)
        .await
        .map_err(|_| provider_abort())?;
    // Step 8: build with the grant triple.
    Ok(Some(build_reader(
        base_url,
        Some(value),
        Some(connection_id),
        caller,
        shared,
        Some(grant_id.to_string()),
        grant.refreshed_at.clone(),
    )))
}

/// Resolves ONE connection to a ready reader (E41-6 gate +
/// policy, E41-7 selection/fence/decrypt/audit). `Ok(None)`
/// is a candidate-local resolution failure (skip / fall
/// through). An `Err` supplies a sanitized error for
/// exhaustion. Every decrypt attempt records one access event; fence and
/// non-`latest` failures record one failure event and never
/// decrypt. Phase 43: a `Some(grant_id)` descriptor forks
/// after the connection fetch into the grant arm above;
/// `None` keeps today's shared path byte-identical.
#[allow(clippy::too_many_arguments)]
async fn resolve_connection_reader(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    shared: &SharedGitHubDeps,
    base_url: &str,
    caller: &SkillScanCaller,
    actor: &Actor,
    connection_id: Uuid,
    grant_id: Option<&str>,
    board: &BoardAccess,
) -> Result<Option<ResolvedReader>, ScanError> {
    let row = store
        .get_tool_connection_in_company(caller.company_id, connection_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(row) = row else {
        return Ok(None);
    };
    if let Some(grant_id) = grant_id {
        return resolve_grant_reader(
            store,
            provider,
            shared,
            base_url,
            caller,
            actor,
            connection_id,
            &row,
            grant_id,
            board,
        )
        .await;
    }
    if !passes_github_gate(&row) || row.credential_policy != "shared" {
        return Ok(None);
    }
    // legacyShared defense at resolve time (enumeration
    // already suppresses; this covers any descriptor
    // constructed elsewhere): a connection with grant
    // rows never mints the shared credential.
    let grants = store
        .list_tool_connection_grants(caller.company_id, connection_id)
        .await
        .map_err(|_| provider_abort())?;
    if !grants.is_empty() {
        return Ok(None);
    }
    let bindings = store
        .list_tool_connection_secret_bindings(caller.company_id, connection_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(binding) = select_binding(&bindings) else {
        return Ok(None);
    };
    let secret = match binding.secret_id {
        Some(secret_id) => store
            .get_active_company_secret(caller.company_id, secret_id)
            .await
            .map_err(|_| provider_abort())?,
        None => None,
    };
    let version_mismatch = binding
        .version_selector
        .as_deref()
        .is_some_and(|selector| selector != "latest");
    let failure = match &secret {
        Some(_) if version_mismatch => AuditFailure::VersionMissing,
        _ => AuditFailure::ProviderError,
    };

    // Upstream secrets.ts records access after resolution, best-effort.
    // Write a failure first so a cancelled request or unavailable audit store
    // cannot produce an unaudited decrypt. Success updates this same event.
    let event_id = store
        .insert_secret_access_event(&access_event(
            caller.company_id,
            secret.as_ref(),
            actor,
            connection_id,
            &binding.config_path,
            failure,
        ))
        .await
        .map_err(|_| provider_abort())?;
    let Some(secret) = secret else {
        return Ok(None);
    };
    if version_mismatch {
        return Ok(None);
    }
    let plaintext = provider
        .decrypt(&caller.company_id.to_string(), &secret.ciphertext)
        .map_err(|_| provider_abort())?;
    let Some(value) = strip_credential_prefix(&plaintext) else {
        return Ok(None);
    };
    store
        .complete_tool_connection_secret_access(caller.company_id, event_id)
        .await
        .map_err(|_| provider_abort())?;
    Ok(Some(build_reader(
        base_url,
        Some(value),
        Some(connection_id),
        caller,
        shared,
        None,
        None,
    )))
}

/// One lazy scan candidate (GAP-FIX): enough identity to
/// resolve credentials on demand, carrying NO secret
/// material. `Connection` decrypts (with its audit event)
/// only when the scan/probe actually attempts it;
/// `Anonymous` never touches a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateDescriptor {
    Connection {
        connection_id: Uuid,
        grant_id: Option<String>,
    },
    Anonymous,
}

impl CandidateDescriptor {
    pub fn connection_id(&self) -> Option<Uuid> {
        match self {
            CandidateDescriptor::Connection { connection_id, .. } => Some(*connection_id),
            CandidateDescriptor::Anonymous => None,
        }
    }

    pub fn grant_id(&self) -> Option<&str> {
        match self {
            CandidateDescriptor::Connection { grant_id, .. } => grant_id.as_deref(),
            CandidateDescriptor::Anonymous => None,
        }
    }
}

/// GAP-FIX F5 (upstream `candidates()` chosen-first sort,
/// `skill-source-github-access.ts:52`): move the descriptor
/// matching `chosen` (the `(connection_id, grant_id)` pair
/// the reader that actually succeeded reported; the
/// anonymous chosen is `Some((None, None))`) to the front,
/// preserving the relative order of the rest. Match
/// requires BOTH components equal (Phase 43 E43-10 — two
/// grants may share one connection). No match leaves the
/// order unchanged.
pub fn rotate_candidate_first(
    descriptors: &mut [CandidateDescriptor],
    chosen: Option<(Option<String>, Option<String>)>,
) {
    rotate_matching_candidate(descriptors, |descriptor| {
        let pair = (
            descriptor.connection_id().map(|id| id.to_string()),
            descriptor.grant_id().map(str::to_string),
        );
        Some(pair) == chosen
    });
}

// Upstream compares the winning connection and grant, then appends anonymous
// (`skill-source-github-access.ts:42-54`). Only credential descriptors may
// move ahead; anonymous always remains last.
pub(crate) fn prefer_credential_candidate(
    descriptors: &mut [CandidateDescriptor],
    connection_id: Option<&str>,
    grant_id: Option<&str>,
) {
    if let Some(connection) = connection_id
        && let Ok(connection) = Uuid::parse_str(connection)
    {
        rotate_matching_candidate(descriptors, |descriptor| match descriptor {
            CandidateDescriptor::Connection {
                connection_id: id,
                grant_id: g,
            } => *id == connection && g.as_deref() == grant_id,
            CandidateDescriptor::Anonymous => false,
        });
    }
}

fn rotate_matching_candidate(
    descriptors: &mut [CandidateDescriptor],
    matches: impl FnMut(&CandidateDescriptor) -> bool,
) {
    if let Some(index) = descriptors.iter().position(matches) {
        descriptors[..=index].rotate_right(1);
    }
}

/// On whose behalf saved credentials are used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Person {
    pub user: Option<String>,
    /// The board of a local installation, which needs no membership.
    pub trusted: bool,
    /// It is an agent that asks for them. Nobody let it use what is theirs
    /// alone.
    pub by_agent: bool,
}

impl Person {
    fn on_board(actor: &Actor) -> Self {
        let Actor::Board {
            user_id, source, ..
        } = actor
        else {
            return Self {
                user: None,
                trusted: false,
                by_agent: false,
            };
        };
        Self {
            user: (!user_id.is_nil()).then(|| user_id.to_string()),
            trusted: matches!(source, crate::auth::BoardSource::LocalImplicit),
            by_agent: false,
        }
    }

    /// Whoever asks, or whom an agent works for in its run.
    pub(crate) async fn behind(
        store: &Store,
        actor: &Actor,
        company_id: Uuid,
    ) -> Result<Self, ApiError> {
        let Actor::Agent {
            agent_id,
            run_id,
            responsible_user_id,
            ..
        } = actor
        else {
            actor.require_board()?;
            return Ok(Self::on_board(actor));
        };
        // A run without a task works for the owner, whoever caused it.
        let run = match run_id {
            Some(id) => store.get_run_context(company_id, *id).await?,
            None => None,
        };
        let on_task = run.is_some_and(|run| run.issue_id.is_some() && run.agent_id == *agent_id);
        let standard = agent_has_standard_trust(store, company_id, *agent_id, *run_id);
        if !on_task || !standard.await? {
            return Err(ApiError::forbidden(
                "Repositories are for agents with standard trust, while they work on a task",
            ));
        }
        let user = responsible_user_id.trim();
        if matches!(user, "" | "unknown") {
            return Err(ApiError::forbidden(
                "Repository access requires a responsible user",
            ));
        }
        let trusted = user == "local-board";
        Ok(Self {
            user: (!trusted).then(|| user.to_owned()),
            trusted,
            by_agent: true,
        })
    }
}

/// Upstream `tool-access.ts:721-722` requires active non-viewer
/// membership for saved credentials, instance administrators included: only
/// the trusted local board is exempt.
async fn access_of(
    store: &Store,
    company_id: Uuid,
    person: &Person,
) -> Result<BoardAccess, ScanError> {
    let mut access = BoardAccess {
        can_use_credentials: person.trusted,
        acting_user: person.user.clone(),
        active_member: person.trusted,
        by_agent: person.by_agent,
    };
    if let (false, Some(user)) = (person.trusted, &person.user) {
        let membership = store
            .load_authorization_inputs(company_id, "user", user, None, None)
            .await
            .map_err(|_| provider_abort())?
            .membership;
        if let Some(membership) = membership.filter(|one| one.status == "active") {
            access.active_member = true;
            access.can_use_credentials = membership.role.as_deref() != Some("viewer");
        }
    }
    Ok(access)
}

/// Whether this person may use credentials that are kept here at all.
pub(crate) async fn may_use_credentials(
    store: &Store,
    company_id: Uuid,
    person: &Person,
) -> Result<bool, ScanError> {
    let access = access_of(store, company_id, person).await?;
    Ok(access.can_use_credentials)
}

async fn load_board_access(
    store: &Store,
    caller: &SkillScanCaller,
    actor: &Actor,
) -> Result<BoardAccess, ScanError> {
    access_of(store, caller.company_id, &Person::on_board(actor)).await
}

/// Whether the company has a connection to GitHub, even one that is off or
/// that this person may not use.
pub(crate) async fn has_github(store: &Store, company_id: Uuid) -> Result<bool, ScanError> {
    let connections = store.list_tool_connections(company_id).await;
    let connections = connections.map_err(|_| provider_abort())?;
    Ok(connections.iter().any(is_github))
}

/// A GitHub connection, and with which of its sign-ins somebody may use it.
/// `None` stands for the one credential that all share.
pub(crate) struct Reachable {
    pub connection: ToolConnectionRow,
    pub grants: Vec<Option<String>>,
}

/// What this person may use GitHub with. Nothing is decrypted.
pub(crate) async fn reachable(
    store: &Store,
    company_id: Uuid,
    person: &Person,
) -> Result<Vec<Reachable>, ScanError> {
    let access = access_of(store, company_id, person).await?;
    if !access.can_use_credentials {
        return Ok(Vec::new());
    }
    let failed = |_| provider_abort();
    let mut found = Vec::new();
    let connections = store.list_tool_connections(company_id).await;
    for connection in connections.map_err(failed)? {
        if !passes_github_gate(&connection) {
            continue;
        }
        let grants = store.list_tool_connection_grants(company_id, connection.id);
        let grants = grants.await.map_err(failed)?;
        let ids: Vec<String> = grants.iter().map(|grant| grant.id.clone()).collect();
        let members = store.list_connection_grant_members(company_id, &ids);
        let members = members.await.map_err(failed)?;
        let audience = |grant: &ConnectionGrantRow| -> Vec<String> {
            let own = members.iter().filter(|one| one.grant_id == grant.id);
            own.map(|one| one.subject_id.clone()).collect()
        };
        // Once there are sign-ins, whatever became of them, nobody uses the
        // credential that was there before.
        let shared = grants.is_empty()
            && connection.credential_policy == "shared"
            && connection.auth_kind != "oauth";
        let mut usable: Vec<Option<String>> = grants
            .iter()
            .filter(|grant| {
                grant.status == "active"
                    && fits_policy(grant, &connection)
                    && may_use(grant, &audience(grant), &access)
            })
            .map(|grant| Some(grant.id.clone()))
            .collect();
        if shared {
            usable.push(None);
        }
        if !usable.is_empty() {
            found.push(Reachable {
                connection,
                grants: usable,
            });
        }
    }
    Ok(found)
}

fn check_caller(caller: &SkillScanCaller, actor: &Actor) -> Result<(), ScanError> {
    let outside_scope = match actor {
        Actor::Board {
            source: crate::auth::BoardSource::BoardKey,
            ..
        } => !actor.can_access_company(caller.company_id),
        Actor::Board { company_scope, .. } => {
            company_scope.is_some_and(|company| company != caller.company_id)
        }
        Actor::Agent { company_id, .. } => *company_id != caller.company_id,
        Actor::None => true,
    };
    if outside_scope || scan_caller(actor, caller.company_id) != *caller {
        return Err(reconnect_error());
    }
    Ok(())
}

/// Enumerates lazy scan candidates in order
/// (E41-6/E41-9/E41-10/E41-11, Phase 43 E43-5) WITHOUT
/// decrypting anything. Agent actors never enumerate board
/// credentials: pinned fails closed with the private-run
/// message before any credential read; unpinned yields the
/// anonymous candidate only (run credentials BLOCKED, B3).
/// GAP-FIX F6 ordering: the agent+pinned private message
/// precedes the pinned-grant arm (upstream agent `headers()`
/// throws the private message for any pinned connection).
/// GAP-FIX F7 / E43-5 step 3: the viewer fence precedes
/// the grant arm — an active viewer-role board member gets
/// the anonymous candidate only (unpinned) or the upstream
/// viewer refusal (any pin). Phase 43 pinned-grant arm:
/// both pins emit exactly one grant triple with NO
/// anonymous fallback; a grant-only pin fails closed empty
/// (it cannot be fenced). Unpinned enumeration emits only
/// `grant_id: None` shared descriptors (B2 auto-selection
/// stays BLOCKED, E43-5 step 7) — `legacyShared` in RS
/// terms is upstream's `!grants.length && shared`
/// (`tool-access.ts:739`): a shared-policy connection
/// carrying any grant row emits no shared descriptor,
/// pinned or unpinned (GAP-FIX: the shared credential is
/// never served once grants exist).
/// `Actor::None` errors with the reconnect exhaustion
/// message, never anonymous-with-board-keys.
pub async fn resolve_candidate_descriptors(
    store: &Store,
    caller: &SkillScanCaller,
    actor: &Actor,
    pinned_connection_id: Option<Uuid>,
    pinned_grant_id: Option<&str>,
) -> Result<Vec<CandidateDescriptor>, ScanError> {
    check_caller(caller, actor)?;
    if matches!(actor, Actor::Agent { .. }) {
        // GAP-FIX F6: agent + pinned answers the private-run
        // message even when a grant id is also pinned.
        if pinned_connection_id.is_some() {
            return Err(ScanError::Unprocessable(PRIVATE_AGENT_MESSAGE.to_string()));
        }
        // E43-5 step 4: agent + grant-only pin fails closed empty.
        if pinned_grant_id.is_some() {
            return Ok(Vec::new());
        }
        return Ok(vec![CandidateDescriptor::Anonymous]);
    }
    // E43-5 step 4: a grant id without its connection
    // cannot be fenced. It fails closed for every actor,
    // before the viewer fence could answer anonymously.
    if pinned_grant_id.is_some() && pinned_connection_id.is_none() {
        return Ok(Vec::new());
    }
    let board = load_board_access(store, caller, actor).await?;
    if !board.can_use_credentials {
        return match pinned_connection_id {
            Some(_) => Err(ScanError::Unprocessable(
                "GitHub access requires an active company member.".to_string(),
            )),
            None => Ok(vec![CandidateDescriptor::Anonymous]),
        };
    }
    // Phase 43 pinned-grant arm (E43-5 step 4): emitted
    // without touching grant rows; all eligibility
    // evaluates candidate-locally at resolve time.
    if let (Some(connection_id), Some(grant_id)) = (pinned_connection_id, pinned_grant_id) {
        return Ok(vec![CandidateDescriptor::Connection {
            connection_id,
            grant_id: Some(grant_id.to_string()),
        }]);
    }
    if let Some(connection_id) = pinned_connection_id {
        // legacyShared (upstream `tool-access.ts:739`):
        // `!grants.length && policy === 'shared'` — a
        // connection carrying ANY grant row never serves
        // the shared credential, pinned or not. Unpinned
        // grant enumeration stays BLOCKED (B2, E43-12), so
        // this fails closed empty instead of downgrading
        // to the shared PAT.
        let grants = store
            .list_tool_connection_grants(caller.company_id, connection_id)
            .await
            .map_err(|_| provider_abort())?;
        if !grants.is_empty() {
            return Ok(Vec::new());
        }
        return Ok(vec![CandidateDescriptor::Connection {
            connection_id,
            grant_id: None,
        }]);
    }
    let mut rows: Vec<ToolConnectionRow> = store
        .list_tool_connections(caller.company_id)
        .await
        .map_err(|_| provider_abort())?
        .into_iter()
        .filter(|row| passes_github_gate(row) && row.credential_policy == "shared")
        .collect();
    rows.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| b.id.to_string().cmp(&a.id.to_string()))
    });
    // legacyShared per row (upstream `!grants.length`):
    // a shared-policy connection carrying any grant row
    // emits NO shared descriptor unpinned either (grant
    // enumeration itself stays BLOCKED/B2 — fail-closed
    // to the next candidate / anonymous).
    let mut descriptors: Vec<CandidateDescriptor> = Vec::new();
    for row in &rows {
        let grants = store
            .list_tool_connection_grants(caller.company_id, row.id)
            .await
            .map_err(|_| provider_abort())?;
        if grants.is_empty() {
            descriptors.push(CandidateDescriptor::Connection {
                connection_id: row.id,
                grant_id: None,
            });
        }
    }
    descriptors.push(CandidateDescriptor::Anonymous);
    Ok(descriptors)
}

/// Resolves ONE lazy descriptor (GAP-FIX): acquires a limiter permit
/// before credential resolution so decrypts cannot occur when limited.
pub async fn resolve_descriptor(
    ctx: &SkillScanFallback<'_>,
    descriptor: &CandidateDescriptor,
) -> Result<Option<ResolvedReader>, ScanError> {
    let (_permit, resolved) = ctx.resolve_attempt(descriptor).await?;
    resolved
}

async fn resolve_permitted_descriptor(
    ctx: &SkillScanFallback<'_>,
    descriptor: &CandidateDescriptor,
) -> Result<Option<ResolvedReader>, ScanError> {
    match descriptor {
        CandidateDescriptor::Connection {
            connection_id,
            grant_id,
        } => {
            // One inputs load serves the credential-use recheck
            // and the grant audience check (E43-11).
            let board = load_board_access(ctx.store, ctx.caller, ctx.actor).await?;
            if !board.can_use_credentials {
                return Ok(None);
            }
            resolve_connection_reader(
                ctx.store,
                ctx.provider,
                ctx.shared,
                ctx.base_url,
                ctx.caller,
                ctx.actor,
                *connection_id,
                grant_id.as_deref(),
                &board,
            )
            .await
        }
        CandidateDescriptor::Anonymous => Ok(Some(build_reader(
            ctx.base_url,
            None,
            None,
            ctx.caller,
            ctx.shared,
            None,
            None,
        ))),
    }
}

/// Eager Vec builder over the lazy descriptors (retained
/// for direct callers/tests). GAP-FIX semantics: a
/// candidate-local resolution failure (gate, fence,
/// selection, corrupt/empty decrypt) omits that candidate
/// and preserves order. A limiter denial aborts before decrypting.
#[allow(clippy::too_many_arguments)] // pinned E41-11 surface (+provider)
pub async fn resolve_github_readers(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    shared: &SharedGitHubDeps,
    base_url: &str,
    caller: &SkillScanCaller,
    actor: &Actor,
    pinned_connection_id: Option<Uuid>,
    pinned_grant_id: Option<&str>,
) -> Result<Vec<ResolvedReader>, ScanError> {
    let ctx = SkillScanFallback {
        store,
        provider,
        shared,
        base_url,
        caller,
        actor,
    };
    let descriptors =
        resolve_candidate_descriptors(store, caller, actor, pinned_connection_id, pinned_grant_id)
            .await?;
    let mut readers = Vec::new();
    for descriptor in &descriptors {
        let (_permit, resolved) = ctx.resolve_attempt(descriptor).await?;
        if let Ok(Some(reader)) = resolved {
            readers.push(reader);
        }
    }
    Ok(readers)
}

/// Borrowed context for the E41-8 loop: everything a
/// force-refresh re-resolution needs without rebuilding the
/// resolver inputs per candidate.
pub struct SkillScanFallback<'a> {
    pub store: &'a Store,
    pub provider: &'a Arc<dyn SecretProvider>,
    pub shared: &'a SharedGitHubDeps,
    pub base_url: &'a str,
    pub caller: &'a SkillScanCaller,
    pub actor: &'a Actor,
}

impl SkillScanFallback<'_> {
    /// For everything that is read within it.
    pub(crate) fn admit(&self) -> Result<ActiveScanGuard, ScanError> {
        check_caller(self.caller, self.actor)?;
        ActiveScanGuard::acquire(
            &self.shared.limiter,
            &self.caller.company_id.to_string(),
            &self.caller.caller_id,
            false,
        )
    }

    /// With one of what [`reachable`] found, when this person still may.
    pub(crate) async fn reader_for(
        &self,
        person: &Person,
        connection_id: Uuid,
        grant_id: Option<&str>,
    ) -> Result<Option<ResolvedReader>, ScanError> {
        let access = access_of(self.store, self.caller.company_id, person).await?;
        if !access.can_use_credentials {
            return Ok(None);
        }
        resolve_connection_reader(
            self.store,
            self.provider,
            self.shared,
            self.base_url,
            self.caller,
            self.actor,
            connection_id,
            grant_id,
            &access,
        )
        .await
    }

    /// Reserve before credential resolution, including for API probes
    /// (upstream applies the limiter only around scans and snapshots).
    /// Admission errors abort the operation. Resolution errors can fall
    /// through after the permit is released.
    pub(crate) async fn resolve_attempt(
        &self,
        descriptor: &CandidateDescriptor,
    ) -> Result<(ActiveScanGuard, Result<Option<ResolvedReader>, ScanError>), ScanError> {
        check_caller(self.caller, self.actor)?;
        let permit = ActiveScanGuard::acquire(
            &self.shared.limiter,
            &self.caller.company_id.to_string(),
            &self.caller.caller_id,
            true,
        )?;
        let resolved = resolve_permitted_descriptor(self, descriptor).await;
        Ok((permit, resolved))
    }
}

/// Denied predicate (401/403 collapsed into `MSG_DENIED`
/// by the HTTP status mapping, E40-4): shared by the scan
/// fallback loop and the probe loops' force-retry-once.
pub fn is_denied(err: &ScanError) -> bool {
    matches!(err, ScanError::Unprocessable(msg) if msg == MSG_DENIED)
        || matches!(err.status(), Some(401 | 403))
}

/// W3-31 S4: forced credential refresh retry is 401-only
/// (upstream `providerStatus(error) !== 401` gate); the
/// legacy collapsed denied message keeps its refresh for
/// fake-reader producers.
pub fn is_refreshable(err: &ScanError) -> bool {
    err.status() == Some(401) || matches!(err, ScanError::Unprocessable(msg) if msg == MSG_DENIED)
}

/// E41-8 interim predicate (faithful status-keyed form
/// BLOCKED on a `ScanError` status extension): next
/// candidate iff `NotFound` (upstream 404) or the denied
/// message (upstream 401/403 collapsed, E40-4). Everything
/// else — ref-unavailable/generic `Unprocessable`,
/// `TooManyRequests`, `Provider`, `Cancelled`, deferred,
/// package-exceeds, invalid-path — aborts immediately.
/// Phase 42 E42-13: single-sourced here for the worker's
/// checkCommit probe loop (`scan_with_fallback` behavior
/// unchanged).
pub fn is_fallthrough(err: &ScanError) -> bool {
    matches!(err, ScanError::NotFound(_))
        || matches!(err.status(), Some(401 | 403 | 404))
        || matches!(err, ScanError::Unprocessable(msg) if msg == MSG_DENIED)
}

/// Runs the scan closure over lazy candidates in order
/// (E41-8, GAP-FIX lazy): each descriptor resolves (decrypts)
/// only when its attempt starts, so candidates after a
/// success are never decrypted and a corrupt ciphertext is
/// a candidate-local skip remembered as `last_error`
/// (upstream `headers()` failure → next candidate), never a
/// whole-resolution abort. On success returns `(scan,
/// chosen_connection_id, chosen_grant_id)` with the ids of
/// the reader that actually succeeded (set-on-success-only,
/// E41-14); on a denied outcome for a board connection
/// candidate, re-resolves that connection's credentials
/// fresh exactly once and retries (no token-endpoint call —
/// E41-10); agents and the anonymous candidate never
/// refresh. On abort-class operation errors returns
/// immediately; on exhaustion returns the last operation or
/// resolution error, else the 403 reconnect message as
/// `Unprocessable`.
pub async fn scan_with_fallback<F, Fut>(
    ctx: &SkillScanFallback<'_>,
    candidates: Vec<CandidateDescriptor>,
    mut op: F,
) -> Result<(ScannedSkillSource, Option<String>, Option<String>), ScanError>
where
    F: FnMut(Arc<dyn GitHubRead>) -> Fut,
    Fut: Future<Output = Result<ScannedSkillSource, ScanError>>,
{
    let mut last_error: Option<ScanError> = None;
    for descriptor in &candidates {
        let mut refreshed = false;
        loop {
            let (attempt, resolved) = ctx.resolve_attempt(descriptor).await?;
            let resolved = match resolved {
                Ok(Some(reader)) => reader,
                Ok(None) => break,
                Err(err) => {
                    last_error = Some(err);
                    break;
                }
            };
            match attempt.run(op(resolved.reader)).await {
                Ok(mut scan) => {
                    // The grant is supplied separately to publish. Bind the
                    // scan stamp to the same resolved reader as that grant.
                    scan.connection_id.clone_from(&resolved.connection_id);
                    return Ok((scan, resolved.connection_id, resolved.grant_id));
                }
                Err(err) if is_fallthrough(&err) => {
                    let retry =
                        !refreshed && is_refreshable(&err) && resolved.connection_id.is_some();
                    last_error = Some(err);
                    if !retry {
                        break;
                    }
                    refreshed = true;
                }
                Err(err) => return Err(err),
            }
        }
    }
    Err(last_error.unwrap_or_else(reconnect_error))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use paperclip_db::{NewToolApplication, NewToolConnection};

    use super::*;
    use crate::auth::BoardSource;
    use crate::services::secrets::SecretResult;

    #[derive(Default)]
    struct CountingProvider(AtomicUsize);

    impl SecretProvider for CountingProvider {
        fn encrypt(&self, _company: &str, _plaintext: &str) -> SecretResult<String> {
            unreachable!("the fixture supplies opaque stored material")
        }

        fn decrypt(&self, _company: &str, _stored: &str) -> SecretResult<String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok("fixture-credential".to_owned())
        }
    }

    pub(crate) async fn seed_github_connection(store: &Store, company_id: Uuid) -> Uuid {
        let app_id = Uuid::new_v4();
        let connection_id = Uuid::new_v4();
        let secret_id = store
            .create_secret(
                company_id,
                "github-token",
                "company",
                "fixture-material",
                None,
            )
            .await
            .unwrap();
        store
            .create_tool_connection(
                company_id,
                &NewToolConnection {
                    id: connection_id,
                    application_id: app_id,
                    application_to_create: Some(NewToolApplication {
                        id: app_id,
                        application_key: Some("github".to_owned()),
                        name: "GitHub".to_owned(),
                        type_: "rest_api".to_owned(),
                    }),
                    name: "GitHub".to_owned(),
                    uid: "github/test".to_owned(),
                    connection_kind: "managed".to_owned(),
                    connection_purpose: "tool".to_owned(),
                    ownership: "customer".to_owned(),
                    transport: "rest_api".to_owned(),
                    auth_kind: "none".to_owned(),
                    credential_policy: "shared".to_owned(),
                    status: "active".to_owned(),
                    enabled: true,
                    agent_instructions: None,
                    config: r#"{"sourceTemplateKey":"github"}"#.to_owned(),
                    transport_config: "{}".to_owned(),
                    credential_refs: "[]".to_owned(),
                    credential_secret_refs: serde_json::json!([{
                        "secretId": secret_id,
                        "configPath": "oauth.access_token"
                    }])
                    .to_string(),
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .unwrap();
        store
            .apply_connection_credential_bindings(company_id, connection_id, &[])
            .await
            .unwrap();
        connection_id
    }

    fn local_board() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    #[tokio::test]
    async fn direct_resolver_waits_for_permit_and_audit_storage() {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("GitHub auth", "GHA").await.unwrap();
        let descriptor = CandidateDescriptor::Connection {
            connection_id: seed_github_connection(&store, company.id).await,
            grant_id: None,
        };
        let counter = Arc::new(CountingProvider::default());
        let provider: Arc<dyn SecretProvider> = counter.clone();
        let shared = SharedGitHubDeps::new();
        let actor = local_board();
        let caller = scan_caller(&actor, company.id);
        let ctx = SkillScanFallback {
            store: &store,
            provider: &provider,
            shared: &shared,
            base_url: "invalid-api-base",
            caller: &caller,
            actor: &actor,
        };

        let permit = shared
            .limiter
            .acquire(&company.id.to_string(), &caller.caller_id)
            .unwrap();
        assert!(matches!(
            resolve_descriptor(&ctx, &descriptor).await,
            Err(ScanError::TooManyRequests { .. })
        ));
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        drop(permit);

        let resolved = resolve_descriptor(&ctx, &descriptor)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved.connection_id,
            descriptor.connection_id().map(|id| id.to_string())
        );
        let audit: Vec<(String, Option<String>)> =
            sqlx::query_as("SELECT outcome, error_code FROM secret_access_events")
                .fetch_all(store.pool())
                .await
                .unwrap();
        assert_eq!(audit, vec![("success".to_owned(), None)]);
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);

        sqlx::query(
            "CREATE TRIGGER audit_unavailable BEFORE INSERT ON secret_access_events
             BEGIN SELECT RAISE(ABORT, 'fixture audit unavailable'); END",
        )
        .execute(store.pool())
        .await
        .unwrap();
        assert!(matches!(
            resolve_descriptor(&ctx, &descriptor).await,
            Err(ScanError::Provider(_))
        ));
        assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn descriptors_respect_actor_company_and_live_membership() {
        let store = Store::connect_memory().await.unwrap();
        let company = store
            .create_company("GitHub membership", "GHM")
            .await
            .unwrap();
        let connection = seed_github_connection(&store, company.id).await;
        let actor = Actor::Board {
            user_id: Uuid::new_v4(),
            source: BoardSource::BoardKey,
            company_scope: Some(company.id),
            instance_admin: false,
            // Access was present at extraction; the store recheck below
            // sees the membership has since disappeared.
            memberships: vec![company.id],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let caller = scan_caller(&actor, company.id);
        assert_eq!(
            resolve_candidate_descriptors(&store, &caller, &actor, None, None)
                .await
                .unwrap(),
            vec![CandidateDescriptor::Anonymous]
        );
        assert!(
            resolve_candidate_descriptors(&store, &caller, &actor, Some(connection), None)
                .await
                .is_err()
        );

        let wrong_scope = scan_caller(&actor, Uuid::new_v4());
        assert!(
            resolve_candidate_descriptors(&store, &wrong_scope, &actor, None, None)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn board_key_scan_rejects_company_outside_owners_access() {
        let store = Store::connect_memory().await.unwrap();
        let company = store.create_company("Alpha", "ALP").await.unwrap();
        let user = store
            .create_user("Ada", "ada@example.com", None)
            .await
            .unwrap();
        let actor = Actor::Board {
            user_id: user.id,
            source: BoardSource::BoardKey,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        let caller = scan_caller(&actor, company.id);
        assert!(
            resolve_candidate_descriptors(&store, &caller, &actor, None, None)
                .await
                .is_err()
        );
    }

    #[test]
    fn two_candidates_use_credential_probe_winner_first_and_keep_anonymous_last() {
        let connection_id = Uuid::new_v4();
        let first = CandidateDescriptor::Connection {
            connection_id,
            grant_id: Some("first-grant".to_owned()),
        };
        let second = CandidateDescriptor::Connection {
            connection_id,
            grant_id: Some("second-grant".to_owned()),
        };
        let mut candidates = [first.clone(), second.clone()];
        prefer_credential_candidate(
            &mut candidates,
            Some(&connection_id.to_string()),
            second.grant_id(),
        );
        assert_eq!(candidates, [second, first.clone()]);

        let mut candidates = [first.clone(), CandidateDescriptor::Anonymous];
        // An anonymous probe winner supplies neither id. Upstream adds
        // anonymous after preferring any saved credential.
        let winner = &candidates[1];
        let winner_connection = winner.connection_id();
        let winner_grant = winner.grant_id().map(str::to_owned);
        prefer_credential_candidate(
            &mut candidates,
            winner_connection.as_ref().map(Uuid::to_string).as_deref(),
            winner_grant.as_deref(),
        );
        assert_eq!(candidates, [first, CandidateDescriptor::Anonymous]);
    }

    #[test]
    fn preferred_credentials_keep_anonymous_last_and_require_both_ids() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let mut descriptors = vec![
            CandidateDescriptor::Connection {
                connection_id: a,
                grant_id: None,
            },
            CandidateDescriptor::Connection {
                connection_id: b,
                grant_id: None,
            },
            CandidateDescriptor::Connection {
                connection_id: b,
                grant_id: Some("grant".to_owned()),
            },
            CandidateDescriptor::Anonymous,
        ];
        let original = descriptors.clone();
        prefer_credential_candidate(&mut descriptors, None, None);
        prefer_credential_candidate(
            &mut descriptors,
            Some(b.to_string().as_str()),
            Some("other-grant"),
        );
        assert_eq!(descriptors, original);

        prefer_credential_candidate(
            &mut descriptors,
            Some(b.to_string().as_str()),
            Some("grant"),
        );
        assert_eq!(
            descriptors[0],
            CandidateDescriptor::Connection {
                connection_id: b,
                grant_id: Some("grant".to_owned()),
            }
        );
        assert_eq!(descriptors.last(), Some(&CandidateDescriptor::Anonymous));

        prefer_credential_candidate(&mut descriptors, Some(b.to_string().as_str()), None);
        assert_eq!(
            descriptors[0],
            CandidateDescriptor::Connection {
                connection_id: b,
                grant_id: None,
            }
        );
        assert_eq!(descriptors.last(), Some(&CandidateDescriptor::Anonymous));
    }
}
