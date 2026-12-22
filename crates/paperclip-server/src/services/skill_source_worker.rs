//! Skill-source worker ticker (Phase 33 E33-1..E33-6,
//! Phase 34 E34-15, Phase 42 E42-9..E42-14): periodically
//! claims pending project bindings and due company sources
//! for every active company, authorizes the stored setup
//! OUTSIDE any tx, reserves skill-work budget, scans via
//! the Phase 41 candidate fallback, publishes/links, and
//! stamps guarded terminal outcomes.
//!
//! Recorded divergences (contract E33-1..E33-3, E33-6,
//! E34 D-W1/D-W2/E34-16, E42-12..E42-14):
//! - No delivery-work coordinator / wake-on-adopt /
//!   deadline scheduling: fixed 5000 ms polling (the
//!   literal lives at the `main.rs` spawn site; WIRE lane
//!   spawns after `AppState::new`). Worst-case enqueue
//!   pickup latency is one interval.
//! - Global ordering is company-creation order
//!   (`list_companies` order), NOT upstream global
//!   `nextSyncAt`; per company the arms run pending ->
//!   due -> admit-again (the DB claim op bundles admit,
//!   so the upstream admit-all-first phase is approximated
//!   per company). A busy early company can starve later
//!   ones until its queue drains (bounded by the budget).
//! - Platform re-decides landed in Phase 34 (E34-15):
//!   `project:read` over the stored setup actor (binding
//!   arm only), then `skill_config:update` fatal-except,
//!   then the skill-policy evaluate. Recorded
//!   divergences: D-W1 multi-fault precedence (setup-shape
//!   rules 1-2 run before the platform arms; upstream
//!   `importBinding` decides `project:read` first), E34-16 /
//!   E42-11 403-deactivation deferred (every denial keeps
//!   the retry/error-row shape; no `active=false`).
//! - E42-12: binding scan uses the package fallback
//!   (upstream sync `:210` body wins over the contract
//!   R3 note); due-source scan is plain (upstream
//!   `skill-sources.ts:307`). Existing sources are checked
//!   for provenance before linking. New sources publish
//!   in the same transaction as the lease-guarded link
//!   and initial-work refund.
//! - E42-13: `assertSource` substituted by claim
//!   company-scope + platform decide; `recoverSetup`
//!   activity-log repair skipped (missing setups deny at
//!   authorize); the checkCommit `company.skill_source_checked`
//!   activity is logged via `Store::log_activity` AFTER
//!   the unchanged stamp commits (upstream audits in-tx);
//!   abort-signal stamp classes skipped (no RS abort
//!   sweep). The identity-mismatch stamp fires once
//!   (upstream stamps via refresh catch + sweep skip).
//! - E42-14: publishes as `publish_actor(stored_http_actor)`
//!   (no `PublishActor::System`); scan audit goes to the
//!   `SkillAudit` sink outside any tx.

use std::sync::Arc;
use std::time::Duration;

use paperclip_db::{
    AuthorizationInputs, ClaimedCompanySkillSource, ClaimedSkillSourceBinding,
    NewSkillSourceForPublish, PublishSourceTarget, SkillSourceBindingSettlement,
    SkillSourceProvenance, SkillWorkReserveError, Store, StoreError,
};
use paperclip_domain::{AgentStatus, CompanyStatus};
use serde_json::{Value, json};
use time::{Duration as TimeDuration, OffsetDateTime};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::services::authorization::{
    DecideAction, DecideResource, decide, project_adoption_actor, stored_http_actor,
    stored_setup_decide_actor,
};
use crate::services::secrets::SecretProvider;
use crate::services::skill_github_auth::{
    RECONNECT_MESSAGE, SkillScanFallback, is_fallthrough, prefer_credential_candidate,
    resolve_candidate_descriptors, scan_caller, scan_with_fallback,
};
use crate::services::skill_github_http::SharedGitHubDeps;
use crate::services::skill_policy::{SkillPolicyPrincipal, evaluate};
use crate::services::skill_publish::{
    PublishServiceError, PublishServiceInput, new_skill_key, publish_actor,
    publish_skill_source_scan,
};
use crate::services::skill_scan::{
    GitHubRead, PackageMode, ScanError, ScanInput, ScanOptions, ScannedSkillSource, SkillAudit,
    scan_github_skills, scan_github_skills_with_package_fallback,
};

/// Claimed bindings per sweep across all companies
/// (E33-3/E42-9): upstream selects at most 10 pending
/// globally per pass (`skill-source-sync.ts:264`). The
/// due arm shares one global budget of the same size
/// across the sweep (GAP-FIX REV-security F4 /
/// REV-correctness F4; upstream global due `LIMIT 10`
/// at `:271`, contract "up to 20 ops/sweep").
pub const SWEEP_BUDGET: usize = 10;

/// E33-6 rule 1 verbatim (upstream `skill-source-sync.ts:120`).
const AGENT_SETUP_DENY: &str =
    "Choose a GitHub connection to authorize this agent-created repository.";
/// E33-6 rule 2 verbatim (upstream `skill-source-sync.ts:108`).
const MISSING_SETUP_DENY: &str = "Choose a GitHub connection to enable automatic updates.";
const SETUP_USER_UNAVAILABLE: &str = "The person who connected this source no longer has company access. Choose another GitHub connection.";
const SETUP_AGENT_UNAVAILABLE: &str =
    "The agent who connected this source is unavailable. Choose a GitHub connection.";
/// E33-6 rule 3 verbatim (upstream `skill-source-sync.ts:143`).
const POLICY_DENY: &str = "Automatic skill updates are denied by company policy.";
/// E34-15 arm 3 verbatim (upstream `skill-source-sync.ts:204`).
const PROJECT_ACCESS_DENY: &str =
    "Project access changed. Choose an authorized GitHub connection to retry.";
/// E34-15 arm 4 verbatim (upstream `skill-source-sync.ts:140`).
const PLATFORM_DENY: &str = "Automatic skill updates are unavailable for the setup identity.";
/// Initial-budget limited message verbatim
/// (`skill-source-import-budget.ts:18`).
const INITIAL_LIMITED_MSG: &str =
    "Automatic repository import is temporarily limited. It will resume when work credits refill.";
/// Automatic-budget limited message verbatim
/// (`skill-source-refresh-budget.ts:24`).
const AUTOMATIC_LIMITED_MSG: &str = "Automatic refresh is temporarily limited. Use Refresh now, or wait for automatic updates to resume.";
/// Repository-identity conflict verbatim
/// (`skill-sources.ts:282,310`).
const IDENTITY_MSG: &str =
    "The repository at this URL has changed identity. Add it as a new source.";
/// Binding catch-all verbatim (`skill-source-sync.ts:247`).
const BINDING_GENERIC_MSG: &str = "Skill import failed. Retry from Skills.";
/// Source catch-all verbatim (`skill-sources.ts:348`).
const SOURCE_GENERIC_MSG: &str = "Refresh failed. The installed skills were kept. Try again.";
/// Oversized-degradation guard verbatim
/// (`skill-sources.ts:321`, GAP-FIX C-F2).
const OVERSIZED_MSG: &str = "The repository exceeds the supported package size. Installed repository skills and their dependencies were kept. Reduce the repository package size before refreshing.";
/// Provider-unconfigured stamp (E42-9 pinned posture).
const PROVIDER_UNAVAILABLE_MSG: &str = "Skill source worker is unavailable.";
/// Reserve/unchanged CAS conflict verbatim
/// (`skill-source-refresh-budget.ts:33`, `skill-sources.ts:295`).
const REFRESH_CHANGED_MSG: &str = "Source refresh changed. Try again.";
/// Legacy-dependency disable prefix (`skill-sources.ts:289` LIKE).
const LEGACY_DEPENDENCY_PREFIX: &str =
    "This skill depends on files that its imported package cannot provide.";

/// Worker dependencies (E42-9): the shared GitHub client/
/// limiter deps, the API base URL, the scan audit sink,
/// and the secret provider (`None` = every claimed row
/// stamps unavailable, per-row, sweep continues).
#[derive(Clone)]
pub struct SkillWorkerDeps {
    pub shared: SharedGitHubDeps,
    pub base_url: String,
    pub audit: Arc<dyn SkillAudit>,
    pub provider: Option<Arc<dyn SecretProvider>>,
}

/// One worker sweep outcome (E42-9, mirrors upstream
/// `{imported, checked}`, `skill-source-sync.ts:301`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct WorkerSweepOutcome {
    pub imported: usize,
    pub checked: usize,
}

