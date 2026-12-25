//! Authorization `decide()` substrate, first tranche
//! (Phase 34 contract E34-1..E34-11): board + standard-agent
//! arms for exactly two actions (`project:read`,
//! `skill_config:update`), the protected skill-grant
//! tri-state, the responsible-user intersection (incl. the
//! skill exception), and the project-privacy overlay.
//!
//! `decide()` is PURE and synchronous (E34-1): it performs
//! no store I/O; every read arrives preloaded in
//! [`AuthorizationInputs`] (E34-12, DB lane). Port of
//! upstream `server/src/services/authorization.ts`
//! (`decideBase` board/agent branches,
//! `decideWithProtectedChangeGrants`, `decidePrincipalGrant`,
//! `applyResponsibleUserIntersection`, privacy gate in
//! `decide()`), reduced to the two tranche actions.
//!
//! Recorded absences/divergences (contract section 8):
//! - Authorizing-user intersection absent (E34-9): Rust
//!   `Actor` has no authorizing field.
//! - Interaction denial is an exact no-op (E34-10): both
//!   tranche actions map to no upstream operation.
//! - Shadow/off env modes not ported (E34-8/E34-11):
//!   enforce-only equals the upstream default.
//! - Instance-admin DB source is the `"user".is_instance_admin`
//!   column, not upstream `instance_user_roles` (E34-21).
//! - Agent key-scope / low-trust pre-arms absent (E34-22).
//! - Unscoped `scopeAllows` reduction: upstream
//!   `authorization.ts:500-501` denies ANY non-empty grant
//!   scope when no requested scope is supplied (both
//!   tranche callers pass none), whatever its keys.

use std::collections::BTreeSet;

use paperclip_db::resource_visibility::ReadScope;
use paperclip_db::{
    AuthorizationInputs, GrantSnapshot, IssueCreator, MembershipSnapshot, Store, StoreError,
    WorkerBindingAuth,
};
use paperclip_domain::{Approval, HeartbeatRun, Issue, Project};
use serde_json::Value;
use uuid::Uuid;

use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::services::skill_policy::{SkillPolicyPrincipal, evaluate};

/// Direct skill-change permission (E34-6).
const SKILLS_CREATE: &str = "skills:create";
/// Suggest-changes skill permission (E34-6).
const SKILLS_SUGGEST: &str = "skills:suggest-changes";

/// The tranche actions (E34-1) plus `issue:read` /
/// `issue:comment` / `issue:mutate` (run-identity step 1,
/// D10–D12). Every other upstream action is out of scope
/// this phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecideAction {
    ProjectRead,
    SkillConfigUpdate,
    IssueRead,
    IssueComment,
    IssueMutate,
}

impl DecideAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ProjectRead => "project:read",
            Self::SkillConfigUpdate => "skill_config:update",
            Self::IssueRead => "issue:read",
            Self::IssueComment => "issue:comment",
            Self::IssueMutate => "issue:mutate",
        }
    }
}

/// The two tranche resource kinds (E34-1).
#[derive(Debug, Clone, PartialEq)]
pub enum DecideResource {
    Company {
        company_id: Uuid,
    },
    Project {
        company_id: Uuid,
        project_id: Option<Uuid>,
    },
}

impl DecideResource {
    pub fn company_id(&self) -> Uuid {
        match self {
            Self::Company { company_id } => *company_id,
            Self::Project { company_id, .. } => *company_id,
        }
    }
}

/// Actor shape `decide()` consumes (E34-2). Board reuses
/// `crate::auth::BoardSource` directly.
#[derive(Debug, Clone, PartialEq)]
pub enum DecideActor {
    Board {
        user_id: Option<String>,
        source: BoardSource,
        is_instance_admin: bool,
        ignore_instance_admin: bool,
    },
    Agent {
        agent_id: String,
        company_id: Uuid,
        on_behalf_of_user_id: Option<String>,
    },
    None,
}

/// Grant echo on allow/deny-scope outcomes where upstream
/// echoes the matched grant (E34-3/E34-5/E34-6). `scope` is
/// the DB scope verbatim (`None` = no scope stored).
#[derive(Debug, Clone, PartialEq)]
pub struct GrantEcho {
    pub principal_type: &'static str,
    pub principal_id: String,
    pub permission_key: String,
    pub scope: Option<Value>,
}

/// One authorization verdict (E34-3), mirroring upstream
/// `AuthorizationDecision` minus the non-tranche fields.
/// `code` is set only by the responsible-user intersection.
#[derive(Debug, Clone, PartialEq)]
pub struct AuthorizationDecision {
    pub allowed: bool,
    pub action: &'static str,
    pub reason: &'static str,
    pub explanation: String,
    pub code: Option<&'static str>,
    pub grant: Option<GrantEcho>,
}

fn allow(
    action: DecideAction,
    reason: &'static str,
    explanation: impl Into<String>,
    grant: Option<GrantEcho>,
) -> AuthorizationDecision {
    AuthorizationDecision {
        allowed: true,
        action: action.as_str(),
        reason,
        explanation: explanation.into(),
        code: None,
        grant,
    }
}

fn deny(
    action: DecideAction,
    reason: &'static str,
    explanation: impl Into<String>,
    grant: Option<GrantEcho>,
) -> AuthorizationDecision {
    AuthorizationDecision {
        allowed: false,
        action: action.as_str(),
        reason,
        explanation: explanation.into(),
        code: None,
        grant,
    }
}

/// Batch `project:read` evaluation (Phase 35 E35-3):
/// upstream `decideReads` reduced to the tranche —
/// `decide(actor, ProjectRead, resource, inputs[i])` per
/// index, order preserved (the pure sync `decide()` makes
/// the sequential map the faithful reduction of upstream's
/// concurrency-8 pool). ONLY `Project` resources are
/// accepted: the upstream issue/company action mapping
/// names actions the Rust tranche does not have (E34-1),
/// so a non-Project resource is a caller bug pinned by
/// `debug_assert`, never a silent company-scope fallback.
/// Lengths must match (`assert_eq!`, house fail-loud:
/// silent zip-truncation would manufacture denials).
pub fn decide_reads(
    actor: &DecideActor,
    resources: &[DecideResource],
    inputs: &[AuthorizationInputs],
) -> Vec<AuthorizationDecision> {
    assert_eq!(
        resources.len(),
        inputs.len(),
        "decide_reads resources/inputs length mismatch"
    );
    resources
        .iter()
        .zip(inputs.iter())
        .map(|(resource, input)| {
            debug_assert!(
                matches!(resource, DecideResource::Project { .. }),
                "decide_reads accepts only Project resources (E35-3)"
            );
            decide(actor, DecideAction::ProjectRead, resource, input)
        })
        .collect()
}

/// Pure authorization decision (E34-1): base arms →
/// responsible-user intersection → project-privacy overlay.
/// Authorizing-user intersection (E34-9) and interaction
/// (E34-10) are exact no-ops in this tranche.
pub fn decide(
    actor: &DecideActor,
    action: DecideAction,
    resource: &DecideResource,
    inputs: &AuthorizationInputs,
) -> AuthorizationDecision {
    let company_id = resource.company_id();
    let base = decide_base(actor, action, company_id, inputs);
    let intersected = apply_responsible_user_intersection(actor, action, company_id, base, inputs);
    apply_project_privacy(actor, action, resource, intersected, inputs)
}

fn membership_active(membership: &Option<MembershipSnapshot>) -> bool {
    membership
        .as_ref()
        .is_some_and(|membership| membership.status == "active")
}

