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

use paperclip_db::{NewSecretAccessEvent, SecretRow, Store, ToolConnectionRow};
use serde_json::Value;
use uuid::Uuid;

use super::secrets::SecretProvider;
use super::skill_github_http::{
    ActiveScanGuard, HttpGitHubRead, MSG_DENIED, MSG_PROVIDER_FAILED, SharedGitHubDeps,
};
use super::skill_scan::{GitHubRead, ScanError, ScannedSkillSource};
use crate::auth::Actor;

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
}

impl ResolvedReader {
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
    if !row.enabled || row.status != "active" {
        return false;
    }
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
enum AuditOutcome {
    Success,
    ProviderError,
    VersionMissing,
}

impl AuditOutcome {
    fn parts(&self) -> (&'static str, Option<&'static str>) {
        match self {
            AuditOutcome::Success => ("success", None),
            AuditOutcome::ProviderError => ("failure", Some("provider_error")),
            AuditOutcome::VersionMissing => ("failure", Some("version_missing")),
        }
    }
}

fn access_event(
    company_id: Uuid,
    secret: Option<&SecretRow>,
    actor: &Actor,
    connection_id: Uuid,
    config_path: &str,
    audit: AuditOutcome,
) -> NewSecretAccessEvent {
    let (outcome, error_code) = audit.parts();
    let (actor_type, actor_id) = event_actor(actor);
    NewSecretAccessEvent {
        company_id,
        secret_id: secret.map(|row| row.id),
        user_secret_definition_id: None,
        secret_scope: "company".to_string(),
        version: secret.map(|row| row.version),
        provider: secret
            .map(|row| row.provider.clone())
            .unwrap_or_else(|| "local_encrypted".to_string()),
        responsible_user_id: None,
        credential_owner_user_id: None,
        credential_subject_type: None,
        credential_subject_id: None,
        actor_type,
        actor_id,
        consumer_type: "tool_connection".to_string(),
        consumer_id: connection_id.to_string(),
        config_path: Some(config_path.to_string()),
        issue_id: None,
        heartbeat_run_id: None,
        plugin_id: None,
        outcome: outcome.to_string(),
        error_code: error_code.map(str::to_string),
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
        version_selector: value
            .get("versionSelector")
            .and_then(Value::as_str)
            .map(str::to_string),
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

fn build_reader(
    base_url: &str,
    token: Option<String>,
    connection_id: Option<Uuid>,
    caller: &SkillScanCaller,
    shared: &SharedGitHubDeps,
) -> ResolvedReader {
    let reader = HttpGitHubRead::new_with_shared(
        base_url.to_string(),
        token,
        connection_id.map(|id| id.to_string()),
        None,
        caller.company_id.to_string(),
        caller.caller_id.clone(),
        shared.clone(),
    );
    ResolvedReader {
        connection_id: reader.connection_id().map(str::to_string),
        grant_id: None,
        reader: Arc::new(reader),
    }
}

/// Resolves ONE connection to a ready reader (E41-6 gate +
/// policy, E41-7 selection/fence/decrypt/audit). `Ok(None)`
/// is a candidate-local resolution failure (skip / fall
/// through). An `Err` supplies a sanitized error for
/// exhaustion. Every decrypt attempt records one access event; fence and
/// non-`latest` failures record one failure event and never
/// decrypt.
async fn resolve_connection_reader(
    store: &Store,
    provider: &Arc<dyn SecretProvider>,
    shared: &SharedGitHubDeps,
    base_url: &str,
    caller: &SkillScanCaller,
    actor: &Actor,
    connection_id: Uuid,
) -> Result<Option<ResolvedReader>, ScanError> {
    let row = store
        .get_tool_connection_in_company(caller.company_id, connection_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(row) = row else {
        return Ok(None);
    };
    if !passes_github_gate(&row) || row.credential_policy != "shared" {
        return Ok(None);
    }
    let bindings = store
        .list_tool_connection_secret_bindings(caller.company_id, connection_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(binding) = select_binding(&bindings) else {
        return Ok(None);
    };
    let Some(secret_id) = binding.secret_id else {
        return Ok(None);
    };
    let secret = store
        .get_secret(secret_id)
        .await
        .map_err(|_| provider_abort())?;
    let Some(secret) = secret.filter(|secret| {
        secret.company_id == caller.company_id
            && secret.scope == "company"
            && secret.deleted_at.is_none()
            && secret.status == "active"
    }) else {
        super::secrets::record_secret_access_event(
            store,
            access_event(
                caller.company_id,
                None,
                actor,
                connection_id,
                &binding.config_path,
                AuditOutcome::ProviderError,
            ),
        )
        .await;
        return Ok(None);
    };
    if binding.version_selector.as_deref() != Some("latest") {
        super::secrets::record_secret_access_event(
            store,
            access_event(
                caller.company_id,
                Some(&secret),
                actor,
                connection_id,
                &binding.config_path,
                AuditOutcome::VersionMissing,
            ),
        )
        .await;
        return Ok(None);
    }
    match provider.decrypt(&caller.company_id.to_string(), &secret.ciphertext) {
        Err(_) => {
            super::secrets::record_secret_access_event(
                store,
                access_event(
                    caller.company_id,
                    Some(&secret),
                    actor,
                    connection_id,
                    &binding.config_path,
                    AuditOutcome::ProviderError,
                ),
            )
            .await;
            Err(provider_abort())
        }
        Ok(plaintext) => {
            // GAP-FIX audit integrity: validate the stripped
            // value BEFORE recording success — a plaintext that
            // strips to empty is a failed candidate and must
            // record a provider_error failure, never Success.
            let Some(value) = strip_credential_prefix(&plaintext) else {
                super::secrets::record_secret_access_event(
                    store,
                    access_event(
                        caller.company_id,
                        Some(&secret),
                        actor,
                        connection_id,
                        &binding.config_path,
                        AuditOutcome::ProviderError,
                    ),
                )
                .await;
                return Ok(None);
            };
            super::secrets::record_secret_access_event(
                store,
                access_event(
                    caller.company_id,
                    Some(&secret),
                    actor,
                    connection_id,
                    &binding.config_path,
                    AuditOutcome::Success,
                ),
            )
            .await;
            Ok(Some(build_reader(
                base_url,
                Some(value),
                Some(connection_id),
                caller,
                shared,
            )))
        }
    }
}

/// One lazy scan candidate (GAP-FIX): enough identity to
/// resolve credentials on demand, carrying NO secret
/// material. `Connection` decrypts (with its audit event)
/// only when the scan/probe actually attempts it;
/// `Anonymous` never touches a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateDescriptor {
    Connection(Uuid),
    Anonymous,
}

impl CandidateDescriptor {
    pub fn connection_id(&self) -> Option<Uuid> {
        match self {
            CandidateDescriptor::Connection(id) => Some(*id),
            CandidateDescriptor::Anonymous => None,
        }
    }
}

/// GAP-FIX F5 (upstream `candidates()` chosen-first sort,
/// `skill-source-github-access.ts:52`): move the descriptor
/// matching `chosen_connection_id` (the reader that actually
/// succeeded — `None` selects the anonymous descriptor) to
/// the front, preserving the relative order of the rest.
/// No match leaves the order unchanged.
pub fn rotate_candidate_first(
    descriptors: &mut Vec<CandidateDescriptor>,
    chosen_connection_id: Option<&str>,
) {
    let position = descriptors.iter().position(|descriptor| {
        descriptor
            .connection_id()
            .map(|id| id.to_string())
            .as_deref()
            == chosen_connection_id
    });
    if let Some(index) = position.filter(|index| *index != 0) {
        let chosen = descriptors.remove(index);
        descriptors.insert(0, chosen);
    }
}

/// Upstream `gitHubReadGrantAccess` viewer fence
/// (`tool-access.ts:721-722`): a non-local-trusted board
/// user whose ACTIVE company membership role is `viewer`
/// may not use saved GitHub credentials. Local-implicit
/// (trusted) and nil board users keep the pre-existing
/// route-fenced behaviour (the import `assert` stage owns
/// missing-membership denial); this fence covers the
/// explicit viewer role the resolver can observe. A store
/// failure fails closed (`Err` provider abort) — never
/// decrypts on uncertainty.
async fn board_is_viewer(
    store: &Store,
    caller: &SkillScanCaller,
    actor: &Actor,
) -> Result<bool, ScanError> {
    match actor {
        Actor::Board {
            source: crate::auth::BoardSource::LocalImplicit,
            ..
        } => Ok(false),
        Actor::Board { user_id, .. } if user_id.is_nil() => Ok(false),
        Actor::Board { user_id, .. } => {
            let inputs = store
                .load_authorization_inputs(
                    caller.company_id,
                    "user",
                    &user_id.to_string(),
                    None,
                    None,
                )
                .await
                .map_err(|_| provider_abort())?;
            Ok(inputs.membership.is_some_and(|membership| {
                membership.status == "active" && membership.role.as_deref() == Some("viewer")
            }))
        }
        _ => Ok(false),
    }
}

/// Enumerates lazy scan candidates in order
/// (E41-6/E41-9/E41-10/E41-11) WITHOUT decrypting anything.
/// Agent actors never enumerate board credentials: pinned
/// fails closed with the private-run message before any
/// credential read; unpinned yields the anonymous candidate
/// only (run credentials BLOCKED, B3). GAP-FIX F6 ordering:
/// the agent+pinned private message precedes the pinned-
/// grant fail-closed arm (upstream agent `headers()` throws
/// the private message for any pinned connection), while a
/// non-null pinned grant id still fails closed with zero
/// candidates for every other shape (B1) — never
/// ignored-and-shared. GAP-FIX F7: an active viewer-role
/// board member gets the anonymous candidate only
/// (unpinned) or the upstream viewer refusal (pinned).
/// `Actor::None` errors with the reconnect exhaustion
/// message, never anonymous-with-board-keys.
pub async fn resolve_candidate_descriptors(
    store: &Store,
    caller: &SkillScanCaller,
    actor: &Actor,
    pinned_connection_id: Option<Uuid>,
    pinned_grant_id: Option<&str>,
) -> Result<Vec<CandidateDescriptor>, ScanError> {
    if matches!(actor, Actor::None) {
        return Err(reconnect_error());
    }
    // GAP-FIX F6: agent + pinned answers the private-run
    // message even when a grant id is also pinned.
    if matches!(actor, Actor::Agent { .. }) && pinned_connection_id.is_some() {
        return Err(ScanError::Unprocessable(PRIVATE_AGENT_MESSAGE.to_string()));
    }
    if pinned_grant_id.is_some() {
        return Ok(Vec::new());
    }
    if matches!(actor, Actor::Agent { .. }) {
        return Ok(vec![CandidateDescriptor::Anonymous]);
    }
    if board_is_viewer(store, caller, actor).await? {
        return match pinned_connection_id {
            Some(_) => Err(ScanError::Unprocessable(
                "GitHub access requires an active company member.".to_string(),
            )),
            None => Ok(vec![CandidateDescriptor::Anonymous]),
        };
    }
    if let Some(connection_id) = pinned_connection_id {
        return Ok(vec![CandidateDescriptor::Connection(connection_id)]);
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
    let mut descriptors: Vec<CandidateDescriptor> = rows
        .iter()
        .map(|row| CandidateDescriptor::Connection(row.id))
        .collect();
    descriptors.push(CandidateDescriptor::Anonymous);
    Ok(descriptors)
}

/// Resolves ONE lazy descriptor (GAP-FIX): a connection
/// descriptor decrypts through the E41-6/E41-7 path exactly
/// once per attempt; the anonymous descriptor builds a
/// token-less reader and touches no secret.
pub async fn resolve_descriptor(
    ctx: &SkillScanFallback<'_>,
    descriptor: &CandidateDescriptor,
) -> Result<Option<ResolvedReader>, ScanError> {
    match descriptor {
        CandidateDescriptor::Connection(connection_id) => {
            if !ctx.actor.is_board() || board_is_viewer(ctx.store, ctx.caller, ctx.actor).await? {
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
            )
            .await
        }
        CandidateDescriptor::Anonymous if matches!(ctx.actor, Actor::None) => {
            Err(reconnect_error())
        }
        CandidateDescriptor::Anonymous => Ok(Some(build_reader(
            ctx.base_url,
            None,
            None,
            ctx.caller,
            ctx.shared,
        ))),
    }
}

/// Eager Vec builder over the lazy descriptors (retained
/// for direct callers/tests). GAP-FIX semantics: a
/// candidate-local resolution failure (gate, fence,
/// selection, corrupt/empty decrypt) omits that candidate
/// and preserves order instead of aborting the whole
/// resolution; only enumeration infrastructure errors
/// abort as `Err`.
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
        if let Ok(Some(reader)) = resolve_descriptor(&ctx, descriptor).await {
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
    /// Charge attempts that fail resolution as well as attempts that reach GitHub.
    pub(crate) fn acquire_attempt(&self) -> Result<ActiveScanGuard, ScanError> {
        ActiveScanGuard::acquire(
            &self.shared.limiter,
            &self.caller.company_id.to_string(),
            &self.caller.caller_id,
            true,
        )
    }
}

fn is_denied(err: &ScanError) -> bool {
    matches!(err, ScanError::Unprocessable(msg) if msg == MSG_DENIED)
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
    matches!(err, ScanError::NotFound(_)) || is_denied(err)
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
            let attempt = ctx.acquire_attempt()?;
            let resolved = match resolve_descriptor(ctx, descriptor).await {
                Ok(Some(reader)) => reader,
                Ok(None) => break,
                Err(err) => {
                    last_error = Some(err);
                    break;
                }
            };
            match attempt.run(op(resolved.reader)).await {
                Ok(scan) => return Ok((scan, resolved.connection_id, resolved.grant_id)),
                Err(err) if is_fallthrough(&err) => {
                    let retry = !refreshed && is_denied(&err) && resolved.connection_id.is_some();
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