/// Errors returned by the skill-source worker service.
#[derive(Debug, thiserror::Error)]
pub enum SkillWorkerError {
    #[error("store error: {0}")]
    Store(#[from] StoreError),
}

fn fmt_stamp(value: OffsetDateTime) -> String {
    // Canonical form mirroring the DB house `fmt_time`:
    // UTC, fixed millisecond width, trailing Z (lexical
    // order equals chronological order).
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

/// Retry scheduling (E42-4, verbatim `skill-source-retry.ts:2-9`):
/// `backoff = min(3600000, 300000 * 2^min(fc,4))`; a finite
/// provider delay is honored as `max(backoff,
/// min(86400000, delay))`. Callers pass the PRE-increment
/// failure count, so the first failure schedules +5min.
/// The automatic-budget `retryAfterSeconds` quirk lives at
/// the call sites (limited-automatic maps to `None`).
pub fn skill_source_retry_at(
    provider_delay_ms: Option<i64>,
    pre_failure_count: i64,
    now: OffsetDateTime,
) -> String {
    let exponent = pre_failure_count.clamp(0, 4) as u32;
    let backoff = (300_000_i64 << exponent).min(3_600_000);
    let delay = match provider_delay_ms {
        Some(delay) => backoff.max(delay.min(86_400_000)),
        None => backoff,
    };
    fmt_stamp(now + TimeDuration::milliseconds(delay))
}

/// Provider-delay extraction (E42-4): only
/// `TooManyRequests` carries a delay (`seconds * 1000`).
fn scan_delay(err: &ScanError) -> Option<i64> {
    match err {
        ScanError::TooManyRequests {
            retry_after_seconds,
            ..
        } => Some((*retry_after_seconds as i64).saturating_mul(1_000)),
        _ => None,
    }
}

/// Stamp message for a scan failure (E42-12 step 8):
/// client-safe scan messages verbatim; provider/deferred/
/// cancelled collapse to the arm's generic message
/// (upstream sanitizes status-less errors verbatim,
/// `skill-source-sync.ts:247` / `skill-sources.ts:348`).
fn scan_stamp_message(err: &ScanError, generic: &str) -> String {
    match err {
        ScanError::Provider(_) | ScanError::Deferred | ScanError::Cancelled => generic.to_owned(),
        _ => err.to_string(),
    }
}

/// Skill-policy principal for a stored setup (shared by
/// the locator-level authorize and the GAP-FIX C-F3
/// per-candidate authorize): agent principal only on the
/// source arm with an agent setup, else board.
fn skill_policy_principal(
    project: Option<Uuid>,
    refresh_agent_id: Option<&str>,
    agent_role: Option<&str>,
    refresh_user_id: Option<&str>,
) -> SkillPolicyPrincipal {
    match (project, refresh_agent_id) {
        // Run-identity D13–D16: the stored setup agent's
        // role loads into the policy principal (TS
        // `skillSourceSetupContext` resolveAgentPrincipal).
        (None, Some(agent_id)) => {
            SkillPolicyPrincipal::agent(agent_id, agent_role.map(str::to_owned))
        }
        _ => SkillPolicyPrincipal::board(refresh_user_id.unwrap_or("board")),
    }
}

/// Per-candidate skill-policy authorize (GAP-FIX C-F3,
/// upstream `authorizeScan` `skill-sources.ts:104-112` and
/// the create loop `:238-241`): same evaluate + verbatim
/// denial as the locator-level arm, over a resource
/// carrying the candidate identity.
fn authorize_skill_candidate(
    policy: &Value,
    principal: &SkillPolicyPrincipal,
    action: &str,
    resource: Value,
) -> Result<(), String> {
    let decision = evaluate(policy, principal, action, &resource);
    if decision.get("allowed").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(POLICY_DENY.to_owned())
    }
}

/// Oversized-degradation guard predicate (GAP-FIX C-F2,
/// upstream `skill-sources.ts:311-322` over the stored
/// detail): a `repository`-mode source whose fresh scan
/// degraded to `skills` mode or a repository subset must
/// keep its installed skills when installed files would
/// be omitted (subset: file absent from the scan;
/// skills-mode: installed file outside the entry root)
/// or when a scanned skill references outside files.
#[allow(clippy::too_many_arguments)]
fn oversized_refresh_guard_trips(
    stored_package_mode: &str,
    scan_is_skills: bool,
    scan_subset: bool,
    has_references: bool,
    entries: &[Value],
    stored_package_files: &[String],
    included_files: &std::collections::HashSet<String>,
) -> bool {
    if stored_package_mode != "repository" || !(scan_is_skills || scan_subset) {
        return false;
    }
    let installed: Vec<&Value> = entries
        .iter()
        .filter(|entry| entry.get("skillId").is_some_and(|value| !value.is_null()))
        .collect();
    if installed.is_empty() {
        return false;
    }
    let omitted = installed.iter().any(|entry| {
        let root = entry
            .get("path")
            .and_then(Value::as_str)
            .map(|path| match path.rfind('/') {
                Some(index) => &path[..index],
                None => ".",
            })
            .unwrap_or(".");
        stored_package_files.iter().any(|file| {
            if scan_subset {
                !included_files.contains(file)
            } else {
                root != "." && !file.starts_with(&format!("{root}/"))
            }
        })
    });
    omitted || (scan_is_skills && has_references)
}

/// Derive `owner/repo` from a GitHub repository URL
/// (GAP-FIX C-F5): https/ssh/scp-style shapes, `.git`
/// suffix and trailing slashes stripped. `None` when no
/// two-segment path follows a `github.com` host.
fn parse_github_full_name(repository_url: &str) -> Option<String> {
    let url = repository_url.trim();
    let path = if let Some(rest) = url.split_once("://").map(|(_, rest)| rest) {
        rest.split_once('/')?.1
    } else if let Some((_, after_colon)) = url.split_once(':') {
        after_colon
    } else {
        url
    };
    let mut segments = path.trim_matches('/').split('/');
    let owner = segments.next().filter(|text| !text.is_empty())?;
    let repo = segments.next().filter(|text| !text.is_empty())?;
    let repo = repo.strip_suffix(".git").unwrap_or(repo);
    if repo.is_empty() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

/// Stored-setup authorization (E42-11, generalizes the
/// landed Phase 33/34 `authorize_binding`): rules in
/// order — agent-setup deny, missing-setup deny,
/// `project:read` (binding arm only), platform
/// `skill_config:update` fatal-except, then the
/// skill-policy evaluate (`skills.import` on the binding
/// arm, `skills.update` on the source arm; board
/// principal, or agent principal for source-arm agent
/// setups). The binding arm passes the landed call
/// shape/values exactly (rules 1-4, verbatim strings).
/// Pure and synchronous over snapshot inputs; the caller
/// holds NO tx (post-claim).
#[allow(clippy::too_many_arguments)]
fn authorize_worker_setup(
    policy: &Value,
    company_id: Uuid,
    refresh_user_id: Option<&str>,
    refresh_agent_id: Option<&str>,
    agent_role: Option<&str>,
    refresh_local_trusted: bool,
    connection_id: Option<&str>,
    refresh_grant_id: Option<&str>,
    inputs: &AuthorizationInputs,
    project: Option<Uuid>,
    action: &str,
    locator: &str,
) -> Result<(), String> {
    // GAP-FIX C-F8 (upstream JS-falsy, `sync.ts:102-108`):
    // empty-string setup ids are missing setups, not
    // principals. Normalize before every rule below.
    let refresh_user_id = refresh_user_id.filter(|text| !text.is_empty());
    let refresh_agent_id = refresh_agent_id.filter(|text| !text.is_empty());
    if let Some(agent_id) = refresh_agent_id {
        // Rule 1 splits by arm (E42-11): binding arm
        // denies every agent setup; the source arm allows
        // agent setups ONLY with both a connection and a
        // grant pinned (upstream sync `:120`, JS-falsy
        // empty strings deny).
        let grantless =
            matches!(connection_id, None | Some("")) || matches!(refresh_grant_id, None | Some(""));
        if project.is_some() || grantless {
            return Err(AGENT_SETUP_DENY.to_owned());
        }
        let _ = agent_id;
    }
    if refresh_user_id.is_none() && !refresh_local_trusted {
        return Err(MISSING_SETUP_DENY.to_owned());
    }
    // GAP-FIX REV-security F2/F3: an active viewer-role
    // board setup never publishes on either worker arm.
    // `membership_active` ignores role and the resolver
    // downgrades an observed viewer to anonymous-only,
    // which would attribute anonymous content to the
    // viewer. The snapshot membership is loaded by the
    // stored string id, so this also covers non-UUID
    // stored ids whose HTTP projection collapses to the
    // nil board (the F3 nil-fence bypass). Local-trusted
    // setups keep their short-circuit.
    if refresh_agent_id.is_none()
        && !refresh_local_trusted
        && inputs.membership.as_ref().is_some_and(|membership| {
            membership.status == "active" && membership.role.as_deref() == Some("viewer")
        })
    {
        return Err(PLATFORM_DENY.to_owned());
    }
    let actor = if project.is_some() {
        project_adoption_actor(refresh_user_id, refresh_local_trusted)
    } else {
        stored_setup_decide_actor(
            company_id,
            refresh_user_id,
            refresh_agent_id,
            refresh_local_trusted,
        )
    };
    if let Some(project_id) = project {
        let project_decision = decide(
            &actor,
            DecideAction::ProjectRead,
            &DecideResource::Project {
                company_id,
                project_id: Some(project_id),
            },
            inputs,
        );
        if !project_decision.allowed {
            return Err(PROJECT_ACCESS_DENY.to_owned());
        }
    }
    let platform_decision = decide(
        &actor,
        DecideAction::SkillConfigUpdate,
        &DecideResource::Company { company_id },
        inputs,
    );
    if !platform_decision.allowed
        && !matches!(
            platform_decision.reason,
            "deny_no_grant" | "deny_missing_consent" | "deny_missing_grant"
        )
    {
        return Err(PLATFORM_DENY.to_owned());
    }
    let principal = skill_policy_principal(project, refresh_agent_id, agent_role, refresh_user_id);
    let resource = json!({
        "sourceType": "git",
        "sourceLocator": locator,
    });
    let decision = evaluate(policy, &principal, action, &resource);
    if decision.get("allowed").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(POLICY_DENY.to_owned())
    }
}

/// Binding terminal error stamp (E42-7 op 2): lease
/// cleared, `failure_count+1`, `next_sync_at` from the
/// E42-4 scheduler over the snapshot pre-count. A lost
/// CAS race (concurrent owner) or a store failure is
/// logged and swallowed — the sweep continues.
#[allow(clippy::too_many_arguments)]
async fn stamp_binding_error(
    store: &Store,
    company_id: Uuid,
    binding_id: Uuid,
    lease_token: &str,
    pre_failure_count: i64,
    now: OffsetDateTime,
    message: &str,
    delay_ms: Option<i64>,
) {
    let next_sync_at = skill_source_retry_at(delay_ms, pre_failure_count, now);
    if let Err(err) = store
        .write_claimed_skill_source_binding_error(
            company_id,
            binding_id,
            lease_token,
            message,
            &next_sync_at,
        )
        .await
    {
        tracing::error!(error = %err, "skill source binding error stamp failed");
    }
}

/// Source terminal error stamp (E42-7 op 3): revision +
/// token guarded; same swallow-and-continue posture as
/// the binding stamp.
#[allow(clippy::too_many_arguments)]
async fn stamp_source_error(
    store: &Store,
    company_id: Uuid,
    source_id: Uuid,
    lease_token: &str,
    expected_revision: i64,
    pre_failure_count: i64,
    now: OffsetDateTime,
    message: &str,
    delay_ms: Option<i64>,
) {
    let next_sync_at = skill_source_retry_at(delay_ms, pre_failure_count, now);
    if let Err(err) = store
        .write_skill_source_worker_error(
            company_id,
            source_id,
            lease_token,
            expected_revision,
            message,
            &next_sync_at,
        )
        .await
    {
        tracing::error!(error = %err, "skill source worker error stamp failed");
    }
}

/// Publish outcome mapping for worker stamps (E42-12
/// step 8): client-safe service messages verbatim;
/// store failures log detail server-side and stamp the
/// arm's generic message.
fn publish_stamp_message(err: &PublishServiceError, generic: &str) -> String {
    match err {
        PublishServiceError::Store(detail) => {
            tracing::error!(error = %detail, "skill source publish failed");
            generic.to_owned()
        }
        other => other.to_string(),
    }
}

fn package_mode_str(mode: Option<PackageMode>) -> &'static str {
    match mode {
        Some(PackageMode::Repository) => "repository",
        _ => "skills",
    }
}

// An unusable stored pin is a failed authorization, not an unpinned scan.
// A grant without its connection is ambiguous even when grants are available.
fn stored_connection_pin(
    connection_id: Option<&str>,
    grant_id: Option<&str>,
) -> Result<Option<Uuid>, &'static str> {
    match connection_id {
        Some(value) => Uuid::parse_str(value)
            .map(Some)
            .map_err(|_| RECONNECT_MESSAGE),
        None if grant_id.is_some() => Err(RECONNECT_MESSAGE),
        None => Ok(None),
    }
}

/// Binding flow (E42-12, mirrors upstream sync `:195-253`
/// over the DB-lane claim/link ops): authorize ->
/// enumerate -> reserve -> scan+fallback -> existing-source
/// lookup/link-only OR Insert publish (with conflict
/// re-lookup) -> link and conditional settle. Returns
/// true iff the binding linked (`imported++` upstream).
/// Every failure stamps N3 and returns false; a lost
/// link CAS (`false` from the link op) is silent.
async fn process_binding(
    store: &Store,
    deps: &SkillWorkerDeps,
    provider: &Arc<dyn SecretProvider>,
    policy: &Value,
    claimed: &ClaimedSkillSourceBinding,
    now: OffsetDateTime,
) -> bool {
    let auth = &claimed.auth;
    let token = claimed.lease_token.as_str();
    macro_rules! fail {
        ($message:expr, $delay:expr) => {{
            stamp_binding_error(
                store,
                auth.company_id,
                auth.binding_id,
                token,
                auth.failure_count,
                now,
                &$message,
                $delay,
            )
            .await;
            return false;
        }};
    }
    // 1. Authorize outside any tx (E42-11 binding arm).
    if let Err(message) = authorize_worker_setup(
        policy,
        auth.company_id,
        auth.refresh_user_id.as_deref(),
        auth.refresh_agent_id.as_deref(),
        None,
        auth.refresh_local_trusted,
        auth.connection_id.as_deref(),
        auth.refresh_grant_id.as_deref(),
        &auth.inputs,
        Some(auth.project_id),
        "skills.import",
        &auth.repository_url,
    ) {
        fail!(message, None);
    }
    // 2. Enumerate without touching credentials. Unlike upstream sync
    // :208-210, a row with zero candidates keeps its work credits.
    let actor = stored_http_actor(auth.refresh_user_id.as_deref(), auth.refresh_local_trusted);
    let caller = scan_caller(&actor, auth.company_id);
    let pinned = match stored_connection_pin(
        auth.connection_id.as_deref(),
        auth.refresh_grant_id.as_deref(),
    ) {
        Ok(pinned) => pinned,
        Err(message) => fail!(message, None),
    };
    let descriptors = match resolve_candidate_descriptors(
        store,
        &caller,
        &actor,
        pinned,
        auth.refresh_grant_id.as_deref(),
    )
    .await
    {
        Ok(descriptors) => descriptors,
        Err(err) => {
            let delay = scan_delay(&err);
            fail!(scan_stamp_message(&err, BINDING_GENERIC_MSG), delay);
        }
    };
    if descriptors.is_empty() {
        fail!(RECONNECT_MESSAGE, None);
    }
    // 3. Charge before any credential resolution (E42-2).
    let now_str = fmt_stamp(now);
    match store
        .reserve_initial_skill_work(auth.company_id, auth.binding_id, token, &now_str)
        .await
    {
        Ok(()) => {}
        Err(SkillWorkReserveError::LimitedInitial { retry_after_ms }) => {
            fail!(INITIAL_LIMITED_MSG, Some(retry_after_ms));
        }
        Err(SkillWorkReserveError::Conflict(message)) => {
            fail!(message, None);
        }
        Err(SkillWorkReserveError::LimitedAutomatic { .. }) => {
            fail!(BINDING_GENERIC_MSG, None);
        }
        Err(SkillWorkReserveError::Store(err)) => {
            tracing::error!(error = %err, "initial skill work reserve failed");
            fail!(BINDING_GENERIC_MSG, None);
        }
    }
    // 4. Scan + fallback (package fallback per upstream
    // sync `:210`; no ref-probe loop on this arm).
    let ctx = SkillScanFallback {
        store,
        provider,
        shared: &deps.shared,
        base_url: &deps.base_url,
        caller: &caller,
        actor: &actor,
    };
    let audit = Arc::clone(&deps.audit);
    let input = ScanInput {
        package_mode: Some(PackageMode::Repository),
        repository_url: auth.repository_url.clone(),
        tracking_ref: auth.tracking_ref.clone(),
        commit_sha: None,
        only_skill_path: None,
    };
    let scanned = scan_with_fallback(&ctx, descriptors, |reader: Arc<dyn GitHubRead>| {
        let input = input.clone();
        let audit: Arc<dyn SkillAudit> = Arc::clone(&audit);
        let options = ScanOptions::default();
        async move {
            scan_github_skills_with_package_fallback(&input, &*reader, &*audit, &options).await
        }
    })
    .await;
    let scanned = match scanned {
        Ok(scanned) => scanned,
        Err(err) => {
            let delay = scan_delay(&err);
            fail!(scan_stamp_message(&err, BINDING_GENERIC_MSG), delay);
        }
    };
    finish_binding_scan(store, policy, claimed, now, scanned).await
}