/// Upstream `decideBase` reduced to the tranche (E34-4,
/// E34-7): board and agent branches only.
fn decide_base(
    actor: &DecideActor,
    action: DecideAction,
    company_id: Uuid,
    inputs: &AuthorizationInputs,
) -> AuthorizationDecision {
    match actor {
        DecideActor::None => {
            // E34-7 step 1 / register R1: explanation pinned
            // inert (no Phase-34 caller reaches decide None).
            deny(
                action,
                "deny_unauthenticated",
                "Authentication required.",
                None,
            )
        }
        DecideActor::Board {
            user_id,
            source,
            is_instance_admin,
            ignore_instance_admin,
        } => {
            // E34-4 step 1: local implicit board first.
            if *source == BoardSource::LocalImplicit {
                return allow(
                    action,
                    "allow_local_board",
                    "Allowed because the actor is the local implicit board.",
                    None,
                );
            }
            // E35-14 (Phase-34 LOW-1, pinned divergence):
            // a stored principal-existence miss denies
            // BEFORE the instance-admin arm — an orphaned
            // membership row for a deleted user must not
            // pass. Upstream board arms never check this;
            // the LocalImplicit arm above still wins (the
            // nil-UUID local board has no user row). `None`
            // (agent principals, hand-built inputs) skips.
            if inputs.principal_user_exists == Some(false) {
                return deny(
                    action,
                    "deny_missing_membership",
                    "This user is not an active member of this company.",
                    None,
                );
            }
            // E34-4 step 2 / E34-21: extractor flag OR the
            // DB-loaded inputs flag, unless ignored.
            if !ignore_instance_admin && (*is_instance_admin || inputs.is_instance_admin) {
                return allow(
                    action,
                    "allow_instance_admin",
                    "Allowed because the actor is an instance admin.",
                    None,
                );
            }
            let Some(user_id) = user_id.as_ref().filter(|id| !id.trim().is_empty()) else {
                return deny(
                    action,
                    "deny_unauthenticated",
                    "Board user id is required.",
                    None,
                );
            };
            match action {
                // Run-identity D10: `issue:read` board base is
                // the same active-membership rule as
                // `project:read` (viewer role included; the
                // status check is role-blind).
                DecideAction::ProjectRead | DecideAction::IssueRead => {
                    if membership_active(&inputs.membership) {
                        allow(
                            action,
                            "allow_simple_company_member",
                            "Allowed by standard same-company board membership visibility.",
                            None,
                        )
                    } else {
                        deny(
                            action,
                            "deny_missing_membership",
                            "This user is not an active member of this company.",
                            None,
                        )
                    }
                }
                // Run-identity D11/D12: write bases deny
                // viewer-role members (TS board write base);
                // the read arms above stay role-blind. The
                // local-implicit/instance-admin pre-arms above
                // still apply to every action.
                DecideAction::IssueComment | DecideAction::IssueMutate => {
                    let role = inputs
                        .membership
                        .as_ref()
                        .and_then(|membership| membership.role.as_deref());
                    if membership_active(&inputs.membership) && role != Some("viewer") {
                        allow(
                            action,
                            "allow_simple_company_member",
                            "Allowed by standard same-company board membership visibility.",
                            None,
                        )
                    } else if membership_active(&inputs.membership) {
                        deny(
                            action,
                            "deny_missing_grant",
                            format!(
                                "This user does not have permission to {}.",
                                action_phrase(action)
                            ),
                            None,
                        )
                    } else {
                        deny(
                            action,
                            "deny_missing_membership",
                            "This user is not an active member of this company.",
                            None,
                        )
                    }
                }
                DecideAction::SkillConfigUpdate => protected_skill_grants(
                    action,
                    "user",
                    user_id,
                    &inputs.membership,
                    &inputs.grants,
                ),
            }
        }
        DecideActor::Agent {
            agent_id,
            company_id: actor_company_id,
            ..
        } => {
            if agent_id.trim().is_empty() {
                return deny(
                    action,
                    "deny_unauthenticated",
                    "Agent authentication required.",
                    None,
                );
            }
            if *actor_company_id != company_id {
                return deny(
                    action,
                    "deny_company_boundary",
                    "Agent key cannot access another company.",
                    None,
                );
            }
            let loaded_company = company_id.to_string();
            if inputs.agent_company_id.as_deref() != Some(loaded_company.as_str()) {
                return deny(
                    action,
                    "deny_company_boundary",
                    "Actor agent was not found in the target company.",
                    None,
                );
            }
            match action {
                DecideAction::ProjectRead
                | DecideAction::IssueRead
                | DecideAction::IssueComment
                | DecideAction::IssueMutate => allow(
                    action,
                    "allow_company_agent",
                    "Allowed by standard same-company agent visibility.",
                    None,
                ),
                DecideAction::SkillConfigUpdate => protected_skill_grants(
                    action,
                    "agent",
                    agent_id,
                    &inputs.membership,
                    &inputs.grants,
                ),
            }
        }
    }
}

fn grant_echo(
    principal_type: &'static str,
    principal_id: &str,
    permission_key: &str,
    scope: &Option<Value>,
) -> GrantEcho {
    GrantEcho {
        principal_type,
        principal_id: principal_id.to_owned(),
        permission_key: permission_key.to_owned(),
        scope: scope.clone(),
    }
}

/// Upstream `decidePrincipalGrant` minus the `tools:*`
/// role-default arm (unreachable: tranche keys are
/// `skills:*` only, E34-5).
fn decide_principal_grant(
    action: DecideAction,
    principal_type: &'static str,
    principal_id: &str,
    permission_key: &str,
    membership: &Option<MembershipSnapshot>,
    grants: &[GrantSnapshot],
) -> AuthorizationDecision {
    if !membership_active(membership) {
        let explanation = if principal_type == "agent" {
            "This agent is not an active member of this company."
        } else {
            "This user is not an active member of this company."
        };
        return deny(action, "deny_missing_membership", explanation, None);
    }
    let Some(grant) = grants
        .iter()
        .find(|grant| grant.permission_key == permission_key)
    else {
        return deny(
            action,
            "deny_missing_grant",
            format!("Missing permission: {permission_key}."),
            None,
        );
    };
    if !scope_allows_unscoped(&grant.scope) {
        return deny(
            action,
            "deny_scope",
            format!("Permission {permission_key} does not cover the requested scope."),
            Some(grant_echo(
                principal_type,
                principal_id,
                permission_key,
                &grant.scope,
            )),
        );
    }
    allow(
        action,
        "allow_explicit_grant",
        format!("Allowed by explicit grant {permission_key}."),
        Some(grant_echo(
            principal_type,
            principal_id,
            permission_key,
            &grant.scope,
        )),
    )
}

/// Upstream `decideWithProtectedChangeGrants` for the
/// skill keys, order pinned verbatim (E34-6). With no
/// requested scope, `allow_consented_change` is
/// unreachable in this tranche.
fn protected_skill_grants(
    action: DecideAction,
    principal_type: &'static str,
    principal_id: &str,
    membership: &Option<MembershipSnapshot>,
    grants: &[GrantSnapshot],
) -> AuthorizationDecision {
    let direct = decide_principal_grant(
        action,
        principal_type,
        principal_id,
        SKILLS_CREATE,
        membership,
        grants,
    );
    if direct.allowed {
        return allow(
            action,
            "allow_direct_change",
            format!("Allowed by direct change permission {SKILLS_CREATE}."),
            direct.grant,
        );
    }
    if direct.reason == "deny_missing_membership" {
        return direct;
    }
    let suggest = decide_principal_grant(
        action,
        principal_type,
        principal_id,
        SKILLS_SUGGEST,
        membership,
        grants,
    );
    if suggest.allowed {
        return deny(
            action,
            "deny_missing_consent",
            format!(
                "Permission {SKILLS_SUGGEST} requires accepted change consent before applying this mutation."
            ),
            suggest.grant,
        );
    }
    if suggest.reason == "deny_missing_membership" {
        return suggest;
    }
    if direct.reason == "deny_scope" {
        return direct;
    }
    if suggest.reason == "deny_scope" {
        return suggest;
    }
    deny(
        action,
        "deny_no_grant",
        format!("Missing permission: {SKILLS_CREATE} or {SKILLS_SUGGEST}."),
        None,
    )
}

/// `scopeAllows` reduced EXACTLY for the no-requested-scope
/// case (E34-1 carries no scope parameter; both tranche
/// callers pass none upstream). Upstream
/// `authorization.ts:500-501`: an absent/null/empty grant
/// scope allows, and ANY non-empty scope denies when
/// `!requestedScope` — whatever its keys or values
/// (unknown keys and empty lists included).
fn scope_allows_unscoped(scope: &Option<Value>) -> bool {
    match scope {
        None | Some(Value::Null) => true,
        Some(Value::Object(object)) => object.is_empty(),
        Some(Value::Array(items)) => items.is_empty(),
        Some(Value::String(text)) => text.is_empty(),
        Some(_) => false,
    }
}

fn action_phrase(action: DecideAction) -> &'static str {
    match action {
        DecideAction::ProjectRead => "view this project",
        DecideAction::SkillConfigUpdate => "change skills",
        DecideAction::IssueRead => "view this issue",
        DecideAction::IssueComment => "comment on this task",
        DecideAction::IssueMutate => "change this task",
    }
}

