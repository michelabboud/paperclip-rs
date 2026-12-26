//! Decisions bounded-core routes (Phase 10 contract section S2):
//! HMAC-signed decision specs with provenance + snapshot
//! existence on create, signature verification on decide/dismiss,
//! lazy expiry, stats, and board/gated cancel.
//!
//! Phase 11 S3 executes TWO of six effect types synchronously
//! inside decide (`comment_on_issue`, `update_issue_status`)
//! with per-effect execution rows (migration 0033); Phase 12
//! S6 adds `assign_issue` under the same claim/staleness/
//! finish discipline (board-only authority divergence D12-4
//! recorded for the Phase 11-13 effects). Phase 13 adds
//! `resolve_blocker` under the same discipline via the
//! dedicated store op. Phase 14 U2 adds `create_issue`
//! under the same claim-once / strict-staleness / finish
//! discipline via its dedicated store op (defaults parent
//! and project from the signed target, honors draft
//! `blockedByIssueIds`, result exactly `{issueId}`); the
//! signed target stays the execution row's target. Phase 15
//! W2 adds the last one (`cancel_issue_tree`) under the same
//! claim-once / strict-staleness / finish discipline via its
//! dedicated store op: create signs the BFS descendant scope
//! (`descendantCount`/`descendantIds`) into the target
//! snapshot, and the executor cancels the signed tree in
//! reverse order with the interpolated `reasonComment` on
//! the target only (result exactly `{cancelledIssueIds}`).
//! Recorded divergences: no upstream interaction-policy
//! asserts (GAP-FIX, security review HIGH: create-time
//! per-descendant authz and the in-tx origin deny now both
//! require every cancel-referenced issue — target and
//! descendants — to be positively assigned to the origin
//! agent, failing closed where upstream would consult its
//! full trust/privacy substrate); cancel rides the
//! board-direct branch, so no decider `tasks:assign` half
//! applies (decide is already board-gated).
//! GAP-FIX (security review HIGH): `create_issue` executes
//! only under origin intersection — the store op denies
//! `deny_decision_intersection` when the origin agent lacks
//! mutate (CORE-lite predicate) on any referenced issue, and
//! the executor denies the same when an assignee-bearing
//! `create_issue`/`assign_issue` draft's decider lacks
//! null-scope `tasks:assign`.
//! Phase 16 X1 origin halves: the Phase-15 positive
//! predicate (`assignee_agent_id == Some(origin_agent)`,
//! the W15-2 accepted fail-closed divergence) now ships for
//! all six effect types at create (403) and in-tx at decide
//! (`deny_decision_intersection` /
//! `origin_agent_not_assignee`): comment / status /
//! resolve_blocker (target + in-company remove ids) /
//! assign-origin join cancel (target + descendants) under
//! the positive form. Phase 17 (X16-8 closed) joins
//! `create_issue` (target + effective parent + blockers)
//! onto the same positive form at create and in-tx; Rust
//! positive remains stricter than upstream mutate (accepted
//! W15-2 divergence, same as the other five). There is NO
//! board-origin exemption anywhere: create/bundle require a run-bound
//! agent and `origin_agent_id` is NOT NULL, so the decider
//! is always board and the origin always an agent (X16-2).
//! Assign both-halves failure reports `userReason` only
//! (executor-first; X16-9 recorded divergence).
//! Continuation delivery is attempted after settle/dismiss/
//! cancel/lazy-expire when policy wakes the origin agent.
//! Interaction policy stays DEFERRED (no decide substrate).
//!
//! Authz pins: create/bundle require company then an agent with
//! run context (403 otherwise); list is board-only; stats are
//! board|agent with agents forced to their own origin; get is
//! board|agent with agents origin-only; decide/dismiss are
//! board-only (`local-implicit-board` for LocalImplicit, mirroring
//! upstream `boardUserId`); cancel is board|agent origin-only.
//! Proposals to lay decisions aside: `routes_archive_proposals`.
//!
//! Signing: the secret is the `decision_signing_secret` String
//! INT stores on `AppState` at boot (resolved once fail-fast by
//! `services::decision_signing`, never a OnceLock). The signed
//! spec is `{decisionId, options, targetSnapshots}` under the
//! manual canonical serializer.
//!
//! The handler generates the decision id before insert, signs
//! the spec over it, and passes it to the store as the row id
//! (upstream likewise generates the id before insert), so
//! decide-time verification over the row id matches.

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_archive_proposals::{ARCHIVE, carry_out, key_of, proposed};
use crate::services::agent_files::to_the_end;
use crate::services::attention_receipts::Handled;
use crate::services::authorization::{read_scope, require_read_scope};
use crate::services::decision_signing as signing;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/decisions",
            post(create_decision).get(list_decisions),
        )
        .route("/api/companies/{cid}/decision-bundles", post(create_bundle))
        .route("/api/companies/{cid}/decisions/stats", get(decision_stats))
        .route("/api/decisions/{id}", get(get_decision))
        .route("/api/decisions/{id}/decide", post(decide_decision))
        .route("/api/decisions/{id}/dismiss", post(dismiss_decision))
        .route("/api/decisions/{id}/cancel", post(cancel_decision))
}

type HandlerResult = Result<Response, ApiError>;

pub(crate) fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

fn signing_secret(state: &AppState) -> &str {
    &state.decision_signing_secret
}

fn fmt_rfc3339(at: OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_default()
}

fn parse_rfc3339_loose(raw: &str) -> Option<OffsetDateTime> {
    let text = raw.trim();
    if let Ok(parsed) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
    {
        return Some(parsed);
    }
    let date = time::Date::parse(
        text,
        &time::macros::format_description!("[year]-[month]-[day]"),
    )
    .ok()?;
    Some(time::PrimitiveDateTime::new(date, time::Time::MIDNIGHT).assume_utc())
}

fn now() -> OffsetDateTime {
    paperclip_domain::now()
}

// -- actor helpers -----------------------------------------------------------------

/// Decided-by identity: the board user id string, with the
/// upstream `local-implicit-board` literal for LocalImplicit.
/// Identity-less non-local board actors (nil user id, e.g. a
/// legacy board key) answer 401 instead of stamping the nil
/// UUID as decider: decide/dismiss/cancel execute destructive
/// effects (`resolve_blocker` deletes dependency edges), so
/// they must never run under a shared anonymous identity
/// (secrets `me_owner` / cli-auth precedent).
fn board_user_id(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => Ok("local-implicit-board".to_owned()),
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Ok(user_id.to_string()),
        Actor::Board { .. } => Err(ApiError::unauthorized(
            "User identity required for board decisions",
        )),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn require_board_or_agent(actor: &Actor) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } | Actor::Agent { .. } => Ok(()),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Create requires an agent acting inside a run (API-key agents
/// carry `run_id None` and correctly 403).
pub(crate) fn agent_context(actor: &Actor) -> Result<(Uuid, Uuid), ApiError> {
    match actor {
        Actor::Agent {
            agent_id,
            run_id: Some(run_id),
            ..
        } => Ok((*agent_id, *run_id)),
        _ => Err(ApiError::forbidden("Agent run context required")),
    }
}

fn parse_company(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("company not found"))
}

fn parse_decision_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::resource_not_found())
}

fn row_company_id(row: &Value) -> Option<Uuid> {
    row.get("companyId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

async fn load_decision(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<(Value, Uuid, Uuid), ApiError> {
    let id = parse_decision_id(raw_id)?;
    let scope =
        read_scope(actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let row = match state.store.get_decision(id).await {
        Ok(row) => row,
        Err(paperclip_db::StoreError::NotFound(_)) => return Err(ApiError::resource_not_found()),
        Err(err) => return Err(err.into()),
    };
    let company_id =
        row_company_id(&row).ok_or_else(|| ApiError::internal("decision row missing company"))?;
    if !actor.can_access_company(company_id)
        || !state
            .store
            .decision_readable(company_id, &scope, id)
            .await?
    {
        return Err(ApiError::resource_not_found());
    }
    actor.require_company(company_id)?;
    let origin_agent_id = row
        .get("originAgentId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| ApiError::internal("decision row missing origin agent"))?;
    Ok((row, company_id, origin_agent_id))
}

/// Outcome shape (Phase 11 S3): the decision row plus its
/// effect execution rows ordered by effect index (empty for
/// open/zero-effect decisions, legitimately).
/// Reload-then-outcome: used after continuation delivery so
/// the response reflects the flipped pending/delivered state.
async fn fresh_outcome(state: &AppState, decision_id: Uuid) -> Result<Value, ApiError> {
    let row = state.store.get_decision(decision_id).await?;
    outcome_with_executions(state, row).await
}

async fn outcome_with_executions(state: &AppState, row: Value) -> Result<Value, ApiError> {
    let decision_id = row
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let executions = match decision_id {
        Some(id) => Value::Array(state.store.list_decision_effect_executions(id).await?),
        None => json!([]),
    };
    let mut row = row;
    if let Some(obj) = row.as_object_mut() {
        obj.insert("executions".to_owned(), executions);
    }
    Ok(row)
}

async fn log_decision_activity(
    state: &AppState,
    company_id: Uuid,
    actor_type: &str,
    actor_id: &str,
    action: &str,
    decision: &Value,
    details: &Value,
) {
    let agent_id = decision
        .get("originAgentId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    let run_id = decision
        .get("originRunId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok());
    if let Err(err) = state
        .store
        .log_activity(
            company_id,
            actor_type,
            actor_id,
            action,
            "decision",
            decision
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default(),
            agent_id,
            run_id,
            details,
        )
        .await
    {
        tracing::warn!(%err, %action, "decision activity log failed");
    }
}

// -- body validation -------------------------------------------------------------

fn body_object(body: &Value) -> Result<&Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))
}

fn reject_only_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

fn req_trimmed(body: &Value, key: &str, min: usize, max: usize) -> Result<String, ApiError> {
    match body.get(key) {
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(text.to_owned())
        }
        _ => Err(ApiError::validation(format!("field {key} is required"))),
    }
}

fn opt_trimmed_nullable(
    body: &Value,
    key: &str,
    min: usize,
    max: usize,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let text = raw.trim();
            let len = text.chars().count();
            if len < min || len > max {
                return Err(ApiError::validation(format!(
                    "field {key} must be a string of {min} to {max} characters"
                )));
            }
            Ok(Some(text.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {key} must be a string"
        ))),
    }
}

fn req_string_max(body: &Value, key: &str, max: usize) -> Result<String, ApiError> {
    match body.get(key) {
        Some(Value::String(raw)) if raw.chars().count() <= max => Ok(raw.clone()),
        Some(Value::String(_)) => Err(ApiError::validation(format!(
            "field {key} must be at most {max} characters"
        ))),
        _ => Err(ApiError::validation(format!("field {key} is required"))),
    }
}

fn uuid_field(value: &Value, field: &str) -> Result<Uuid, ApiError> {
    match value {
        Value::String(raw) => Uuid::parse_str(raw)
            .map_err(|_| ApiError::validation(format!("field {field} must be a UUID string"))),
        _ => Err(ApiError::validation(format!(
            "field {field} must be a UUID string"
        ))),
    }
}

fn opt_uuid_field(body: &Value, key: &str) -> Result<Option<Uuid>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(uuid_field(value, key)?)),
    }
}

const ISSUE_STATUSES: [&str; 7] = [
    "backlog",
    "todo",
    "in_progress",
    "in_review",
    "done",
    "blocked",
    "cancelled",
];

/// Collect effect target ids (upstream `decisionEffectTargetIssueIds`).
fn effect_target_ids(effect: &Value) -> Vec<Uuid> {
    let mut ids = Vec::new();
    let mut push = |raw: Option<&Value>| {
        if let Some(Value::String(s)) = raw
            && let Ok(id) = Uuid::parse_str(s)
            && !ids.contains(&id)
        {
            ids.push(id);
        }
    };
    push(effect.get("targetIssueId"));
    if effect.get("type").and_then(Value::as_str) == Some("create_issue")
        && let Some(draft) = effect.get("draft")
    {
        push(draft.get("parentId"));
        if let Some(blocked) = draft.get("blockedByIssueIds").and_then(Value::as_array) {
            for entry in blocked {
                push(Some(entry));
            }
        }
    }
    if effect.get("type").and_then(Value::as_str) == Some("resolve_blocker")
        && let Some(remove) = effect
            .get("removeBlockedByIssueIds")
            .and_then(Value::as_array)
    {
        for entry in remove {
            push(Some(entry));
        }
    }
    ids
}