async fn finish_binding_scan(
    store: &Store,
    policy: &Value,
    claimed: &ClaimedSkillSourceBinding,
    now: OffsetDateTime,
    (scan, chosen_connection_id, chosen_grant_id): (
        ScannedSkillSource,
        Option<String>,
        Option<String>,
    ),
) -> bool {
    let auth = &claimed.auth;
    let token = claimed.lease_token.as_str();
    macro_rules! fail {
        ($message:expr, $delay:expr) => {{
            stamp_binding_error(
                store,
                auth.company_id,
                auth.binding_id,
                token,
                auth.failure_count,
                now,
                &$message,
                $delay,
            )
            .await;
            return false;
        }};
    }
    // Refund only for a full repository scan (sync :243).
    let (download, scanned_bytes) =
        if scan.package_mode == Some(PackageMode::Skills) || scan.repository_subset == Some(true) {
            (None, None)
        } else {
            (scan.download_bytes, Some(scan.scan_bytes))
        };
    // 5/6. Existing-source lookup (E42-7 op 5); FOUND ->
    // re-authorize + link-only, NOT FOUND -> Insert
    // publish with conflict re-lookup fallback.
    let repository_url = scan.repository_url.clone();
    let repository_id = scan.repository_id.clone();
    let existing = match store
        .get_company_skill_source_by_repository_ref(
            auth.company_id,
            &repository_url,
            auth.tracking_ref.as_deref(),
        )
        .await
    {
        Ok(row) => row,
        Err(err) => {
            tracing::error!(error = %err, "existing skill source lookup failed");
            fail!(BINDING_GENERIC_MSG, None);
        }
    };
    let inputs = match store
        .load_authorization_inputs(
            auth.company_id,
            "user",
            auth.refresh_user_id.as_deref().unwrap_or_default(),
            None,
            Some(auth.project_id),
        )
        .await
    {
        Ok(inputs) => inputs,
        Err(err) => {
            tracing::error!(error = %err, "binding authorization inputs load failed");
            fail!(BINDING_GENERIC_MSG, None);
        }
    };
    let locator = existing
        .as_ref()
        .and_then(|row| row.repository_url.as_deref())
        .unwrap_or(&repository_url);
    if let Err(message) = authorize_worker_setup(
        policy,
        auth.company_id,
        auth.refresh_user_id.as_deref(),
        auth.refresh_agent_id.as_deref(),
        None,
        auth.refresh_local_trusted,
        auth.connection_id.as_deref(),
        auth.refresh_grant_id.as_deref(),
        &inputs,
        Some(auth.project_id),
        "skills.import",
        locator,
    ) {
        fail!(message, None);
    }
    let source_id = if let Some(row) = existing {
        row.id
    } else {
        // 6. Insert publish (source id minted up front;
        // the connection and grant come from the winning reader).
        let source_id = Uuid::new_v4();
        let actor = stored_http_actor(auth.refresh_user_id.as_deref(), auth.refresh_local_trusted);
        let (pub_actor, audit_actor_type, audit_actor_id) =
            match publish_actor(&actor, auth.company_id) {
                Ok(parts) => parts,
                Err(err) => {
                    tracing::error!(error = %err, "worker publish actor derivation failed");
                    fail!(BINDING_GENERIC_MSG, None);
                }
            };
        // `publish_actor` returns `ApiError` (no Display
        // bind); the match above borrows it only for the
        // log line, which formats via Display in scope.
        let selected_paths: Vec<String> = scan.candidates.iter().map(|c| c.path.clone()).collect();
        // GAP-FIX C-F3 (upstream create loop
        // `skill-sources.ts:238-241`): per-candidate
        // `skills.import` authorize over the minted
        // skill key before publishing.
        let principal = skill_policy_principal(
            Some(auth.project_id),
            auth.refresh_agent_id
                .as_deref()
                .filter(|text| !text.is_empty()),
            None,
            auth.refresh_user_id
                .as_deref()
                .filter(|text| !text.is_empty()),
        );
        for candidate in &scan.skills {
            if !selected_paths.contains(&candidate.path) || candidate.error.is_some() {
                continue;
            }
            let resource = json!({
                "sourceType": "git",
                "sourceLocator": scan.repository_url,
                "skillKey": new_skill_key(
                    &scan.repository_id,
                    source_id,
                    0,
                    &candidate.path,
                    &candidate.name,
                ),
            });
            if let Err(message) =
                authorize_skill_candidate(policy, &principal, "skills.import", resource)
            {
                fail!(message, None);
            }
        }
        let target = PublishSourceTarget::InsertForBinding {
            source: NewSkillSourceForPublish {
                id: source_id,
                repository_id: Some(scan.repository_id.clone()),
                repository_url: scan.repository_url.clone(),
                full_name: scan.full_name.clone(),
                package_mode: package_mode_str(scan.package_mode).to_owned(),
                // GAP-FIX C-F1 (upstream `skill-sources.ts:248`):
                // a HEAD-tracked binding stores `HEAD`, not the
                // resolved default branch name, so later default
                // branch renames keep following HEAD.
                tracking_ref: if auth.tracking_ref.as_deref() == Some("HEAD") {
                    "HEAD".to_owned()
                } else {
                    scan.tracking_ref.clone()
                },
                connection_id: chosen_connection_id,
                access_scope: "projects".to_owned(),
                import_new_skills: true,
                refresh_user_id: auth.refresh_user_id.clone(),
                refresh_agent_id: auth.refresh_agent_id.clone(),
                refresh_local_trusted: auth.refresh_local_trusted,
                refresh_grant_id: chosen_grant_id.clone(),
            },
            settlement: SkillSourceBindingSettlement {
                binding_id: auth.binding_id,
                lease_token: token.to_owned(),
                download_bytes: download,
                scan_bytes: scanned_bytes,
            },
        };
        let published = publish_skill_source_scan(
            store,
            PublishServiceInput {
                company_id: auth.company_id,
                target,
                scan,
                selected_paths,
                excluded_folders: vec![],
                selection_reviewed: true,
                actor: pub_actor,
                audit_actor_type,
                audit_actor_id,
                chosen_grant_id,
            },
        )
        .await;
        match published {
            Ok(_) => return true,
            Err(PublishServiceError::BindingClaimLost) => return false,
            Err(PublishServiceError::Conflict(conflict_message)) => {
                // Concurrent creator won (sync `:223-228`):
                // re-lookup, then link-only below.
                let concurrent = match store
                    .get_company_skill_source_by_repository_ref(
                        auth.company_id,
                        &repository_url,
                        auth.tracking_ref.as_deref(),
                    )
                    .await
                {
                    Ok(row) => row,
                    Err(err) => {
                        tracing::error!(error = %err, "concurrent skill source lookup failed");
                        fail!(BINDING_GENERIC_MSG, None);
                    }
                };
                match concurrent {
                    Some(row) => row.id,
                    None => {
                        fail!(conflict_message, None);
                    }
                }
            }
            Err(err) => {
                let message = publish_stamp_message(&err, BINDING_GENERIC_MSG);
                fail!(message, None);
            }
        }
    };
    match store
        .link_claimed_skill_source_binding_and_settle(
            auth.company_id,
            auth.binding_id,
            token,
            source_id,
            Some(&SkillSourceProvenance {
                repository_url: &repository_url,
                tracking_ref: auth.tracking_ref.as_deref(),
                repository_id: &repository_id,
            }),
            download,
            scanned_bytes,
        )
        .await
    {
        Ok(linked) => linked,
        // A removed or changed source tells the user why (upstream `:247`).
        Err(StoreError::Conflict(message)) => fail!(message, None),
        Err(err) => {
            tracing::error!(error = %err, "binding link failed");
            // The lease may still be ours: stamp the
            // failure so the row does not strand claimed.
            fail!(BINDING_GENERIC_MSG, None);
        }
    }
}