fn lower_first(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Upstream `plainDelegatedUserDenial` for tranche reasons.
fn plain_delegated_denial(subject: &str, reason: &str, action: DecideAction) -> String {
    let phrase = action_phrase(action);
    match reason {
        "deny_missing_membership" => {
            format!("{subject} is no longer an active member of this company.")
        }
        "deny_company_boundary" => format!("{subject} cannot act in this company."),
        "deny_unauthenticated" => {
            format!(
                "Paperclip could not confirm who {} is.",
                lower_first(subject)
            )
        }
        "deny_missing_grant" | "deny_no_grant" | "deny_scope" => {
            format!("{subject} does not have permission to {phrase}.")
        }
        "deny_missing_consent" => {
            format!(
                "{subject} can propose this change, but it needs approval before it is applied."
            )
        }
        "deny_project_private" => format!("{subject} cannot see this private project."),
        _ => format!("{subject} does not have permission to {phrase}."),
    }
}

/// Upstream `applyResponsibleUserIntersection` (E34-8),
/// enforce-mode only. Runs when the actor is an agent, the
/// base decision allowed, and `on_behalf_of` is non-blank.
fn apply_responsible_user_intersection(
    actor: &DecideActor,
    action: DecideAction,
    company_id: Uuid,
    base: AuthorizationDecision,
    inputs: &AuthorizationInputs,
) -> AuthorizationDecision {
    let (agent_id, on_behalf_of) = match actor {
        DecideActor::Agent {
            agent_id,
            on_behalf_of_user_id,
            ..
        } => (agent_id, on_behalf_of_user_id),
        _ => return base,
    };
    if !base.allowed {
        return base;
    }
    let Some(responsible_id) = on_behalf_of
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    else {
        return base;
    };
    let responsible = inputs.responsible.as_ref();
    let user_exists = responsible.is_some_and(|snapshot| snapshot.user_exists);
    let responsible_membership = responsible.and_then(|snapshot| snapshot.membership.as_ref());
    let responsible_active =
        membership_active(&responsible.and_then(|snapshot| snapshot.membership.clone()));
    // E34-8 step 1: skill exception — the agent's own direct
    // grant plus an active NON-VIEWER responsible user
    // suffices; no duplicate board grant required.
    // E35-15: hand-built inputs must also carry
    // `user_exists` (the loader zeroes membership/grants
    // for an absent responsible user upstream-faithfully;
    // this guard keeps pure callers on the same contract).
    let skill_exception = action == DecideAction::SkillConfigUpdate
        && user_exists
        && responsible_active
        && responsible_membership
            .is_none_or(|membership| membership.role.as_deref() != Some("viewer"))
        && base.reason == "allow_direct_change"
        && base.grant.as_ref().is_some_and(|grant| {
            grant.principal_type == "agent"
                && grant.principal_id == *agent_id
                && (grant.permission_key == SKILLS_CREATE || grant.permission_key == SKILLS_SUGGEST)
        });
    if skill_exception {
        return base;
    }
    // E34-8 step 2: board re-decide over the responsible
    // snapshot (decideBase only), only when the user exists
    // with an active membership.
    let user_decision = if user_exists && responsible_active {
        let snapshot = responsible.expect("responsible snapshot present");
        let mut responsible_inputs = inputs.clone();
        responsible_inputs.membership = snapshot.membership.clone();
        responsible_inputs.grants = snapshot.grants.clone();
        responsible_inputs.is_instance_admin = false;
        let board_actor = DecideActor::Board {
            user_id: Some(responsible_id.to_owned()),
            source: BoardSource::Session,
            is_instance_admin: false,
            ignore_instance_admin: true,
        };
        decide_base(&board_actor, action, company_id, &responsible_inputs)
    } else {
        deny(
            action,
            "deny_missing_membership",
            "The person this agent acts for is no longer an active member of this company.",
            None,
        )
    };
    if user_decision.allowed {
        return base;
    }
    // E34-8 step 4: deny carrying the user decision's reason
    // and grant, coded by snapshot availability.
    let unavailable = !(user_exists && responsible_active);
    let mut denied = deny(
        action,
        user_decision.reason,
        if unavailable {
            "The person this agent acts for is no longer an active member of this company."
                .to_owned()
        } else {
            plain_delegated_denial(
                "The person this agent acts for",
                user_decision.reason,
                action,
            )
        },
        user_decision.grant,
    );
    denied.code = Some(if unavailable {
        "RESPONSIBLE_USER_UNAVAILABLE"
    } else {
        "RESPONSIBLE_USER_UNAUTHORIZED"
    });
    denied
}

fn subject_present(inputs: &AuthorizationInputs, subject_type: &str, subject_id: &str) -> bool {
    inputs
        .project_access_subjects
        .iter()
        .any(|(kind, id)| kind == subject_type && id == subject_id)
}

/// Upstream post-intersection project-privacy gate (E34-11),
/// enforce-mode only.
fn apply_project_privacy(
    actor: &DecideActor,
    action: DecideAction,
    resource: &DecideResource,
    decision: AuthorizationDecision,
    inputs: &AuthorizationInputs,
) -> AuthorizationDecision {
    let DecideResource::Project {
        project_id: Some(_),
        ..
    } = resource
    else {
        return decision;
    };
    if action != DecideAction::ProjectRead
        || !decision.allowed
        || matches!(
            decision.reason,
            "allow_instance_admin" | "allow_local_board"
        )
    {
        return decision;
    }
    let Some(visibility) = inputs.project_visibility.as_deref() else {
        return decision;
    };
    let open = visibility == "open";
    let readable = match actor {
        DecideActor::Board { user_id, .. } => {
            open || user_id
                .as_ref()
                .is_some_and(|id| subject_present(inputs, "user", id))
        }
        DecideActor::Agent {
            agent_id,
            on_behalf_of_user_id,
            ..
        } => {
            let own = open || subject_present(inputs, "agent", agent_id);
            if !own {
                false
            } else {
                match on_behalf_of_user_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                {
                    None => true,
                    Some(delegate_id) => {
                        let delegate_readable =
                            open || subject_present(inputs, "user", delegate_id);
                        let delegate_active = membership_active(
                            &inputs
                                .responsible
                                .as_ref()
                                .and_then(|snapshot| snapshot.membership.clone()),
                        );
                        delegate_readable && delegate_active
                    }
                }
            }
        }
        DecideActor::None => false,
    };
    if readable {
        decision
    } else {
        deny(
            action,
            "deny_project_private",
            "Project is private and the actor is not an access member.",
            None,
        )
    }
}

/// Stored-setup actor conversion (E34-2), verbatim mirror of
/// upstream `setupActor` (`skill-source-sync.ts:102-106`):
/// agent setups carry the refresh user as `on_behalf_of`
/// unless it is `"local-board"`; board setups are session
/// (or local-implicit when trusted). Phase 42 E42-10: the
/// generalized form over bare snapshot fields (the due-source
/// arm has no `WorkerBindingAuth`); this wrapper keeps every
/// landed caller byte-identical.
pub fn stored_setup_actor(auth: &WorkerBindingAuth) -> DecideActor {
    stored_setup_decide_actor(
        auth.company_id,
        auth.refresh_user_id.as_deref(),
        auth.refresh_agent_id.as_deref(),
        auth.refresh_local_trusted,
    )
}

/// Generalized stored-setup `DecideActor` (Phase 42 E42-10):
/// same upstream `setupActor` mapping (`skill-source-sync.ts:
/// 102-106`) over bare snapshot fields.
pub fn stored_setup_decide_actor(
    company_id: Uuid,
    refresh_user_id: Option<&str>,
    refresh_agent_id: Option<&str>,
    refresh_local_trusted: bool,
) -> DecideActor {
    match refresh_agent_id {
        Some(agent_id) => DecideActor::Agent {
            agent_id: agent_id.to_owned(),
            company_id,
            on_behalf_of_user_id: refresh_user_id
                .filter(|user_id| *user_id != "local-board")
                .map(str::to_owned),
        },
        None => DecideActor::Board {
            user_id: refresh_user_id.map(str::to_owned),
            source: if refresh_local_trusted {
                BoardSource::LocalImplicit
            } else {
                BoardSource::Session
            },
            is_instance_admin: false,
            ignore_instance_admin: false,
        },
    }
}

/// A binding stores a principal, so old and new queued work both
/// re-authorize using current membership and explicit project access.
pub(crate) fn project_adoption_actor(
    refresh_user_id: Option<&str>,
    refresh_local_trusted: bool,
) -> DecideActor {
    DecideActor::Board {
        user_id: refresh_user_id.map(str::to_owned),
        source: if refresh_local_trusted {
            BoardSource::LocalImplicit
        } else {
            BoardSource::Session
        },
        is_instance_admin: false,
        ignore_instance_admin: true,
    }
}

/// Stored-setup HTTP actor (Phase 42 E42-10): ALWAYS the
/// board reader projection (upstream `readerActor`,
/// `skill-source-sync.ts:121-122` — board even for agent
/// setups). A stored user id that does not parse as a UUID
/// (the fixture `"board-user-1"` shape) collapses to the nil
/// board, so the scan limiter keys `board:local_implicit` /
/// `board:session` while `DecideActor` keeps the string id —
/// recorded limiter-only divergence, pinned by test.
pub fn stored_http_actor(refresh_user_id: Option<&str>, refresh_local_trusted: bool) -> Actor {
    Actor::Board {
        user_id: refresh_user_id
            .and_then(|text| Uuid::parse_str(text).ok())
            .unwrap_or_else(Uuid::nil),
        source: if refresh_local_trusted {
            BoardSource::LocalImplicit
        } else {
            BoardSource::Session
        },
        company_scope: None,
        instance_admin: false,
        memberships: vec![],
        read_only_companies: Vec::new(),
        read_only: false,
        restricted_key: false,
    }
}

/// HTTP actor conversion (E34-2): the nil-UUID local board
/// keeps its string id (the `LocalImplicit` arm short-circuits
/// before any lookup; the loader tolerates the miss).
pub fn http_actor(actor: &Actor) -> DecideActor {
    match actor {
        Actor::Board {
            user_id,
            source,
            instance_admin,
            ..
        } => DecideActor::Board {
            user_id: Some(user_id.to_string()),
            source: *source,
            is_instance_admin: *instance_admin,
            // The key extractor has already applied credential restrictions.
            ignore_instance_admin: *source == BoardSource::BoardKey && !*instance_admin,
        },
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id,
            ..
        } => DecideActor::Agent {
            agent_id: agent_id.to_string(),
            company_id: *company_id,
            on_behalf_of_user_id: agent_person(responsible_user_id),
        },
        Actor::None => DecideActor::None,
    }
}

/// The person an agent credential acts for. People here are UUID
/// users: the placeholders and an older key's free label name nobody
/// (as in `require_agent_key_delegation`), so that agent acts with its
/// own rights alone.
pub fn agent_person(label: &str) -> Option<String> {
    crate::routes_issues::d1_person(label).filter(|person| Uuid::parse_str(person).is_ok())
}