fn validate_effect(raw: &Value) -> Result<Value, ApiError> {
    let Some(effect) = raw.as_object() else {
        return Err(ApiError::validation("decision effect must be an object"));
    };
    let ty = match effect.get("type") {
        Some(Value::String(s)) => s.clone(),
        _ => return Err(ApiError::validation("field type is required")),
    };
    let known = [
        "comment_on_issue",
        "create_issue",
        "update_issue_status",
        "assign_issue",
        "cancel_issue_tree",
        "resolve_blocker",
    ];
    if !known.contains(&ty.as_str()) {
        return Err(ApiError::validation(format!(
            "unknown decision effect type: {ty}"
        )));
    }
    let target = uuid_field(
        effect
            .get("targetIssueId")
            .ok_or_else(|| ApiError::validation("field targetIssueId is required"))?,
        "targetIssueId",
    )?;
    let staleness = match effect.get("staleness") {
        Some(Value::String(s)) if s == "strict" || s == "lenient" => s.clone(),
        _ => {
            return Err(ApiError::validation(
                "field staleness must be one of strict, lenient",
            ));
        }
    };
    if ty == "cancel_issue_tree" && staleness != "strict" {
        return Err(ApiError::validation(
            "field staleness must be strict for cancel_issue_tree",
        ));
    }
    // Unknown nested keys are stripped by upstream zod objects;
    // the normalized rebuild below is what gets signed + stored.
    let mut out = Map::new();
    out.insert("type".to_owned(), json!(ty));
    out.insert("targetIssueId".to_owned(), json!(target.to_string()));
    out.insert("staleness".to_owned(), json!(staleness));
    let comment_field = |out: &mut Map<String, Value>| -> Result<(), ApiError> {
        match effect.get("comment") {
            None | Some(Value::Null) => Ok(()),
            Some(Value::String(raw)) => {
                let text = raw.trim();
                if text.is_empty() || text.chars().count() > 20_000 {
                    return Err(ApiError::validation(
                        "field comment must be a string of 1 to 20000 characters",
                    ));
                }
                out.insert("comment".to_owned(), json!(text));
                Ok(())
            }
            Some(_) => Err(ApiError::validation("field comment must be a string")),
        }
    };
    match ty.as_str() {
        "comment_on_issue" => {
            let text = req_trimmed(raw, "bodyMarkdown", 1, 20_000)?;
            out.insert("bodyMarkdown".to_owned(), json!(text));
        }
        "create_issue" => {
            let draft_raw = effect
                .get("draft")
                .ok_or_else(|| ApiError::validation("field draft is required"))?;
            let Some(draft) = draft_raw.as_object() else {
                return Err(ApiError::validation("field draft must be an object"));
            };
            let mut normalized = Map::new();
            normalized.insert(
                "title".to_owned(),
                json!(req_trimmed(draft_raw, "title", 1, 500)?),
            );
            if let Some(desc) = draft.get("description") {
                match desc {
                    Value::Null => {
                        normalized.insert("description".to_owned(), Value::Null);
                    }
                    Value::String(s) if s.chars().count() <= 100_000 => {
                        normalized.insert("description".to_owned(), json!(s));
                    }
                    _ => {
                        return Err(ApiError::validation(
                            "field description must be a string of at most 100000 characters",
                        ));
                    }
                }
            }
            let agent_assignee = opt_uuid_field(draft_raw, "assigneeAgentId")?;
            if let Some(id) = agent_assignee {
                normalized.insert("assigneeAgentId".to_owned(), json!(id.to_string()));
            }
            let user_assignee = opt_trimmed_nullable(draft_raw, "assigneeUserId", 1, 10_000)?;
            if let Some(user_id) = &user_assignee {
                normalized.insert("assigneeUserId".to_owned(), json!(user_id));
            }
            if agent_assignee.is_some() && user_assignee.is_some() {
                return Err(ApiError::validation("Only one assignee may be set"));
            }
            if let Some(parent) = opt_uuid_field(draft_raw, "parentId")? {
                normalized.insert("parentId".to_owned(), json!(parent.to_string()));
            }
            if let Some(project) = opt_uuid_field(draft_raw, "projectId")? {
                normalized.insert("projectId".to_owned(), json!(project.to_string()));
            }
            if let Some(goal) = opt_uuid_field(draft_raw, "goalId")? {
                normalized.insert("goalId".to_owned(), json!(goal.to_string()));
            }
            if let Some(blocked) = draft.get("blockedByIssueIds") {
                let Some(items) = blocked.as_array() else {
                    return Err(ApiError::validation(
                        "field blockedByIssueIds must be an array",
                    ));
                };
                if items.len() > 100 {
                    return Err(ApiError::validation(
                        "field blockedByIssueIds must have at most 100 entries",
                    ));
                }
                let mut ids = Vec::new();
                for item in items {
                    ids.push(json!(uuid_field(item, "blockedByIssueIds")?.to_string()));
                }
                normalized.insert("blockedByIssueIds".to_owned(), Value::Array(ids));
            }
            out.insert("draft".to_owned(), Value::Object(normalized));
        }
        "update_issue_status" => {
            match effect.get("status") {
                Some(Value::String(s)) if ISSUE_STATUSES.contains(&s.as_str()) => {
                    out.insert("status".to_owned(), json!(s));
                }
                _ => {
                    return Err(ApiError::validation(
                        "field status must be a valid issue status",
                    ));
                }
            }
            comment_field(&mut out)?;
        }
        "assign_issue" => {
            let agent_assignee = opt_uuid_field(raw, "assigneeAgentId")?;
            if let Some(id) = agent_assignee {
                out.insert("assigneeAgentId".to_owned(), json!(id.to_string()));
            }
            let user_assignee = opt_trimmed_nullable(raw, "assigneeUserId", 1, 10_000)?;
            if let Some(user_id) = &user_assignee {
                out.insert("assigneeUserId".to_owned(), json!(user_id));
            }
            let count =
                usize::from(agent_assignee.is_some()) + usize::from(user_assignee.is_some());
            if count != 1 {
                return Err(ApiError::validation("Exactly one assignee must be set"));
            }
            comment_field(&mut out)?;
        }
        "cancel_issue_tree" => {
            let text = req_trimmed(raw, "reasonComment", 1, 20_000)?;
            out.insert("reasonComment".to_owned(), json!(text));
        }
        "resolve_blocker" => {
            let Some(items) = effect
                .get("removeBlockedByIssueIds")
                .and_then(Value::as_array)
            else {
                return Err(ApiError::validation(
                    "field removeBlockedByIssueIds is required",
                ));
            };
            if items.is_empty() || items.len() > 100 {
                return Err(ApiError::validation(
                    "field removeBlockedByIssueIds must have 1 to 100 entries",
                ));
            }
            let mut ids = Vec::new();
            for item in items {
                ids.push(json!(
                    uuid_field(item, "removeBlockedByIssueIds")?.to_string()
                ));
            }
            out.insert("removeBlockedByIssueIds".to_owned(), Value::Array(ids));
        }
        _ => unreachable!("kind checked above"),
    }
    Ok(Value::Object(out))
}

struct ValidatedOptions {
    normalized: Value,
    target_ids: Vec<Uuid>,
    cancel_target_ids: Vec<Uuid>,
    guarded_target_ids: Vec<Uuid>,
}

fn validate_options(raw: &Value) -> Result<ValidatedOptions, ApiError> {
    let Some(options) = raw.as_array() else {
        return Err(ApiError::validation("field options must be an array"));
    };
    if options.is_empty() || options.len() > 8 {
        return Err(ApiError::validation(
            "field options must have 1 to 8 entries",
        ));
    }
    let mut normalized = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut targets: Vec<Uuid> = Vec::new();
    let mut cancel_target_ids: Vec<Uuid> = Vec::new();
    let mut guarded_target_ids: Vec<Uuid> = Vec::new();
    for option in options {
        let Some(map) = option.as_object() else {
            return Err(ApiError::validation("decision option must be an object"));
        };
        let id = req_trimmed(option, "id", 1, 120)?;
        if seen.contains(&id) {
            return Err(ApiError::validation("Decision option ids must be unique"));
        }
        seen.push(id.clone());
        let label = req_trimmed(option, "label", 1, 240)?;
        let mut out = Map::new();
        out.insert("id".to_owned(), json!(id));
        out.insert("label".to_owned(), json!(label));
        if let Some(desc) = map.get("description") {
            match desc {
                Value::Null => {
                    out.insert("description".to_owned(), Value::Null);
                }
                Value::String(s) if s.chars().count() <= 2_000 => {
                    out.insert("description".to_owned(), json!(s));
                }
                _ => {
                    return Err(ApiError::validation(
                        "field description must be a string of at most 2000 characters",
                    ));
                }
            }
        }
        let style = match map.get("style") {
            None => None,
            Some(Value::String(s))
                if ["default", "primary", "destructive"].contains(&s.as_str()) =>
            {
                Some(s.clone())
            }
            _ => {
                return Err(ApiError::validation(
                    "field style must be one of default, primary, destructive",
                ));
            }
        };
        if let Some(style) = &style {
            out.insert("style".to_owned(), json!(style));
        }
        let Some(effects) = map.get("effects").and_then(Value::as_array) else {
            return Err(ApiError::validation("field effects is required"));
        };
        if effects.len() > 10 {
            return Err(ApiError::validation(
                "field effects must have at most 10 entries",
            ));
        }
        let mut normalized_effects = Vec::new();
        for effect in effects {
            let normalized_effect = validate_effect(effect)?;
            if normalized_effect.get("type").and_then(Value::as_str) == Some("cancel_issue_tree")
                && style.as_deref() != Some("destructive")
            {
                return Err(ApiError::validation(
                    "Options that cancel an issue tree must use destructive style",
                ));
            }
            for target in effect_target_ids(&normalized_effect) {
                if !targets.contains(&target) {
                    targets.push(target);
                }
            }
            // Phase 16 X1 pin 2: comment / status / assign /
            // resolve ids (resolve via the helper includes
            // its `removeBlockedByIssueIds`) join the
            // create-time positive-assignment guard beside
            // the Phase-15 cancel guard. Phase 17 (X16-8):
            // `create_issue` ids (target + draft parent +
            // `blockedByIssueIds` via the helper) join the
            // same guard; cancel ids keep their existing
            // handling (collected independently below, no
            // behaviour change).
            if matches!(
                normalized_effect.get("type").and_then(Value::as_str),
                Some(
                    "comment_on_issue"
                        | "create_issue"
                        | "update_issue_status"
                        | "assign_issue"
                        | "resolve_blocker"
                )
            ) {
                for target in effect_target_ids(&normalized_effect) {
                    if !guarded_target_ids.contains(&target) {
                        guarded_target_ids.push(target);
                    }
                }
            }
            // Phase 15 W2: cancel targets additionally get
            // their signed descendant scope at create (pin 2);
            // `effect_target_ids` itself stays unchanged
            // (cancel contributes only its direct target).
            if normalized_effect.get("type").and_then(Value::as_str) == Some("cancel_issue_tree")
                && let Some(target) = normalized_effect
                    .get("targetIssueId")
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                && !cancel_target_ids.contains(&target)
            {
                cancel_target_ids.push(target);
            }
            normalized_effects.push(normalized_effect);
        }
        out.insert("effects".to_owned(), Value::Array(normalized_effects));
        normalized.push(Value::Object(out));
    }
    Ok(ValidatedOptions {
        normalized: Value::Array(normalized),
        target_ids: targets,
        cancel_target_ids,
        guarded_target_ids,
    })
}

fn validate_inputs(raw: &Value) -> Result<Value, ApiError> {
    let Some(inputs) = raw.as_array() else {
        return Err(ApiError::validation("field inputs must be an array"));
    };
    if inputs.len() > 4 {
        return Err(ApiError::validation(
            "field inputs must have at most 4 entries",
        ));
    }
    let mut normalized = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for input in inputs {
        let Some(map) = input.as_object() else {
            return Err(ApiError::validation("decision input must be an object"));
        };
        let id = req_trimmed(input, "id", 1, 120)?;
        if seen.contains(&id) {
            return Err(ApiError::validation("Decision input ids must be unique"));
        }
        seen.push(id.clone());
        let label = req_trimmed(input, "label", 1, 240)?;
        let mut out = Map::new();
        out.insert("id".to_owned(), json!(id));
        out.insert("label".to_owned(), json!(label));
        if let Some(placeholder) = map.get("placeholder") {
            match placeholder {
                Value::Null => {
                    out.insert("placeholder".to_owned(), Value::Null);
                }
                Value::String(s) if s.chars().count() <= 500 => {
                    out.insert("placeholder".to_owned(), json!(s));
                }
                _ => {
                    return Err(ApiError::validation(
                        "field placeholder must be a string of at most 500 characters",
                    ));
                }
            }
        }
        if let Some(required) = map.get("required") {
            match required {
                Value::Bool(b) => {
                    out.insert("required".to_owned(), Value::Bool(*b));
                }
                _ => {
                    return Err(ApiError::validation("field required must be a boolean"));
                }
            }
        }
        if let Some(max_length) = map.get("maxLength") {
            match max_length.as_i64() {
                Some(v) if (1..=20_000).contains(&v) => {
                    out.insert("maxLength".to_owned(), json!(v));
                }
                _ => {
                    return Err(ApiError::validation(
                        "field maxLength must be a positive integer up to 20000",
                    ));
                }
            }
        }
        normalized.push(Value::Object(out));
    }
    Ok(Value::Array(normalized))
}

pub(crate) struct ParsedCreate {
    /// Signed with those of the tasks. What a request sends never gets here.
    pub more_snapshots: Map<String, Value>,
    title: String,
    pub body_text: String,
    rule_key: Option<String>,
    options: Value,
    target_ids: Vec<Uuid>,
    cancel_target_ids: Vec<Uuid>,
    guarded_target_ids: Vec<Uuid>,
    inputs: Option<Value>,
    expires_at: Option<OffsetDateTime>,
    idempotency_key: Option<String>,
    continuation_policy: String,
    metadata: Value,
}

const CREATE_KEYS: [&str; 9] = [
    "title",
    "body",
    "ruleKey",
    "options",
    "inputs",
    "expiresAt",
    "idempotencyKey",
    "continuationPolicy",
    "metadata",
];

pub(crate) fn parse_create_decision(body: &Value) -> Result<ParsedCreate, ApiError> {
    body_object(body)?;
    reject_only_keys(body, &CREATE_KEYS)?;
    let title = req_trimmed(body, "title", 1, 500)?;
    let body_text = req_string_max(body, "body", 100_000)?;
    let rule_key = opt_trimmed_nullable(body, "ruleKey", 0, 240)?;
    let options_raw = body
        .get("options")
        .ok_or_else(|| ApiError::validation("field options is required"))?;
    let ValidatedOptions {
        normalized: options,
        target_ids,
        cancel_target_ids,
        guarded_target_ids,
    } = validate_options(options_raw)?;
    let inputs = match body.get("inputs") {
        None | Some(Value::Null) => None,
        Some(value) => Some(validate_inputs(value)?),
    };
    let expires_at =
        match body.get("expiresAt") {
            None => None,
            Some(Value::String(raw)) => Some(parse_rfc3339_loose(raw).ok_or_else(|| {
                ApiError::validation("field expiresAt must be an RFC3339 timestamp")
            })?),
            Some(_) => {
                return Err(ApiError::validation(
                    "field expiresAt must be an RFC3339 timestamp",
                ));
            }
        };
    let idempotency_key = opt_trimmed_nullable(body, "idempotencyKey", 1, 500)?;
    let continuation_policy = match body.get("continuationPolicy") {
        None => "none".to_owned(),
        Some(Value::String(s)) if s == "none" || s == "wake_origin_agent" => s.clone(),
        _ => {
            return Err(ApiError::validation(
                "field continuationPolicy must be one of none, wake_origin_agent",
            ));
        }
    };
    let metadata = match body.get("metadata") {
        None => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            return Err(ApiError::validation("field metadata must be an object"));
        }
    };
    Ok(ParsedCreate {
        more_snapshots: Map::new(),
        title,
        body_text,
        rule_key,
        options,
        target_ids,
        cancel_target_ids,
        guarded_target_ids,
        inputs,
        expires_at,
        idempotency_key,
        continuation_policy,
        metadata,
    })
}