/// `encodeURIComponent` subset for probe ref segments
/// (unreserved set per ECMA-262): branch/tag names with
/// `/` encode to `%2F` like the routes probe loop.
fn encode_uri_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z'
            | b'a'..=b'z'
            | b'0'..=b'9'
            | b'-'
            | b'_'
            | b'.'
            | b'!'
            | b'~'
            | b'*'
            | b'\''
            | b'('
            | b')' => out.push(byte as char),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Due-source flow (E42-13, mirrors upstream sync
/// `:267-302` + `skill-sources.ts:263-354` over the
/// DB-lane claim/stamp ops): authorize (source arm) ->
/// checkCommit probe loop with unchanged fast path ->
/// reserve automatic -> plain scan+fallback (probe
/// winner rotated first) -> settle automatic BEFORE
/// publish -> identity recheck -> union selection ->
/// publish Existing. Returns true iff checked
/// (unchanged stamp or publish success landed).
async fn process_source(
    store: &Store,
    deps: &SkillWorkerDeps,
    provider: &Arc<dyn SecretProvider>,
    policy: &Value,
    src: &ClaimedCompanySkillSource,
    now: OffsetDateTime,
) -> bool {
    let token = src.lease_token.as_str();
    macro_rules! fail {
        ($message:expr, $delay:expr) => {{
            stamp_source_error(
                store,
                src.company_id,
                src.source_id,
                token,
                src.revision,
                src.failure_count,
                now,
                &$message,
                $delay,
            )
            .await;
            return false;
        }};
    }
    // 1. Load inputs post-claim (agent shape mirrors the
    // claim loader: responsible filtered `local-board`),
    // then authorize on the source arm (`skills.update`).
    let setup_user = src.refresh_user_id.as_deref().filter(|id| !id.is_empty());
    let setup_agent = src.refresh_agent_id.as_deref().filter(|id| !id.is_empty());
    if !src.refresh_local_trusted && setup_user.is_none() {
        fail!(MISSING_SETUP_DENY, None);
    }
    let inputs = match setup_agent {
        Some(agent_id) => {
            let responsible = setup_user.filter(|user_id| *user_id != "local-board");
            store
                .load_authorization_inputs(src.company_id, "agent", agent_id, responsible, None)
                .await
        }
        None => {
            store
                .load_authorization_inputs(
                    src.company_id,
                    "user",
                    setup_user.unwrap_or_default(),
                    None,
                    None,
                )
                .await
        }
    };
    let inputs = match inputs {
        Ok(inputs) => inputs,
        Err(err) => {
            tracing::error!(error = %err, "source authorization inputs load failed");
            fail!(SOURCE_GENERIC_MSG, None);
        }
    };
    // The trust of the setup identity is checked before selecting a reader.
    if !src.refresh_local_trusted {
        let active_user = if setup_agent.is_some() {
            inputs.responsible.as_ref().is_some_and(|user| {
                user.user_exists
                    && user
                        .membership
                        .as_ref()
                        .is_some_and(|row| row.status == "active")
            })
        } else {
            inputs.principal_user_exists == Some(true)
                && inputs
                    .membership
                    .as_ref()
                    .is_some_and(|row| row.status == "active")
        };
        if !active_user {
            fail!(SETUP_USER_UNAVAILABLE, None);
        }
    }
    let mut setup_agent_role: Option<String> = None;
    if let Some(agent_id) = setup_agent {
        let Ok(id) = Uuid::parse_str(agent_id) else {
            fail!(SETUP_AGENT_UNAVAILABLE, None);
        };
        match store.get_agent(id).await {
            Ok(agent)
                if agent.company_id == src.company_id
                    && agent.status != AgentStatus::Terminated =>
            {
                setup_agent_role = Some(agent.role.as_str().to_owned());
            }
            Ok(_) | Err(StoreError::NotFound(_)) => fail!(SETUP_AGENT_UNAVAILABLE, None),
            Err(err) => {
                tracing::error!(error = %err, "source setup agent load failed");
                fail!(SOURCE_GENERIC_MSG, None);
            }
        }
    }
    if let Err(message) = authorize_worker_setup(
        policy,
        src.company_id,
        setup_user,
        setup_agent,
        setup_agent_role.as_deref(),
        src.refresh_local_trusted,
        src.connection_id.as_deref(),
        src.refresh_grant_id.as_deref(),
        &inputs,
        None,
        "skills.update",
        &src.repository_url,
    ) {
        fail!(message, None);
    }
    // 2. Resolution shared by the probe loop and the scan.
    let actor = stored_http_actor(src.refresh_user_id.as_deref(), src.refresh_local_trusted);
    let caller = scan_caller(&actor, src.company_id);
    let pinned = match stored_connection_pin(
        src.connection_id.as_deref(),
        src.refresh_grant_id.as_deref(),
    ) {
        Ok(pinned) => pinned,
        Err(message) => fail!(message, None),
    };
    let descriptors = match resolve_candidate_descriptors(
        store,
        &caller,
        &actor,
        pinned,
        src.refresh_grant_id.as_deref(),
    )
    .await
    {
        Ok(descriptors) => descriptors,
        Err(err) => {
            let delay = scan_delay(&err);
            fail!(scan_stamp_message(&err, SOURCE_GENERIC_MSG), delay);
        }
    };
    // Upstream reserves before scanning a changed source. A source with
    // no credential candidates has no scan to reserve for.
    if descriptors.is_empty() {
        fail!(RECONNECT_MESSAGE, None);
    }
    let ctx = SkillScanFallback {
        store,
        provider,
        shared: &deps.shared,
        base_url: &deps.base_url,
        caller: &caller,
        actor: &actor,
    };
    // 3. checkCommit gate (E42-13 step 2): only with a
    // stored repository identity + last scan commit +
    // full_name. Probe loop over the descriptors with
    // the shared E41-8 fallthrough predicate; the winner
    // rotates first for the scan below.
    let has_identity = src
        .repository_id
        .as_deref()
        .is_some_and(|text| !text.is_empty());
    let has_last_commit = src
        .last_scan_commit
        .as_deref()
        .is_some_and(|text| !text.is_empty());
    // GAP-FIX C-F5: the upstream gate needs only identity
    // + last commit (`skill-sources.ts:280`); derive the
    // probe path from the repository URL when the stored
    // full name is NULL instead of skipping the probe.
    let derived_full_name = parse_github_full_name(&src.repository_url);
    let full_name = src
        .full_name
        .as_deref()
        .filter(|text| !text.is_empty())
        .or(derived_full_name.as_deref());
    let mut probe_chosen: Option<(Option<String>, Option<String>)> = None;
    if has_identity
        && has_last_commit
        && let Some(full_name) = full_name
    {
        let stored_repo_id = src.repository_id.as_deref().unwrap_or_default();
        let stored_commit = src.last_scan_commit.as_deref().unwrap_or_default();
        let cancel = CancellationToken::new();
        let mut last_error: Option<ScanError> = None;
        let mut probed = false;
        // GAP-FIX probe force-retry (upstream `authorized()`
        // per-candidate retry, `skill-source-github-access.ts`):
        // a denied outcome on a board connection candidate
        // re-resolves that candidate fresh exactly once and
        // restarts its probe, mirroring `scan_with_fallback`.
        'candidates: for descriptor in &descriptors {
            let mut refreshed = false;
            'attempt: loop {
                let (attempt, resolved) = match ctx.resolve_attempt(descriptor).await {
                    Ok(attempt) => attempt,
                    Err(err) => fail!(
                        scan_stamp_message(&err, SOURCE_GENERIC_MSG),
                        scan_delay(&err)
                    ),
                };
                let resolved = match resolved {
                    Ok(Some(reader)) => reader,
                    Ok(None) => break 'attempt,
                    Err(err) => {
                        last_error = Some(err);
                        break 'attempt;
                    }
                };
                let repo_path = format!("/repos/{full_name}");
                let probe = attempt.run(async {
                    let repo_resp = resolved.reader.api_path(&repo_path, &cancel).await?;
                    let repo_id = match repo_resp.get("id") {
                        Some(Value::Number(number)) => Some(number.to_string()),
                        Some(Value::String(text)) => Some(text.clone()),
                        _ => None,
                    };
                    if repo_id.as_deref() != Some(stored_repo_id) {
                        return Err(ScanError::Unprocessable(IDENTITY_MSG.to_owned()));
                    }
                    let default_branch = repo_resp
                        .get("default_branch")
                        .and_then(Value::as_str)
                        .unwrap_or("HEAD");
                    let ref_name = match src.tracking_ref.as_deref() {
                        None | Some("HEAD") => default_branch,
                        Some(other) => other,
                    };
                    let commit_path = format!(
                        "/repos/{full_name}/commits/{}",
                        encode_uri_component(ref_name)
                    );
                    resolved.reader.api_path(&commit_path, &cancel).await
                });
                let head_resp = match probe.await {
                    Ok(value) => value,
                    Err(err) if is_fallthrough(&err) => {
                        let retry = !refreshed
                            && crate::services::skill_github_auth::is_refreshable(&err)
                            && resolved.connection_id.is_some();
                        last_error = Some(err);
                        if retry {
                            refreshed = true;
                            continue 'attempt;
                        }
                        break 'attempt;
                    }
                    Err(err) => {
                        let delay = scan_delay(&err);
                        fail!(scan_stamp_message(&err, SOURCE_GENERIC_MSG), delay);
                    }
                };
                let head_sha = match head_resp.get("sha").and_then(Value::as_str) {
                    Some(text) => text.to_owned(),
                    None => {
                        // GAP-FIX C-F7 (upstream `:291`
                        // false): a missing head sha is a
                        // changed result — fall through to
                        // reserve + scan with this reader
                        // rotated first, no stamp.
                        probe_chosen =
                            Some((resolved.connection_id.clone(), resolved.grant_id.clone()));
                        probed = true;
                        break 'candidates;
                    }
                };
                let tree_sha = head_resp
                    .pointer("/commit/tree/sha")
                    .and_then(Value::as_str)
                    .filter(|text| text.len() == 40 && text.chars().all(|c| c.is_ascii_hexdigit()))
                    .map(str::to_lowercase);
                // Legacy-dependency disable (`skill-sources.ts:
                // 287-291`): any error-prefixed entry skips the
                // fast path entirely.
                let entries = match store
                    .list_skill_source_entries(src.company_id, src.source_id)
                    .await
                {
                    Ok(entries) => entries,
                    Err(err) => {
                        tracing::error!(error = %err, "source entries pre-read failed");
                        fail!(SOURCE_GENERIC_MSG, None);
                    }
                };
                let legacy = entries.iter().any(|entry| {
                    entry
                        .get("error")
                        .and_then(Value::as_str)
                        .is_some_and(|msg| msg.starts_with(LEGACY_DEPENDENCY_PREFIX))
                });
                probe_chosen = Some((resolved.connection_id.clone(), resolved.grant_id.clone()));
                probed = true;
                let tree_matches =
                    tree_sha.is_some() && tree_sha.as_deref() == src.last_scan_tree_sha.as_deref();
                let unchanged = !legacy && (head_sha == stored_commit || tree_matches);
                if unchanged {
                    let unchanged_tree = head_sha != stored_commit;
                    let next_sync_at = fmt_stamp(now + TimeDuration::minutes(5));
                    let now_str = fmt_stamp(now);
                    match store
                        .stamp_skill_source_scan_unchanged(
                            src.company_id,
                            src.source_id,
                            token,
                            src.revision,
                            &head_sha,
                            tree_sha.as_deref(),
                            resolved.connection_id.as_deref(),
                            resolved.grant_id.as_deref(),
                            &now_str,
                            &next_sync_at,
                        )
                        .await
                    {
                        Ok(true) => {
                            // Checked activity (upstream audits
                            // in-tx; RS logs post-stamp, E42-14).
                            let details = json!({
                                "commit": head_sha,
                                "unchangedTree": unchanged_tree,
                                "refreshUserId": src.refresh_user_id,
                            });
                            if let Err(err) = store
                                .log_activity(
                                    src.company_id,
                                    "system",
                                    "skill-source-sync",
                                    "company.skill_source_checked",
                                    "company_skill_source",
                                    &src.source_id.to_string(),
                                    None,
                                    None,
                                    &details,
                                )
                                .await
                            {
                                tracing::error!(error = %err, "checked activity log failed");
                            }
                            return true;
                        }
                        Ok(false) => {
                            fail!(REFRESH_CHANGED_MSG, None);
                        }
                        Err(err) => {
                            tracing::error!(error = %err, "unchanged stamp failed");
                            fail!(SOURCE_GENERIC_MSG, None);
                        }
                    }
                }
                break 'candidates;
            }
        }
        if !probed {
            match &last_error {
                Some(err) => {
                    let delay = scan_delay(err);
                    let message = scan_stamp_message(err, SOURCE_GENERIC_MSG);
                    fail!(message, delay);
                }
                None => {
                    fail!(RECONNECT_MESSAGE, None);
                }
            }
        }
    }
    // 4. Reserve automatic work (E42-3; the fast path
    // above precedes the reserve, `skill-sources.ts:280<306`).
    // Limited-automatic delay maps to `None` (E42-4 quirk).
    let now_str = fmt_stamp(now);
    match store
        .reserve_automatic_skill_work(src.company_id, src.source_id, token, &now_str)
        .await
    {
        Ok(()) => {}
        Err(SkillWorkReserveError::LimitedAutomatic { .. }) => {
            fail!(AUTOMATIC_LIMITED_MSG, None);
        }
        Err(SkillWorkReserveError::LimitedInitial { retry_after_ms }) => {
            fail!(INITIAL_LIMITED_MSG, Some(retry_after_ms));
        }
        Err(SkillWorkReserveError::Conflict(message)) => {
            fail!(message, None);
        }
        Err(SkillWorkReserveError::Store(err)) => {
            tracing::error!(error = %err, "automatic skill work reserve failed");
            fail!(SOURCE_GENERIC_MSG, None);
        }
    }
    // 5. Plain scan + fallback (upstream `skill-sources.ts:
    // 307`), probe winner rotated first (E42-13 step 4).
    let input_mode = if src.access_scope == "projects" || src.package_mode == "repository" {
        PackageMode::Repository
    } else {
        PackageMode::Skills
    };
    let mut scan_descriptors = descriptors;
    if let Some((connection, grant)) = &probe_chosen {
        prefer_credential_candidate(
            &mut scan_descriptors,
            connection.as_deref(),
            grant.as_deref(),
        );
    }
    let audit = Arc::clone(&deps.audit);
    let input = ScanInput {
        package_mode: Some(input_mode),
        repository_url: src.repository_url.clone(),
        tracking_ref: src.tracking_ref.clone(),
        commit_sha: None,
        only_skill_path: None,
    };
    let scanned = scan_with_fallback(&ctx, scan_descriptors, |reader: Arc<dyn GitHubRead>| {
        let input = input.clone();
        let audit: Arc<dyn SkillAudit> = Arc::clone(&audit);
        let options = ScanOptions::default();
        async move { scan_github_skills(&input, &*reader, &*audit, &options).await }
    })
    .await;
    let (scan, _chosen_connection_id, chosen_grant_id) = match scanned {
        Ok(result) => result,
        Err(err) => {
            let delay = scan_delay(&err);
            fail!(scan_stamp_message(&err, SOURCE_GENERIC_MSG), delay);
        }
    };
    // 6. Settle automatic BEFORE publish (`skill-sources.ts:
    // 308-309` order certified: a later publish Conflict
    // keeps the refund). `{}` when the normalized input
    // mode is repository and the result mode is skills or
    // a subset.
    let empty_refund = input_mode == PackageMode::Repository
        && (scan.package_mode == Some(PackageMode::Skills) || scan.repository_subset == Some(true));
    let (settle_download, settle_scan) = if empty_refund {
        (None, None)
    } else {
        (scan.download_bytes, Some(scan.scan_bytes))
    };
    if let Err(err) = store
        .settle_automatic_skill_work(
            src.company_id,
            src.source_id,
            token,
            settle_download,
            settle_scan,
        )
        .await
    {
        tracing::error!(error = %err, "automatic skill work settle failed");
        fail!(SOURCE_GENERIC_MSG, None);
    }
    // 7. Identity recheck against the scan (`:310`).
    if let Some(stored_id) = src.repository_id.as_deref()
        && !stored_id.is_empty()
        && stored_id != scan.repository_id
    {
        fail!(IDENTITY_MSG, None);
    }
    // 8. Union selection (`:323-329` verbatim): previous
    // `selected` entry paths (entry order), PLUS every
    // scanned skill not already entered and not excluded
    // when `import_new_skills`.
    let entries = match store
        .list_skill_source_entries(src.company_id, src.source_id)
        .await
    {
        Ok(entries) => entries,
        Err(err) => {
            tracing::error!(error = %err, "source entries pre-read failed");
            fail!(SOURCE_GENERIC_MSG, None);
        }
    };
    // GAP-FIX C-F2 (`skill-sources.ts:311-322`): a
    // degraded repository scan must not publish over
    // installed skills whose files it would omit. Runs
    // after settle (upstream order), before selection.
    let stored_package_files: Vec<String> = src
        .repository_package_json
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .and_then(|value| value.get("files").and_then(Value::as_array).cloned())
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.get("path").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let included_files: std::collections::HashSet<String> = scan
        .repository_files
        .as_ref()
        .map(|files| files.iter().map(|file| file.path.clone()).collect())
        .unwrap_or_default();
    if oversized_refresh_guard_trips(
        &src.package_mode,
        scan.package_mode == Some(PackageMode::Skills),
        scan.repository_subset == Some(true),
        scan.skills
            .iter()
            .any(|skill| !skill.inspection.references.is_empty()),
        &entries,
        &stored_package_files,
        &included_files,
    ) {
        fail!(OVERSIZED_MSG, None);
    }
    let mut selected_paths: Vec<String> = Vec::new();
    let mut entered_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    for entry in &entries {
        if let Some(path) = entry.get("path").and_then(Value::as_str) {
            entered_paths.insert(path.to_owned());
            if entry.get("selection").and_then(Value::as_str) == Some("selected") {
                selected_paths.push(path.to_owned());
            }
        }
    }
    if src.import_new_skills {
        for skill in &scan.skills {
            if entered_paths.contains(&skill.path) {
                continue;
            }
            let excluded = src
                .excluded_folders
                .iter()
                .any(|folder| folder.is_empty() || skill.path.starts_with(&format!("{folder}/")));
            if excluded {
                continue;
            }
            selected_paths.push(skill.path.clone());
        }
    }
    // GAP-FIX C-F3 (`authorizeScan`, `skill-sources.ts:
    // 104-112`, called at `:330`): per selected candidate,
    // `skills.update` over the installed skill identity
    // or `skills.import` over the minted key.
    let principal = skill_policy_principal(
        None,
        src.refresh_agent_id
            .as_deref()
            .filter(|text| !text.is_empty()),
        setup_agent_role.as_deref(),
        src.refresh_user_id
            .as_deref()
            .filter(|text| !text.is_empty()),
    );
    let selected_set: std::collections::HashSet<&str> =
        selected_paths.iter().map(String::as_str).collect();
    for candidate in &scan.skills {
        if !selected_set.contains(candidate.path.as_str()) || candidate.error.is_some() {
            continue;
        }
        let old_entry = entries.iter().find(|entry| {
            entry.get("path").and_then(Value::as_str) == Some(candidate.path.as_str())
        });
        let installed_skill = match old_entry
            .and_then(|entry| entry.get("skillId").and_then(Value::as_str))
            .and_then(|text| Uuid::parse_str(text).ok())
        {
            Some(skill_id) => store
                .get_company_skill(src.company_id, skill_id)
                .await
                .ok()
                .and_then(|value| {
                    value
                        .get("key")
                        .and_then(Value::as_str)
                        .map(|key| (skill_id.to_string(), key.to_owned()))
                }),
            None => None,
        };
        let (action, resource) = match installed_skill {
            Some((skill_id, skill_key)) => (
                "skills.update",
                json!({
                    "sourceType": "git",
                    "sourceLocator": src.repository_url,
                    "skillId": skill_id,
                    "skillKey": skill_key,
                }),
            ),
            None => (
                "skills.import",
                json!({
                    "sourceType": "git",
                    "sourceLocator": src.repository_url,
                    "skillKey": new_skill_key(
                        &scan.repository_id,
                        src.source_id,
                        src.revision,
                        &candidate.path,
                        &candidate.name,
                    ),
                }),
            ),
        };
        if let Err(message) = authorize_skill_candidate(policy, &principal, action, resource) {
            fail!(message, None);
        }
    }
    // 9. Publish Existing under the claim CAS (db guard
    // authoritative; success stamp clears the lease).
    let (pub_actor, audit_actor_type, audit_actor_id) = match publish_actor(&actor, src.company_id)
    {
        Ok(parts) => parts,
        Err(err) => {
            tracing::error!(error = %err, "worker publish actor derivation failed");
            fail!(SOURCE_GENERIC_MSG, None);
        }
    };
    let published = publish_skill_source_scan(
        store,
        PublishServiceInput {
            company_id: src.company_id,
            target: PublishSourceTarget::Existing {
                source_id: src.source_id,
                expected_revision: src.revision,
                expected_lease_token: Some(token.to_owned()),
            },
            scan,
            selected_paths,
            excluded_folders: src.excluded_folders.clone(),
            selection_reviewed: false,
            actor: pub_actor,
            audit_actor_type,
            audit_actor_id,
            chosen_grant_id,
        },
    )
    .await;
    match published {
        Ok(_) => true,
        Err(err) => {
            let message = publish_stamp_message(&err, SOURCE_GENERIC_MSG);
            fail!(message, None);
        }
    }
}