/// Whose task privacy applies to this request (W2-17). `None` is an
/// unauthenticated caller, who reads nothing. The company fence stays
/// with the caller.
pub fn read_scope(actor: &Actor) -> Option<ReadScope> {
    match actor {
        Actor::Board {
            source,
            instance_admin,
            ..
        } => Some(
            // The key extractor has already applied credential restrictions.
            if *instance_admin || *source == BoardSource::LocalImplicit {
                ReadScope::Admin(crate::routes_issues::board_user_id(actor))
            } else {
                ReadScope::User(crate::routes_issues::board_user_id(actor))
            },
        ),
        Actor::Agent {
            responsible_user_id,
            ..
        } if responsible_user_id == crate::auth::EVERYBODY => Some(ReadScope::User(String::new())),
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => Some(ReadScope::Agent {
            agent_id: *agent_id,
            on_behalf_of: agent_person(responsible_user_id),
        }),
        Actor::None => None,
    }
}

/// [`read_scope`], or 401 for a signed-out caller.
pub fn require_read_scope(actor: &Actor) -> Result<ReadScope, ApiError> {
    read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))
}

/// Whether this caller may read this task (TS `issue:read`). The
/// company fence is [`require_readable_issue`]'s.
pub async fn issue_readable(store: &Store, actor: &Actor, issue: &Issue) -> Result<bool, ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Ok(false);
    };
    let readable = store
        .readable_issue_ids(issue.company_id, &scope, &BTreeSet::from([issue.id]))
        .await
        .map_err(ApiError::from)?;
    Ok(readable.contains(&issue.id))
}

/// The gate every direct task route passes a loaded task through. A
/// task the caller may not read answers exactly as a missing one, also
/// to a viewer trying to write: "read-only" would admit it exists.
pub async fn require_readable_issue(
    store: &Store,
    actor: &Actor,
    issue: Issue,
) -> Result<Issue, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    if !actor.can_access_company(issue.company_id) || !issue_readable(store, actor, &issue).await? {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(issue.company_id)?;
    Ok(issue)
}

/// The run, if this caller may read its task. A foreign or unreadable
/// run answers as a missing one, before any other refusal.
pub async fn require_readable_run(
    store: &Store,
    actor: &Actor,
    run_id: Uuid,
) -> Result<HeartbeatRun, ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Err(ApiError::unauthorized("authentication required"));
    };
    let missing = || ApiError::not_found("Heartbeat run not found");
    let run = match store.get_run(run_id).await {
        Ok(run) => run,
        Err(StoreError::NotFound(_)) => return Err(missing()),
        Err(err) => return Err(err.into()),
    };
    if !actor.can_access_company(run.company_id)
        || store
            .readable_run_ids(run.company_id, &scope, &BTreeSet::from([run.id]))
            .await?
            .is_empty()
    {
        return Err(missing());
    }
    actor.require_company(run.company_id)?;
    Ok(run)
}

/// [`require_readable_issue`] for a project.
pub async fn require_readable_project(
    store: &Store,
    actor: &Actor,
    project: Project,
) -> Result<Project, ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Err(ApiError::unauthorized("authentication required"));
    };
    if !actor.can_access_company(project.company_id)
        || !store
            .project_readable(project.company_id, &scope, project.id)
            .await
            .map_err(ApiError::from)?
    {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(project.company_id)?;
    Ok(project)
}

/// The rows whose task (named by `key`) this caller may read, for
/// references inside an answer: hidden ones are left out unnamed.
pub async fn retain_readable_issues(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    key: &str,
    rows: Vec<Value>,
) -> Result<Vec<Value>, ApiError> {
    let Some(scope) = read_scope(actor) else {
        return Ok(Vec::new());
    };
    let id = |row: &Value| -> Option<Uuid> { Uuid::parse_str(row.get(key)?.as_str()?).ok() };
    let readable = store
        .readable_issue_ids(company_id, &scope, &rows.iter().filter_map(id).collect())
        .await
        .map_err(ApiError::from)?;
    Ok(rows
        .into_iter()
        .filter(|row| id(row).is_some_and(|id| readable.contains(&id)))
        .collect())
}