fn open_cap() -> i64 {
    std::env::var("PAPERCLIP_DECISIONS_OPEN_CAP")
        .ok()
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .unwrap_or(50)
}

fn same_input_values(left: &Value, right: &Value) -> bool {
    let empty = Map::new();
    let l = left.as_object().unwrap_or(&empty);
    let r = right.as_object().unwrap_or(&empty);
    l.len() == r.len() && l.iter().all(|(k, v)| r.get(k) == Some(v))
}

// -- create -------------------------------------------------------------------------

#[derive(Debug)]
struct Provenance {
    origin_issue_id: Uuid,
    responsible_user_id: Option<String>,
}

async fn run_provenance(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
) -> Result<Provenance, ApiError> {
    let found = state
        .store
        .get_run_provenance(run_id, company_id, agent_id)
        .await?;
    let Some((issue_id, responsible_user_id)) = found else {
        return Err(ApiError::forbidden(
            "Decision provenance requires the origin run",
        ));
    };
    let Some(origin_issue_id) = issue_id else {
        return Err(ApiError::validation("Origin run is not issue-scoped"));
    };
    Ok(Provenance {
        origin_issue_id,
        responsible_user_id,
    })
}

pub(crate) async fn create_one(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    bundle_id: Option<Uuid>,
    parsed: &ParsedCreate,
) -> Result<Value, ApiError> {
    // Handler order pinned by contract S2.2: provenance ->
    // open cap -> expiry window -> target existence/snapshots ->
    // idempotency equivalence -> sign -> insert.
    let provenance = run_provenance(state, company_id, agent_id, run_id).await?;

    let open = state
        .store
        .count_open_decisions(company_id, agent_id)
        .await?;
    if open >= open_cap() {
        return Err(ApiError::too_many_requests("Open decision cap reached"));
    }

    let at = now();
    let expires = parsed
        .expires_at
        .unwrap_or_else(|| at + time::Duration::days(7));
    if expires <= at || expires > at + time::Duration::days(30) {
        return Err(ApiError::validation("expiresAt must be within 30 days"));
    }

    let mut snapshots = Map::new();
    for target_id in &parsed.target_ids {
        let issue = state
            .store
            .get_issue(*target_id)
            .await
            .map_err(|err| match err {
                paperclip_db::StoreError::NotFound(_) => {
                    ApiError::validation("All referenced issues must exist in the company")
                }
                other => ApiError::from(other),
            })?;
        if issue.company_id != company_id {
            return Err(ApiError::validation(
                "All referenced issues must exist in the company",
            ));
        }
        // GAP-FIX (security review HIGH; upstream
        // `decisions.ts:184-189` required-action authz on the
        // target): a cancel target must be positively
        // assigned to the origin agent at create time, the
        // same fail-closed predicate the executor re-checks
        // in-tx. Unassigned, user-assigned, and other-agent
        // targets never sign.
        if parsed.cancel_target_ids.contains(target_id) && issue.assignee_agent_id != Some(agent_id)
        {
            return Err(ApiError::forbidden(
                "Decision effect exceeds the origin authority boundary",
            ));
        }
        // Phase 16 X1 pin 2 (generalizes the cancel guard
        // above): a comment/status/assign/resolve target
        // (resolve includes its remove ids via
        // `effect_target_ids`) must be positively assigned
        // to the origin agent at create time — the W15-2
        // positive predicate, same 403 string. Phase 17
        // (X16-8 closed): `create_issue` target + draft
        // parent + blockers (via `effect_target_ids`) join
        // the same guard over the same set S the executor
        // re-checks in-tx. No board-origin exemption:
        // `agent_id` here is always the run-bound origin
        // agent (`agent_context`), and the executor
        // re-checks in-tx. Rust order kept: this runs before
        // the idempotency return below (upstream-order
        // divergence recorded under X16-5); bundles inherit
        // via `create_one`.
        if parsed.guarded_target_ids.contains(target_id)
            && issue.assignee_agent_id != Some(agent_id)
        {
            return Err(ApiError::forbidden(
                "Decision effect exceeds the origin authority boundary",
            ));
        }
        let mut snapshot = json!({
            "status": serde_json::to_value(issue.status).unwrap_or(Value::Null),
            "assigneeAgentId": issue.assignee_agent_id.map(|u| Value::String(u.to_string())),
            "assigneeUserId": issue.assignee_user_id.clone().map(Value::String),
            "updatedAt": fmt_rfc3339(issue.updated_at),
        });
        // Phase 15 W2 (contract 5.2 pin 2): a cancel target's
        // signed snapshot additionally carries its BFS
        // descendant scope; signing auto-covers it via
        // `targetSnapshots`. Every descendant is verified
        // company-scoped with the same fetch pattern above.
        if parsed.cancel_target_ids.contains(target_id) {
            let descendant_ids = state
                .store
                .list_issue_descendant_ids(company_id, *target_id)
                .await?;
            for descendant_id in &descendant_ids {
                let descendant =
                    state
                        .store
                        .get_issue(*descendant_id)
                        .await
                        .map_err(|err| match err {
                            paperclip_db::StoreError::NotFound(_) => ApiError::validation(
                                "All referenced issues must exist in the company",
                            ),
                            other => ApiError::from(other),
                        })?;
                if descendant.company_id != company_id {
                    return Err(ApiError::validation(
                        "All referenced issues must exist in the company",
                    ));
                }
                // GAP-FIX (security review HIGH; upstream
                // `decisions.ts:192-199` per-descendant
                // `issue:mutate` authz): every signed
                // descendant must be positively assigned to
                // the origin agent at create time, mirroring
                // the executor's in-tx deny.
                if descendant.assignee_agent_id != Some(agent_id) {
                    return Err(ApiError::forbidden(
                        "Decision effect exceeds the origin authority boundary",
                    ));
                }
            }
            if let Some(snapshot_obj) = snapshot.as_object_mut() {
                snapshot_obj.insert("descendantCount".to_owned(), json!(descendant_ids.len()));
                snapshot_obj.insert(
                    "descendantIds".to_owned(),
                    json!(
                        descendant_ids
                            .iter()
                            .map(|id| id.to_string())
                            .collect::<Vec<_>>()
                    ),
                );
            }
        }
        snapshots.insert(target_id.to_string(), snapshot);
    }
    snapshots.extend(parsed.more_snapshots.clone());
    let snapshots = Value::Object(snapshots);

    if let Some(key) = &parsed.idempotency_key
        && let Some(existing) = state
            .store
            .get_decision_by_idempotency_key(company_id, key)
            .await?
    {
        let equivalent = existing.get("title").and_then(Value::as_str)
            == Some(parsed.title.as_str())
            && existing.get("body").and_then(Value::as_str) == Some(parsed.body_text.as_str())
            && signing::canonical_json(existing.get("options").unwrap_or(&Value::Null))
                == signing::canonical_json(&parsed.options)
            && signing::canonical_json(existing.get("inputs").unwrap_or(&Value::Null))
                == signing::canonical_json(parsed.inputs.as_ref().unwrap_or(&Value::Null))
            && (parsed.more_snapshots.is_empty()
                || signing::canonical_json(&existing["targetSnapshots"])
                    == signing::canonical_json(&snapshots));
        if !equivalent {
            return Err(ApiError::conflict(
                "Decision idempotency key already used with a different payload",
            ));
        }
        return Ok(existing);
    }

    // The id generated here is signed into the spec and passed
    // to the store as the row id, so decide-time verification
    // over the row id recomputes the same signature.
    let decision_id = paperclip_domain::new_id();
    let spec = json!({
        "decisionId": decision_id.to_string(),
        "options": parsed.options,
        "targetSnapshots": snapshots,
    });
    let signed_spec = signing::sign_decision_spec(signing_secret(state), &spec);

    let created = state
        .store
        .create_decision(
            decision_id,
            company_id,
            bundle_id,
            agent_id,
            provenance.origin_issue_id,
            run_id,
            parsed.rule_key.as_deref(),
            &parsed.title,
            &parsed.body_text,
            &parsed.options,
            parsed.inputs.as_ref(),
            &fmt_rfc3339(expires),
            parsed.idempotency_key.as_deref(),
            &signed_spec,
            &snapshots,
            &parsed.continuation_policy,
            &parsed.metadata,
            &parsed.target_ids,
        )
        .await?;
    log_decision_activity(
        state,
        company_id,
        "agent",
        &agent_id.to_string(),
        "decision.created",
        &created,
        &json!({
            "originIssueId": provenance.origin_issue_id.to_string(),
            "originAgentId": agent_id.to_string(),
            "originResponsibleUserId": provenance.responsible_user_id,
        }),
    )
    .await;
    Ok(created)
}

async fn create_decision(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let (agent_id, run_id) = agent_context(&actor)?;
    let parsed = parse_create_decision(&body)?;
    let created = create_one(&state, company_id, agent_id, run_id, None, &parsed).await?;
    json_response(StatusCode::CREATED, created)
}

const BUNDLE_KEYS: [&str; 3] = ["title", "summary", "decisions"];

async fn create_bundle(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    let (agent_id, run_id) = agent_context(&actor)?;
    body_object(&body)?;
    reject_only_keys(&body, &BUNDLE_KEYS)?;
    let title = req_trimmed(&body, "title", 1, 500)?;
    let summary = req_string_max(&body, "summary", 100_000)?;
    let Some(items) = body.get("decisions").and_then(Value::as_array) else {
        return Err(ApiError::validation("field decisions is required"));
    };
    if items.is_empty() || items.len() > 50 {
        return Err(ApiError::validation(
            "field decisions must have 1 to 50 entries",
        ));
    }
    let mut parsed_items = Vec::with_capacity(items.len());
    for item in items {
        parsed_items.push(parse_create_decision(item)?);
    }
    // Provenance gates the bundle insert (upstream createBundle).
    // NOTE: no spanning transaction exists in the pinned ops, so
    // a mid-loop failure leaves the bundle row behind (recorded
    // divergence from the upstream tx rollback).
    let provenance = run_provenance(&state, company_id, agent_id, run_id).await?;
    let bundle = state
        .store
        .create_decision_bundle(
            company_id,
            agent_id,
            provenance.origin_issue_id,
            run_id,
            &title,
            &summary,
        )
        .await?;
    let bundle_id = bundle
        .get("id")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| ApiError::internal("bundle row missing id"))?;
    let mut created = Vec::with_capacity(parsed_items.len());
    for parsed in &parsed_items {
        created.push(
            create_one(
                &state,
                company_id,
                agent_id,
                run_id,
                Some(bundle_id),
                parsed,
            )
            .await?,
        );
    }
    let mut out = bundle.as_object().cloned().unwrap_or_default();
    out.insert("decisions".to_owned(), Value::Array(created));
    json_response(StatusCode::CREATED, Value::Object(out))
}

// -- reads --------------------------------------------------------------------------

fn query_uuid(
    params: &HashMap<String, String>,
    key: &str,
    error_message: &str,
) -> Result<Option<Uuid>, ApiError> {
    match params.get(key) {
        None => Ok(None),
        Some(raw) => Uuid::parse_str(raw)
            .map(Some)
            .map_err(|_| ApiError::validation(error_message.to_owned())),
    }
}

pub(crate) async fn list_decisions(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    actor.require_board()?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    for key in params.keys() {
        if ![
            "status",
            "bundleId",
            "targetIssueId",
            "originAgentId",
            "limit",
        ]
        .contains(&key.as_str())
        {
            return Err(ApiError::validation("Invalid decision filters"));
        }
    }
    let status = match params.get("status").map(String::as_str) {
        None => None,
        Some(s @ ("open" | "decided" | "expired" | "cancelled")) => Some(s.to_owned()),
        Some(_) => return Err(ApiError::validation("Invalid decision filters")),
    };
    let bundle_id = query_uuid(&params, "bundleId", "Invalid decision filters")?;
    let target_issue_id = query_uuid(&params, "targetIssueId", "Invalid decision filters")?;
    let origin_agent_id = query_uuid(&params, "originAgentId", "Invalid decision filters")?;
    let limit = match params.get("limit") {
        None => 50,
        Some(raw) => {
            let parsed: i64 = raw
                .parse()
                .map_err(|_| ApiError::validation("Invalid decision filters"))?;
            if !(1..=100).contains(&parsed) {
                return Err(ApiError::validation("Invalid decision filters"));
            }
            parsed
        }
    };
    let scope =
        read_scope(&actor).ok_or_else(|| ApiError::unauthorized("authentication required"))?;
    let rows = state
        .store
        .list_decisions(
            company_id,
            &scope,
            status.as_deref(),
            bundle_id,
            target_issue_id,
            origin_agent_id,
            limit,
        )
        .await?;
    // targetChanged for open rows over direct snapshot targets
    // only (bounded from svc:333-343); executions ride along on
    // every row (Phase 11 S3; empty until effects run).
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut row = row;
        let mut changed = Map::new();
        if row.get("status").and_then(Value::as_str) == Some("open")
            && let Some(snapshots) = row
                .get("targetSnapshots")
                .and_then(Value::as_object)
                .cloned()
        {
            for one in proposed(&row).unwrap_or_default() {
                let is_stale = state.store.is_reviewed_stale(company_id, &one).await?;
                changed.insert(key_of(&one.source), Value::Bool(is_stale));
            }
            for (key, snapshot) in &snapshots {
                let Ok(target_id) = Uuid::parse_str(key) else {
                    continue;
                };
                let current = state
                    .store
                    .get_issue(target_id)
                    .await
                    .ok()
                    .map(|issue| fmt_rfc3339(issue.updated_at));
                let snapshot_at = snapshot.get("updatedAt").and_then(Value::as_str);
                let is_changed = match (&current, snapshot_at) {
                    (Some(current), Some(snapshot_at)) => current != snapshot_at,
                    _ => true,
                };
                changed.insert(key.clone(), Value::Bool(is_changed));
            }
        }
        if let Some(obj) = row.as_object_mut() {
            obj.insert("targetChanged".to_owned(), Value::Object(changed));
        }
        let row = outcome_with_executions(&state, row).await?;
        out_rows.push(row);
    }
    json_response(StatusCode::OK, Value::Array(out_rows))
}