/// One worker sweep (E42-9): iterate active companies in
/// `list_companies` order (policy loaded once per company,
/// shared by both arms). Per company: pending arm
/// (claims <= remaining global pending budget; the claim op
/// admits first, even at budget 0) -> due arm (claims <=
/// remaining global due budget, GAP-FIX F4 both reviews)
/// -> admit again (budget-0 claim,
/// admits and claims nothing). A `None` provider stamps
/// every claimed row unavailable and the sweep continues
/// (E42-9 pinned posture). Returns `{imported, checked}`.
pub async fn tick_once(
    store: &Store,
    deps: &SkillWorkerDeps,
) -> Result<WorkerSweepOutcome, SkillWorkerError> {
    let companies = store.list_companies().await?;
    let now = OffsetDateTime::now_utc();
    let now_str = fmt_stamp(now);
    let lease_expires_at = fmt_stamp(now + TimeDuration::minutes(10));
    let mut outcome = WorkerSweepOutcome {
        imported: 0,
        checked: 0,
    };
    let mut pending_budget = SWEEP_BUDGET;
    let mut due_budget = SWEEP_BUDGET;
    for company in &companies {
        if company.status != CompanyStatus::Active {
            continue;
        }
        let policy = store.get_skill_policy(company.id).await?;
        if pending_budget > 0 {
            let claimed = store
                .claim_pending_skill_source_bindings(
                    company.id,
                    pending_budget,
                    &now_str,
                    &lease_expires_at,
                )
                .await?;
            pending_budget = pending_budget.saturating_sub(claimed.len());
            for binding in &claimed {
                match &deps.provider {
                    Some(provider) => {
                        if process_binding(store, deps, provider, &policy, binding, now).await {
                            outcome.imported += 1;
                        }
                    }
                    None => {
                        stamp_binding_error(
                            store,
                            company.id,
                            binding.auth.binding_id,
                            &binding.lease_token,
                            binding.auth.failure_count,
                            now,
                            PROVIDER_UNAVAILABLE_MSG,
                            None,
                        )
                        .await;
                    }
                }
            }
        }
        // GAP-FIX F4 (both reviews): one global due
        // budget per sweep, decremented by claimed rows
        // (mirrors the pending arm), not a fresh budget
        // per company.
        let due = if due_budget > 0 {
            let claimed_due = store
                .claim_due_company_skill_sources(
                    company.id,
                    due_budget,
                    &now_str,
                    &lease_expires_at,
                )
                .await?;
            due_budget = due_budget.saturating_sub(claimed_due.len());
            claimed_due
        } else {
            Vec::new()
        };
        for source in &due {
            match &deps.provider {
                Some(provider) => {
                    if process_source(store, deps, provider, &policy, source, now).await {
                        outcome.checked += 1;
                    }
                }
                None => {
                    stamp_source_error(
                        store,
                        company.id,
                        source.source_id,
                        &source.lease_token,
                        source.revision,
                        source.failure_count,
                        now,
                        PROVIDER_UNAVAILABLE_MSG,
                        None,
                    )
                    .await;
                }
            }
        }
        // Admit again (upstream sync `:300`): a budget-0
        // claim admits deferred rows and claims nothing.
        store
            .claim_pending_skill_source_bindings(company.id, 0, &now_str, &lease_expires_at)
            .await?;
    }
    Ok(outcome)
}