/// Remove the parent and project of readable rows where the caller may
/// not read those (a task never grants what it hangs under). The key
/// goes too, as on a task that has none; answers that always carry it
/// fill in null afterwards.
pub async fn redact_issue_references(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    issues: &mut [Value],
) -> Result<(), ApiError> {
    let ids = |issues: &[Value], key: &str| -> BTreeSet<Uuid> {
        issues
            .iter()
            .filter_map(|issue| Uuid::parse_str(issue.get(key)?.as_str()?).ok())
            .collect()
    };
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let parents = store
        .readable_issue_ids(company_id, &scope, &ids(issues, "parentId"))
        .await
        .map_err(ApiError::from)?;
    let projects = store
        .readable_project_ids(company_id, &scope, &ids(issues, "projectId"))
        .await
        .map_err(ApiError::from)?;
    for issue in issues {
        for (key, readable) in [("parentId", &parents), ("projectId", &projects)] {
            if let Some(row) = issue.as_object_mut()
                && let Some(id) = row.get(key).and_then(Value::as_str)
                && !Uuid::parse_str(id).is_ok_and(|id| readable.contains(&id))
            {
                row.remove(key);
                // They tell of the project: its folders and its branches.
                if key == "projectId" {
                    for name in [
                        "projectWorkspaceId",
                        "executionWorkspacePreference",
                        "executionWorkspaceSettings",
                        "workspaceSelection",
                        "workspacePendingSelection",
                    ] {
                        if let Some(value) = row.get_mut(name) {
                            *value = Value::Null;
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

/// The approval, if this caller may read every task it concerns.
pub async fn require_readable_approval(
    store: &Store,
    actor: &Actor,
    id: Uuid,
) -> Result<Approval, ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let approval = match store.get_approval(id).await {
        Ok(approval) => approval,
        Err(StoreError::NotFound(_)) => return Err(ApiError::resource_not_found()),
        Err(err) => return Err(err.into()),
    };
    if !actor.can_access_company(approval.company_id)
        || !store
            .approval_readable(approval.company_id, &scope, id)
            .await?
    {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(approval.company_id)?;
    Ok(approval)
}

/// The projects of this company the caller may read, for lists that
/// name the project of a task they show (D75).
pub async fn readable_projects(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
) -> Result<BTreeSet<Uuid>, ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    Ok(store.all_readable_project_ids(company_id, &scope).await?)
}

/// Blank stored references to tasks and projects the caller may not
/// read, in rows that are readable themselves (D75).
pub async fn blank_hidden_references(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    rows: &mut [Value],
    issue_keys: &[&str],
    project_keys: &[&str],
) -> Result<(), ApiError> {
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let ids = |rows: &[Value], keys: &[&str]| -> BTreeSet<Uuid> {
        rows.iter()
            .flat_map(|row| keys.iter().filter_map(|key| row.get(*key)?.as_str()))
            .filter_map(|id| Uuid::parse_str(id).ok())
            .collect()
    };
    let issues = store
        .readable_issue_ids(company_id, &scope, &ids(rows, issue_keys))
        .await?;
    let projects = store
        .readable_project_ids(company_id, &scope, &ids(rows, project_keys))
        .await?;
    for row in rows {
        for (keys, readable) in [(issue_keys, &issues), (project_keys, &projects)] {
            for key in keys {
                if let Some(value) = row.get_mut(*key)
                    && value.as_str().is_some_and(|id| {
                        !Uuid::parse_str(id).is_ok_and(|id| readable.contains(&id))
                    })
                {
                    *value = Value::Null;
                }
            }
        }
    }
    Ok(())
}

/// Blank the run a readable row came from where the caller may not read
/// that run.
pub async fn blank_hidden_runs(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    rows: &mut [Value],
    key: &str,
) -> Result<(), ApiError> {
    let scope = require_read_scope(actor)?;
    let run = |row: &Value| Uuid::parse_str(row.get(key)?.as_str()?).ok();
    let ids: BTreeSet<Uuid> = rows.iter().filter_map(run).collect();
    let readable = store.readable_run_ids(company_id, &scope, &ids).await?;
    for row in rows {
        if run(row).is_some_and(|id| !readable.contains(&id)) {
            row[key] = Value::Null;
        }
    }
    Ok(())
}

/// Whether a stored project ID is one of these projects.
pub fn names_readable_project(projects: &BTreeSet<Uuid>, id: Option<&str>) -> bool {
    id.and_then(|id| Uuid::parse_str(id).ok())
        .is_some_and(|id| projects.contains(&id))
}

/// Who a new task is recorded as made by, from the same credentials
/// (TS `createIssue`). An agent's person is responsible, not creator.
pub fn issue_creator(actor: &Actor) -> IssueCreator {
    match actor {
        Actor::Board { .. } => IssueCreator {
            user_id: crate::routes_issues::d1_person(&crate::routes_issues::board_user_id(actor)),
            is_operator: matches!(
                actor,
                Actor::Board {
                    source: BoardSource::LocalImplicit,
                    ..
                }
            ),
            ..IssueCreator::default()
        },
        Actor::Agent {
            agent_id,
            responsible_user_id,
            run_id,
            ..
        } => IssueCreator {
            user_id: None,
            agent_id: Some(*agent_id),
            run_id: *run_id,
            // Nobody for whoever owns the task, but an agent of the local
            // operator puts private work in that operator's project.
            responsible_user_id: crate::routes_issues::d1_person(responsible_user_id)
                .or_else(|| Some(responsible_user_id.clone()).filter(|id| id == "local-board")),
            ..IssueCreator::default()
        },
        Actor::None => IssueCreator::default(),
    }
}

/// The rules of a company for its skills and for whom they are asked, when that
/// one may change skills at all.
pub async fn skill_rules(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(Value, SkillPolicyPrincipal), ApiError> {
    // Principal identity shared by both stages (upstream
    // `:192-200`): board id uses the `local-board` form for
    // the nil-UUID implicit board (`routes_skill_sources`
    // precedent); the agent role loads from the agent row
    // (run-identity D13–D16 Gate A, mirroring Gate B).
    let (principal_type, principal_id, responsible_user_id) = match actor {
        Actor::Board { user_id, .. } => {
            let id = if user_id.is_nil() {
                "local-board".to_owned()
            } else {
                user_id.to_string()
            };
            ("user", id, None)
        }
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => (
            "agent",
            agent_id.to_string(),
            // D1 filter aligned with `http_actor` (blank /
            // `local-board` / `unknown` = no person).
            crate::routes_issues::d1_person(responsible_user_id),
        ),
        Actor::None => return Err(ApiError::unauthorized("Authentication required")),
    };
    let inputs = store
        .load_authorization_inputs(
            company_id,
            principal_type,
            &principal_id,
            responsible_user_id.as_deref(),
            None,
        )
        .await?;
    let decision = decide(
        &http_actor(actor),
        DecideAction::SkillConfigUpdate,
        &DecideResource::Company { company_id },
        &inputs,
    );
    if !decision.allowed
        && !matches!(
            decision.reason,
            "deny_no_grant" | "deny_missing_consent" | "deny_missing_grant"
        )
    {
        return Err(ApiError::forbidden(decision.explanation));
    }
    let policy = store.get_skill_policy(company_id).await?;
    let principal = if principal_type == "agent" {
        let agent_id = Uuid::parse_str(&principal_id).unwrap_or_else(|_| Uuid::nil());
        let role = store
            .get_agent(agent_id)
            .await
            .ok()
            .map(|row| row.role.as_str().to_owned());
        SkillPolicyPrincipal::agent(principal_id, role)
    } else {
        SkillPolicyPrincipal::board(principal_id)
    };
    Ok((policy, principal))
}

/// Skill-import authorize glue (E39-7, route layer,
/// pre-publish): mirrors upstream
/// `assertCanMutateCompanySkills` in order — (1) platform
/// `skill_config:update` decide, where a deny whose reason
/// is outside the fatal-except set
/// `{deny_no_grant, deny_missing_consent, deny_missing_grant}`
/// answers `forbidden(decision.explanation)` verbatim;
/// (2) company skill-policy `evaluate`, where a denial
/// answers the pinned verbatim 403. Callers run this
/// BEFORE the publish tx, so a deny writes nothing.
pub async fn assert_skill_import_authorized(
    store: &Store,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    resource: &Value,
) -> Result<(), ApiError> {
    let (policy, principal) = skill_rules(store, actor, company_id).await?;
    let verdict = evaluate(&policy, &principal, action, resource);
    if verdict.get("allowed").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(ApiError::forbidden("Skill action denied by company policy"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::ResponsibleSnapshot;
    use serde_json::json;

    const COMPANY: &str = "11111111-1111-1111-1111-111111111111";
    const OTHER_COMPANY: &str = "22222222-2222-2222-2222-222222222222";
    const USER: &str = "33333333-3333-3333-3333-333333333333";
    const RESPONSIBLE: &str = "44444444-4444-4444-4444-444444444444";
    const AGENT: &str = "55555555-5555-5555-5555-555555555555";
    const PROJECT: &str = "66666666-6666-6666-6666-666666666666";

    fn company() -> Uuid {
        Uuid::parse_str(COMPANY).unwrap()
    }

    fn project_resource() -> DecideResource {
        DecideResource::Project {
            company_id: company(),
            project_id: Some(Uuid::parse_str(PROJECT).unwrap()),
        }
    }

    fn company_resource() -> DecideResource {
        DecideResource::Company {
            company_id: company(),
        }
    }

    // Run-identity step 1 (D1): the `"unknown"` mint sentinel is
    // not a person at the HTTP projection.
    #[test]
    fn http_actor_filters_unknown_sentinel() {
        let agent = |responsible: &str| Actor::Agent {
            agent_id: Uuid::parse_str(AGENT).unwrap(),
            company_id: company(),
            responsible_user_id: responsible.to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        match http_actor(&agent("unknown")) {
            DecideActor::Agent {
                on_behalf_of_user_id,
                ..
            } => assert_eq!(on_behalf_of_user_id, None),
            other => panic!("expected agent, got {other:?}"),
        }
        match http_actor(&agent("  unknown  ")) {
            DecideActor::Agent {
                on_behalf_of_user_id,
                ..
            } => assert_eq!(on_behalf_of_user_id, None),
            other => panic!("expected agent, got {other:?}"),
        }
        match http_actor(&agent(RESPONSIBLE)) {
            DecideActor::Agent {
                on_behalf_of_user_id,
                ..
            } => assert_eq!(on_behalf_of_user_id.as_deref(), Some(RESPONSIBLE)),
            other => panic!("expected agent, got {other:?}"),
        }
        // D1 also filters the local-board sentinel (S6 sweep).
        match http_actor(&agent("local-board")) {
            DecideActor::Agent {
                on_behalf_of_user_id,
                ..
            } => assert_eq!(on_behalf_of_user_id, None),
            other => panic!("expected agent, got {other:?}"),
        }
    }

    fn membership(status: &str, role: Option<&str>) -> Option<MembershipSnapshot> {
        Some(MembershipSnapshot {
            status: status.to_owned(),
            role: role.map(ToOwned::to_owned),
        })
    }

    fn grant(key: &str, scope: Option<Value>) -> GrantSnapshot {
        GrantSnapshot {
            permission_key: key.to_owned(),
            scope,
        }
    }

    fn board_actor(source: BoardSource) -> DecideActor {
        DecideActor::Board {
            user_id: Some(USER.to_owned()),
            source,
            is_instance_admin: false,
            ignore_instance_admin: false,
        }
    }

    fn agent_actor(on_behalf_of: Option<&str>) -> DecideActor {
        DecideActor::Agent {
            agent_id: AGENT.to_owned(),
            company_id: company(),
            on_behalf_of_user_id: on_behalf_of.map(ToOwned::to_owned),
        }
    }

    fn agent_inputs() -> AuthorizationInputs {
        AuthorizationInputs {
            agent_company_id: Some(COMPANY.to_owned()),
            ..AuthorizationInputs::default()
        }
    }

    #[test]
    fn issue_read_board_and_agent_arms() {
        // Board: viewer+active allows (role-blind status
        // check, run-identity D10); missing membership denies.
        let board = board_actor(BoardSource::Session);
        let viewer_inputs = AuthorizationInputs {
            membership: membership("active", Some("viewer")),
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &board,
            DecideAction::IssueRead,
            &company_resource(),
            &viewer_inputs,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_simple_company_member");
        assert_eq!(decision.action, "issue:read");
        let denied = decide(
            &board,
            DecideAction::IssueRead,
            &company_resource(),
            &AuthorizationInputs::default(),
        );
        assert!(!denied.allowed);
        assert_eq!(denied.reason, "deny_missing_membership");
        // Agent: same-company base allows (no person attached).
        let agent = DecideActor::Agent {
            agent_id: "agent-1".to_owned(),
            company_id: Uuid::parse_str(COMPANY).expect("COMPANY uuid"),
            on_behalf_of_user_id: None,
        };
        let decision = decide(
            &agent,
            DecideAction::IssueRead,
            &company_resource(),
            &agent_inputs(),
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_company_agent");
    }

    #[test]
    fn issue_comment_board_viewer_denied_member_and_agent_allow() {
        let board = board_actor(BoardSource::Session);
        let viewer_inputs = AuthorizationInputs {
            membership: membership("active", Some("viewer")),
            ..AuthorizationInputs::default()
        };
        for action in [DecideAction::IssueComment, DecideAction::IssueMutate] {
            let denied = decide(&board, action, &company_resource(), &viewer_inputs);
            assert!(!denied.allowed, "{action:?}");
            assert_eq!(denied.reason, "deny_missing_grant");
            assert_eq!(denied.action, action.as_str());
        }
        let member_inputs = AuthorizationInputs {
            membership: membership("active", Some("member")),
            ..AuthorizationInputs::default()
        };
        let allowed = decide(
            &board,
            DecideAction::IssueComment,
            &company_resource(),
            &member_inputs,
        );
        assert!(allowed.allowed);
        assert_eq!(allowed.reason, "allow_simple_company_member");
        // Intersection: a viewer responsible user fails the
        // board re-decide for writes (UNAUTHORIZED code).
        let mut inputs = agent_inputs();
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("viewer")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::IssueComment,
            &company_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_grant");
        assert_eq!(decision.code, Some("RESPONSIBLE_USER_UNAUTHORIZED"));
        assert_eq!(
            decision.explanation,
            "The person this agent acts for does not have permission to comment on this task."
        );
    }

    #[test]
    fn local_board_allows_both_actions_with_empty_inputs() {
        let board = DecideActor::Board {
            user_id: None,
            source: BoardSource::LocalImplicit,
            is_instance_admin: false,
            ignore_instance_admin: false,
        };
        let inputs = AuthorizationInputs::default();
        for (action, resource) in [
            (DecideAction::ProjectRead, project_resource()),
            (DecideAction::SkillConfigUpdate, company_resource()),
        ] {
            let decision = decide(&board, action, &resource, &inputs);
            assert!(decision.allowed, "{action:?}");
            assert_eq!(decision.reason, "allow_local_board");
            assert_eq!(decision.action, action.as_str());
        }
    }

    #[test]
    fn instance_admin_via_actor_flag_inputs_flag_and_ignore() {
        let inputs = AuthorizationInputs::default();
        let mut flagged = board_actor(BoardSource::Session);
        if let DecideActor::Board {
            is_instance_admin, ..
        } = &mut flagged
        {
            *is_instance_admin = true;
        }
        let decision = decide(
            &flagged,
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert_eq!(decision.reason, "allow_instance_admin");

        let admin_inputs = AuthorizationInputs {
            is_instance_admin: true,
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &board_actor(BoardSource::Session),
            DecideAction::ProjectRead,
            &project_resource(),
            &admin_inputs,
        );
        assert_eq!(decision.reason, "allow_instance_admin");

        let ignored = DecideActor::Board {
            user_id: Some(USER.to_owned()),
            source: BoardSource::Session,
            is_instance_admin: true,
            ignore_instance_admin: true,
        };
        let decision = decide(
            &ignored,
            DecideAction::ProjectRead,
            &project_resource(),
            &admin_inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_membership");
    }

    #[test]
    fn board_project_read_viewer_active_allows_suspended_and_missing_deny() {
        let board = board_actor(BoardSource::Session);
        let viewer_inputs = AuthorizationInputs {
            membership: membership("active", Some("viewer")),
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &board,
            DecideAction::ProjectRead,
            &project_resource(),
            &viewer_inputs,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_simple_company_member");

        for inputs in [
            AuthorizationInputs {
                membership: membership("suspended", Some("member")),
                ..AuthorizationInputs::default()
            },
            AuthorizationInputs::default(),
        ] {
            let decision = decide(
                &board,
                DecideAction::ProjectRead,
                &project_resource(),
                &inputs,
            );
            assert!(!decision.allowed);
            assert_eq!(decision.reason, "deny_missing_membership");
            assert_eq!(
                decision.explanation,
                "This user is not an active member of this company."
            );
        }
    }

    fn skill_decide(grants: Vec<GrantSnapshot>) -> AuthorizationDecision {
        let inputs = AuthorizationInputs {
            membership: membership("active", Some("member")),
            grants,
            ..AuthorizationInputs::default()
        };
        decide(
            &board_actor(BoardSource::Session),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        )
    }

    #[test]
    fn skill_protected_tri_state_matrix() {
        // Direct unscoped ⇒ allow_direct_change + echo.
        let decision = skill_decide(vec![grant("skills:create", None)]);
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_direct_change");
        let echo = decision.grant.expect("grant echo");
        assert_eq!(echo.principal_type, "user");
        assert_eq!(echo.principal_id, USER);
        assert_eq!(echo.permission_key, "skills:create");
        assert_eq!(echo.scope, None);

        // Suggest-only ⇒ deny_missing_consent + echo.
        let decision = skill_decide(vec![grant("skills:suggest-changes", None)]);
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_consent");
        assert_eq!(
            decision.grant.expect("grant echo").permission_key,
            "skills:suggest-changes"
        );

        // Neither ⇒ deny_no_grant, no echo.
        let decision = skill_decide(vec![]);
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_no_grant");
        assert!(decision.grant.is_none());
        assert_eq!(
            decision.explanation,
            "Missing permission: skills:create or skills:suggest-changes."
        );
    }

    #[test]
    fn skill_non_member_propagates_missing_membership() {
        let inputs = AuthorizationInputs {
            grants: vec![grant("skills:create", None)],
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &board_actor(BoardSource::Session),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_membership");
    }

    #[test]
    fn skill_scope_pins_and_ordering() {
        // Direct grant with each pinned scope shape.
        let cases: Vec<(Value, bool)> = vec![
            (json!({}), true),
            (json!({"unknownKey": 1}), false),
            (json!({"projectId": "x"}), false),
            (json!({"allow": ["project:x"]}), false),
            (json!({"userIds": []}), false),
            (json!({"provider": "x"}), false),
        ];
        for (scope, allowed) in cases {
            let decision = skill_decide(vec![grant("skills:create", Some(scope.clone()))]);
            assert_eq!(decision.allowed, allowed, "scope {scope}");
            if allowed {
                assert_eq!(decision.reason, "allow_direct_change", "scope {scope}");
            } else {
                assert_eq!(decision.reason, "deny_scope", "scope {scope}");
                assert_eq!(decision.grant.expect("deny_scope echo").scope, Some(scope));
            }
        }

        // Ordering pin (E34-6 step 3 vs 5): direct deny_scope
        // + suggest allowed ⇒ deny_missing_consent.
        let decision = skill_decide(vec![
            grant("skills:create", Some(json!({"projectId": "x"}))),
            grant("skills:suggest-changes", None),
        ]);
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_consent");
        assert_eq!(
            decision.grant.expect("suggest echo").permission_key,
            "skills:suggest-changes"
        );
    }

    #[test]
    fn agent_project_read_same_company_allow_and_boundaries() {
        let decision = decide(
            &agent_actor(None),
            DecideAction::ProjectRead,
            &project_resource(),
            &agent_inputs(),
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_company_agent");

        // Cross-company actor.
        let cross = DecideActor::Agent {
            agent_id: AGENT.to_owned(),
            company_id: Uuid::parse_str(OTHER_COMPANY).unwrap(),
            on_behalf_of_user_id: None,
        };
        let decision = decide(
            &cross,
            DecideAction::ProjectRead,
            &project_resource(),
            &agent_inputs(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_company_boundary");
        assert_eq!(
            decision.explanation,
            "Agent key cannot access another company."
        );

        // Missing loaded-agent row.
        let inputs = AuthorizationInputs::default();
        let decision = decide(
            &agent_actor(None),
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_company_boundary");
        assert_eq!(
            decision.explanation,
            "Actor agent was not found in the target company."
        );
    }

    fn responsible_snapshot(
        user_exists: bool,
        membership: Option<MembershipSnapshot>,
        grants: Vec<GrantSnapshot>,
    ) -> Option<ResponsibleSnapshot> {
        Some(ResponsibleSnapshot {
            user_exists,
            membership,
            grants,
        })
    }

    #[test]
    fn responsible_skill_exception_allows_without_board_grant() {
        let mut inputs = agent_inputs();
        inputs.membership = membership("active", Some("member"));
        inputs.grants = vec![grant("skills:create", None)];
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("admin")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_direct_change");
        assert_eq!(decision.code, None);
        let echo = decision.grant.expect("agent grant echo");
        assert_eq!(echo.principal_type, "agent");
        assert_eq!(echo.principal_id, AGENT);
    }

    #[test]
    fn responsible_viewer_denies_unauthorized_with_plain_explanation() {
        let mut inputs = agent_inputs();
        inputs.membership = membership("active", Some("member"));
        inputs.grants = vec![grant("skills:create", None)];
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("viewer")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_no_grant");
        assert_eq!(decision.code, Some("RESPONSIBLE_USER_UNAUTHORIZED"));
        assert_eq!(
            decision.explanation,
            "The person this agent acts for does not have permission to change skills."
        );
    }

    #[test]
    fn responsible_missing_denies_unavailable_verbatim() {
        // No responsible snapshot at all: userExists=false.
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::ProjectRead,
            &project_resource(),
            &agent_inputs(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_membership");
        assert_eq!(decision.code, Some("RESPONSIBLE_USER_UNAVAILABLE"));
        assert_eq!(
            decision.explanation,
            "The person this agent acts for is no longer an active member of this company."
        );
    }

    #[test]
    fn responsible_no_on_behalf_of_base_stands() {
        let mut inputs = agent_inputs();
        inputs.membership = membership("active", Some("member"));
        inputs.grants = vec![grant("skills:create", None)];
        let decision = decide(
            &agent_actor(None),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_direct_change");
        assert_eq!(decision.code, None);
    }

    #[test]
    fn project_privacy_board_matrix() {
        let board = board_actor(BoardSource::Session);
        let base = AuthorizationInputs {
            membership: membership("active", Some("member")),
            ..AuthorizationInputs::default()
        };
        // Private + subject row ⇒ allow.
        let mut inputs = base.clone();
        inputs.project_visibility = Some("private".to_owned());
        inputs.project_access_subjects = vec![("user".to_owned(), USER.to_owned())];
        let decision = decide(
            &board,
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(decision.allowed, "{decision:?}");

        // Private, no row ⇒ deny_project_private.
        let mut inputs = base.clone();
        inputs.project_visibility = Some("private".to_owned());
        let decision = decide(
            &board,
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_project_private");
        assert_eq!(
            decision.explanation,
            "Project is private and the actor is not an access member."
        );

        // Open, no row ⇒ allow.
        let mut inputs = base.clone();
        inputs.project_visibility = Some("open".to_owned());
        let decision = decide(
            &board,
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(decision.allowed);

        // Missing project row (visibility None) ⇒ allow stands.
        let decision = decide(
            &board,
            DecideAction::ProjectRead,
            &project_resource(),
            &base,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_simple_company_member");

        // Instance-admin private-no-row ⇒ exempt allow.
        let mut admin_board = board_actor(BoardSource::Session);
        if let DecideActor::Board {
            is_instance_admin, ..
        } = &mut admin_board
        {
            *is_instance_admin = true;
        }
        let mut inputs = base;
        inputs.project_visibility = Some("private".to_owned());
        let decision = decide(
            &admin_board,
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(decision.allowed);
        assert_eq!(decision.reason, "allow_instance_admin");
    }

    #[test]
    fn project_privacy_agent_delegate_matrix() {
        // Private: own agent row + responsible active + delegate
        // user row ⇒ intersection passes, then privacy allows.
        let mut inputs = agent_inputs();
        inputs.project_visibility = Some("private".to_owned());
        inputs.project_access_subjects = vec![
            ("agent".to_owned(), AGENT.to_owned()),
            ("user".to_owned(), RESPONSIBLE.to_owned()),
        ];
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("member")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(decision.allowed, "{decision:?}");
        assert_eq!(decision.reason, "allow_company_agent");

        // Responsible inactive ⇒ denied even on an OPEN project
        // (intersection denies UNAVAILABLE; the overlay's
        // delegate-membership AND would deny likewise).
        let mut inputs = agent_inputs();
        inputs.project_visibility = Some("open".to_owned());
        inputs.responsible =
            responsible_snapshot(true, membership("suspended", Some("member")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.code, Some("RESPONSIBLE_USER_UNAVAILABLE"));
    }

    #[test]
    fn project_privacy_agent_private_deny_own_and_delegate_rows() {
        // Private, delegate user row present but NO own agent
        // row ⇒ deny_project_private (own-row branch). The
        // responsible intersection passes (active member), so
        // only the privacy overlay can deny.
        let mut inputs = agent_inputs();
        inputs.project_visibility = Some("private".to_owned());
        inputs.project_access_subjects = vec![("user".to_owned(), RESPONSIBLE.to_owned())];
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("member")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(!decision.allowed, "{decision:?}");
        assert_eq!(decision.reason, "deny_project_private");
        assert_eq!(decision.code, None);

        // Private, own agent row present but NO delegate user
        // row ⇒ deny_project_private (delegate-readable
        // branch), likewise past the intersection.
        let mut inputs = agent_inputs();
        inputs.project_visibility = Some("private".to_owned());
        inputs.project_access_subjects = vec![("agent".to_owned(), AGENT.to_owned())];
        inputs.responsible =
            responsible_snapshot(true, membership("active", Some("member")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::ProjectRead,
            &project_resource(),
            &inputs,
        );
        assert!(!decision.allowed, "{decision:?}");
        assert_eq!(decision.reason, "deny_project_private");
        assert_eq!(decision.code, None);
    }

    #[test]
    fn none_actor_denies_unauthenticated() {
        let decision = decide(
            &DecideActor::None,
            DecideAction::ProjectRead,
            &project_resource(),
            &AuthorizationInputs::default(),
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_unauthenticated");
    }

    #[test]
    fn actor_conversions_match_e34_2() {
        // http_actor: blank responsible ⇒ None; board-key style
        // board actor keeps its flag and source.
        let agent_http = Actor::Agent {
            agent_id: Uuid::parse_str(AGENT).unwrap(),
            company_id: company(),
            responsible_user_id: "  ".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(
            http_actor(&agent_http),
            DecideActor::Agent {
                agent_id: AGENT.to_owned(),
                company_id: company(),
                on_behalf_of_user_id: None,
            }
        );
        assert_eq!(http_actor(&Actor::None), DecideActor::None);
        let board_http = Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: true,
            memberships: vec![],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        };
        assert_eq!(
            http_actor(&board_http),
            DecideActor::Board {
                user_id: Some(Uuid::nil().to_string()),
                source: BoardSource::LocalImplicit,
                is_instance_admin: true,
                ignore_instance_admin: false,
            }
        );

        // stored_setup_actor: agent setup with "local-board"
        // refresh user ⇒ on_behalf_of None.
        let auth = WorkerBindingAuth {
            binding_id: Uuid::nil(),
            company_id: company(),
            project_id: Uuid::parse_str(PROJECT).unwrap(),
            workspace_id: None,
            repository_url: "https://github.com/owner/repo".to_owned(),
            tracking_ref: None,
            connection_id: None,
            refresh_user_id: Some("local-board".to_owned()),
            refresh_agent_id: Some(AGENT.to_owned()),
            refresh_local_trusted: false,
            refresh_grant_id: None,
            failure_count: 0,
            inputs: AuthorizationInputs::default(),
        };
        assert_eq!(
            stored_setup_actor(&auth),
            DecideActor::Agent {
                agent_id: AGENT.to_owned(),
                company_id: company(),
                on_behalf_of_user_id: None,
            }
        );
        let board_auth = WorkerBindingAuth {
            refresh_agent_id: None,
            refresh_user_id: Some(USER.to_owned()),
            refresh_local_trusted: true,
            ..auth
        };
        assert_eq!(
            stored_setup_actor(&board_auth),
            DecideActor::Board {
                user_id: Some(USER.to_owned()),
                source: BoardSource::LocalImplicit,
                is_instance_admin: false,
                ignore_instance_admin: false,
            }
        );
    }

    #[test]
    fn stored_http_actor_board_projection_table() {
        // Phase 42 E42-10: UUID board user, session source.
        assert_eq!(
            stored_http_actor(Some(USER), false),
            Actor::Board {
                user_id: Uuid::parse_str(USER).unwrap(),
                source: BoardSource::Session,
                company_scope: None,
                instance_admin: false,
                memberships: vec![],
                read_only_companies: Vec::new(),
                read_only: false,
                restricted_key: false,
            }
        );
        // Trusted nil board.
        assert_eq!(
            stored_http_actor(None, true),
            Actor::Board {
                user_id: Uuid::nil(),
                source: BoardSource::LocalImplicit,
                company_scope: None,
                instance_admin: false,
                memberships: vec![],
                read_only_companies: Vec::new(),
                read_only: false,
                restricted_key: false,
            }
        );
        // Non-UUID stored id collapses to nil (limiter-only
        // divergence) while the decide actor keeps the string.
        let http = stored_http_actor(Some("board-user-1"), true);
        assert!(matches!(
            &http,
            Actor::Board {
                user_id,
                source: BoardSource::LocalImplicit,
                ..
            } if user_id.is_nil()
        ));
        assert_eq!(
            stored_setup_decide_actor(company(), Some("board-user-1"), None, true),
            DecideActor::Board {
                user_id: Some("board-user-1".to_owned()),
                source: BoardSource::LocalImplicit,
                is_instance_admin: false,
                ignore_instance_admin: false,
            }
        );
        // Generalized decide actor equals the wrapper shape.
        assert_eq!(
            stored_setup_decide_actor(company(), Some("local-board"), Some(AGENT), false),
            DecideActor::Agent {
                agent_id: AGENT.to_owned(),
                company_id: company(),
                on_behalf_of_user_id: None,
            }
        );
        assert_eq!(
            stored_setup_decide_actor(company(), Some(USER), None, false),
            DecideActor::Board {
                user_id: Some(USER.to_owned()),
                source: BoardSource::Session,
                is_instance_admin: false,
                ignore_instance_admin: false,
            }
        );
    }

    #[test]
    fn decide_reads_preserves_order_and_empty_is_empty() {
        let board = board_actor(BoardSource::Session);
        let member = AuthorizationInputs {
            membership: membership("active", Some("member")),
            project_visibility: Some("open".to_owned()),
            ..AuthorizationInputs::default()
        };
        let outsider = AuthorizationInputs {
            project_visibility: Some("open".to_owned()),
            ..AuthorizationInputs::default()
        };
        let other_project = Uuid::parse_str("77777777-7777-7777-7777-777777777777").unwrap();
        let resources = vec![
            project_resource(),
            DecideResource::Project {
                company_id: company(),
                project_id: Some(other_project),
            },
            project_resource(),
        ];
        let decisions = decide_reads(&board, &resources, &[member.clone(), outsider, member]);
        assert_eq!(decisions.len(), 3);
        assert!(decisions[0].allowed, "{:?}", decisions[0]);
        assert!(!decisions[1].allowed, "{:?}", decisions[1]);
        assert_eq!(decisions[1].reason, "deny_missing_membership");
        assert!(decisions[2].allowed, "{:?}", decisions[2]);
        assert!(
            decide_reads(&board, &[], &[]).is_empty(),
            "empty input decides nothing (E35-3)"
        );
    }

    #[test]
    #[should_panic(expected = "length mismatch")]
    fn decide_reads_length_mismatch_panics() {
        let board = board_actor(BoardSource::Session);
        let _ = decide_reads(
            &board,
            &[project_resource()],
            &[
                AuthorizationInputs::default(),
                AuthorizationInputs::default(),
            ],
        );
    }

    #[test]
    fn principal_existence_gate_denies_before_instance_admin() {
        // E35-14: Some(false) denies even with an active
        // membership and the instance-admin actor flag.
        let mut flagged = board_actor(BoardSource::Session);
        if let DecideActor::Board {
            is_instance_admin, ..
        } = &mut flagged
        {
            *is_instance_admin = true;
        }
        let ghost = AuthorizationInputs {
            principal_user_exists: Some(false),
            membership: membership("active", Some("member")),
            is_instance_admin: true,
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &flagged,
            DecideAction::ProjectRead,
            &project_resource(),
            &ghost,
        );
        assert!(!decision.allowed);
        assert_eq!(decision.reason, "deny_missing_membership");
        assert_eq!(
            decision.explanation,
            "This user is not an active member of this company."
        );

        // LocalImplicit still wins: the nil-UUID local
        // board has no user row and never consults it.
        let local = DecideActor::Board {
            user_id: None,
            source: BoardSource::LocalImplicit,
            is_instance_admin: false,
            ignore_instance_admin: false,
        };
        let decision = decide(
            &local,
            DecideAction::ProjectRead,
            &project_resource(),
            &ghost,
        );
        assert!(decision.allowed, "{decision:?}");
        assert_eq!(decision.reason, "allow_local_board");

        // Some(true) passes through to the existing arms.
        let live = AuthorizationInputs {
            principal_user_exists: Some(true),
            membership: membership("active", Some("member")),
            ..AuthorizationInputs::default()
        };
        let decision = decide(
            &board_actor(BoardSource::Session),
            DecideAction::ProjectRead,
            &project_resource(),
            &live,
        );
        assert!(decision.allowed, "{decision:?}");
    }

    #[test]
    fn responsible_exception_requires_existing_user() {
        // E35-15: hand-built inputs with a deleted
        // responsible user (orphan membership + agent
        // direct grant) must NOT fire the skill exception.
        let mut inputs = agent_inputs();
        inputs.membership = membership("active", Some("member"));
        inputs.grants = vec![grant("skills:create", None)];
        inputs.responsible =
            responsible_snapshot(false, membership("active", Some("admin")), vec![]);
        let decision = decide(
            &agent_actor(Some(RESPONSIBLE)),
            DecideAction::SkillConfigUpdate,
            &company_resource(),
            &inputs,
        );
        assert!(!decision.allowed, "{decision:?}");
        assert_eq!(decision.code, Some("RESPONSIBLE_USER_UNAVAILABLE"));
    }

    // -- E39-7 assert_skill_import_authorized (store-backed) --

    fn authz_board_actor(user_id: Uuid, source: BoardSource) -> Actor {
        Actor::Board {
            user_id,
            source,
            company_scope: None,
            instance_admin: false,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    async fn authz_company(store: &Store) -> Uuid {
        store
            .create_company("Authz Co", "AUTHZ39")
            .await
            .expect("company")
            .id
    }

    fn import_resource() -> Value {
        json!({"sourceType": "git", "sourceLocator": "https://github.com/Owner/Repo"})
    }

    #[tokio::test]
    async fn import_authorized_none_actor_unauthorized() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        match assert_skill_import_authorized(
            &store,
            &Actor::None,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        {
            Err(ApiError::Unauthorized(msg)) => assert_eq!(msg, "Authentication required"),
            Err(other) => panic!("expected Unauthorized, got {other:?}"),
            Ok(()) => panic!("expected Unauthorized, got Ok"),
        }
    }

    #[tokio::test]
    async fn import_authorized_local_board_no_policy_allowed() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        let actor = authz_board_actor(Uuid::nil(), BoardSource::LocalImplicit);
        assert_skill_import_authorized(
            &store,
            &actor,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        .expect("local board import authorized");
    }

    #[tokio::test]
    async fn import_authorized_policy_deny_forbidden_verbatim() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        store
            .replace_skill_policy(
                company_id,
                0,
                &json!({"defaultEffect": "deny", "rules": []}),
            )
            .await
            .expect("deny policy");
        let actor = authz_board_actor(Uuid::nil(), BoardSource::LocalImplicit);
        match assert_skill_import_authorized(
            &store,
            &actor,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        {
            Err(ApiError::Forbidden(msg)) => {
                assert_eq!(msg, "Skill action denied by company policy");
            }
            Err(other) => panic!("expected Forbidden, got {other:?}"),
            Ok(()) => panic!("expected Forbidden, got Ok"),
        }
    }

    #[tokio::test]
    async fn import_authorized_platform_non_exempt_deny_explanation_verbatim() {
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        // Session board user with no user row: the loader's
        // principal-existence miss denies
        // `deny_missing_membership` (outside the fatal-except
        // set), so the decide explanation passes verbatim.
        let actor = authz_board_actor(Uuid::new_v4(), BoardSource::Session);
        match assert_skill_import_authorized(
            &store,
            &actor,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        {
            Err(ApiError::Forbidden(msg)) => {
                assert_eq!(msg, "This user is not an active member of this company.");
            }
            Err(other) => panic!("expected Forbidden, got {other:?}"),
            Ok(()) => panic!("expected Forbidden, got Ok"),
        }
    }

    #[tokio::test]
    async fn import_authorized_deny_no_grant_exempt_reaches_policy() {
        use paperclip_domain::{AdapterType, AgentRole};
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        let agent = store
            .create_agent(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        // Active membership but no skills grant: the
        // platform stage denies deny_missing_grant, which
        // is in the fatal-except set (E39-7).
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, created_at, updated_at) \
             VALUES (?, ?, 'agent', ?, 'active', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(agent.id.to_string())
        .execute(store.pool())
        .await
        .expect("membership");
        let actor = Actor::Agent {
            agent_id: agent.id,
            company_id,
            responsible_user_id: "user-1".to_string(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_skill_import_authorized(
            &store,
            &actor,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        .expect("deny_missing_grant exempt");
    }

    #[tokio::test]
    async fn import_authorized_agent_role_denies_via_roles_rule() {
        use paperclip_domain::{AdapterType, AgentRole};
        let store = Store::connect_memory().await.expect("memory store");
        let company_id = authz_company(&store).await;
        let agent = store
            .create_agent(
                company_id,
                "Worker",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        sqlx::query(
            "INSERT INTO company_memberships \
             (id, company_id, principal_type, principal_id, status, created_at, updated_at) \
             VALUES (?, ?, 'agent', ?, 'active', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
        )
        .bind(Uuid::new_v4().to_string())
        .bind(company_id.to_string())
        .bind(agent.id.to_string())
        .execute(store.pool())
        .await
        .expect("membership");
        // Deny every engineer via a roles rule; the default
        // effect allows, so only the loaded agent role can
        // deny (run-identity D13–D16 Gate A). Responsible
        // `"unknown"` is no person (D1): the platform stage
        // reaches the policy stage.
        store
            .replace_skill_policy(
                company_id,
                0,
                &json!({
                    "schemaVersion": 1, "defaultEffect": "allow", "rules": [{
                        "id": "deny-engineers", "priority": 0, "effect": "deny",
                        "subject": {"type": "roles", "roles": ["engineer"]},
                        "actions": ["skills.import"],
                    }]
                }),
            )
            .await
            .expect("policy");
        let actor = Actor::Agent {
            agent_id: agent.id,
            company_id,
            responsible_user_id: "unknown".to_string(),
            run_id: None,
            relayed_human_user_id: None,
        };
        match assert_skill_import_authorized(
            &store,
            &actor,
            company_id,
            "skills.import",
            &import_resource(),
        )
        .await
        {
            Err(ApiError::Forbidden(msg)) => {
                assert_eq!(msg, "Skill action denied by company policy");
            }
            Err(other) => panic!("expected policy Forbidden, got {other:?}"),
            Ok(()) => panic!("expected roles-rule deny, got Ok"),
        }
    }

    /// W2-17: which privacy a request reads under, and who a task it
    /// makes is recorded as made by.
    #[test]
    fn read_scope_and_creator_follow_the_credential() {
        let person = Uuid::new_v4();
        let company = Uuid::new_v4();
        let board = |source, user_id, instance_admin| Actor::Board {
            source,
            user_id,
            company_scope: None,
            instance_admin,
            memberships: vec![company],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        };
        let member = board(BoardSource::BoardKey, person, false);
        assert_eq!(
            read_scope(&member),
            Some(ReadScope::User(person.to_string()))
        );
        assert_eq!(
            issue_creator(&member).user_id.as_deref(),
            Some(person.to_string().as_str())
        );
        for actor in [
            board(BoardSource::BoardKey, person, true),
            board(BoardSource::LocalImplicit, Uuid::nil(), false),
        ] {
            let reader = crate::routes_issues::board_user_id(&actor);
            assert_eq!(read_scope(&actor), Some(ReadScope::Admin(reader)));
        }
        // The local board is nobody in particular.
        let local = issue_creator(&board(BoardSource::LocalImplicit, Uuid::nil(), false));
        assert_eq!((local.user_id, local.agent_id), (None, None));

        let (agent_id, run) = (Uuid::new_v4(), Uuid::new_v4());
        for (label, on_behalf_of) in [
            (person.to_string(), Some(person.to_string())),
            ("unknown".to_owned(), None),
            ("local-board".to_owned(), None),
            (" ".to_owned(), None),
        ] {
            let actor = Actor::Agent {
                agent_id,
                company_id: company,
                responsible_user_id: label.clone(),
                run_id: Some(run),
                relayed_human_user_id: None,
            };
            let creator = issue_creator(&actor);
            let local = (label == "local-board").then(|| label.clone());
            assert_eq!(creator.responsible_user_id, on_behalf_of.clone().or(local));
            assert_eq!(creator.user_id, None);
            assert_eq!(
                (creator.agent_id, creator.run_id),
                (Some(agent_id), Some(run))
            );
            assert_eq!(
                read_scope(&actor),
                Some(ReadScope::Agent {
                    agent_id,
                    on_behalf_of
                })
            );
        }
        // An older key's free label names nobody, so its agent reads
        // with its own rights alone.
        let labelled = Actor::Agent {
            agent_id,
            company_id: company,
            responsible_user_id: "ops team".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        assert_eq!(
            read_scope(&labelled),
            Some(ReadScope::Agent {
                agent_id,
                on_behalf_of: None
            })
        );
        assert_eq!(read_scope(&Actor::None), None);
    }
}