async fn decision_stats(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> HandlerResult {
    require_board_or_agent(&actor)?;
    let company_id = parse_company(&cid)?;
    actor.require_company(company_id)?;
    for key in params.keys() {
        if !["groupBy", "originAgentId", "since"].contains(&key.as_str()) {
            return Err(ApiError::validation("Invalid decision stats filters"));
        }
    }
    if params.get("groupBy").map(String::as_str) != Some("ruleKey") {
        return Err(ApiError::validation("Invalid decision stats filters"));
    }
    let requested_origin = query_uuid(&params, "originAgentId", "Invalid decision stats filters")?;
    let since = match params.get("since") {
        None => None,
        Some(raw) => {
            Some(fmt_rfc3339(parse_rfc3339_loose(raw).ok_or_else(|| {
                ApiError::validation("Invalid decision stats filters")
            })?))
        }
    };
    let effective_origin = match &actor {
        Actor::Agent { agent_id, .. } => {
            if let Some(requested) = requested_origin
                && requested != *agent_id
            {
                return Err(ApiError::forbidden(
                    "Agents may only read their own decision stats",
                ));
            }
            Some(*agent_id)
        }
        _ => requested_origin,
    };
    let stats = state
        .store
        .decision_stats(
            company_id,
            &require_read_scope(&actor)?,
            effective_origin,
            since.as_deref(),
        )
        .await?;
    json_response(StatusCode::OK, stats)
}

pub(crate) async fn get_decision(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    require_board_or_agent(&actor)?;
    let (row, _company_id, origin_agent_id) = load_decision(&state, &actor, &id).await?;
    if let Actor::Agent { agent_id, .. } = &actor
        && *agent_id != origin_agent_id
    {
        return Err(ApiError::forbidden(
            "Only the origin agent may read this decision",
        ));
    }
    json_response(StatusCode::OK, outcome_with_executions(&state, row).await?)
}

// -- decide / dismiss / cancel ---------------------------------------------------------

struct DecideInput {
    option_id: String,
    input_values: Value,
    idempotency_key: Option<String>,
}

fn parse_decide_body(body: &Value) -> Result<DecideInput, ApiError> {
    body_object(body)?;
    reject_only_keys(body, &["optionId", "inputValues", "idempotencyKey"])?;
    let option_id = req_trimmed(body, "optionId", 1, 120)?;
    let input_values = match body.get("inputValues") {
        None => json!({}),
        Some(value @ Value::Object(map)) => {
            for (key, entry) in map {
                match entry {
                    Value::String(s) if s.chars().count() <= 20_000 => {}
                    _ => {
                        return Err(ApiError::validation(format!(
                            "field inputValues.{key} must be a string of at most 20000 characters"
                        )));
                    }
                }
            }
            value.clone()
        }
        Some(_) => {
            return Err(ApiError::validation(
                "field inputValues must be an object of strings",
            ));
        }
    };
    let idempotency_key = opt_trimmed_nullable(body, "idempotencyKey", 1, 500)?;
    Ok(DecideInput {
        option_id,
        input_values,
        idempotency_key,
    })
}

fn verify_row(state: &AppState, row: &Value) -> Result<(), ApiError> {
    let spec = json!({
        "decisionId": row.get("id").cloned().unwrap_or(Value::Null),
        "options": row.get("options").cloned().unwrap_or(Value::Null),
        "targetSnapshots": row.get("targetSnapshots").cloned().unwrap_or(Value::Null),
    });
    let signature = row
        .get("signedSpec")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if signing::verify_decision_spec(signing_secret(state), &spec, signature) {
        Ok(())
    } else {
        Err(ApiError::forbidden(
            "Decision signature verification failed",
        ))
    }
}

/// Base metadata for claim ops (Phase 11 S3.3): the row's own
/// metadata with the Phase 10 deferred markers stripped. The
/// store claim ops merge `continuationPending=true` when the
/// wake policy applies (contract pin).
fn claim_base_metadata(row: &Value) -> Map<String, Value> {
    let mut meta = row
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    meta.remove("effectsDeferred");
    meta.remove("continuationDeferred");
    meta
}

/// `{{input.X}}` interpolation port (upstream decisions.ts
/// `:73-75`): only `[A-Za-z0-9_-]+` keys match; missing values
/// interpolate to empty. Applied ONLY to visible effect texts
/// (contract S3.1; full-effect-JSON scan deferred with policy).
fn interpolate_input(text: &str, values: &Map<String, Value>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{input.") {
        out.push_str(&rest[..start]);
        let after = &rest[start + "{{input.".len()..];
        match after.find("}}") {
            Some(end) => {
                let key = &after[..end];
                let valid = !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
                if valid {
                    if let Some(Value::String(value)) = values.get(key) {
                        out.push_str(value);
                    }
                    rest = &after[end + 2..];
                } else {
                    out.push_str("{{input.");
                    rest = after;
                }
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

fn row_uuid(row: &Value, key: &str) -> Option<Uuid> {
    row.get(key)
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
}

/// Leniently parsed `create_issue` draft (Phase 14 U2,
/// contract 5.2 pin 3): mirrors the assign/resolve executor
/// arms — the signed spec was create-validated, so any
/// drift (both assignees, bad UUID, oversized or non-array
/// `blockedByIssueIds`, missing/blank/overlong title, bad
/// description) yields `None` and the caller records the
/// loud deferred row instead of guessing.
struct CreateIssueDraft {
    title: String,
    description: Option<String>,
    parent_id: Option<Uuid>,
    project_id: Option<Uuid>,
    goal_id: Option<Uuid>,
    assignee_agent_id: Option<Uuid>,
    assignee_user_id: Option<String>,
    blocked_by_issue_ids: Vec<Uuid>,
}

fn opt_draft_uuid(draft: &Map<String, Value>, key: &str) -> Option<Option<Uuid>> {
    match draft.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(raw)) => Uuid::parse_str(raw).ok().map(Some),
        Some(_) => None,
    }
}

fn parse_create_issue_draft(effect: &Value) -> Option<CreateIssueDraft> {
    let draft = effect.get("draft")?.as_object()?;
    let title = match draft.get("title") {
        Some(Value::String(raw)) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 500 {
                return None;
            }
            text.to_owned()
        }
        _ => return None,
    };
    let description = match draft.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) if raw.chars().count() <= 100_000 => Some(raw.clone()),
        Some(_) => return None,
    };
    let parent_id = opt_draft_uuid(draft, "parentId")?;
    let project_id = opt_draft_uuid(draft, "projectId")?;
    let goal_id = opt_draft_uuid(draft, "goalId")?;
    let assignee_agent_id = opt_draft_uuid(draft, "assigneeAgentId")?;
    let assignee_user_id = match draft.get("assigneeUserId") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            let text = raw.trim();
            if text.is_empty() || text.chars().count() > 10_000 {
                return None;
            }
            Some(text.to_owned())
        }
        Some(_) => return None,
    };
    // Create allows zero assignees (unlike assign's xor);
    // both set is drift.
    if assignee_agent_id.is_some() && assignee_user_id.is_some() {
        return None;
    }
    let blocked_by_issue_ids = match draft.get("blockedByIssueIds") {
        None => Vec::new(),
        Some(Value::Array(items)) if items.len() <= 100 => {
            let mut ids = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(raw) => ids.push(Uuid::parse_str(raw).ok()?),
                    _ => return None,
                }
            }
            ids
        }
        Some(_) => return None,
    };
    Some(CreateIssueDraft {
        title,
        description,
        parent_id,
        project_id,
        goal_id,
        assignee_agent_id,
        assignee_user_id,
        blocked_by_issue_ids,
    })
}