/// Spawn the skill-source ticker: `tick_once` every
/// `interval` (minimum 1ms), logging failures instead of
/// stopping (mirrors `routines::spawn_ticker`). The first
/// tick fires immediately, mirroring upstream's initial
/// run at registration.
pub fn spawn_ticker(
    store: Store,
    deps: SkillWorkerDeps,
    interval: Duration,
) -> tokio::task::JoinHandle<()> {
    let interval = interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        loop {
            ticker.tick().await;
            if let Err(e) = tick_once(&store, &deps).await {
                tracing::error!(error = %e, "skill source ticker pass failed");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::ProjectSkillSourceRow;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex as StdMutex;
    use std::sync::OnceLock;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const PAST: &str = "2000-01-01T00:00:00.000Z";

    /// The snapshot opener's download slot admits fewer
    /// concurrent opens than parallel scan tests, so
    /// scan-bearing tests serialize on this lock
    /// (phase41 fixture precedent).
    static SCAN_SERIAL: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    // ---- recording stub (127.0.0.1:0, zero external network) ----

    #[derive(Debug, Clone)]
    #[allow(dead_code)]
    struct Recorded {
        path: String,
        authorization: Option<String>,
    }

    type Responder = Arc<dyn Fn(&str, Option<&str>) -> (u16, String) + Send + Sync>;

    async fn handle_connection(
        mut socket: tokio::net::TcpStream,
        respond: Responder,
        recorded: Arc<StdMutex<Vec<Recorded>>>,
    ) {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match socket.read(&mut chunk).await {
                Ok(0) | Err(_) => return,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
            if String::from_utf8_lossy(&buf).contains("\r\n\r\n") {
                break;
            }
        }
        let text = String::from_utf8_lossy(&buf).into_owned();
        let mut lines = text.lines();
        let request_line = lines.next().unwrap_or_default();
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or_default()
            .to_owned();
        let mut authorization = None;
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("authorization")
            {
                authorization = Some(value.trim().to_owned());
            }
        }
        recorded.lock().unwrap().push(Recorded {
            path: path.clone(),
            authorization: authorization.clone(),
        });
        let (status, body) = respond(&path, authorization.as_deref());
        let response = format!(
            "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        let _ = socket.shutdown().await;
    }

    async fn spawn_stub(respond: Responder) -> (String, Arc<StdMutex<Vec<Recorded>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let recorded = Arc::new(StdMutex::new(Vec::new()));
        let recorded_writer = Arc::clone(&recorded);
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let recorded = Arc::clone(&recorded_writer);
                let respond = Arc::clone(&respond);
                tokio::spawn(handle_connection(socket, respond, recorded));
            }
        });
        (format!("http://127.0.0.1:{port}"), recorded)
    }

    fn github_responder(head_sha: String) -> Responder {
        Arc::new(move |path: &str, _auth: Option<&str>| {
            let lower = path.to_ascii_lowercase();
            if lower == "/repos/owner/repo" {
                (
                    200,
                    r#"{"id":4242,"full_name":"owner/repo","default_branch":"main"}"#.to_string(),
                )
            } else if lower == "/repos/owner/repo/commits/main" {
                (200, format!(r#"{{"sha":"{head_sha}"}}"#))
            } else if lower.starts_with("/repos/") && lower.contains("/commits/") {
                (404, "{}".to_string())
            } else {
                (200, "{}".to_string())
            }
        })
    }

    // ---- local git repo + PATH shim ----

    struct GitFixture {
        head_sha: String,
    }

    static GIT_FIXTURE: OnceLock<GitFixture> = OnceLock::new();

    fn run_git_raw(git: &Path, dir: &Path, args: &[&str]) {
        let output = std::process::Command::new(git)
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn find_real_git() -> PathBuf {
        let path_var = std::env::var_os("PATH").expect("PATH");
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("git");
            if candidate.is_file() {
                return candidate;
            }
        }
        panic!("git not found on PATH");
    }

    fn git_fixture() -> &'static GitFixture {
        GIT_FIXTURE.get_or_init(|| {
            let real_git = find_real_git();
            let root = std::env::temp_dir().join(format!(
                "paperclip-phase42-worker-fixture-{}-{}",
                std::process::id(),
                Uuid::new_v4()
            ));
            let repo = root.join("repo");
            std::fs::create_dir_all(repo.join("alpha")).expect("repo dirs");
            std::fs::create_dir_all(repo.join("beta")).expect("repo dirs");
            let skill = |title: &str| {
                format!("---\nname: Test Skill\ndescription: A test skill.\n---\n\n# {title}\n")
            };
            std::fs::write(repo.join("alpha/SKILL.md"), skill("Alpha")).expect("alpha skill");
            std::fs::write(repo.join("beta/SKILL.md"), skill("Beta")).expect("beta skill");
            run_git_raw(&real_git, &repo, &["init", "-b", "main", "--quiet"]);
            run_git_raw(&real_git, &repo, &["add", "-A"]);
            run_git_raw(
                &real_git,
                &repo,
                &[
                    "-c",
                    "user.name=Phase42 Test",
                    "-c",
                    "user.email=phase42@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "fixture",
                ],
            );
            let output = std::process::Command::new(&real_git)
                .args(["rev-parse", "HEAD"])
                .current_dir(&repo)
                .output()
                .expect("rev-parse");
            let head_sha = String::from_utf8_lossy(&output.stdout).trim().to_string();
            assert_eq!(head_sha.len(), 40, "fixture head: {head_sha}");
            let shim_dir = root.join("shim");
            std::fs::create_dir_all(&shim_dir).expect("shim dir");
            let script = format!(
                "#!/bin/sh\n\
                 count=$#\n\
                 i=0\n\
                 while [ $i -lt $count ]; do\n\
                 a=$1; shift\n\
                 if [ \"$a\" = \"https://github.com/owner/repo.git\" ]; then a=\"{}\"; fi\n\
                 set -- \"$@\" \"$a\"\n\
                 i=$((i+1))\n\
                 done\n\
                 exec {} -c protocol.file.allow=always \"$@\"\n",
                repo.display(),
                real_git.display()
            );
            let shim_path = shim_dir.join("git");
            std::fs::write(&shim_path, script).expect("write shim");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&shim_path, std::fs::Permissions::from_mode(0o755))
                    .expect("chmod shim");
            }
            let old_path = std::env::var_os("PATH").expect("PATH");
            let mut paths = vec![shim_dir];
            paths.extend(std::env::split_paths(&old_path));
            // SAFETY: runs once inside OnceLock::get_or_init;
            // concurrent PATH readers resolve git either way.
            unsafe {
                std::env::set_var("PATH", std::env::join_paths(paths).expect("join PATH"));
            }
            GitFixture { head_sha }
        })
    }

    fn test_provider() -> Arc<dyn SecretProvider> {
        Arc::new(crate::services::secrets::LocalEncryptedProvider::from_master_key(&[3u8; 32]))
    }

    /// Deps whose rows never reach a scan (authorize/reserve
    /// denials stamp first); the base URL is never dialed.
    fn deny_deps() -> SkillWorkerDeps {
        SkillWorkerDeps {
            shared: crate::services::skill_github_http::SharedGitHubDeps::new(),
            base_url: "http://127.0.0.1:9".to_owned(),
            audit: Arc::new(crate::services::skill_audit::LocalSkillAudit),
            provider: Some(test_provider()),
        }
    }

    /// Deps backed by a fresh recording stub + the shared
    /// git fixture (scan-bearing tests).
    async fn scan_deps() -> (SkillWorkerDeps, Arc<StdMutex<Vec<Recorded>>>) {
        let (base_url, recorded) =
            spawn_stub(github_responder(git_fixture().head_sha.clone())).await;
        (
            SkillWorkerDeps {
                shared: crate::services::skill_github_http::SharedGitHubDeps::new(),
                base_url,
                audit: Arc::new(crate::services::skill_audit::LocalSkillAudit),
                provider: Some(test_provider()),
            },
            recorded,
        )
    }

    /// Stored setup shape stamped on a seeded binding
    /// (mirrors the DB-lane `board_setup` fixture).
    struct Setup<'a> {
        user: Option<&'a str>,
        agent: Option<&'a str>,
        local_trusted: bool,
    }

    fn board_setup() -> Setup<'static> {
        Setup {
            user: Some("board-user-1"),
            agent: None,
            local_trusted: true,
        }
    }

    async fn make_company(store: &Store, prefix: &str) -> Uuid {
        store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .unwrap()
            .id
    }

    async fn make_project(store: &Store, company_id: Uuid) -> Uuid {
        store
            .create_project(company_id, None, "Proj", None)
            .await
            .unwrap()
            .id
    }

    /// Raw active due pending binding (fake fixture;
    /// raw pool seeding precedent in server tests).
    async fn seed_binding(
        store: &Store,
        company_id: Uuid,
        project_id: Uuid,
        repository_url: &str,
        setup: Setup<'_>,
    ) -> Uuid {
        seed_binding_full(
            store,
            company_id,
            project_id,
            repository_url,
            setup,
            None,
            None,
            None,
        )
        .await
    }

    /// Full-variant binding seed (E42-10/E42-5 rig):
    /// optional connection pin, grant pin, tracking ref.
    #[allow(clippy::too_many_arguments)]
    async fn seed_binding_full(
        store: &Store,
        company_id: Uuid,
        project_id: Uuid,
        repository_url: &str,
        setup: Setup<'_>,
        connection_id: Option<Uuid>,
        refresh_grant_id: Option<&str>,
        tracking_ref: Option<&str>,
    ) -> Uuid {
        let id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO project_skill_sources (id, company_id, project_id, \
             workspace_id, source_id, repository_url, tracking_ref, active, \
             status, next_sync_at, lease_token, lease_expires_at, last_error, \
             refresh_user_id, refresh_agent_id, refresh_local_trusted, \
             connection_id, refresh_grant_id, created_at) \
             VALUES (?, ?, ?, NULL, NULL, ?, ?, 1, 'pending', ?, NULL, \
             NULL, NULL, ?, ?, ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(project_id.to_string())
        .bind(repository_url)
        .bind(tracking_ref)
        .bind(PAST)
        .bind(setup.user)
        .bind(setup.agent)
        .bind(i64::from(setup.local_trusted))
        .bind(connection_id.map(|id| id.to_string()))
        .bind(refresh_grant_id)
        .bind(PAST)
        .execute(store.pool())
        .await
        .unwrap();
        id
    }

    async fn binding_row(
        store: &Store,
        company_id: Uuid,
        binding_id: Uuid,
    ) -> ProjectSkillSourceRow {
        store
            .list_project_skill_sources(company_id)
            .await
            .unwrap()
            .into_iter()
            .find(|row| row.id == binding_id)
            .expect("binding row")
    }

    async fn linked_count(store: &Store, company_id: Uuid) -> usize {
        store
            .list_project_skill_sources(company_id)
            .await
            .unwrap()
            .iter()
            .filter(|row| row.source_id.is_some())
            .count()
    }

    async fn source_count(store: &Store, company_id: Uuid) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_sources WHERE company_id = ?")
            .bind(company_id.to_string())
            .fetch_one(store.pool())
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn p43_binding_claim_lost_after_scan_admission_publishes_nothing() {
        use crate::services::skill_scan::test_fakes::{FakeAudit, make_rig, skill_md};
        use paperclip_db::{
            SKILL_WORK_CAPACITY_BYTES, SKILL_WORK_RESERVATION_BYTES, skill_work_refund,
        };
        use std::collections::HashMap;

        let mut blobs = HashMap::new();
        let entries = vec![skill_md("private/SKILL.md", "# Private", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let mut actual = Vec::new();
        let mut expected = Vec::new();

        for (change, links) in [
            (
                Some("lease_token = 'replacement', refresh_user_id = 'replacement-setup'"),
                false,
            ),
            (Some("active = 0"), false),
            // A slow scan can outlive its lease. Until another sweep
            // replaces the token the claim is still this worker's.
            (Some("lease_expires_at = '2000-01-01T00:00:00.000Z'"), true),
            (None, true),
        ] {
            let store = Store::connect_memory().await.unwrap();
            let company_id = make_company(&store, "CLAIM").await;
            let project_id = make_project(&store, company_id).await;
            let input = ScanInput {
                repository_url: "https://github.com/Owner/Repo".to_owned(),
                tracking_ref: Some("main".to_owned()),
                package_mode: Some(PackageMode::Repository),
                ..ScanInput::default()
            };
            let binding_id = seed_binding_full(
                &store,
                company_id,
                project_id,
                &input.repository_url,
                board_setup(),
                None,
                None,
                Some("main"),
            )
            .await;
            let now = OffsetDateTime::now_utc();
            let claim = store
                .claim_pending_skill_source_bindings(
                    company_id,
                    1,
                    &fmt_stamp(now),
                    &fmt_stamp(now + TimeDuration::minutes(10)),
                )
                .await
                .unwrap()
                .pop()
                .unwrap();
            store
                .reserve_initial_skill_work(
                    company_id,
                    binding_id,
                    &claim.lease_token,
                    &fmt_stamp(now),
                )
                .await
                .unwrap();
            if let Some(change) = change {
                sqlx::query(sqlx::AssertSqlSafe(format!(
                    "UPDATE project_skill_sources SET {change} WHERE id = ?"
                )))
                .bind(binding_id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
            }
            let scan = scan_github_skills(
                &input,
                &rig.read,
                &FakeAudit::empty(),
                &ScanOptions::default(),
            )
            .await
            .unwrap();
            assert_eq!(scan.skills.len(), 1);
            assert!(scan.skills[0].error.is_none(), "{:?}", scan.skills[0]);
            let policy = store.get_skill_policy(company_id).await.unwrap();
            let cost = SKILL_WORK_CAPACITY_BYTES - SKILL_WORK_RESERVATION_BYTES;
            if links {
                let refund = skill_work_refund(scan.download_bytes, Some(scan.scan_bytes));
                assert!(refund > 0);
                expected.push((true, (1, 1, 1, 1, cost + refund)));
            } else {
                expected.push((false, (0, 0, 0, 0, cost)));
            }
            let linked =
                finish_binding_scan(&store, &policy, &claim, now, (scan.clone(), None, None)).await;
            if links {
                assert!(
                    binding_row(&store, company_id, binding_id)
                        .await
                        .source_id
                        .is_some()
                );
                let labelled: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM company_skills s \
                     JOIN company_skill_sources c ON c.id = s.access_source_id",
                )
                .fetch_one(store.pool())
                .await
                .unwrap();
                assert_eq!(labelled, 1, "publication limits the skill to its project");
                // Linking clears the token. Even a linked binding that
                // somehow still carries it must not link or refund again.
                sqlx::query("UPDATE project_skill_sources SET lease_token = ? WHERE id = ?")
                    .bind(&claim.lease_token)
                    .bind(binding_id.to_string())
                    .execute(store.pool())
                    .await
                    .unwrap();
                assert!(
                    !finish_binding_scan(&store, &policy, &claim, now, (scan, None, None)).await,
                    "the same claim cannot link or refund again"
                );
            }
            let state: (i64, i64, i64, i64, i64) = sqlx::query_as(
                "SELECT (SELECT COUNT(*) FROM company_skill_sources),
                 (SELECT COUNT(*) FROM company_skills),
                 (SELECT COUNT(*) FROM company_skill_versions),
                 (SELECT COUNT(*) FROM activity_log WHERE action = 'company.skill_source_refreshed'),
                 (SELECT available_bytes FROM company_skill_import_budgets)",
            )
            .fetch_one(store.pool())
            .await
            .unwrap();
            actual.push((linked, state));
        }
        assert_eq!(
            actual, expected,
            "only the claim holder can publish, link and refund, and only once"
        );
    }

    #[tokio::test]
    async fn binding_does_not_link_or_publish_after_project_membership_changes() {
        use crate::services::skill_scan::test_fakes::{FakeAudit, make_rig, skill_md};
        use std::collections::HashMap;

        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "REV").await;
        let project_id = make_project(&store, company_id).await;
        let (user_id, user) = make_member(&store, company_id, "rev", "operator").await;
        store.set_user_instance_admin(user_id, true).await.unwrap();
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        store
            .insert_project_access_member(company_id, project_id, "user", &user)
            .await
            .unwrap();
        let input = ScanInput {
            repository_url: "https://github.com/Owner/Repo".to_owned(),
            tracking_ref: Some("main".to_owned()),
            package_mode: Some(PackageMode::Repository),
            ..ScanInput::default()
        };
        let binding_id = seed_binding_full(
            &store,
            company_id,
            project_id,
            &input.repository_url,
            real_setup(&user),
            None,
            None,
            Some("main"),
        )
        .await;
        let now = OffsetDateTime::now_utc();
        let claim = store
            .claim_pending_skill_source_bindings(
                company_id,
                1,
                &fmt_stamp(now),
                &fmt_stamp(now + TimeDuration::minutes(10)),
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        let mut blobs = HashMap::new();
        let entries = vec![skill_md("one/SKILL.md", "# One", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let scan = scan_github_skills(
            &input,
            &rig.read,
            &FakeAudit::empty(),
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        assert_eq!(scan.skills.len(), 1);

        store
            .set_user_company_access_tx(user_id, company_id, false)
            .await
            .unwrap();
        let policy = store.get_skill_policy(company_id).await.unwrap();
        assert!(!finish_binding_scan(&store, &policy, &claim, now, (scan, None, None)).await);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.source_id, None);
        assert_eq!(row.last_error.as_deref(), Some(PROJECT_ACCESS_DENY));
        assert_eq!(source_count(&store, company_id).await, 0);
        let skills: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM company_skills")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(skills, 0);
    }

    #[tokio::test]
    async fn p43_binding_reports_a_repository_that_changed_identity() {
        use crate::services::skill_scan::test_fakes::{FakeAudit, make_rig, skill_md};
        use std::collections::HashMap;

        let mut blobs = HashMap::new();
        let entries = vec![skill_md("one/SKILL.md", "# One", &mut blobs)];
        let rig = make_rig(entries, blobs);
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "IDENT").await;
        let project_id = make_project(&store, company_id).await;
        let input = ScanInput {
            repository_url: "https://github.com/Owner/Repo".to_owned(),
            tracking_ref: Some("main".to_owned()),
            package_mode: Some(PackageMode::Repository),
            ..ScanInput::default()
        };
        let binding_id = seed_binding_full(
            &store,
            company_id,
            project_id,
            &input.repository_url,
            board_setup(),
            None,
            None,
            Some("main"),
        )
        .await;
        let scan = scan_github_skills(
            &input,
            &rig.read,
            &FakeAudit::empty(),
            &ScanOptions::default(),
        )
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO company_skill_sources \
             (id, company_id, repository_url, tracking_ref, repository_id, created_at) \
             VALUES (?, ?, ?, 'main', 'another-repository', ?)",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(&scan.repository_url)
        .bind(PAST)
        .execute(store.pool())
        .await
        .unwrap();
        let now = OffsetDateTime::now_utc();
        let claim = store
            .claim_pending_skill_source_bindings(
                company_id,
                1,
                &fmt_stamp(now),
                &fmt_stamp(now + TimeDuration::minutes(10)),
            )
            .await
            .unwrap()
            .pop()
            .unwrap();
        let policy = store.get_skill_policy(company_id).await.unwrap();
        assert!(!finish_binding_scan(&store, &policy, &claim, now, (scan, None, None)).await);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.source_id, None);
        assert_eq!(
            row.last_error.as_deref(),
            Some("Source repository or branch changed during import. Retry from Skills.")
        );
        assert_eq!(row.lease_token, None, "released for a later retry");
    }

    #[tokio::test]
    async fn tick_skips_paused_company_then_processes_when_active() {
        let _guard = SCAN_SERIAL.lock().await;
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W1").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            board_setup(),
        )
        .await;
        let (deps, _recorded) = scan_deps().await;

        store
            .update_company(
                company_id,
                None,
                None,
                Some(CompanyStatus::Paused),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.source_id, None);
        assert_eq!(row.status, "pending");
        assert_eq!(source_count(&store, company_id).await, 0);

        store
            .update_company(
                company_id,
                None,
                None,
                Some(CompanyStatus::Active),
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(row.lease_token, None);
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_global_budget_fills_in_company_order() {
        let _guard = SCAN_SERIAL.lock().await;
        let store = Store::connect_memory().await.unwrap();
        let company_a = make_company(&store, "WA").await;
        let company_b = make_company(&store, "WB").await;
        // Deterministic `list_companies` order
        // (created_at, id): A strictly before B.
        for (company_id, stamp) in [
            (company_a, "2026-01-01T00:00:00.000Z"),
            (company_b, "2026-01-02T00:00:00.000Z"),
        ] {
            sqlx::query("UPDATE companies SET created_at = ? WHERE id = ?")
                .bind(stamp)
                .bind(company_id.to_string())
                .execute(store.pool())
                .await
                .unwrap();
        }
        let project_a = make_project(&store, company_a).await;
        let project_b = make_project(&store, company_b).await;
        // One repository URL + tracking ref for all
        // bindings (the git shim fixture serves exactly
        // it; links after the first per company ride the
        // lookup/link arm, whose op 5 match is on the
        // snapshot tracking ref). Distinct member setups
        // per binding: the shared nil-board caller would
        // exhaust the scan limiter's 6-downloads/minute
        // caller bucket (upstream-faithful, E40-13).
        for n in 0..7 {
            let (_ua, user_a) = make_member(&store, company_a, &format!("wa{n}"), "member").await;
            seed_binding_full(
                &store,
                company_a,
                project_a,
                "https://github.com/owner/repo",
                real_setup(&user_a),
                None,
                None,
                Some("main"),
            )
            .await;
            let (_ub, user_b) = make_member(&store, company_b, &format!("wb{n}"), "member").await;
            seed_binding_full(
                &store,
                company_b,
                project_b,
                "https://github.com/owner/repo",
                real_setup(&user_b),
                None,
                None,
                Some("main"),
            )
            .await;
        }
        let (deps, _recorded) = scan_deps().await;

        // Sweep 1: claims budget 10 fills from A first
        // (7), then B takes the remaining 3.
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 10);
        assert_eq!(linked_count(&store, company_a).await, 7);
        assert_eq!(linked_count(&store, company_b).await, 3);

        // Sweep 2: A's queue is drained; B's remainder links.
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 4);
        assert_eq!(linked_count(&store, company_a).await, 7);
        assert_eq!(linked_count(&store, company_b).await, 7);
    }

    #[tokio::test]
    async fn tick_policy_deny_then_allow_flip_loads_policy_per_sweep() {
        let _guard = SCAN_SERIAL.lock().await;
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W2").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            board_setup(),
        )
        .await;
        let (deps, _recorded) = scan_deps().await;

        let deny_doc = json!({
            "schemaVersion": 1,
            "defaultEffect": "allow",
            "rules": [{
                "id": "deny-import",
                "priority": 0,
                "effect": "deny",
                "subject": {"type": "roles", "roles": ["board"]},
                "actions": ["skills.import"],
                "resources": {"sourceTypes": ["git"]},
            }],
        });
        store
            .replace_skill_policy(company_id, 0, &deny_doc)
            .await
            .unwrap();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Automatic skill updates are denied by company policy.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);

        // Flip to allow and make the parked row due
        // again: the next sweep must re-load the policy
        // document and link the binding.
        let allow_doc = json!({
            "schemaVersion": 1,
            "defaultEffect": "allow",
            "rules": [],
        });
        store
            .replace_skill_policy(company_id, 1, &allow_doc)
            .await
            .unwrap();
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[tokio::test]
    async fn tick_agent_setup_binding_denied_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W3").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            Setup {
                user: Some("board-user-1"),
                agent: Some("11111111-1111-1111-1111-111111111111"),
                local_trusted: false,
            },
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Choose a GitHub connection to authorize this agent-created repository.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_missing_setup_binding_denied_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W4").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            Setup {
                user: None,
                agent: None,
                local_trusted: false,
            },
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Choose a GitHub connection to enable automatic updates.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    /// Real seeded user (fake fixture) for the E34-15
    /// platform-arm tests: `local_trusted: false` setups
    /// decide through membership/grants, not local board.
    async fn make_user(store: &Store, slug: &str) -> (Uuid, String) {
        let user = store
            .create_user(
                &format!("User {slug}"),
                &format!("{slug}@example.test"),
                None,
            )
            .await
            .unwrap();
        (user.id, user.id.to_string())
    }

    async fn make_member(
        store: &Store,
        company_id: Uuid,
        slug: &str,
        role: &str,
    ) -> (Uuid, String) {
        let (user_id, user_id_text) = make_user(store, slug).await;
        store
            .ensure_membership(company_id, "user", &user_id_text, Some(role))
            .await
            .unwrap();
        (user_id, user_id_text)
    }

    fn real_setup(user: &str) -> Setup<'_> {
        Setup {
            user: Some(user),
            agent: None,
            local_trusted: false,
        }
    }

    #[tokio::test]
    async fn tick_revoked_member_denied_project_access_changed() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W5").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w5", "member").await;
        sqlx::query("UPDATE company_memberships SET status = 'inactive' WHERE principal_id = ?")
            .bind(&user_id_text)
            .execute(store.pool())
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        // E34-16 pin: denial keeps the retry shape.
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_user_without_membership_denied_project_access_changed() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W6").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_user(&store, "w6").await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_viewer_member_denied_at_authorize_gapfix_f2() {
        // GAP-FIX REV-security F2/F3: an active viewer
        // setup denies at authorize (PLATFORM_DENY) on
        // the binding arm — no anonymous-downgrade publish
        // attributed to the viewer. (Flips the landed
        // viewer-tolerated assertion.)
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W7").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w7", "viewer").await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Automatic skill updates are unavailable for the setup identity.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_empty_user_setup_denied_missing_verbatim_gapfix_f8() {
        // GAP-FIX C-F8: a stored empty-string user id is
        // a missing setup (upstream JS-falsy), stamped
        // with the rule-2 denial verbatim.
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W7E").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            Setup {
                user: Some(""),
                agent: None,
                local_trusted: false,
            },
        )
        .await;
        let deps = deny_deps();

        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Choose a GitHub connection to enable automatic updates.")
        );
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[test]
    fn oversized_guard_table_gapfix_c_f2() {
        use std::collections::HashSet;
        let installed = vec![json!({"path": "alpha/SKILL.md", "skillId": "skill-1"})];
        let root_installed = vec![json!({"path": "SKILL.md", "skillId": "skill-1"})];
        let uninstalled = vec![json!({"path": "alpha/SKILL.md", "skillId": null})];
        let stored = vec!["alpha/SKILL.md".to_owned(), "shared/lib.txt".to_owned()];
        let included_partial: HashSet<String> = ["alpha/SKILL.md".to_owned()].into_iter().collect();
        let included_all: HashSet<String> =
            ["alpha/SKILL.md".to_owned(), "shared/lib.txt".to_owned()]
                .into_iter()
                .collect();

        // Subset scan omitting an installed file: trips.
        assert!(oversized_refresh_guard_trips(
            "repository",
            false,
            true,
            false,
            &installed,
            &stored,
            &included_partial
        ));
        // Subset scan including everything: does not trip.
        assert!(!oversized_refresh_guard_trips(
            "repository",
            false,
            true,
            false,
            &installed,
            &stored,
            &included_all
        ));
        // Skills-mode degradation, installed file outside
        // the entry root: trips.
        assert!(oversized_refresh_guard_trips(
            "repository",
            true,
            false,
            false,
            &installed,
            &stored,
            &included_all
        ));
        // Skills-mode with outside references: trips even
        // when no stored file is omitted (root entry).
        assert!(oversized_refresh_guard_trips(
            "repository",
            true,
            false,
            true,
            &root_installed,
            &stored,
            &included_all
        ));
        // Skills-mode without omission or references: no.
        assert!(!oversized_refresh_guard_trips(
            "repository",
            true,
            false,
            false,
            &root_installed,
            &stored,
            &included_all
        ));
        // Stored skills-mode source, uninstalled entries,
        // and non-degraded repository scans never trip.
        assert!(!oversized_refresh_guard_trips(
            "skills",
            false,
            true,
            false,
            &installed,
            &stored,
            &included_partial
        ));
        assert!(!oversized_refresh_guard_trips(
            "repository",
            false,
            true,
            false,
            &uninstalled,
            &stored,
            &included_partial
        ));
        assert!(!oversized_refresh_guard_trips(
            "repository",
            false,
            false,
            true,
            &installed,
            &stored,
            &included_partial
        ));
    }

    #[test]
    fn parse_full_name_shapes_gapfix_c_f5() {
        assert_eq!(
            parse_github_full_name("https://github.com/owner/repo"),
            Some("owner/repo".to_owned())
        );
        assert_eq!(
            parse_github_full_name("https://github.com/owner/repo.git"),
            Some("owner/repo".to_owned())
        );
        assert_eq!(
            parse_github_full_name("https://github.com/owner/repo/"),
            Some("owner/repo".to_owned())
        );
        assert_eq!(
            parse_github_full_name("git@github.com:owner/repo.git"),
            Some("owner/repo".to_owned())
        );
        assert_eq!(
            parse_github_full_name("ssh://git@github.com/owner/repo.git"),
            Some("owner/repo".to_owned())
        );
        assert_eq!(parse_github_full_name("https://github.com/owner"), None);
        assert_eq!(parse_github_full_name(""), None);
    }

    #[tokio::test]
    async fn tick_scoped_skills_create_grant_denied_platform_verbatim() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W8").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w8", "member").await;
        store
            .set_principal_grants(
                company_id,
                "user",
                &user_id_text,
                &[(
                    "skills:create".to_owned(),
                    Some(json!({"projectId": project_id.to_string()})),
                )],
                None,
            )
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;
        let deps = deny_deps();

        // Scoped direct grant => deny_scope, not in the
        // fatal-except set => platform denial verbatim.
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(row.status, "error");
        assert_eq!(
            row.last_error.as_deref(),
            Some("Automatic skill updates are unavailable for the setup identity.")
        );
        assert!(row.active);
        assert_eq!(row.source_id, None);
        assert_eq!(source_count(&store, company_id).await, 0);
    }

    #[tokio::test]
    async fn tick_private_project_access_member_flow() {
        let _guard = SCAN_SERIAL.lock().await;
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "W9").await;
        let project_id = make_project(&store, company_id).await;
        let (_user_id, user_id_text) = make_member(&store, company_id, "w9", "member").await;
        sqlx::query("UPDATE projects SET visibility = 'private' WHERE id = ?")
            .bind(project_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        let binding_id = seed_binding(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            real_setup(&user_id_text),
        )
        .await;
        let (deps, _recorded) = scan_deps().await;

        // Member but not a project access member => denied.
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 0);
        let row = binding_row(&store, company_id, binding_id).await;
        assert_eq!(
            row.last_error.as_deref(),
            Some("Project access changed. Choose an authorized GitHub connection to retry.")
        );
        assert_eq!(row.source_id, None);

        // Grant the access row, make the parked row due
        // again, and the next sweep links.
        store
            .insert_project_access_member(company_id, project_id, "user", &user_id_text)
            .await
            .unwrap();
        sqlx::query("UPDATE project_skill_sources SET next_sync_at = ? WHERE id = ?")
            .bind(PAST)
            .bind(binding_id.to_string())
            .execute(store.pool())
            .await
            .unwrap();
        assert_eq!(tick_once(&store, &deps).await.unwrap().imported, 1);
        let row = binding_row(&store, company_id, binding_id).await;
        assert!(row.source_id.is_some());
        assert_eq!(row.status, "ready");
        assert_eq!(source_count(&store, company_id).await, 1);
    }

    #[test]
    fn binding_setup_does_not_restore_instance_admin_authority() {
        let company_id = Uuid::now_v7();
        let project_id = Uuid::now_v7();
        let inputs = AuthorizationInputs {
            principal_user_exists: Some(true),
            is_instance_admin: true,
            project_visibility: Some("private".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            authorize_worker_setup(
                &json!({}),
                company_id,
                Some("test-user"),
                None,
                None,
                false,
                None,
                None,
                &inputs,
                Some(project_id),
                "skills.import",
                "https://example.test/org/repo",
            ),
            Err(PROJECT_ACCESS_DENY.to_owned())
        );
    }

    #[tokio::test]
    async fn tick_grant_pins_fail_closed_without_reserving_work() {
        let store = Store::connect_memory().await.unwrap();
        let company_id = make_company(&store, "WPIN").await;
        let project_id = make_project(&store, company_id).await;
        let binding_id = seed_binding_full(
            &store,
            company_id,
            project_id,
            "https://github.com/owner/repo",
            board_setup(),
            None,
            Some("grant-1"),
            None,
        )
        .await;
        let connection = Uuid::new_v4();
        let source_id = seed_due_source_raw(&store, company_id, None, Some("grant-1"), false).await;
        let _unlinked_conn = connection;
        let deps = SkillWorkerDeps {
            base_url: "invalid-api-base".to_owned(),
            ..deny_deps()
        };

        let outcome = tick_once(&store, &deps).await.unwrap();
        assert_eq!((outcome.imported, outcome.checked), (0, 0));
        let binding = binding_row(&store, company_id, binding_id).await;
        assert_eq!(binding.status, "error");
        assert_eq!(binding.last_error.as_deref(), Some(RECONNECT_MESSAGE));
        assert_eq!(binding.lease_token, None);
        assert_eq!(binding.source_id, None);
        let budgets: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM company_skill_import_budgets")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(budgets, 0);

        let state: (String, Option<String>, Option<String>, i64) = sqlx::query_as(
            "SELECT refresh_grant_id, last_error, lease_token, automatic_budget_bytes
             FROM company_skill_sources WHERE id = ?",
        )
        .bind(source_id.to_string())
        .fetch_one(store.pool())
        .await
        .unwrap();
        assert_eq!(
            state,
            (
                "grant-1".to_owned(),
                Some(RECONNECT_MESSAGE.to_owned()),
                None,
                512 * 1024 * 1024
            )
        );
    }

    async fn seed_due_source_raw(
        store: &Store,
        company_id: Uuid,
        connection: Option<Uuid>,
        grant: Option<&str>,
        check_commit: bool,
    ) -> Uuid {
        let source_id = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO company_skill_sources (id, company_id, repository_url, full_name,
             repository_id, last_scan_commit, connection_id, refresh_grant_id, refresh_local_trusted,
             created_at) VALUES (?, ?, 'https://github.com/owner/repo', 'owner/repo', ?, ?, ?, ?, 1, ?)",
        )
        .bind(source_id.to_string())
        .bind(company_id.to_string())
        .bind(check_commit.then_some("123"))
        .bind(check_commit.then_some("last-scan"))
        .bind(connection.map(|id| id.to_string()))
        .bind(grant)
        .bind(PAST)
        .execute(store.pool())
        .await
        .unwrap();
        source_id
    }

    #[tokio::test]
    async fn due_probe_checks_limiter_before_resolving_credentials() {
        let store = Store::connect_memory().await.unwrap();
        let company = make_company(&store, "WPROBE").await;
        let connection =
            crate::services::skill_github_auth::tests::seed_github_connection(&store, company)
                .await;
        let source_id = seed_due_source_raw(&store, company, Some(connection), None, true).await;
        let deps = SkillWorkerDeps {
            base_url: "invalid-api-base".to_owned(),
            ..deny_deps()
        };
        let caller = scan_caller(&stored_http_actor(None, true), company);
        let _permit = deps
            .shared
            .limiter
            .acquire(&company.to_string(), &caller.caller_id)
            .unwrap();

        assert_eq!(tick_once(&store, &deps).await.unwrap().checked, 0);
        let row = store
            .get_company_skill_source_any_scope(company, source_id)
            .await
            .unwrap()
            .unwrap();
        assert!(
            row.last_error
                .as_deref()
                .unwrap()
                .contains("already running")
        );
        assert!(row.lease_token.is_none());
        let access_events: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM secret_access_events")
            .fetch_one(store.pool())
            .await
            .unwrap();
        assert_eq!(access_events, 0);
    }

    #[test]
    fn retry_schedule_table_matches_upstream_values() {
        // E42-4 rows (`skill-source-retry.test.ts` values):
        // fc0=300k, fc2=1.2M, fc20+=3.6M cap, delay honored
        // when larger, tiny delay falls back to backoff,
        // huge delay clamps to 86.4M (24h). Automatic-BUDGET
        // seconds quirk: callers pass `None` for
        // limited-automatic (pinned at the stamp sites);
        // the pure fn cannot receive Infinity (i64 domain),
        // so the `None` backoff row pins that arm.
        let base = OffsetDateTime::parse(
            "2026-01-01T00:00:00.000Z",
            &time::format_description::well_known::Rfc3339,
        )
        .unwrap();
        let cases: &[(Option<i64>, i64, &str)] = &[
            (None, 0, "2026-01-01T00:05:00.000Z"),
            (None, 2, "2026-01-01T00:20:00.000Z"),
            (None, 20, "2026-01-01T01:00:00.000Z"),
            (Some(7_200_000), 0, "2026-01-01T02:00:00.000Z"),
            (Some(100), 0, "2026-01-01T00:05:00.000Z"),
            (Some(1_000_000_000_000), 0, "2026-01-02T00:00:00.000Z"),
            // Limited-initial honored (900k > 300k backoff).
            (Some(900_000), 0, "2026-01-01T00:15:00.000Z"),
            // Negative delay never beats backoff.
            (Some(-5), 1, "2026-01-01T00:10:00.000Z"),
        ];
        for (delay, fc, expected) in cases {
            assert_eq!(
                skill_source_retry_at(*delay, *fc, base),
                *expected,
                "delay={delay:?} fc={fc}"
            );
        }
    }

    #[test]
    fn stored_actor_limiter_keys_pin_nil_divergence() {
        // E42-10 recorded quirk: non-UUID stored user ids
        // collapse to the nil board for the limiter key
        // while decide keeps the string id.
        let company = Uuid::new_v4();
        let nil_http = stored_http_actor(Some("board-user-1"), true);
        assert_eq!(
            scan_caller(&nil_http, company).caller_id,
            "board:local_implicit"
        );
        let session_http = stored_http_actor(Some("board-user-1"), false);
        assert_eq!(
            scan_caller(&session_http, company).caller_id,
            "board:session"
        );
        let uuid_text = "33333333-3333-3333-3333-333333333333";
        let uuid_http = stored_http_actor(Some(uuid_text), false);
        assert_eq!(
            scan_caller(&uuid_http, company).caller_id,
            format!("board:{uuid_text}")
        );
        let none_http = stored_http_actor(None, true);
        assert_eq!(
            scan_caller(&none_http, company).caller_id,
            "board:local_implicit"
        );
    }
}