/// Decider `tasks:assign` half of origin intersection
/// (GAP-FIX; upstream `decisions.ts:464-478`): true when the
/// decider Actor effectively holds a null-scope
/// `tasks:assign` grant (instance-admin/local-implicit, a
/// role default via membership, or an explicit null-scope
/// grant row — the bounded access core's effective-grant
/// semantics). Scoped grants do not count here (fail closed,
/// recorded divergence): a scoped-only decider denies loud
/// via the same `deny_decision_intersection` row.
async fn decider_can_assign(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<bool, ApiError> {
    Ok(
        crate::routes_access::effective_grant_keys(state, actor, company_id)
            .await?
            .contains("tasks:assign"),
    )
}

/// Assigning a private task gives access to it, which takes someone who
/// manages that (D86). The store reports a task that is missing.
async fn decider_may_hand_over(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    issue_id: Uuid,
) -> Result<bool, ApiError> {
    let issue = match state.store.get_issue(issue_id).await {
        Ok(issue) if issue.company_id == company_id => issue,
        Ok(_) | Err(paperclip_db::StoreError::NotFound(_)) => return Ok(true),
        Err(err) => return Err(err.into()),
    };
    Ok(issue.visibility == "open"
        || crate::routes_privacy::manages_issue_privacy(state, actor, &issue).await?)
}

/// Execute the chosen option's effects sequentially in index
/// order (contract S3.1/S3.3): signed-spec verification already
/// gated decide; every referenced issue is existence-checked
/// inside each store op; strict staleness compares against the
/// signed snapshot. Deferred types record loud failed rows.
async fn execute_decision_effects(
    state: &AppState,
    company_id: Uuid,
    claimed: &Value,
    decided_by: &str,
    origin_responsible: Option<String>,
    decider_actor: &Actor,
) -> Result<Vec<Value>, ApiError> {
    let decision_id =
        row_uuid(claimed, "id").ok_or_else(|| ApiError::internal("decision row missing id"))?;
    let origin_run_id = row_uuid(claimed, "originRunId")
        .ok_or_else(|| ApiError::internal("decision row missing origin run"))?;
    let chosen_option_id = claimed
        .get("chosenOptionId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let effects: Vec<Value> = claimed
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options
                .iter()
                .find(|o| o.get("id").and_then(Value::as_str) == Some(chosen_option_id.as_str()))
        })
        .and_then(|option| option.get("effects"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let values = claimed
        .get("inputValues")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let snapshots = claimed
        .get("targetSnapshots")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let activity_details = json!({
        "decidedByUserId": decided_by,
        "originResponsibleUserId": origin_responsible,
    });
    let mut rows = Vec::with_capacity(effects.len());
    for (index, effect) in effects.iter().enumerate() {
        let effect_type = effect
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let target_issue_id = uuid_field(
            effect
                .get("targetIssueId")
                .ok_or_else(|| ApiError::internal("effect missing targetIssueId"))?,
            "targetIssueId",
        )?;
        let expected_updated_at: Option<String> =
            if effect.get("staleness").and_then(Value::as_str) == Some("strict") {
                snapshots
                    .get(&target_issue_id.to_string())
                    .and_then(|s| s.get("updatedAt"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            } else {
                None
            };
        let client_request_id = format!("decision-effect:{decision_id}:{index}");
        let idx = index as i64;
        let row = match effect_type.as_str() {
            "comment_on_issue" => {
                let raw_body = effect
                    .get("bodyMarkdown")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let body = interpolate_input(raw_body, &values);
                state
                    .store
                    .execute_decision_comment_effect(
                        decision_id,
                        idx,
                        company_id,
                        target_issue_id,
                        &body,
                        decided_by,
                        origin_run_id,
                        &client_request_id,
                        expected_updated_at.as_deref(),
                        &activity_details,
                    )
                    .await?
            }
            "update_issue_status" => {
                let status = effect
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let comment = effect
                    .get("comment")
                    .and_then(Value::as_str)
                    .map(|c| interpolate_input(c, &values));
                state
                    .store
                    .execute_decision_status_effect(
                        decision_id,
                        idx,
                        company_id,
                        target_issue_id,
                        &status,
                        comment.as_deref(),
                        decided_by,
                        origin_run_id,
                        &client_request_id,
                        expected_updated_at.as_deref(),
                        &activity_details,
                    )
                    .await?
            }
            "assign_issue" => {
                // Exactly-one was validated at create and the
                // spec is signed; the executor re-derives the
                // assignee shape and records a loud failed row
                // on any drift instead of guessing.
                let assignee_agent_id = match effect.get("assigneeAgentId") {
                    None | Some(Value::Null) => None,
                    Some(value) => Some(uuid_field(value, "assigneeAgentId")?),
                };
                let assignee_user_id = match effect.get("assigneeUserId") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) if !text.trim().is_empty() => {
                        Some(text.trim().to_owned())
                    }
                    Some(_) => None,
                };
                let comment = effect
                    .get("comment")
                    .and_then(Value::as_str)
                    .map(|c| interpolate_input(c, &values));
                let valid_shape = usize::from(assignee_agent_id.is_some())
                    + usize::from(assignee_user_id.is_some())
                    == 1;
                // GAP-FIX decider half: `assign_issue` always
                // bears an assignee, so the decider must hold
                // `tasks:assign` (upstream `decisions.ts:464`);
                // shape drift still records the deferred row
                // first (checked above via `valid_shape`).
                let decider_ok = valid_shape
                    && decider_can_assign(state, decider_actor, company_id).await?
                    && decider_may_hand_over(state, decider_actor, company_id, target_issue_id)
                        .await?;
                if valid_shape && decider_ok {
                    state
                        .store
                        .execute_decision_assign_effect(
                            decision_id,
                            idx,
                            company_id,
                            target_issue_id,
                            assignee_agent_id,
                            assignee_user_id.as_deref(),
                            comment.as_deref(),
                            decided_by,
                            origin_run_id,
                            &client_request_id,
                            expected_updated_at.as_deref(),
                            &activity_details,
                        )
                        .await?
                } else if valid_shape {
                    // Decider lacks `tasks:assign`: loud deny
                    // row, no assignment applied.
                    state
                        .store
                        .record_denied_decision_effect(
                            decision_id,
                            idx,
                            "assign_issue",
                            target_issue_id,
                            "deny_decision_intersection",
                            &json!({
                                "reason": "deny_decision_intersection",
                                "userReason": "deny_tasks_assign",
                                "originReason": Value::Null,
                            }),
                            &activity_details,
                        )
                        .await?
                } else {
                    state
                        .store
                        .record_deferred_decision_effect(
                            decision_id,
                            idx,
                            "assign_issue",
                            target_issue_id,
                            &activity_details,
                        )
                        .await?
                }
            }
            "resolve_blocker" => {
                // Phase 13: mirror the assign arm. The signed
                // spec was create-validated (1..=100 UUIDs), so
                // the executor parses `removeBlockedByIssueIds`
                // leniently and any drift records the same loud
                // deferred row assign uses instead of guessing.
                // The store op owns claim-once, existence,
                // strict-staleness, and the finish rows.
                let remove_ids: Option<Vec<Uuid>> = match effect.get("removeBlockedByIssueIds") {
                    Some(Value::Array(items)) if !items.is_empty() && items.len() <= 100 => {
                        let mut parsed = Vec::with_capacity(items.len());
                        let mut valid = true;
                        for item in items {
                            match item {
                                Value::String(raw) => match Uuid::parse_str(raw) {
                                    Ok(id) => parsed.push(id),
                                    Err(_) => {
                                        valid = false;
                                        break;
                                    }
                                },
                                _ => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        valid.then_some(parsed)
                    }
                    _ => None,
                };
                match remove_ids {
                    Some(ids) => {
                        state
                            .store
                            .execute_decision_resolve_blocker_effect(
                                decision_id,
                                idx,
                                company_id,
                                target_issue_id,
                                &ids,
                                decided_by,
                                origin_run_id,
                                expected_updated_at.as_deref(),
                                &activity_details,
                            )
                            .await?
                    }
                    None => {
                        state
                            .store
                            .record_deferred_decision_effect(
                                decision_id,
                                idx,
                                "resolve_blocker",
                                target_issue_id,
                                &activity_details,
                            )
                            .await?
                    }
                }
            }
            "create_issue" => {
                // Phase 14 U2 (contract 5.2 pin 3): mirror
                // the assign/resolve arms. Parse the draft
                // leniently; on any drift record the same
                // loud deferred row. Strict staleness is
                // MULTI-REF here (target + effective parent
                // + every blocker): the target-only
                // `expected_updated_at` above is
                // insufficient, so build the full stamp
                // map from the create-time snapshots (a
                // strict effect missing any referenced
                // snapshot is drift -> deferred row).
                // Lenient passes `None` (no stamp checks).
                // The store op owns claim-once (replay
                // returns the same `{issueId}` with zero
                // duplicates), same-company existence for
                // every reference, the parent/project
                // defaults from the signed target, and
                // the executed finish whose result is
                // exactly `{"issueId": <new id>}`. Title
                // and description pass verbatim (no
                // interpolation, no comment insert). The
                // store op also owns the origin half of the
                // intersection deny (in-tx); the decider half
                // runs just below before the op is called.
                let draft = parse_create_issue_draft(effect);
                let expected: Option<Option<Vec<(Uuid, String)>>> = match &draft {
                    Some(parsed)
                        if effect.get("staleness").and_then(Value::as_str) == Some("strict") =>
                    {
                        let mut referenced = vec![target_issue_id];
                        if let Some(parent) = parsed.parent_id
                            && !referenced.contains(&parent)
                        {
                            referenced.push(parent);
                        }
                        for blocker in &parsed.blocked_by_issue_ids {
                            if !referenced.contains(blocker) {
                                referenced.push(*blocker);
                            }
                        }
                        let mut stamps = Vec::with_capacity(referenced.len());
                        let mut complete = true;
                        for referenced_id in referenced {
                            match snapshots
                                .get(&referenced_id.to_string())
                                .and_then(|s| s.get("updatedAt"))
                                .and_then(Value::as_str)
                            {
                                Some(stamp) => stamps.push((referenced_id, stamp.to_owned())),
                                None => {
                                    complete = false;
                                    break;
                                }
                            }
                        }
                        // GAP-FIX: a strict effect missing any
                        // referenced snapshot is drift -> the
                        // deferred row below (outer `None`),
                        // never a stamp-less call into the op
                        // (which would read as lenient). Only a
                        // complete stamp set reaches the op.
                        complete.then_some(Some(stamps))
                    }
                    Some(_) => Some(None),
                    None => None,
                };
                match (draft, expected) {
                    (Some(parsed), Some(expected_stamps)) => {
                        let expected_refs: Option<Vec<(Uuid, &str)>> =
                            expected_stamps.as_ref().map(|stamps| {
                                stamps
                                    .iter()
                                    .map(|(id, stamp)| (*id, stamp.as_str()))
                                    .collect()
                            });
                        // GAP-FIX decider half: an
                        // assignee-bearing draft requires the
                        // decider's `tasks:assign` (upstream
                        // `decisions.ts:464`); no-assignee
                        // drafts ride the board-direct branch.
                        // The origin half is the store op's
                        // in-tx check. Denial records the loud
                        // intersection row and creates nothing.
                        let needs_assign =
                            parsed.assignee_agent_id.is_some() || parsed.assignee_user_id.is_some();
                        let decider_ok = !needs_assign
                            || decider_can_assign(state, decider_actor, company_id).await?;
                        if decider_ok {
                            state
                                .store
                                .execute_decision_create_effect(
                                    decision_id,
                                    idx,
                                    company_id,
                                    target_issue_id,
                                    &parsed.title,
                                    parsed.description.as_deref(),
                                    parsed.parent_id,
                                    parsed.project_id,
                                    parsed.goal_id,
                                    parsed.assignee_agent_id,
                                    parsed.assignee_user_id.as_deref(),
                                    &parsed.blocked_by_issue_ids,
                                    decided_by,
                                    origin_run_id,
                                    expected_refs.as_deref(),
                                    &activity_details,
                                )
                                .await?
                        } else {
                            state
                                .store
                                .record_denied_decision_effect(
                                    decision_id,
                                    idx,
                                    "create_issue",
                                    target_issue_id,
                                    "deny_decision_intersection",
                                    &json!({
                                        "reason": "deny_decision_intersection",
                                        "userReason": "deny_tasks_assign",
                                        "originReason": Value::Null,
                                    }),
                                    &activity_details,
                                )
                                .await?
                        }
                    }
                    _ => {
                        state
                            .store
                            .record_deferred_decision_effect(
                                decision_id,
                                idx,
                                "create_issue",
                                target_issue_id,
                                &activity_details,
                            )
                            .await?
                    }
                }
            }
            "cancel_issue_tree" => {
                // Phase 15 W2 (contract 5.2 pin 4): mirror the
                // create_issue arm's drift discipline. Missing
                // or empty-after-interpolation `reasonComment`,
                // or a strict effect with no signed target
                // stamp, records the same loud deferred row
                // (never call the op stamp-less). The signed
                // descendant scope parses leniently into
                // `Option<Vec<Uuid>>`: missing / non-array /
                // any unparseable entry passes `None` through
                // and the store op owns the loud
                // `invalid_signed_cancellation_scope` finish.
                // NO `decider_can_assign` call: cancel rides
                // the board-direct branch upstream
                // (`decisions.ts:464-478`) and Rust decide is
                // already board-gated; the origin half over
                // target + descendants is the store op's in-tx
                // deny (every referenced issue must be
                // assigned to the origin agent; GAP-FIX).
                // The op owns claim-once
                // replay, reverse-order cancels, the single
                // target comment, and the exact
                // `{cancelledIssueIds}` result.
                let raw_reason = effect
                    .get("reasonComment")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let reason = interpolate_input(raw_reason, &values);
                let signed_descendants: Option<Vec<Uuid>> = match snapshots
                    .get(&target_issue_id.to_string())
                    .and_then(|s| s.get("descendantIds"))
                {
                    Some(Value::Array(items)) => {
                        let mut parsed = Vec::with_capacity(items.len());
                        let mut valid = true;
                        for item in items {
                            match item {
                                Value::String(raw) => match Uuid::parse_str(raw) {
                                    Ok(id) => parsed.push(id),
                                    Err(_) => {
                                        valid = false;
                                        break;
                                    }
                                },
                                _ => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        valid.then_some(parsed)
                    }
                    _ => None,
                };
                if reason.trim().is_empty() || expected_updated_at.is_none() {
                    state
                        .store
                        .record_deferred_decision_effect(
                            decision_id,
                            idx,
                            "cancel_issue_tree",
                            target_issue_id,
                            &activity_details,
                        )
                        .await?
                } else {
                    let (row, interrupted) = state
                        .store
                        .execute_decision_cancel_tree_effect(
                            decision_id,
                            idx,
                            company_id,
                            target_issue_id,
                            signed_descendants.as_deref(),
                            &reason,
                            decided_by,
                            origin_run_id,
                            expected_updated_at.as_deref(),
                            &client_request_id,
                            &activity_details,
                        )
                        .await?;
                    for run_id in &interrupted {
                        crate::services::heartbeat::signal_cancel(run_id);
                    }
                    row
                }
            }
            other => {
                state
                    .store
                    .record_deferred_decision_effect(
                        decision_id,
                        idx,
                        other,
                        target_issue_id,
                        &activity_details,
                    )
                    .await?
            }
        };
        rows.push(row);
    }
    Ok(rows)
}

/// Continuation delivery attempt (contract S3.3): when policy is
/// `wake_origin_agent` and `continuationPending` is true, enqueue
/// the origin wake idempotently; on success flip pending off.
/// On Conflict leave pending true (sweep DEFERRED loud, warn).
async fn deliver_decision_continuation(state: &AppState, decision_id: Uuid) {
    let row = match state.store.get_decision(decision_id).await {
        Ok(row) => row,
        Err(err) => {
            tracing::warn!(%err, %decision_id, "decision continuation reload failed");
            return;
        }
    };
    if row.get("continuationPolicy").and_then(Value::as_str) != Some("wake_origin_agent") {
        return;
    }
    let pending = row
        .get("metadata")
        .and_then(|m| m.get("continuationPending"))
        .cloned()
        .unwrap_or(Value::Null);
    if pending != Value::Bool(true) {
        return;
    }
    let outcome_str = match row.get("status").and_then(Value::as_str) {
        Some("expired") => "expired",
        Some("cancelled") => "cancelled",
        Some("decided") => "decided",
        _ => return,
    };
    let (Some(company_id), Some(origin_agent), Some(origin_issue)) = (
        row_uuid(&row, "companyId"),
        row_uuid(&row, "originAgentId"),
        row_uuid(&row, "originIssueId"),
    ) else {
        return;
    };
    let payload = json!({
        "decisionId": decision_id.to_string(),
        "outcome": outcome_str,
        "chosenOptionId": row.get("chosenOptionId").cloned().unwrap_or(Value::Null),
        "executionStatus": row.get("executionStatus").cloned().unwrap_or(Value::Null),
    });
    let key = format!("decision-continuation:{decision_id}");
    match state
        .store
        .enqueue_wakeup(
            company_id,
            origin_agent,
            Some(origin_issue),
            "decision_continuation",
            None,
            &payload,
            Some(&key),
            Some("system"),
            Some("decision-executor"),
        )
        .await
    {
        Ok(_) | Err(paperclip_db::StoreError::NotStartedByOthers) => {
            if let Err(err) = state
                .store
                .mark_decision_continuation_delivered(decision_id, &fmt_rfc3339(now()))
                .await
            {
                tracing::warn!(%err, %decision_id, "decision continuation mark failed");
            }
        }
        Err(err) => {
            tracing::warn!(%err, %decision_id, "decision continuation delivery deferred");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn decide_inner(
    state: &AppState,
    company_id: Uuid,
    decided_by: &str,
    row: &Value,
    input: &DecideInput,
    dismissed: bool,
    dismiss_reason: Option<&str>,
    decider_actor: &Actor,
) -> Result<Value, ApiError> {
    let decision_id = parse_decision_id(row.get("id").and_then(Value::as_str).unwrap_or_default())?;
    let metadata = row
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    // Replay: same key+user, or same option+values+user.
    let status = row
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if status == "decided" {
        let key_replay = input.idempotency_key.is_some()
            && metadata.get("decideIdempotencyKey").and_then(Value::as_str)
                == input.idempotency_key.as_deref();
        let option_replay = row.get("chosenOptionId").and_then(Value::as_str)
            == Some(input.option_id.as_str())
            && same_input_values(
                row.get("inputValues").unwrap_or(&Value::Null),
                &input.input_values,
            );
        if key_replay || option_replay {
            if row.get("decidedByUserId").and_then(Value::as_str) != Some(decided_by) {
                return Err(ApiError::forbidden(
                    "Decision replay belongs to a different user",
                ));
            }
            // Replay: deliver attempt only, NO re-execution.
            deliver_decision_continuation(state, decision_id).await;
            return fresh_outcome(state, decision_id).await;
        }
    }
    if status != "open" {
        return Err(ApiError::conflict("decision_already_resolved"));
    }
    // Lazy expiry (ttl only bounded; sweep deferred).
    let expires_at = row
        .get("expiresAt")
        .and_then(Value::as_str)
        .and_then(parse_rfc3339_loose);
    if expires_at.is_none_or(|at| at <= now()) {
        let mut meta = metadata.clone();
        meta.insert("expiredReason".to_owned(), json!("ttl"));
        let expired = state
            .store
            .expire_decision_if_due(decision_id, &fmt_rfc3339(now()), &Value::Object(meta))
            .await
            .unwrap_or(false);
        log_decision_activity(
            state,
            company_id,
            "system",
            "decision-expiry-sweeper",
            "decision.expired",
            row,
            &json!({ "expiredReason": "ttl" }),
        )
        .await;
        if expired {
            deliver_decision_continuation(state, decision_id).await;
        }
        return Err(ApiError::conflict("decision_expired"));
    }
    let options = row
        .get("options")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if !options
        .iter()
        .any(|o| o.get("id").and_then(Value::as_str) == Some(input.option_id.as_str()))
    {
        return Err(ApiError::validation("Unknown optionId"));
    }
    let values = input.input_values.as_object().cloned().unwrap_or_default();
    if let Some(fields) = row.get("inputs").and_then(Value::as_array) {
        for field in fields {
            let Some(field_id) = field.get("id").and_then(Value::as_str) else {
                continue;
            };
            let value = values
                .get(field_id)
                .and_then(Value::as_str)
                .unwrap_or_default();
            if field.get("required").and_then(Value::as_bool) == Some(true)
                && value.trim().is_empty()
            {
                return Err(ApiError::validation(format!(
                    "Input {field_id} is required"
                )));
            }
            if let Some(max_length) = field.get("maxLength").and_then(Value::as_i64)
                && value.chars().count() as i64 > max_length
            {
                return Err(ApiError::validation(format!(
                    "Input {field_id} is too long"
                )));
            }
        }
    }
    let meta = Value::Object(claim_base_metadata(row));
    let claimed = state
        .store
        .claim_decision_decide(
            decision_id,
            &input.option_id,
            &input.input_values,
            decided_by,
            input.idempotency_key.as_deref(),
            dismissed,
            dismiss_reason,
            &meta,
        )
        .await?;
    let origin_responsible = state
        .store
        .get_run_provenance(
            claimed
                .get("originRunId")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .unwrap_or(Uuid::nil()),
            company_id,
            claimed
                .get("originAgentId")
                .and_then(Value::as_str)
                .and_then(|s| Uuid::parse_str(s).ok())
                .unwrap_or(Uuid::nil()),
        )
        .await
        .ok()
        .flatten()
        .and_then(|(_, responsible)| responsible);
    let mut details = json!({
        "chosenOptionId": input.option_id,
        "decidedByUserId": decided_by,
        "originResponsibleUserId": origin_responsible.clone(),
    });
    if dismissed && let Some(obj) = details.as_object_mut() {
        obj.insert("dismissed".to_owned(), Value::Bool(true));
        obj.insert(
            "dismissReason".to_owned(),
            dismiss_reason.map_or(Value::Null, |r| json!(r)),
        );
    }
    Handled::decision(&claimed, "decided", None)
        .note_in(&state.store, company_id, decider_actor, &mut details)
        .await;
    log_decision_activity(
        state,
        company_id,
        "system",
        "decision-executor",
        if dismissed {
            "decision.dismissed"
        } else {
            "decision.decided"
        },
        &claimed,
        &details,
    )
    .await;
    if let Some(proposal) = proposed(&claimed) {
        let (own, person, decider) = (state.clone(), decided_by.to_owned(), decider_actor.clone());
        to_the_end(async move {
            let mut settled = claimed["metadata"].clone();
            let done = carry_out(&own, &claimed, &proposal, &person, &decider).await;
            if let Err(why) = &done {
                settled["archiveProposalError"] = json!(why);
            }
            let status = if done.is_ok() { "succeeded" } else { "failed" };
            let settled = own
                .store
                .settle_decision_execution(decision_id, status, &settled);
            Ok(settled.await?)
        })
        .await?;
        state.log_bell.ring(company_id);
        deliver_decision_continuation(state, decision_id).await;
        return fresh_outcome(state, decision_id).await;
    }
    // Effects execution (Phase 11 S3): sequential per-effect
    // ops, aggregate settle CAS running -> terminal, then the
    // continuation delivery attempt. Skipped counts as
    // not-executed; zero effects settle succeeded.
    let executions = execute_decision_effects(
        state,
        company_id,
        &claimed,
        decided_by,
        origin_responsible,
        decider_actor,
    )
    .await?;
    let executed_count = executions
        .iter()
        .filter(|e| e.get("status").and_then(Value::as_str) == Some("executed"))
        .count();
    let aggregate = if executions.is_empty() || executed_count == executions.len() {
        "succeeded"
    } else if executed_count > 0 {
        "partial"
    } else {
        "failed"
    };
    let settle_metadata = claimed
        .get("metadata")
        .cloned()
        .unwrap_or_else(|| json!({}));
    state
        .store
        .settle_decision_execution(decision_id, aggregate, &settle_metadata)
        .await?;
    // It can have said something on a task.
    state.log_bell.ring(company_id);
    deliver_decision_continuation(state, decision_id).await;
    fresh_outcome(state, decision_id).await
}

pub(crate) async fn decide_decision(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let decided_by = board_user_id(&actor)?;
    let input = parse_decide_body(&body)?;
    let (row, company_id, _origin) = load_decision(&state, &actor, &id).await?;
    verify_row(&state, &row)?;
    let decided = decide_inner(
        &state,
        company_id,
        &decided_by,
        &row,
        &input,
        false,
        None,
        &actor,
    )
    .await?;
    json_response(StatusCode::OK, decided)
}

pub(crate) async fn dismiss_decision(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let decided_by = board_user_id(&actor)?;
    body_object(&body)?;
    reject_only_keys(&body, &["reason"])?;
    let reason = match body.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if s.chars().count() <= 20_000 => Some(s.clone()),
        _ => {
            return Err(ApiError::validation(
                "field reason must be a string of at most 20000 characters",
            ));
        }
    };
    let (row, company_id, _origin) = load_decision(&state, &actor, &id).await?;
    verify_row(&state, &row)?;
    // Who waves a proposal away did not agree to it (in TS they do).
    let is_proposal = proposed(&row).is_some();
    let empty_option = row
        .get("options")
        .and_then(Value::as_array)
        .and_then(|options| {
            options.iter().find(|option| {
                option
                    .get("effects")
                    .and_then(Value::as_array)
                    .is_some_and(|effects| effects.is_empty())
                    && !(is_proposal && option["id"] == ARCHIVE)
            })
        })
        .and_then(|option| option.get("id").and_then(Value::as_str).map(str::to_owned));
    if let Some(option_id) = empty_option {
        let input = DecideInput {
            option_id,
            input_values: json!({}),
            idempotency_key: None,
        };
        let decided = decide_inner(
            &state,
            company_id,
            &decided_by,
            &row,
            &input,
            true,
            reason.as_deref(),
            &actor,
        )
        .await?;
        return json_response(StatusCode::OK, decided);
    }
    let decision_id = parse_decision_id(&id)?;
    let meta = Value::Object(claim_base_metadata(&row));
    let claimed = state
        .store
        .claim_decision_dismiss(decision_id, &decided_by, reason.as_deref(), &meta)
        .await?;
    let mut details = json!({
        "chosenOptionId": "dismissed",
        "decidedByUserId": decided_by,
        "dismissed": true,
    });
    Handled::decision(&claimed, "decided", None)
        .note_in(&state.store, company_id, &actor, &mut details)
        .await;
    log_decision_activity(
        &state,
        company_id,
        "system",
        "decision-executor",
        "decision.dismissed",
        &claimed,
        &details,
    )
    .await;
    deliver_decision_continuation(&state, decision_id).await;
    json_response(StatusCode::OK, fresh_outcome(&state, decision_id).await?)
}

async fn cancel_decision(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    withdraw_decision(&state, &actor, &id, None).await?;
    let decision_id = parse_decision_id(&id)?;
    json_response(StatusCode::OK, fresh_outcome(&state, decision_id).await?)
}

/// Take back a decision that nobody has made yet, and say why. Tells whether
/// this call did it: it can be taken back already.
pub(crate) async fn withdraw_decision(
    state: &AppState,
    actor: &Actor,
    id: &str,
    reason: Option<&str>,
) -> Result<bool, ApiError> {
    require_board_or_agent(actor)?;
    let (row, company_id, origin_agent_id) = load_decision(state, actor, id).await?;
    let (decided_by, actor_type, actor_id, agent_param, run_param) = match actor {
        Actor::Board { .. } => {
            let user = board_user_id(actor)?;
            (Some(user.clone()), "user", user, None, None)
        }
        Actor::Agent {
            agent_id, run_id, ..
        } => {
            if *agent_id != origin_agent_id {
                return Err(ApiError::forbidden("Only the origin agent may cancel"));
            }
            (
                None,
                "agent",
                agent_id.to_string(),
                Some(*agent_id),
                *run_id,
            )
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    let decision_id = parse_decision_id(id)?;
    let metadata = row.get("metadata").cloned().unwrap_or_else(|| json!({}));
    let (_, is_ours) = state
        .store
        .cancel_decision_once(decision_id, decided_by.as_deref(), reason, &metadata)
        .await?;
    if is_ours {
        let _ = (actor_type, agent_param, run_param);
        let mut details = json!({});
        Handled::decision(&row, "withdrawn", reason)
            .note_in(&state.store, company_id, actor, &mut details)
            .await;
        if let Err(err) = state
            .store
            .log_activity(
                company_id,
                actor_type,
                &actor_id,
                "decision.cancelled",
                "decision",
                id,
                agent_param,
                run_param,
                &details,
            )
            .await
        {
            tracing::warn!(%err, "decision activity log failed");
        }
    }
    deliver_decision_continuation(state, decision_id).await;
    Ok(is_ours)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use paperclip_db::NewIssue;
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use tower::ServiceExt;

    use crate::auth::hash_agent_key;
    use crate::config::Config;

    const TEST_SECRET: &str = "lane-m-test-signing-secret-0123456789";
    const RUN_SECRET: &str = "phase8-test-secret-0123456789";

    /// Serializes the env-cap test against the other create tests.
    /// Async-aware mutex: guards are held across `.await` points
    /// by design (env mutation), so std Mutex would trip clippy.
    static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn lock_env() -> tokio::sync::MutexGuard<'static, ()> {
        ENV_LOCK.lock().await
    }

    #[allow(dead_code)]
    struct Seed {
        company_a: Uuid,
        company_b: Uuid,
        agent_a: Uuid,
        agent_b: Uuid,
        issue_a: Uuid,
        issue_b: Uuid,
        run_a: Uuid,
        token_a: String,
    }

    fn peer() -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, 1]), 49152)
    }

    async fn make_agent(
        store: &paperclip_db::Store,
        company_id: Uuid,
        name: &str,
        key: &str,
    ) -> Uuid {
        let agent = store
            .create_agent(
                company_id,
                name,
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some("user-1"),
                false,
            )
            .await
            .expect("agent");
        store
            .insert_agent_key(agent.id, company_id, "t", &hash_agent_key(key), "user-1")
            .await
            .expect("agent key");
        agent.id
    }

    async fn make_issue(
        store: &paperclip_db::Store,
        company_id: Uuid,
        title: &str,
        assignee: Option<Uuid>,
    ) -> Uuid {
        store
            .create_issue(
                company_id,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: assignee,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    async fn make_run(
        store: &paperclip_db::Store,
        company_id: Uuid,
        agent_id: Uuid,
        issue_id: Uuid,
    ) -> Uuid {
        let id = paperclip_domain::new_id();
        let stamp = fmt_rfc3339(now());
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?)",
        )
        .bind(id.to_string())
        .bind(company_id.to_string())
        .bind(agent_id.to_string())
        .bind(issue_id.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("run row");
        id
    }

    async fn mint_agent_token(
        store: &paperclip_db::Store,
        company_id: Uuid,
        agent_id: Uuid,
        run_id: Uuid,
    ) -> String {
        let token = crate::services::run_token::mint_run_token(
            RUN_SECRET.as_bytes(),
            "default",
            agent_id,
            company_id,
            run_id,
            "user-1",
        );
        store
            .set_run_token(
                run_id,
                &crate::auth::sha256_hex(&token),
                now() + time::Duration::hours(1),
            )
            .await
            .expect("set run token");
        token
    }

    async fn setup() -> (Router, paperclip_db::Store, Seed) {
        let store = paperclip_db::Store::connect_memory()
            .await
            .expect("memory store");
        let company_a = store
            .create_company("Alpha", "ALA")
            .await
            .expect("company a");
        let company_b = store
            .create_company("Beta", "BET")
            .await
            .expect("company b");
        let agent_a = make_agent(&store, company_a.id, "Worker", "key-a").await;
        let agent_b = make_agent(&store, company_a.id, "Peer", "key-b").await;
        let issue_a = make_issue(&store, company_a.id, "Issue A", Some(agent_a)).await;
        let issue_b = make_issue(&store, company_b.id, "Issue B", None).await;
        let run_a = make_run(&store, company_a.id, agent_a, issue_a).await;
        let token_a = mint_agent_token(&store, company_a.id, agent_a, run_a).await;
        let config = Config::from_getter(|key| match key {
            "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
            _ => None,
        })
        .expect("local_trusted config");
        let mut state = AppState::new(store.clone(), config);
        state.decision_signing_secret = TEST_SECRET.to_owned();
        let router = Router::new().merge(routes()).with_state(state);
        (
            router,
            store,
            Seed {
                company_a: company_a.id,
                company_b: company_b.id,
                agent_a,
                agent_b,
                issue_a,
                issue_b,
                run_a,
                token_a,
            },
        )
    }

    fn board_request(method: Method, uri: &str, body: Option<Value>) -> Request<Body> {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request");
        req.extensions_mut().insert(ConnectInfo(peer()));
        req
    }

    fn run_request(
        method: Method,
        uri: &str,
        token: &str,
        run_id: Uuid,
        body: Option<Value>,
    ) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {token}"))
            .header("x-paperclip-run-id", run_id.to_string())
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    fn key_request(method: Method, uri: &str, key: &str, body: Option<Value>) -> Request<Body> {
        Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost")
            .header(axum::http::header::AUTHORIZATION, format!("Bearer {key}"))
            .header("content-type", "application/json")
            .body(match body {
                Some(value) => Body::from(value.to_string()),
                None => Body::empty(),
            })
            .expect("request")
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, value)
    }

    fn create_uri(cid: Uuid) -> String {
        format!("/api/companies/{cid}/decisions")
    }

    fn decision_uri(id: &str) -> String {
        format!("/api/decisions/{id}")
    }

    fn valid_options(issue: Uuid) -> Value {
        json!([
            {
                "id": "go", "label": "Go",
                "effects": [{
                    "type": "comment_on_issue",
                    "targetIssueId": issue.to_string(),
                    "staleness": "strict",
                    "bodyMarkdown": "Proceeding.",
                }],
            },
            { "id": "wait", "label": "Wait", "effects": [] },
        ])
    }

    fn create_payload(issue: Uuid) -> Value {
        json!({
            "title": "Ship it?",
            "body": "Ready to ship.",
            "options": valid_options(issue),
        })
    }

    /// Seed a decision row whose signed spec verifies (direct
    /// insert with a known id, mirroring the HTTP create path).
    async fn seed_decision(
        store: &paperclip_db::Store,
        seed: &Seed,
        options: Value,
        inputs: Option<Value>,
        snapshots: Value,
        expires_at: OffsetDateTime,
        rule_key: Option<&str>,
    ) -> Uuid {
        let id = paperclip_domain::new_id();
        let spec = json!({
            "decisionId": id.to_string(),
            "options": options,
            "targetSnapshots": snapshots,
        });
        let signed = signing::sign_decision_spec(TEST_SECRET, &spec);
        let stamp = fmt_rfc3339(now());
        sqlx::query(
            "INSERT INTO decisions (id, company_id, origin_agent_id, origin_issue_id, origin_run_id, \
             rule_key, title, body, options_json, inputs_json, status, expires_at, signed_spec, \
             target_snapshots_json, continuation_policy, metadata_json, \
             created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'Seeded', 'Body', ?, ?, 'open', ?, ?, ?, 'none', '{}', ?, ?)",
        )
        .bind(id.to_string())
        .bind(seed.company_a.to_string())
        .bind(seed.agent_a.to_string())
        .bind(seed.issue_a.to_string())
        .bind(seed.run_a.to_string())
        .bind(rule_key)
        .bind(serde_json::to_string(&options).expect("options json"))
        .bind(inputs.as_ref().map(|v| serde_json::to_string(v).expect("inputs json")))
        .bind(fmt_rfc3339(expires_at))
        .bind(signed)
        .bind(serde_json::to_string(&snapshots).expect("snapshots json"))
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("seed decision");
        id
    }

    fn snapshots_for(issue: Uuid, updated_at: &str) -> Value {
        json!({
            issue.to_string(): {
                "status": "todo",
                "assigneeAgentId": null,
                "assigneeUserId": null,
                "updatedAt": updated_at,
            }
        })
    }

    #[tokio::test]
    async fn create_requires_run_context_and_provenance_then_happy_path() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;

        // Board cannot create decisions.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &create_uri(seed.company_a),
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("Agent run context required"));

        // API-key agent without a run cannot create either.
        let (status, body) = send(
            router.clone(),
            key_request(
                Method::POST,
                &create_uri(seed.company_a),
                "key-a",
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // The provenance-miss 403 is unreachable through HTTP
        // (run-token auth already binds claims to the run row);
        // exercise the helper directly with a nonexistent run.
        let direct_state = AppState::new(
            store.clone(),
            Config::from_getter(|key| match key {
                "PAPERCLIP_SIGNING_SECRET" => Some(RUN_SECRET.to_owned()),
                _ => None,
            })
            .expect("config"),
        );
        let err = run_provenance(&direct_state, seed.company_a, seed.agent_a, Uuid::new_v4())
            .await
            .expect_err("provenance miss");
        assert_eq!(err.status(), StatusCode::FORBIDDEN);
        assert!(
            matches!(&err, ApiError::Forbidden(msg) if msg == "Decision provenance requires the origin run"),
            "{err:?}"
        );

        // A company-scoped run (no issue) is not issue-scoped: 422.
        let company_run_id = paperclip_domain::new_id();
        let stamp = fmt_rfc3339(now());
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', NULL, 'running', ?, ?)",
        )
        .bind(company_run_id.to_string())
        .bind(seed.company_a.to_string())
        .bind(seed.agent_a.to_string())
        .bind(&stamp)
        .bind(&stamp)
        .execute(store.pool())
        .await
        .expect("company run row");
        let company_token =
            mint_agent_token(&store, seed.company_a, seed.agent_a, company_run_id).await;
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &company_token,
                company_run_id,
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Origin run is not issue-scoped"));

        // Cross-company target issue: 422 existence rule.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(create_payload(seed.issue_b)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("All referenced issues must exist in the company")
        );

        // Unknown effect type and duplicate option ids: 422.
        let unknown = json!({
            "title": "T", "body": "B",
            "options": [{ "id": "x", "label": "X", "effects": [{
                "type": "teleport_issue", "targetIssueId": seed.issue_a.to_string(),
                "staleness": "lenient",
            }] }],
        });
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(unknown),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        let dupe = json!({
            "title": "T", "body": "B",
            "options": [
                { "id": "x", "label": "X", "effects": [] },
                { "id": "x", "label": "Again", "effects": [] },
            ],
        });
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(dupe),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // cancel_issue_tree without destructive style: 422.
        let cancel = json!({
            "title": "T", "body": "B",
            "options": [{ "id": "kill", "label": "Kill", "effects": [{
                "type": "cancel_issue_tree", "targetIssueId": seed.issue_a.to_string(),
                "staleness": "strict", "reasonComment": "No longer needed.",
            }] }],
        });
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(cancel),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Happy path.
        let (status, created) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["status"], json!("open"));
        assert!(
            created["signedSpec"]
                .as_str()
                .expect("signedSpec")
                .starts_with("decision-spec-v1."),
            "{created}"
        );
        assert_eq!(created["originIssueId"], json!(seed.issue_a.to_string()));
        // Effects never run bounded: no execution state is faked.
        assert!(created.get("executionStatus").is_none_or(Value::is_null));
    }

    /// Regression (Phase 10 gap-fix BLOCKER): an HTTP-created
    /// decision must verify at decide/dismiss time. The handler
    /// signs the spec over the id it passes to the store as the
    /// row id; before the fix the store minted a second id and
    /// every board decide/dismiss on a real row answered 403.
    #[tokio::test]
    async fn http_created_decision_verifies_on_decide_and_dismiss() {
        let _guard = lock_env().await;
        let (router, _store, seed) = setup().await;

        let (status, created) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["status"], json!("open"));
        let id = created["id"].as_str().expect("decision id").to_owned();

        let (status, decided) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/decide", decision_uri(&id)),
                Some(json!({ "optionId": "go" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["status"], json!("decided"));
        assert_eq!(decided["chosenOptionId"], json!("go"));

        // A second HTTP-created row verifies on dismiss too.
        let (status, created) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id = created["id"].as_str().expect("decision id").to_owned();
        let (status, dismissed) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/dismiss", decision_uri(&id)),
                Some(json!({ "reason": "Later" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{dismissed}");
        assert_eq!(dismissed["chosenOptionId"], json!("wait"));
        assert_eq!(dismissed["metadata"]["dismissed"], json!(true));
    }

    #[tokio::test]
    async fn create_idempotency_replay_and_conflict() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let mut payload = create_payload(seed.issue_a);
        payload["idempotencyKey"] = json!("key-1");

        let (status, first) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(payload.clone()),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let (status, replay) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{replay}");
        assert_eq!(replay["id"], first["id"]);

        let mut conflict = create_payload(seed.issue_a);
        conflict["idempotencyKey"] = json!("key-1");
        conflict["title"] = json!("Different");
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(conflict),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("Decision idempotency key already used with a different payload")
        );
        assert_eq!(
            store
                .count_open_decisions(seed.company_a, seed.agent_a)
                .await
                .expect("count"),
            1
        );
    }

    #[tokio::test]
    async fn create_open_cap_env_429_and_expiry_window() {
        let _guard = lock_env().await;
        let (router, _store, seed) = setup().await;

        unsafe { std::env::set_var("PAPERCLIP_DECISIONS_OPEN_CAP", "1") };
        let (status, first) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(create_payload(seed.issue_a)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{first}");
        let mut second = create_payload(seed.issue_a);
        second["title"] = json!("Second");
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(second),
            ),
        )
        .await;
        unsafe { std::env::remove_var("PAPERCLIP_DECISIONS_OPEN_CAP") };
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["error"], json!("Open decision cap reached"));

        // Expiry window: past and >30d both 422.
        let far_future = fmt_rfc3339(now() + time::Duration::days(31));
        for expires in ["2000-01-01T00:00:00Z".to_owned(), far_future] {
            let mut payload = create_payload(seed.issue_a);
            payload["expiresAt"] = json!(expires);
            let (status, body) = send(
                router.clone(),
                run_request(
                    Method::POST,
                    &create_uri(seed.company_a),
                    &seed.token_a,
                    seed.run_a,
                    Some(payload),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"], json!("expiresAt must be within 30 days"));
        }
    }

    #[tokio::test]
    async fn bundle_create_returns_bundle_with_decisions() {
        let _guard = lock_env().await;
        let (router, _store, seed) = setup().await;
        let payload = json!({
            "title": "Bundle",
            "summary": "Two calls.",
            "decisions": [
                create_payload(seed.issue_a),
                { "title": "Second", "body": "B2", "options": valid_options(seed.issue_a) },
            ],
        });
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::POST,
                &format!("/api/companies/{}/decision-bundles", seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let bundle_id = body["id"].as_str().expect("bundle id").to_owned();
        let decisions = body["decisions"].as_array().expect("decisions");
        assert_eq!(decisions.len(), 2);
        assert_eq!(decisions[0]["bundleId"], json!(bundle_id));
        assert_eq!(decisions[1]["bundleId"], json!(bundle_id));
    }

    #[tokio::test]
    async fn decide_verify_replay_and_conflicts() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        // Snapshot carries the issue's real updatedAt (Phase 11
        // S3 strict staleness compares against it; a fresh `now()`
        // here would legitimately skip as target_changed).
        let issue_now = store.get_issue(seed.issue_a).await.expect("issue");
        let snapshots = snapshots_for(seed.issue_a, &fmt_rfc3339(issue_now.updated_at));
        let id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots.clone(),
            now() + time::Duration::days(7),
            Some("ship"),
        )
        .await;
        let uri = format!("{}/decide", decision_uri(&id.to_string()));

        // Agents cannot decide.
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::POST,
                &uri,
                &seed.token_a,
                seed.run_a,
                Some(json!({ "optionId": "go" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Unknown option: 422.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, Some(json!({ "optionId": "nope" }))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Happy decide: the comment effect executes for real
        // (Phase 11 S3 flip of the Phase 10 deferred assertions).
        let (status, decided) = send(
            router.clone(),
            board_request(Method::POST, &uri, Some(json!({ "optionId": "go" }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["status"], json!("decided"));
        assert_eq!(decided["chosenOptionId"], json!("go"));
        assert_eq!(decided["decidedByUserId"], json!("local-implicit-board"));
        assert_eq!(decided["executionStatus"], json!("succeeded"));
        assert_eq!(decided["metadata"]["effectsDeferred"], Value::Null);
        let executions = decided["executions"].as_array().expect("executions");
        assert_eq!(executions.len(), 1, "{decided}");
        assert_eq!(executions[0]["status"], json!("executed"));
        assert_eq!(executions[0]["effectType"], json!("comment_on_issue"));
        assert!(
            executions[0]["result"]["commentId"].is_string(),
            "{decided}"
        );
        let decided_at = decided["decidedAt"].clone();

        // Same option+values replay returns the row unchanged.
        let (status, replay) = send(
            router.clone(),
            board_request(Method::POST, &uri, Some(json!({ "optionId": "go" }))),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["decidedAt"], decided_at);

        // Different option after decide: 409.
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri, Some(json!({ "optionId": "wait" }))),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], json!("decision_already_resolved"));

        // Required inputs gate the decide.
        let with_inputs = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            Some(json!([{ "id": "note", "label": "Note", "required": true }])),
            snapshots.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let uri2 = format!("{}/decide", decision_uri(&with_inputs.to_string()));
        let (status, body) = send(
            router.clone(),
            board_request(Method::POST, &uri2, Some(json!({ "optionId": "go" }))),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], json!("Input note is required"));
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::POST,
                &uri2,
                Some(json!({
                    "optionId": "go",
                    "inputValues": { "note": "ok" },
                })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Tampered signature: 403.
        let tampered = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots,
            now() + time::Duration::days(7),
            None,
        )
        .await;
        sqlx::query("UPDATE decisions SET signed_spec = ? WHERE id = ?")
            .bind(format!("decision-spec-v1.{}", "0".repeat(64)))
            .bind(tampered.to_string())
            .execute(store.pool())
            .await
            .expect("tamper");
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/decide", decision_uri(&tampered.to_string())),
                Some(json!({ "optionId": "go" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("Decision signature verification failed")
        );
    }

    #[tokio::test]
    async fn dismiss_empty_option_and_claim_paths() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let snapshots = snapshots_for(seed.issue_a, &fmt_rfc3339(now()));

        // Empty-effect option exists: dismiss decides it.
        let id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/dismiss", decision_uri(&id.to_string())),
                Some(json!({ "reason": "Later" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["chosenOptionId"], json!("wait"));
        assert_eq!(body["metadata"]["dismissed"], json!(true));
        assert_eq!(body["metadata"]["dismissReason"], json!("Later"));

        // No empty-effect option: the dismissed claim.
        let no_empty = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": seed.issue_a.to_string(),
                "staleness": "lenient",
                "bodyMarkdown": "Go.",
            }],
        }]);
        let id2 = seed_decision(
            &store,
            &seed,
            no_empty,
            None,
            snapshots.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/dismiss", decision_uri(&id2.to_string())),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["chosenOptionId"], json!("dismissed"));
        assert_eq!(body["executionStatus"], json!("succeeded"));
        assert_eq!(body["metadata"]["effectsDeferred"], Value::Null);

        // Second dismiss on the claimed row: 409.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/dismiss", decision_uri(&id2.to_string())),
                Some(json!({})),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], json!("decision_already_resolved"));
    }

    #[tokio::test]
    async fn cancel_origin_only_and_idempotent() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let snapshots = snapshots_for(seed.issue_a, &fmt_rfc3339(now()));
        let id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let uri = format!("{}/cancel", decision_uri(&id.to_string()));

        // Non-origin agent (peer, API key): 403.
        let (status, body) = send(
            router.clone(),
            key_request(Method::POST, &uri, "key-b", None),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("Only the origin agent may cancel"));

        // Origin agent cancels; a second cancel is idempotent.
        let (status, body) = send(
            router.clone(),
            run_request(Method::POST, &uri, &seed.token_a, seed.run_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], json!("cancelled"));
        assert_eq!(body["decidedByUserId"], Value::Null);
        let (status, again) = send(
            router.clone(),
            run_request(Method::POST, &uri, &seed.token_a, seed.run_a, None),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{again}");
        assert_eq!(again["id"], body["id"]);

        // Board cancel stamps the local-implicit identity.
        let id2 = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots,
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/cancel", decision_uri(&id2.to_string())),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["decidedByUserId"], json!("local-implicit-board"));
    }

    #[tokio::test]
    async fn list_get_stats_and_lazy_expiry() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        // Stale snapshot timestamp -> targetChanged true.
        let stale = snapshots_for(seed.issue_a, "2000-01-01T00:00:00Z");
        let open_id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            stale,
            now() + time::Duration::days(7),
            Some("ship"),
        )
        .await;

        // List is board-only.
        let (status, _) = send(
            router.clone(),
            run_request(
                Method::GET,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?status=open", create_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let rows = body.as_array().expect("rows");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["targetChanged"][seed.issue_a.to_string()],
            json!(true)
        );

        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!("{}?bogus=1", create_uri(seed.company_a)),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

        // Get: origin agent ok (outcome shape), peer agent 403.
        let (status, body) = send(
            router.clone(),
            run_request(
                Method::GET,
                &decision_uri(&open_id.to_string()),
                &seed.token_a,
                seed.run_a,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["executions"], json!([]));
        let (status, body) = send(
            router.clone(),
            key_request(
                Method::GET,
                &decision_uri(&open_id.to_string()),
                "key-b",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            json!("Only the origin agent may read this decision")
        );

        // Cross-company get: 404 (agent B of company B has no seed here;
        // use a random company-scoped principal via board on company B).
        let (status, _) = send(
            router.clone(),
            board_request(
                Method::GET,
                &decision_uri(&Uuid::new_v4().to_string()),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Stats: board sees the ship group; peer agent asking for
        // another origin is 403.
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/decisions/stats?groupBy=ruleKey",
                    seed.company_a
                ),
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["totals"]["proposed"], json!(1), "{body}");
        assert_eq!(body["groups"][0]["ruleKey"], json!("ship"), "{body}");
        let (status, body) = send(
            router.clone(),
            key_request(
                Method::GET,
                &format!(
                    "/api/companies/{}/decisions/stats?groupBy=ruleKey&originAgentId={}",
                    seed.company_a, seed.agent_a
                ),
                "key-b",
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        // Lazy expiry on decide: 409 and the row flips to expired.
        let expired_id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots_for(seed.issue_a, &fmt_rfc3339(now())),
            now() - time::Duration::days(1),
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/decide", decision_uri(&expired_id.to_string())),
                Some(json!({ "optionId": "wait" })),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], json!("decision_expired"));
        let row = store.get_decision(expired_id).await.expect("row");
        assert_eq!(row["status"], json!("expired"));
    }

    // -- Phase 11 S3: effects execution matrix -------------------------

    async fn decide_option(
        router: &Router,
        decision_id: Uuid,
        option_id: &str,
        input_values: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut payload = json!({ "optionId": option_id });
        if let Some(values) = input_values {
            payload["inputValues"] = values;
        }
        send(
            router.clone(),
            board_request(
                Method::POST,
                &format!("{}/decide", decision_uri(&decision_id.to_string())),
                Some(payload),
            ),
        )
        .await
    }

    async fn comment_count(store: &paperclip_db::Store, issue_id: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM issue_comments WHERE issue_id = ?")
            .bind(issue_id.to_string())
            .fetch_one(store.pool())
            .await
            .expect("comment count")
    }

    #[tokio::test]
    async fn effects_strict_lenient_deleted_cross_and_deferred_matrix() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let stale_snap = snapshots_for(seed.issue_a, "2000-01-01T00:00:00Z");

        // Strict + stale snapshot -> skipped/target_changed, aggregate failed, no comment.
        let strict_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": seed.issue_a.to_string(),
                "staleness": "strict",
                "bodyMarkdown": "Stale comment.",
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            strict_opts,
            None,
            stale_snap.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("skipped"));
        assert_eq!(decided["executions"][0]["error"], json!("target_changed"));
        assert_eq!(comment_count(&store, seed.issue_a).await, 0);

        // Lenient + stale snapshot -> executes for real.
        let lenient_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": seed.issue_a.to_string(),
                "staleness": "lenient",
                "bodyMarkdown": "Lenient comment.",
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            lenient_opts,
            None,
            stale_snap.clone(),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("executed"));
        assert_eq!(comment_count(&store, seed.issue_a).await, 1);
        let author: Option<String> =
            sqlx::query_scalar("SELECT author_user_id FROM issue_comments WHERE issue_id = ?")
                .bind(seed.issue_a.to_string())
                .fetch_one(store.pool())
                .await
                .expect("author");
        assert_eq!(author.as_deref(), Some("local-implicit-board"));
        let run_ref: Option<String> =
            sqlx::query_scalar("SELECT created_by_run_id FROM issue_comments WHERE issue_id = ?")
                .bind(seed.issue_a.to_string())
                .fetch_one(store.pool())
                .await
                .expect("run ref");
        assert_eq!(run_ref.as_deref(), Some(seed.run_a.to_string().as_str()));
        let client_key: Option<String> =
            sqlx::query_scalar("SELECT client_request_id FROM issue_comments WHERE issue_id = ?")
                .bind(seed.issue_a.to_string())
                .fetch_one(store.pool())
                .await
                .expect("client key");
        assert_eq!(
            client_key.as_deref(),
            Some(format!("decision-effect:{id}:0").as_str())
        );

        // Replay (same option+values+user): no dup comment or row.
        let (status, replay) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        assert_eq!(replay["executions"].as_array().expect("execs").len(), 1);
        assert_eq!(comment_count(&store, seed.issue_a).await, 1);

        // Deleted target -> failed/invalid_effect_reference.
        let target = make_issue(&store, seed.company_a, "Target", None).await;
        let deleted_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": target.to_string(),
                "staleness": "lenient",
                "bodyMarkdown": "For a gone issue.",
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            deleted_opts,
            None,
            snapshots_for(target, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        sqlx::query("DELETE FROM issues WHERE id = ?")
            .bind(target.to_string())
            .execute(store.pool())
            .await
            .expect("delete target");
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("failed"));
        assert_eq!(
            decided["executions"][0]["error"],
            json!("invalid_effect_reference")
        );

        // Cross-company target (seeded) -> failed/invalid_effect_reference.
        let cross_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": seed.issue_b.to_string(),
                "staleness": "lenient",
                "bodyMarkdown": "Wrong company.",
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            cross_opts,
            None,
            snapshots_for(seed.issue_b, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(
            decided["executions"][0]["error"],
            json!("invalid_effect_reference")
        );

        // assign_issue -> executed (Phase 12 S6b flip): the
        // issue is reassigned in the decision company and the
        // aggregate settles succeeded.
        let unassigned = make_issue(&store, seed.company_a, "Unassigned", Some(seed.agent_a)).await;
        let assign_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "assign_issue",
                "targetIssueId": unassigned.to_string(),
                "staleness": "lenient",
                "assigneeAgentId": seed.agent_a.to_string(),
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            assign_opts,
            None,
            snapshots_for(unassigned, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("executed"));
        assert_eq!(decided["executions"][0]["error"], Value::Null);
        assert_eq!(
            decided["executions"][0]["result"]["issueId"],
            json!(unassigned.to_string())
        );
        let after = store.get_issue(unassigned).await.expect("unassigned");
        assert_eq!(after.assignee_agent_id, Some(seed.agent_a));
        assert_eq!(after.assignee_user_id, None);

        // Mixed comment + assign -> both execute, aggregate succeeded.
        let mixed_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [
                {
                    "type": "comment_on_issue",
                    "targetIssueId": seed.issue_a.to_string(),
                    "staleness": "lenient",
                    "bodyMarkdown": "Mixed comment.",
                },
                {
                    "type": "assign_issue",
                    "targetIssueId": unassigned.to_string(),
                    "staleness": "lenient",
                    "assigneeAgentId": seed.agent_a.to_string(),
                },
            ],
        }]);
        let mut mixed_snap = stale_snap.clone();
        mixed_snap[unassigned.to_string()] = json!({
            "status": "todo", "assigneeAgentId": null, "assigneeUserId": null,
            "updatedAt": "2000-01-01T00:00:00Z",
        });
        let id = seed_decision(
            &store,
            &seed,
            mixed_opts,
            None,
            mixed_snap,
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("executed"));
        assert_eq!(decided["executions"][1]["status"], json!("executed"));
        assert_eq!(decided["executions"][1]["error"], Value::Null);
        let after = store.get_issue(unassigned).await.expect("unassigned");
        assert_eq!(after.assignee_agent_id, Some(seed.agent_a));
    }

    #[tokio::test]
    async fn effects_status_done_interpolation_and_zero_effect_option() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let status_opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "update_issue_status",
                "targetIssueId": seed.issue_a.to_string(),
                "staleness": "lenient",
                "status": "done",
                "comment": "Wrapped up {{input.note}}.",
            }],
        }]);
        let inputs = json!([{ "id": "note", "label": "Note", "required": true }]);
        let id = seed_decision(
            &store,
            &seed,
            status_opts,
            Some(inputs),
            snapshots_for(seed.issue_a, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) =
            decide_option(&router, id, "go", Some(json!({ "note": "yes" }))).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("executed"));
        assert_eq!(decided["executions"][0]["result"]["status"], json!("done"));
        let issue = store.get_issue(seed.issue_a).await.expect("issue");
        assert_eq!(issue.status.as_str(), "done");
        assert!(issue.completed_at.is_some(), "completed_at stamped");
        let body: String = sqlx::query_scalar("SELECT body FROM issue_comments WHERE issue_id = ?")
            .bind(seed.issue_a.to_string())
            .fetch_one(store.pool())
            .await
            .expect("status comment body");
        assert_eq!(body, "Wrapped up yes.");

        // Zero-effect option settles succeeded with legitimately [].
        let id = seed_decision(
            &store,
            &seed,
            valid_options(seed.issue_a),
            None,
            snapshots_for(seed.issue_a, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "wait", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"));
        assert_eq!(decided["executions"], json!([]));
    }

    #[tokio::test]
    async fn effects_continuation_wake_idempotent_and_pending_flipped() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;
        let mut payload = create_payload(seed.issue_a);
        payload["continuationPolicy"] = json!("wake_origin_agent");
        payload["options"] = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "comment_on_issue",
                "targetIssueId": seed.issue_a.to_string(),
                "staleness": "lenient",
                "bodyMarkdown": "Continuing.",
            }],
        }]);
        let (status, created) = send(
            router.clone(),
            run_request(
                Method::POST,
                &create_uri(seed.company_a),
                &seed.token_a,
                seed.run_a,
                Some(payload),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let id: Uuid = created["id"]
            .as_str()
            .expect("decision id")
            .parse()
            .expect("uuid");
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"));
        assert_eq!(decided["metadata"]["continuationPending"], json!(false));
        assert!(decided["metadata"]["continuationDeliveredAt"].is_string());
        let wake_key = format!("decision-continuation:{id}");
        let wakes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_wakeup_requests \
             WHERE company_id = ? AND idempotency_key = ? AND source = 'decision_continuation'",
        )
        .bind(seed.company_a.to_string())
        .bind(&wake_key)
        .fetch_one(store.pool())
        .await
        .expect("wake count");
        assert_eq!(wakes, 1);

        // Replay: no re-wake, no re-execution.
        let (status, replay) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{replay}");
        let wakes: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM agent_wakeup_requests \
             WHERE company_id = ? AND idempotency_key = ?",
        )
        .bind(seed.company_a.to_string())
        .bind(&wake_key)
        .fetch_one(store.pool())
        .await
        .expect("wake count replay");
        assert_eq!(wakes, 1);
        assert_eq!(comment_count(&store, seed.issue_a).await, 1);
    }

    #[tokio::test]
    async fn effects_assign_user_strict_and_unknown_assignee_matrix() {
        let _guard = lock_env().await;
        let (router, store, seed) = setup().await;

        // User assignee + interpolated comment, lenient.
        let target = make_issue(&store, seed.company_a, "Assign user", Some(seed.agent_a)).await;
        let opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "assign_issue",
                "targetIssueId": target.to_string(),
                "staleness": "lenient",
                "assigneeUserId": "user-42",
                "comment": "Assigned for {{input.note}}.",
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            opts,
            None,
            snapshots_for(target, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) =
            decide_option(&router, id, "go", Some(json!({ "note": "review" }))).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("succeeded"), "{decided}");
        assert_eq!(
            decided["executions"][0]["result"]["assigneeUserId"],
            json!("user-42")
        );
        let after = store.get_issue(target).await.expect("target");
        assert_eq!(after.assignee_user_id.as_deref(), Some("user-42"));
        assert_eq!(after.assignee_agent_id, None);
        let comments: Vec<String> = sqlx::query_scalar(
            "SELECT body FROM issue_comments WHERE issue_id = ? ORDER BY created_at ASC",
        )
        .bind(target.to_string())
        .fetch_all(store.pool())
        .await
        .expect("comments");
        assert_eq!(comments, vec!["Assigned for review.".to_owned()]);

        // Strict staleness: stale snapshot skips, no mutation.
        let target = make_issue(&store, seed.company_a, "Assign strict", Some(seed.agent_a)).await;
        let opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "assign_issue",
                "targetIssueId": target.to_string(),
                "staleness": "strict",
                "assigneeAgentId": seed.agent_a.to_string(),
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            opts,
            None,
            snapshots_for(target, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executions"][0]["status"], json!("skipped"));
        assert_eq!(decided["executions"][0]["error"], json!("target_changed"));
        let after = store.get_issue(target).await.expect("target");
        assert_eq!(after.assignee_agent_id, Some(seed.agent_a));

        // Unknown agent assignee -> failed/invalid_effect_reference.
        let target = make_issue(&store, seed.company_a, "Assign ghost", Some(seed.agent_a)).await;
        let ghost = paperclip_domain::new_id();
        let opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "assign_issue",
                "targetIssueId": target.to_string(),
                "staleness": "lenient",
                "assigneeAgentId": ghost.to_string(),
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            opts,
            None,
            snapshots_for(target, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
        assert_eq!(
            decided["executions"][0]["error"],
            json!("invalid_effect_reference")
        );
        let after = store.get_issue(target).await.expect("target");
        assert_eq!(after.assignee_agent_id, Some(seed.agent_a));

        // Cross-company agent assignee -> failed, no mutation.
        let foreign_agent = make_agent(&store, seed.company_b, "Foreign", "key-foreign").await;
        let target = make_issue(&store, seed.company_a, "Assign cross", Some(seed.agent_a)).await;
        let opts = json!([{
            "id": "go", "label": "Go",
            "effects": [{
                "type": "assign_issue",
                "targetIssueId": target.to_string(),
                "staleness": "lenient",
                "assigneeAgentId": foreign_agent.to_string(),
            }],
        }]);
        let id = seed_decision(
            &store,
            &seed,
            opts,
            None,
            snapshots_for(target, "2000-01-01T00:00:00Z"),
            now() + time::Duration::days(7),
            None,
        )
        .await;
        let (status, decided) = decide_option(&router, id, "go", None).await;
        assert_eq!(status, StatusCode::OK, "{decided}");
        assert_eq!(decided["executionStatus"], json!("failed"), "{decided}");
        assert_eq!(
            decided["executions"][0]["error"],
            json!("invalid_effect_reference"),
            "{decided}"
        );
        let after = store.get_issue(target).await.expect("target");
        assert_eq!(after.assignee_agent_id, Some(seed.agent_a));
    }
}
