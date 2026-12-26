//! Tool profiles (W3-17): the 12 profile routes over migration
//! 0079 (`tool_profiles`, `tool_profile_entries`,
//! `tool_profile_bindings`).
//!
//! **INERTNESS NOTICE (loud, deliberate):** profiles are stored
//! and projected but NOT yet enforced. The effective-profiles
//! resolver, bind/unbind endpoints, and installs land in W3-18;
//! the `app:` managed-profile writer in W3-09B/W3-20;
//! connection-intent profiles in W3-27; the invocation policy
//! decide + gateway consumption in W3-19/W3-21. Until then a
//! created profile grants and denies nothing at runtime. See
//! `docs/plans/parity/w3-17-tool-profiles.md`.
//!
//! W3-19 adds the 9 policy routes (policies CRUD/reorder,
//! trust-rule list/revoke, `policy/test`) over migration
//! 0086 with a live decide core: policies are stored AND
//! decidable via `policy/test`, but live execution is NOT
//! gated — gateway consumption lands in W3-21/W3-22 and
//! `tool_call_events` second audit rows stay null until
//! then (Q9/Q14). Recorded divergences: agent actors 403
//! (bounded board guard, Q2); viewer mutation message
//! `"Permission denied"` (TS: `"Viewer access is
//! read-only"`); house 400/422 body messages instead of
//! TS Zod envelopes (Q5); signed identity-hash secret
//! falls back to redaction-sha256 when
//! `PAPERCLIP_TOOL_ACTION_SIGNING_SECRET` is unset (U2).
//!
//! Bounded guard (frozen decision 1): masked-404 company fence;
//! mutations require instance-admin/local-implicit OR
//! `tools:manage_profiles` OR `tools:admin` (TS tools:admin
//! fallback). Agent actors are denied — the delegated-agent
//! management guard is deferred. Dual `connections:configure`
//! authorization, per-row filtering, and the 0159 gateway
//! RESTRICT FK are recorded divergences.

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{
    DeleteToolProfileOutcome, NewToolAccessAuditEvent, NewToolProfile, NewToolProfileEntry,
    ReviewNewToolsOutcome, TOOL_PROFILE_NAME_CONFLICT, ToolAccessAuditEventRow,
    ToolCatalogEntryRow, ToolConnectionInstallRow, ToolConnectionRow, ToolPolicyRow,
    ToolProfileBindingRow, ToolProfileEntryRow, ToolProfilePatch, ToolProfileRow,
    pending_catalog_entries,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use time::{Duration as TimeDuration, OffsetDateTime};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::permission_held;

const PROFILE_NOT_FOUND: &str = "Tool profile not found";
const ENTRY_NOT_FOUND: &str = "Tool profile entry not found";
const EXPECTED_ID: &str = "Expected a resource identifier";

const PROFILE_STATUSES: [&str; 4] = ["draft", "active", "disabled", "archived"];
const DEFAULT_ACTIONS: [&str; 2] = ["deny", "allow"];
const SELECTOR_TYPES: [&str; 5] = [
    "application",
    "connection",
    "catalog_entry",
    "tool_name",
    "risk_level",
];
const EFFECTS: [&str; 2] = ["include", "exclude"];
const RISK_LEVELS: [&str; 7] = [
    "low",
    "medium",
    "high",
    "critical",
    "read",
    "write",
    "destructive",
];

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/tools/profiles",
            get(list_profiles).post(create_profile),
        )
        .route(
            "/api/companies/{cid}/tools/profiles/summary",
            get(list_profile_summaries),
        )
        .route(
            "/api/tool-connections/{id}/profile-configuration",
            get(connection_profile_configuration),
        )
        .route("/api/tool-profiles/{id}/new-tools", get(list_new_tools))
        .route(
            "/api/tool-profiles/{id}",
            axum::routing::patch(patch_profile).delete(delete_profile),
        )
        .route(
            "/api/tool-profiles/{id}/duplicate",
            axum::routing::post(duplicate_profile),
        )
        .route(
            "/api/tool-profiles/{id}/new-tools/review",
            axum::routing::post(review_new_tools),
        )
        .route(
            "/api/companies/{cid}/tools/profiles/{id}/bind",
            post(bind_profile_route),
        )
        .route(
            "/api/companies/{cid}/tools/profiles/{id}/unbind",
            post(unbind_profile_route),
        )
        .route(
            "/api/companies/{cid}/tools/profiles/effective/agents/{agent_id}",
            get(effective_agent_profiles),
        )
        .route(
            "/api/tool-connections/{id}/installs",
            get(get_connection_installs).put(put_connection_installs),
        )
        .route(
            "/api/tool-profiles/{id}/entries",
            axum::routing::post(create_entry),
        )
        .route(
            "/api/tool-profile-entries/{id}",
            axum::routing::patch(patch_entry).delete(delete_entry),
        )
        .route(
            "/api/companies/{cid}/tools/policies",
            get(list_tool_policies).post(create_tool_policy),
        )
        .route(
            "/api/companies/{cid}/tools/policies/reorder",
            post(reorder_tool_policies),
        )
        .route(
            "/api/companies/{cid}/tools/policies/{policyId}/duplicate",
            post(duplicate_tool_policy),
        )
        .route(
            "/api/companies/{cid}/tools/policies/{policyId}",
            axum::routing::patch(patch_tool_policy).delete(delete_tool_policy),
        )
        .route(
            "/api/companies/{cid}/tools/trust-rules",
            get(list_tool_trust_rules),
        )
        .route(
            "/api/companies/{cid}/tools/trust-rules/{policyId}/revoke",
            post(revoke_tool_trust_rule),
        )
        .route("/api/companies/{cid}/tools/policy/test", post(policy_test))
}

// -- gates -------------------------------------------------------------------

fn masked(err: ApiError, message: &str) -> ApiError {
    match err {
        ApiError::NotFound(_) => ApiError::not_found(message.to_owned()),
        other => other,
    }
}

fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn parse_resource_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::bad_request(EXPECTED_ID))
}

fn read_gate(actor: &Actor) -> Result<(), ApiError> {
    actor.require_board()
}

async fn mutation_gate(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    mask: &str,
) -> Result<(), ApiError> {
    actor.require_board()?;
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, mask))?;
    let admin = matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } | Actor::Board {
            instance_admin: true,
            ..
        }
    );
    if admin {
        return Ok(());
    }
    if permission_held(state, actor, company_id, "tools:manage_profiles").await?
        || permission_held(state, actor, company_id, "tools:admin").await?
    {
        return Ok(());
    }
    Err(ApiError::forbidden("Permission denied"))
}

async fn load_profile(state: &AppState, raw_id: &str) -> Result<ToolProfileRow, ApiError> {
    let id = parse_resource_id(raw_id)?;
    state
        .store
        .find_tool_profile(id)
        .await?
        .ok_or_else(|| ApiError::not_found(PROFILE_NOT_FOUND))
}

fn profile_company_gate(actor: &Actor, profile: &ToolProfileRow) -> Result<(), ApiError> {
    actor
        .require_company(profile.company_id)
        .map_err(|e| masked(e, PROFILE_NOT_FOUND))
}

fn board_actor_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

async fn log_profile_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
    entity_type: &str,
    entity_id: Uuid,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            &board_actor_id(actor),
            action,
            entity_type,
            &entity_id.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

fn conflict_name_response() -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": TOOL_PROFILE_NAME_CONFLICT,
            "code": "tool_access_name_conflict",
        })),
    )
        .into_response()
}

fn validation_response(details: Vec<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "Validation error", "details": details })),
    )
        .into_response()
}

// -- projections ---------------------------------------------------------------

pub(crate) fn profile_json(row: &ToolProfileRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "profileKey": row.profile_key,
        "name": row.name,
        "description": row.description,
        "status": row.status,
        "defaultAction": row.default_action,
        "newToolsReviewedAt": row.new_tools_reviewed_at,
        "metadata": row.metadata,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

pub(crate) fn entry_json(row: &ToolProfileEntryRow) -> Value {
    let conditions: Value = row
        .conditions
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null);
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "profileId": row.profile_id,
        "selectorType": row.selector_type,
        "effect": row.effect,
        "applicationId": row.application_id,
        "connectionId": row.connection_id,
        "catalogEntryId": row.catalog_entry_id,
        "toolName": row.tool_name,
        "riskLevel": row.risk_level,
        "conditions": conditions,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

pub(crate) fn binding_json(row: &ToolProfileBindingRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "profileId": row.profile_id,
        "targetType": row.target_type,
        "targetId": row.target_id,
        "priority": row.priority,
        "metadata": row.metadata,
        "createdByAgentId": row.created_by_agent_id,
        "createdByUserId": row.created_by_user_id,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn entry_matches_catalog(entry: &ToolProfileEntryRow, row: &ToolCatalogEntryRow) -> bool {
    match entry.selector_type.as_str() {
        "application" => entry.application_id == row.application_id,
        "connection" => entry.connection_id == Some(row.connection_id),
        "catalog_entry" => entry.catalog_entry_id == Some(row.id),
        "tool_name" => entry.tool_name.as_deref() == Some(row.tool_name.as_str()),
        "risk_level" => entry.risk_level.as_deref() == Some(row.risk_level.as_str()),
        _ => false,
    }
}

/// Port of TS `summarizeProfile` (projection.ts): excluded match
/// wins over include/default-allow; counts are catalog-set based.
fn summarize_profile(
    profile: &ToolProfileRow,
    entries: &[ToolProfileEntryRow],
    bindings: &[ToolProfileBindingRow],
    catalog: &[ToolCatalogEntryRow],
    agent_ids: &[Uuid],
) -> Value {
    let mut allowed_tools: HashSet<Uuid> = HashSet::new();
    let mut allowed_apps: HashSet<Uuid> = HashSet::new();
    let mut excluded_tools: HashSet<Uuid> = HashSet::new();
    for row in catalog {
        if entries
            .iter()
            .filter(|e| e.effect == "exclude")
            .any(|e| entry_matches_catalog(e, row))
        {
            excluded_tools.insert(row.id);
            continue;
        }
        let included = entries
            .iter()
            .filter(|e| e.effect == "include")
            .any(|e| entry_matches_catalog(e, row));
        if profile.default_action == "allow" || included {
            allowed_tools.insert(row.id);
            if let Some(app) = row.application_id {
                allowed_apps.insert(app);
            }
        }
    }
    let company_text = profile.company_id.to_string();
    let is_company_default = bindings
        .iter()
        .any(|b| b.target_type == "company" && b.target_id == company_text);
    let applies_to_agents: HashSet<Uuid> = if is_company_default {
        agent_ids.iter().copied().collect()
    } else {
        let known: HashSet<Uuid> = agent_ids.iter().copied().collect();
        bindings
            .iter()
            .filter(|b| b.target_type == "agent")
            .filter_map(|b| Uuid::parse_str(&b.target_id).ok())
            .filter(|id| known.contains(id))
            .collect()
    };
    json!({
        "accessMode": if profile.default_action == "allow" { "all_except" } else { "selected" },
        "allowedToolCount": allowed_tools.len(),
        "allowedApplicationCount": allowed_apps.len(),
        "excludedToolCount": excluded_tools.len(),
        "totalToolCount": catalog.len(),
        "assignmentCount": bindings.len(),
        "appliesToAgentCount": applies_to_agents.len(),
        "isCompanyDefault": is_company_default,
    })
}

struct ProfileDetails {
    entries: Vec<ToolProfileEntryRow>,
    bindings: Vec<ToolProfileBindingRow>,
    summary: Value,
    pending_count: usize,
}

async fn load_details(
    state: &AppState,
    profile: &ToolProfileRow,
    catalog: &[ToolCatalogEntryRow],
    agent_ids: &[Uuid],
) -> Result<ProfileDetails, ApiError> {
    let entries = state.store.list_profile_entries(profile.id).await?;
    let bindings = state.store.list_profile_bindings(profile.id).await?;
    let summary = summarize_profile(profile, &entries, &bindings, catalog, agent_ids);
    let pending_count = pending_catalog_entries(profile, &entries, catalog).len();
    Ok(ProfileDetails {
        entries,
        bindings,
        summary,
        pending_count,
    })
}

fn details_json(profile: &ToolProfileRow, details: &ProfileDetails) -> Value {
    let mut out = profile_json(profile);
    out["entries"] = Value::Array(details.entries.iter().map(entry_json).collect());
    out["bindings"] = Value::Array(details.bindings.iter().map(binding_json).collect());
    out["summary"] = details.summary.clone();
    out["newToolsPendingCount"] = json!(details.pending_count);
    out
}

async fn company_catalog_and_agents(
    state: &AppState,
    company_id: Uuid,
) -> Result<(Vec<ToolCatalogEntryRow>, Vec<Uuid>), ApiError> {
    let catalog = state.store.list_company_catalog_entries(company_id).await?;
    let agents = state.store.list_company_agent_ids(company_id).await?;
    Ok((catalog, agents))
}

// -- validators ----------------------------------------------------------------

fn str_field<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn uuid_field(object: &serde_json::Map<String, Value>, key: &str) -> Option<Option<Uuid>> {
    match object.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Uuid::parse_str(text).ok().map(Some),
        Some(_) => None,
    }
}

fn parse_entry_input(
    object: &serde_json::Map<String, Value>,
    default_effect: &str,
) -> Result<NewToolProfileEntry, Vec<String>> {
    let mut details = Vec::new();
    let selector_type = match str_field(object, "selectorType") {
        Some(text) if SELECTOR_TYPES.contains(&text) => text.to_owned(),
        _ => {
            details.push("selectorType is required and must be a known selector".to_owned());
            String::new()
        }
    };
    let effect = match object.get("effect") {
        None | Some(Value::Null) => default_effect.to_owned(),
        Some(Value::String(text)) if EFFECTS.contains(&text.as_str()) => text.clone(),
        _ => {
            details.push("effect must be include or exclude".to_owned());
            default_effect.to_owned()
        }
    };
    let mut id_of = |key: &str| match uuid_field(object, key) {
        Some(value) => value,
        None => {
            details.push(format!("{key} must be a UUID"));
            None
        }
    };
    let application_id = id_of("applicationId");
    let connection_id = id_of("connectionId");
    let catalog_entry_id = id_of("catalogEntryId");
    let tool_name = match object.get("toolName") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() && text.chars().count() <= 240 => {
            Some(text.clone())
        }
        _ => {
            details.push("toolName must be 1..240 characters".to_owned());
            None
        }
    };
    let risk_level = match object.get("riskLevel") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if RISK_LEVELS.contains(&text.as_str()) => Some(text.clone()),
        _ => {
            details.push("riskLevel must be a known risk level".to_owned());
            None
        }
    };
    let conditions = match object.get("conditions") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        _ => {
            details.push("conditions must be an object".to_owned());
            None
        }
    };
    if details.is_empty() {
        Ok(NewToolProfileEntry {
            selector_type,
            effect,
            application_id,
            connection_id,
            catalog_entry_id,
            tool_name,
            risk_level,
            conditions,
        })
    } else {
        Err(details)
    }
}

fn shape_check(entry: &NewToolProfileEntry) -> Result<(), ApiError> {
    let missing = match entry.selector_type.as_str() {
        "application" => entry.application_id.is_none(),
        "connection" => entry.connection_id.is_none(),
        "catalog_entry" => entry.catalog_entry_id.is_none(),
        "tool_name" => entry.tool_name.is_none(),
        "risk_level" => entry.risk_level.is_none(),
        _ => false,
    };
    if !missing {
        return Ok(());
    }
    let message = match entry.selector_type.as_str() {
        "application" => "Application profile entries require applicationId",
        "connection" => "Connection profile entries require connectionId",
        "catalog_entry" => "Catalog-entry profile entries require catalogEntryId",
        "tool_name" => "Tool-name profile entries require toolName",
        _ => "Risk-level profile entries require riskLevel",
    };
    Err(ApiError::bad_request(message))
}

async fn ref_check(
    state: &AppState,
    company_id: Uuid,
    entry: &NewToolProfileEntry,
) -> Result<(), ApiError> {
    match entry.selector_type.as_str() {
        "application" => {
            let id = entry.application_id.expect("shape checked");
            if state
                .store
                .get_tool_application(company_id, id)
                .await?
                .is_none()
            {
                return Err(ApiError::not_found("Tool application not found"));
            }
        }
        "connection" => {
            let id = entry.connection_id.expect("shape checked");
            match state.store.get_tool_connection_by_id(id).await? {
                Some(row) if row.company_id == company_id => {}
                _ => return Err(ApiError::not_found(CONNECTION_NOT_FOUND)),
            }
        }
        "catalog_entry" => {
            let id = entry.catalog_entry_id.expect("shape checked");
            let catalog = state.store.list_company_catalog_entries(company_id).await?;
            if !catalog.iter().any(|row| row.id == id) {
                return Err(ApiError::validation(
                    "Tool profile catalog entry selector must belong to the same company",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

async fn validate_entries(
    state: &AppState,
    company_id: Uuid,
    values: &[Value],
) -> Result<Vec<NewToolProfileEntry>, Response> {
    let mut out = Vec::with_capacity(values.len());
    for value in values {
        let Some(object) = value.as_object() else {
            return Err(validation_response(vec![
                "entries must be objects".to_owned(),
            ]));
        };
        match parse_entry_input(object, "include") {
            Ok(entry) => out.push(entry),
            Err(details) => return Err(validation_response(details)),
        }
    }
    for entry in &out {
        shape_check(entry).map_err(ApiError::into_response)?;
        ref_check(state, company_id, entry)
            .await
            .map_err(ApiError::into_response)?;
    }
    Ok(out)
}

fn profile_key_valid(key: &str) -> bool {
    let trimmed = key.trim();
    !trimmed.is_empty()
        && trimmed.chars().count() <= 160
        && trimmed.chars().enumerate().all(|(index, c)| {
            c.is_ascii_alphanumeric()
                || matches!(c, '.' | '_' | ':' | '-') && (index > 0 || c.is_ascii_alphanumeric())
        })
        && trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric())
}

fn enum_field(
    object: &serde_json::Map<String, Value>,
    key: &str,
    allowed: &[&str],
    details: &mut Vec<String>,
) -> Option<String> {
    match object.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if allowed.contains(&text.as_str()) => Some(text.clone()),
        _ => {
            details.push(format!("{key} must be one of {}", allowed.join(", ")));
            None
        }
    }
}

// -- handlers: reads -----------------------------------------------------------

async fn list_profiles(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    read_gate(&actor)?;
    actor.require_company(cid)?;
    let profiles = state.store.list_tool_profiles(cid).await?;
    let (catalog, agents) = company_catalog_and_agents(&state, cid).await?;
    let mut out = Vec::with_capacity(profiles.len());
    for profile in &profiles {
        let details = load_details(&state, profile, &catalog, &agents).await?;
        out.push(details_json(profile, &details));
    }
    Ok(Json(json!({ "profiles": out })).into_response())
}

async fn list_profile_summaries(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    read_gate(&actor)?;
    actor.require_company(cid)?;
    let profiles = state.store.list_tool_profiles(cid).await?;
    let (catalog, agents) = company_catalog_and_agents(&state, cid).await?;
    let mut out = Vec::with_capacity(profiles.len());
    for profile in &profiles {
        let details = load_details(&state, profile, &catalog, &agents).await?;
        out.push(json!({
            "id": profile.id,
            "name": profile.name,
            "status": profile.status,
            "updatedAt": profile.updated_at,
            "newToolsPendingCount": details.pending_count,
            "summary": details.summary,
        }));
    }
    Ok(Json(json!({ "profiles": out })).into_response())
}

async fn connection_profile_configuration(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    read_gate(&actor)?;
    let connection_id = parse_resource_id(&raw_id)?;
    let connection = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(CONNECTION_NOT_FOUND))?;
    actor
        .require_company(connection.company_id)
        .map_err(|e| masked(e, CONNECTION_NOT_FOUND))?;
    let company_id = connection.company_id;
    let profiles = state.store.list_tool_profiles(company_id).await?;
    let mut out = Vec::new();
    for profile in &profiles {
        let app_key = format!("app:{connection_id}");
        let mut selected = profile.profile_key == app_key;
        if !selected && profile.status == "active" {
            let source = profile.metadata.get("source").and_then(Value::as_str);
            let meta_conn = profile.metadata.get("connectionId").and_then(Value::as_str);
            let meta_agent = profile.metadata.get("agentId").and_then(Value::as_str);
            if source == Some("connection_intent")
                && meta_conn == Some(connection_id.to_string().as_str())
                && let Some(agent_text) = meta_agent
            {
                let expected_key = format!("connection-intent:{connection_id}:{agent_text}");
                if profile.profile_key == expected_key {
                    let bindings = state.store.list_profile_bindings(profile.id).await?;
                    selected = bindings
                        .iter()
                        .any(|b| b.target_type == "agent" && b.target_id == agent_text);
                }
            }
        }
        if selected {
            let entries = state.store.list_profile_entries(profile.id).await?;
            let bindings = state.store.list_profile_bindings(profile.id).await?;
            let mut item = profile_json(profile);
            item["entries"] = Value::Array(entries.iter().map(entry_json).collect());
            item["bindings"] = Value::Array(bindings.iter().map(binding_json).collect());
            out.push(item);
        }
    }
    Ok(Json(json!({ "profiles": out })).into_response())
}

async fn pending_items(state: &AppState, profile: &ToolProfileRow) -> Result<Vec<Value>, ApiError> {
    let entries = state.store.list_profile_entries(profile.id).await?;
    let catalog = state
        .store
        .list_company_catalog_entries(profile.company_id)
        .await?;
    let pending = pending_catalog_entries(profile, &entries, &catalog);
    let applications = state
        .store
        .list_tool_applications(profile.company_id)
        .await?;
    let app_names: HashMap<Uuid, String> =
        applications.into_iter().map(|a| (a.id, a.name)).collect();
    let mut connection_names: HashMap<Uuid, String> = HashMap::new();
    let mut items = Vec::with_capacity(pending.len());
    for row in &pending {
        if !connection_names.contains_key(&row.connection_id)
            && let Some(conn) = state
                .store
                .get_tool_connection_by_id(row.connection_id)
                .await?
        {
            connection_names.insert(conn.id, conn.name.clone());
        }
        items.push(json!({
            "catalogEntryId": row.id,
            "applicationId": row.application_id,
            "applicationName": row.application_id.and_then(|id| app_names.get(&id).cloned()),
            "connectionId": row.connection_id,
            "connectionName": connection_names.get(&row.connection_id).cloned(),
            "toolName": row.tool_name,
            "title": row.title,
            "description": row.description,
            "capability": row.risk_level,
            "riskLevel": row.risk_level,
            "addedAt": row.first_seen_at,
            "firstSeenAt": row.first_seen_at,
        }));
    }
    Ok(items)
}

async fn list_new_tools(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    read_gate(&actor)?;
    let profile = load_profile(&state, &raw_id).await?;
    profile_company_gate(&actor, &profile)?;
    let items = pending_items(&state, &profile).await?;
    Ok(Json(json!({
        "profileId": profile.id,
        "reviewedAt": profile.new_tools_reviewed_at,
        "pendingCount": items.len(),
        "tools": items,
    }))
    .into_response())
}

// -- handlers: mutations ---------------------------------------------------------

fn entries_array(object: &serde_json::Map<String, Value>) -> Option<Vec<Value>> {
    match object.get("entries") {
        Some(Value::Array(items)) => Some(items.clone()),
        _ => None,
    }
}

async fn create_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let mut details = Vec::new();
    let profile_key = str_field(object, "profileKey")
        .map(str::trim)
        .filter(|key| profile_key_valid(key))
        .map(ToOwned::to_owned);
    if profile_key.is_none() {
        details.push("profileKey must match the profile key pattern".to_owned());
    }
    let name = match str_field(object, "name") {
        Some(text) if !text.trim().is_empty() && text.chars().count() <= 160 => {
            Some(text.to_owned())
        }
        _ => {
            details.push("name must be 1..160 characters".to_owned());
            None
        }
    };
    let description = match object.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        _ => {
            details.push("description must be at most 4000 characters".to_owned());
            None
        }
    };
    let status = enum_field(object, "status", &PROFILE_STATUSES, &mut details)
        .unwrap_or_else(|| "active".to_owned());
    let default_action = enum_field(object, "defaultAction", &DEFAULT_ACTIONS, &mut details)
        .unwrap_or_else(|| "deny".to_owned());
    let metadata = match object.get("metadata") {
        None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        _ => {
            details.push("metadata must be an object".to_owned());
            json!({})
        }
    };
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    let raw_entries = entries_array(object).unwrap_or_default();
    if raw_entries.len() > 250 {
        return Ok(validation_response(vec![
            "entries must contain at most 250 items".to_owned(),
        ]));
    }
    let entries = match validate_entries(&state, cid, &raw_entries).await {
        Ok(entries) => entries,
        Err(response) => return Ok(response),
    };
    let (profile_key, name) = (profile_key.expect("checked"), name.expect("checked"));
    let input = NewToolProfile {
        profile_key,
        name,
        description,
        status,
        default_action,
        metadata,
        entries,
    };
    let entry_count = input.entries.len();
    let created_name = input.name.clone();
    let created = match state.store.create_tool_profile(cid, &input).await {
        Ok(row) => row,
        Err(paperclip_db::StoreError::Conflict(message))
            if message == TOOL_PROFILE_NAME_CONFLICT =>
        {
            return Ok(conflict_name_response());
        }
        Err(error) => return Err(error.into()),
    };
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_profile.created",
        "tool_profile",
        created.id,
        json!({ "name": created_name, "entryCount": entry_count }),
    )
    .await?;
    let (catalog, agents) = company_catalog_and_agents(&state, cid).await?;
    let details = load_details(&state, &created, &catalog, &agents).await?;
    Ok((StatusCode::CREATED, Json(details_json(&created, &details))).into_response())
}

async fn patch_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let profile = load_profile(&state, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    const KNOWN: [&str; 7] = [
        "profileKey",
        "name",
        "description",
        "status",
        "defaultAction",
        "metadata",
        "entries",
    ];
    if !object.keys().any(|key| KNOWN.contains(&key.as_str())) {
        return Ok(validation_response(vec![
            "At least one tool profile field is required".to_owned(),
        ]));
    }
    let mut details = Vec::new();
    let profile_key = match str_field(object, "profileKey") {
        Some(text) if profile_key_valid(text) => Some(text.trim().to_owned()),
        None | Some(_) if matches!(object.get("profileKey"), None | Some(Value::Null)) => None,
        _ => {
            details.push("profileKey must match the profile key pattern".to_owned());
            None
        }
    };
    let name = match str_field(object, "name") {
        Some(text) if !text.trim().is_empty() && text.chars().count() <= 160 => {
            Some(text.to_owned())
        }
        None | Some(_) if matches!(object.get("name"), None | Some(Value::Null)) => None,
        _ => {
            details.push("name must be 1..160 characters".to_owned());
            None
        }
    };
    // ?? merge: explicit null keeps the stored value.
    let description = match object.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        _ => {
            details.push("description must be at most 4000 characters".to_owned());
            None
        }
    };
    let status = enum_field(object, "status", &PROFILE_STATUSES, &mut details);
    let default_action = enum_field(object, "defaultAction", &DEFAULT_ACTIONS, &mut details);
    let metadata = match object.get("metadata") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        _ => {
            details.push("metadata must be an object".to_owned());
            None
        }
    };
    if !details.is_empty() {
        return Ok(validation_response(details));
    }
    let entries = match entries_array(object) {
        Some(raw) => {
            if raw.len() > 250 {
                return Ok(validation_response(vec![
                    "entries must contain at most 250 items".to_owned(),
                ]));
            }
            match validate_entries(&state, profile.company_id, &raw).await {
                Ok(entries) => Some(entries),
                Err(response) => return Ok(response),
            }
        }
        None => None,
    };
    let patch = ToolProfilePatch {
        profile_key,
        name,
        description,
        status,
        default_action,
        metadata,
        entries,
    };
    let updated = match state.store.update_tool_profile(profile.id, &patch).await {
        Ok(row) => row,
        Err(paperclip_db::StoreError::Conflict(message))
            if message == TOOL_PROFILE_NAME_CONFLICT =>
        {
            return Ok(conflict_name_response());
        }
        Err(error) => return Err(error.into()),
    };
    let (catalog, agents) = company_catalog_and_agents(&state, profile.company_id).await?;
    let details = load_details(&state, &updated, &catalog, &agents).await?;
    log_profile_activity(
        &state,
        &actor,
        profile.company_id,
        "tool_profile.updated",
        "tool_profile",
        updated.id,
        json!({
            "status": updated.status,
            "entryCount": details.entries.len(),
        }),
    )
    .await?;
    Ok(Json(details_json(&updated, &details)).into_response())
}

async fn duplicate_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let profile = load_profile(&state, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let name = match str_field(object, "name") {
        Some(text) if !text.trim().is_empty() && text.chars().count() <= 160 => text.to_owned(),
        _ => {
            return Ok(validation_response(vec![
                "name must be 1..160 characters".to_owned(),
            ]));
        }
    };
    let include_assignments = matches!(object.get("includeAssignments"), Some(Value::Bool(true)));
    let duplicated = match state
        .store
        .duplicate_tool_profile(profile.id, &name, include_assignments)
        .await
    {
        Ok(row) => row,
        Err(paperclip_db::StoreError::Conflict(message))
            if message == TOOL_PROFILE_NAME_CONFLICT =>
        {
            return Ok(conflict_name_response());
        }
        Err(error) => return Err(error.into()),
    };
    let (catalog, agents) = company_catalog_and_agents(&state, profile.company_id).await?;
    let details = load_details(&state, &duplicated, &catalog, &agents).await?;
    log_profile_activity(
        &state,
        &actor,
        profile.company_id,
        "tool_profile.duplicated",
        "tool_profile",
        duplicated.id,
        json!({
            "sourceProfileId": profile.id,
            "name": duplicated.name,
            "entryCount": details.entries.len(),
            "assignmentCount": details.bindings.len(),
        }),
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(details_json(&duplicated, &details)),
    )
        .into_response())
}

async fn delete_profile(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let profile = load_profile(&state, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let empty = serde_json::Map::new();
    let object = body
        .as_ref()
        .and_then(|Json(value)| value.as_object())
        .unwrap_or(&empty);
    let force = matches!(object.get("force"), Some(Value::Bool(true)));
    let reassign_to = uuid_field(object, "reassignToProfileId").unwrap_or(None);
    let (catalog, agents) = company_catalog_and_agents(&state, profile.company_id).await?;
    let before = load_details(&state, &profile, &catalog, &agents).await?;
    let summary_before = before.summary.clone();
    match state
        .store
        .delete_tool_profile(profile.id, force, reassign_to)
        .await?
    {
        DeleteToolProfileOutcome::Deleted {
            profile: deleted,
            reassigned_to,
            reassigned_binding_count,
        } => {
            let payload = json!({
                "profile": profile_json(&deleted),
                "summary": summary_before,
                "reassignedToProfileId": reassigned_to,
                "reassignedBindingCount": reassigned_binding_count,
            });
            log_profile_activity(
                &state,
                &actor,
                profile.company_id,
                "tool_profile.deleted",
                "tool_profile",
                deleted.id,
                json!({
                    "name": deleted.name,
                    "summary": summary_before,
                    "reassignedToProfileId": reassigned_to,
                    "reassignedBindingCount": reassigned_binding_count,
                }),
            )
            .await?;
            Ok(Json(payload).into_response())
        }
        DeleteToolProfileOutcome::ForceAndReassign => Err(ApiError::bad_request(
            "Use either force or reassignToProfileId when deleting a tool profile, not both",
        )),
        DeleteToolProfileOutcome::CompanyDefault => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "Cannot delete the company default tool profile. Reassign the default profile or pass force=true to delete it.",
                "summary": summary_before,
            })),
        )
            .into_response()),
        DeleteToolProfileOutcome::SelfReassign => Err(ApiError::bad_request(
            "reassignToProfileId must reference a different tool profile",
        )),
        DeleteToolProfileOutcome::InactiveReassign => Err(ApiError::validation(
            "Tool profile assignments can only be reassigned to an active profile",
        )),
        DeleteToolProfileOutcome::TargetNotFound | DeleteToolProfileOutcome::NotFound => {
            Err(ApiError::not_found(PROFILE_NOT_FOUND))
        }
    }
}

async fn review_new_tools(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let profile = load_profile(&state, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let Some(Value::Array(raw_decisions)) = object.get("decisions") else {
        return Ok(validation_response(vec![
            "decisions is required".to_owned(),
        ]));
    };
    if raw_decisions.is_empty() || raw_decisions.len() > 250 {
        return Ok(validation_response(vec![
            "decisions must contain between 1 and 250 entries".to_owned(),
        ]));
    }
    let mut decisions: Vec<(Uuid, bool)> = Vec::with_capacity(raw_decisions.len());
    for item in raw_decisions {
        let Some(item_obj) = item.as_object() else {
            return Ok(validation_response(vec![
                "decisions entries must be objects".to_owned(),
            ]));
        };
        let id = uuid_field(item_obj, "catalogEntryId").flatten();
        let decision = str_field(item_obj, "decision");
        match (id, decision) {
            (Some(id), Some("allow")) => decisions.push((id, true)),
            (Some(id), Some("keep_blocked")) => decisions.push((id, false)),
            _ => {
                return Ok(validation_response(vec![
                    "each decision needs catalogEntryId and decision allow|keep_blocked".to_owned(),
                ]));
            }
        }
    }
    let reviewed_by = board_actor_id(&actor);
    let outcome = state
        .store
        .apply_profile_new_tools_review(profile.id, &decisions, Some(&reviewed_by), None)
        .await?;
    match outcome {
        ReviewNewToolsOutcome::NoPending => Err(ApiError::bad_request(
            "No new tools are pending review for this profile",
        )),
        ReviewNewToolsOutcome::DuplicateDecisions => Err(ApiError::bad_request(
            "New-tools review decisions must not contain duplicate catalogEntryId values",
        )),
        ReviewNewToolsOutcome::CoverageMismatch => Err(ApiError::bad_request(
            "New-tools review decisions must cover every currently pending tool exactly once",
        )),
        ReviewNewToolsOutcome::Reviewed {
            allowed,
            kept_blocked,
            entries_created,
            reviewed_at,
        } => {
            let (catalog, agents) = company_catalog_and_agents(&state, profile.company_id).await?;
            let fresh = state
                .store
                .find_tool_profile(profile.id)
                .await?
                .ok_or_else(|| ApiError::not_found(PROFILE_NOT_FOUND))?;
            let details = load_details(&state, &fresh, &catalog, &agents).await?;
            log_profile_activity(
                &state,
                &actor,
                profile.company_id,
                "tool_profile.new_tools_reviewed",
                "tool_profile",
                profile.id,
                json!({
                    "allowedCount": allowed.len(),
                    "keptBlockedCount": kept_blocked.len(),
                    "reviewedCatalogEntryIds": decisions.iter().map(|(id, _)| id.to_string()).collect::<Vec<_>>(),
                }),
            )
            .await?;
            Ok(Json(json!({
                "profile": details_json(&fresh, &details),
                "reviewedAt": reviewed_at,
                "allowedCount": allowed.len(),
                "keptBlockedCount": kept_blocked.len(),
                "entriesCreated": entries_created,
                "reviewedCatalogEntryIds": decisions.iter().map(|(id, _)| id.to_string()).collect::<Vec<_>>(),
            }))
            .into_response())
        }
    }
}

async fn create_entry(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let profile = load_profile(&state, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    let entry = match parse_entry_input(object, "include") {
        Ok(entry) => entry,
        Err(details) => return Ok(validation_response(details)),
    };
    shape_check(&entry)?;
    ref_check(&state, profile.company_id, &entry).await?;
    let created = state.store.add_profile_entry(profile.id, &entry).await?;
    log_profile_activity(
        &state,
        &actor,
        profile.company_id,
        "tool_profile_entry.created",
        "tool_profile_entry",
        created.id,
        json!({
            "profileId": profile.id,
            "selectorType": created.selector_type,
            "effect": created.effect,
        }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(entry_json(&created))).into_response())
}

async fn load_entry_with_profile(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
) -> Result<(ToolProfileEntryRow, ToolProfileRow), ApiError> {
    let entry_id = parse_resource_id(raw_id)?;
    let entry = state
        .store
        .find_profile_entry(entry_id)
        .await?
        .ok_or_else(|| ApiError::not_found(ENTRY_NOT_FOUND))?;
    let profile = load_profile(state, &entry.profile_id.to_string()).await?;
    actor
        .require_company(profile.company_id)
        .map_err(|e| masked(e, ENTRY_NOT_FOUND))?;
    Ok((entry, profile))
}

async fn patch_entry(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let (existing, profile) = load_entry_with_profile(&state, &actor, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let Some(object) = body.as_object() else {
        return Ok(validation_response(vec![
            "body must be an object".to_owned(),
        ]));
    };
    // ?? merge against the stored row, then shape/ref checks on
    // the merged row (TS parity: type switch without the new
    // selector id shape-400s).
    let merged = NewToolProfileEntry {
        selector_type: str_field(object, "selectorType")
            .filter(|text| SELECTOR_TYPES.contains(text))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| existing.selector_type.clone()),
        effect: str_field(object, "effect")
            .filter(|text| EFFECTS.contains(text))
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| existing.effect.clone()),
        application_id: uuid_field(object, "applicationId")
            .unwrap_or(None)
            .or(existing.application_id),
        connection_id: uuid_field(object, "connectionId")
            .unwrap_or(None)
            .or(existing.connection_id),
        catalog_entry_id: uuid_field(object, "catalogEntryId")
            .unwrap_or(None)
            .or(existing.catalog_entry_id),
        tool_name: str_field(object, "toolName")
            .map(ToOwned::to_owned)
            .or_else(|| existing.tool_name.clone()),
        risk_level: str_field(object, "riskLevel")
            .filter(|text| RISK_LEVELS.contains(text))
            .map(ToOwned::to_owned)
            .or_else(|| existing.risk_level.clone()),
        conditions: match object.get("conditions") {
            Some(value @ Value::Object(_)) => Some(value.clone()),
            _ => existing
                .conditions
                .as_deref()
                .and_then(|text| serde_json::from_str::<Value>(text).ok()),
        },
    };
    shape_check(&merged)?;
    ref_check(&state, profile.company_id, &merged).await?;
    let updated = state
        .store
        .update_profile_entry(existing.id, &merged)
        .await?;
    log_profile_activity(
        &state,
        &actor,
        profile.company_id,
        "tool_profile_entry.updated",
        "tool_profile_entry",
        updated.id,
        json!({
            "profileId": profile.id,
            "selectorType": updated.selector_type,
            "effect": updated.effect,
        }),
    )
    .await?;
    Ok(Json(entry_json(&updated)).into_response())
}

async fn delete_entry(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let (existing, profile) = load_entry_with_profile(&state, &actor, &raw_id).await?;
    mutation_gate(&state, &actor, profile.company_id, PROFILE_NOT_FOUND).await?;
    let deleted = state
        .store
        .delete_profile_entry(existing.id)
        .await?
        .ok_or_else(|| ApiError::not_found(ENTRY_NOT_FOUND))?;
    log_profile_activity(
        &state,
        &actor,
        profile.company_id,
        "tool_profile_entry.deleted",
        "tool_profile_entry",
        deleted.id,
        json!({ "profileId": profile.id }),
    )
    .await?;
    Ok(Json(entry_json(&deleted)).into_response())
}

// -- W3-18 effective-access resolver (pure core, TS port) -------------------
//
// Port of `effectiveToolProfileBindings` +
// `narrowestScopeBindings` (tool-profile-binding-precedence.ts),
// `resolveCatalogAccess` + boundary catalog filter
// (profiles/resolution.ts, connection-access-boundary.ts).
// Conditions on entries are IGNORED here (W3-19 decide owns
// them, plan Q11). Inputs are pre-fetched rows; the handler
// owns store reads.

fn binding_tier_rank(target_type: &str) -> i64 {
    match target_type {
        "gateway" => 0,
        "issue" => 1,
        "routine" => 2,
        "agent" => 3,
        "project" => 4,
        "company" => 5,
        _ => 99,
    }
}

fn profile_metadata_str(profile: &ToolProfileRow, key: &str) -> Option<String> {
    profile
        .metadata
        .as_object()
        .and_then(|meta| meta.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// TS `isConnectionAccessProfile` verbatim (precedence.ts:64).
fn is_connection_access_profile(profile: &ToolProfileRow, connection_id: Option<&str>) -> bool {
    let Some(meta) = profile.metadata.as_object() else {
        return false;
    };
    let meta_str = |key: &str| meta.get(key).and_then(Value::as_str);
    if meta_str("source") == Some("connection_intent") {
        if let (Some(conn), Some(agent)) = (meta_str("connectionId"), meta_str("agentId")) {
            return profile.profile_key == format!("connection-intent:{conn}:{agent}")
                && connection_id.is_none_or(|want| want == conn);
        }
        return false;
    }
    let source = meta_str("source");
    if !matches!(
        source,
        Some("app_gallery_finish") | Some("tool_connection_install")
    ) {
        return false;
    }
    let Some(conn) = meta_str("connectionId") else {
        return false;
    };
    if profile.profile_key != format!("app:{conn}") {
        return false;
    }
    connection_id.is_none_or(|want| want == conn)
}

fn narrowest_scope_bindings(bindings: &[ToolProfileBindingRow]) -> Vec<ToolProfileBindingRow> {
    if bindings.is_empty() {
        return Vec::new();
    }
    let winning = bindings
        .iter()
        .map(|b| binding_tier_rank(&b.target_type))
        .min()
        .unwrap_or(99);
    let mut out: Vec<ToolProfileBindingRow> = bindings
        .iter()
        .filter(|b| binding_tier_rank(&b.target_type) == winning)
        .cloned()
        .collect();
    out.sort_by(|a, b| {
        a.priority
            .cmp(&b.priority)
            .then_with(|| a.created_at.cmp(&b.created_at))
            .then_with(|| a.profile_id.to_string().cmp(&b.profile_id.to_string()))
    });
    out
}

/// TS `effectiveToolProfileBindings` (precedence.ts:83-113):
/// intent-profile bindings leave the narrowest-scope pool;
/// app/intent profile bindings append; dedupe by triple.
fn effective_profile_bindings(
    bindings: &[ToolProfileBindingRow],
    candidate_profiles: &[ToolProfileRow],
) -> Vec<ToolProfileBindingRow> {
    let by_id: std::collections::HashMap<Uuid, &ToolProfileRow> = candidate_profiles
        .iter()
        .map(|profile| (profile.id, profile))
        .collect();
    let access_ids: std::collections::HashSet<Uuid> = candidate_profiles
        .iter()
        .filter(|profile| {
            profile_metadata_str(profile, "source").as_deref() == Some("connection_intent")
        })
        .map(|profile| profile.id)
        .collect();
    let app_ids: std::collections::HashSet<Uuid> = candidate_profiles
        .iter()
        .filter(|profile| is_connection_access_profile(profile, None))
        .map(|profile| profile.id)
        .collect();
    let pooled: Vec<ToolProfileBindingRow> = bindings
        .iter()
        .filter(|binding| !access_ids.contains(&binding.profile_id))
        .cloned()
        .collect();
    let mut selected = narrowest_scope_bindings(&pooled);
    selected.extend(
        bindings
            .iter()
            .filter(|binding| {
                app_ids.contains(&binding.profile_id) && by_id.contains_key(&binding.profile_id)
            })
            .cloned(),
    );
    let mut seen: std::collections::HashSet<(String, String, Uuid)> =
        std::collections::HashSet::new();
    selected.retain(|binding| {
        seen.insert((
            binding.target_type.clone(),
            binding.target_id.clone(),
            binding.profile_id,
        ))
    });
    selected
}

fn profile_ids_in_binding_order(bindings: &[ToolProfileBindingRow]) -> Vec<Uuid> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for binding in bindings {
        if seen.insert(binding.profile_id) {
            out.push(binding.profile_id);
        }
    }
    out
}

/// TS `hasAgentAccessConfiguredMarker` (boundary.ts:28).
fn has_access_marker(connection: &ToolConnectionRow) -> bool {
    let config: Value = serde_json::from_str(&connection.config).unwrap_or(Value::Null);
    let Some(map) = config.as_object() else {
        return false;
    };
    map.get("agentAccessConfigured").and_then(Value::as_bool) == Some(true)
        || map.get("mcpAgentAccessConfigured").and_then(Value::as_bool) == Some(true)
}

/// TS `connectionRequiresInstall` (boundary.ts:37-48).
fn connection_requires_install(
    transport: Option<&str>,
    has_any_installs: bool,
    marker: bool,
    has_unbound_managed: bool,
) -> bool {
    transport == Some("plugin") || has_any_installs || marker || has_unbound_managed
}

struct EffectiveInputs {
    agent_id: Uuid,
    /// Effective bindings (post effective_profile_bindings).
    bindings: Vec<ToolProfileBindingRow>,
    /// Active profiles in binding order.
    active_profiles: Vec<ToolProfileRow>,
    /// All entries of active profiles, (created_at, id) order.
    entries: Vec<ToolProfileEntryRow>,
    /// Active company catalog, tool_name order.
    catalog: Vec<ToolCatalogEntryRow>,
    agent_ids: Vec<Uuid>,
    /// Agent-scope install rows (company + agent targets).
    agent_installs: Vec<ToolConnectionInstallRow>,
    /// All installs per connection id (any target), for boundary.
    installs_by_connection: std::collections::HashMap<Uuid, Vec<ToolConnectionInstallRow>>,
    connections_by_id: std::collections::HashMap<Uuid, ToolConnectionRow>,
    managed_profiles: Vec<ToolProfileRow>,
    bound_profile_ids: std::collections::HashSet<Uuid>,
}

/// TS `resolveInstalledConnectionsForAgent` projection:
/// installed connections (name order) with installs attached.
fn installed_connections_json(inputs: &EffectiveInputs) -> Vec<Value> {
    let mut conn_ids: Vec<Uuid> = inputs
        .agent_installs
        .iter()
        .map(|row| row.connection_id)
        .collect();
    conn_ids.sort();
    conn_ids.dedup();
    let mut rows: Vec<&ToolConnectionRow> = conn_ids
        .iter()
        .filter_map(|id| inputs.connections_by_id.get(id))
        .collect();
    rows.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    rows.iter()
        .map(|conn| {
            let mut installs: Vec<&ToolConnectionInstallRow> = inputs
                .agent_installs
                .iter()
                .filter(|row| row.connection_id == conn.id)
                .collect();
            installs.sort_by(|a, b| {
                a.target_type
                    .cmp(&b.target_type)
                    .then_with(|| a.target_id.cmp(&b.target_id))
                    .then_with(|| a.id.cmp(&b.id))
            });
            let mut body = crate::routes_tool_connections::connection_json(conn);
            body["installs"] = Value::Array(installs.iter().map(|row| install_json(row)).collect());
            body
        })
        .collect()
}

fn install_json(row: &paperclip_db::ToolConnectionInstallRow) -> Value {
    json!({
        "id": row.id,
        "companyId": row.company_id,
        "connectionId": row.connection_id,
        "targetType": row.target_type,
        "targetId": row.target_id,
        "createdByAgentId": row.created_by_agent_id,
        "createdByUserId": row.created_by_user_id,
        "createdAt": row.created_at,
    })
}

/// Pure resolver core (plan step 3): precedence + boundary
/// catalog filter + per-profile exclude-first union.
/// Shared boundary+access computation (W3-27 reuse):
/// eligible catalog rows (install-boundary filtered),
/// allowed catalog ids, allowed tool names.
fn compute_access(
    inputs: &EffectiveInputs,
) -> (
    Vec<ToolCatalogEntryRow>,
    std::collections::HashSet<Uuid>,
    std::collections::BTreeSet<String>,
) {
    let installed_conn_ids: std::collections::HashSet<Uuid> = inputs
        .agent_installs
        .iter()
        .map(|row| row.connection_id)
        .collect();
    // Boundary: blocked = uninstalled connections requiring install.
    let mut blocked: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    let mut seen_conn: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    for entry in &inputs.catalog {
        if installed_conn_ids.contains(&entry.connection_id)
            || !seen_conn.insert(entry.connection_id)
        {
            continue;
        }
        let conn_id = entry.connection_id;
        let conn_str = conn_id.to_string();
        let has_any = inputs
            .installs_by_connection
            .get(&conn_id)
            .is_some_and(|rows| !rows.is_empty());
        let managed: Vec<&ToolProfileRow> = inputs
            .managed_profiles
            .iter()
            .filter(|profile| is_connection_access_profile(profile, Some(&conn_str)))
            .collect();
        let has_unbound = managed
            .iter()
            .any(|profile| !inputs.bound_profile_ids.contains(&profile.id));
        let (transport, marker) = match inputs.connections_by_id.get(&conn_id) {
            Some(conn) => (Some(conn.transport.as_str()), has_access_marker(conn)),
            None => (None, false),
        };
        let installed_for_agent = inputs
            .agent_installs
            .iter()
            .any(|row| row.connection_id == conn_id);
        if connection_requires_install(transport, has_any, marker, has_unbound)
            && !installed_for_agent
        {
            blocked.insert(conn_id);
        }
    }
    let eligible: Vec<&ToolCatalogEntryRow> = inputs
        .catalog
        .iter()
        .filter(|entry| !blocked.contains(&entry.connection_id))
        .collect();

    // Per-profile exclude-first union (resolveCatalogAccess).
    let mut allowed_ids: std::collections::HashSet<Uuid> = std::collections::HashSet::new();
    let mut allowed_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let entries_by_profile: std::collections::HashMap<Uuid, Vec<&ToolProfileEntryRow>> = inputs
        .entries
        .iter()
        .fold(std::collections::HashMap::new(), |mut map, entry| {
            map.entry(entry.profile_id).or_default().push(entry);
            map
        });
    for profile in &inputs.active_profiles {
        let profile_entries = entries_by_profile
            .get(&profile.id)
            .cloned()
            .unwrap_or_default();
        let includes: Vec<&&ToolProfileEntryRow> = profile_entries
            .iter()
            .filter(|entry| entry.effect == "include")
            .collect();
        let excludes: Vec<&&ToolProfileEntryRow> = profile_entries
            .iter()
            .filter(|entry| entry.effect == "exclude")
            .collect();
        for candidate in &eligible {
            if excludes
                .iter()
                .any(|entry| entry_matches_catalog(entry, candidate))
            {
                continue;
            }
            if profile.default_action == "allow"
                || includes
                    .iter()
                    .any(|entry| entry_matches_catalog(entry, candidate))
            {
                allowed_ids.insert(candidate.id);
                allowed_names.insert(candidate.tool_name.clone());
            }
        }
        for entry in includes
            .iter()
            .filter(|entry| entry.selector_type == "tool_name")
        {
            let Some(name) = &entry.tool_name else {
                continue;
            };
            let excluded = excludes.iter().any(|item| {
                item.selector_type == "tool_name"
                    && item.tool_name.as_deref() == Some(name.as_str())
            });
            if !excluded {
                allowed_names.insert(name.clone());
            }
        }
    }

    let eligible_rows: Vec<ToolCatalogEntryRow> =
        eligible.iter().map(|entry| (*entry).clone()).collect();
    (eligible_rows, allowed_ids, allowed_names)
}

fn resolve_effective(inputs: &EffectiveInputs) -> Value {
    let (eligible_rows, allowed_ids, allowed_names) = compute_access(inputs);
    let eligible: Vec<&ToolCatalogEntryRow> = eligible_rows.iter().collect();
    let entries_by_profile: std::collections::HashMap<Uuid, Vec<&ToolProfileEntryRow>> = inputs
        .entries
        .iter()
        .fold(std::collections::HashMap::new(), |mut map, entry| {
            map.entry(entry.profile_id).or_default().push(entry);
            map
        });
    let profiles_json: Vec<Value> = inputs
        .active_profiles
        .iter()
        .map(|profile| {
            let profile_entries: Vec<ToolProfileEntryRow> = entries_by_profile
                .get(&profile.id)
                .map(|rows| rows.iter().map(|row| (*row).clone()).collect())
                .unwrap_or_default();
            let profile_bindings: Vec<ToolProfileBindingRow> = inputs
                .bindings
                .iter()
                .filter(|binding| binding.profile_id == profile.id)
                .cloned()
                .collect();
            let summary = summarize_profile(
                profile,
                &profile_entries,
                &profile_bindings,
                &eligible_rows,
                &inputs.agent_ids,
            );
            let pending_count =
                pending_catalog_entries(profile, &profile_entries, &eligible_rows).len();
            details_json(
                profile,
                &ProfileDetails {
                    entries: profile_entries,
                    bindings: profile_bindings,
                    summary,
                    pending_count,
                },
            )
        })
        .collect();
    let allowed_tools: Vec<Value> = eligible
        .iter()
        .filter(|entry| allowed_ids.contains(&entry.id))
        .map(|entry| crate::routes_tool_catalog::catalog_json(entry))
        .collect();
    json!({
        "agentId": inputs.agent_id,
        "profiles": profiles_json,
        "entries": inputs.entries.iter().map(entry_json).collect::<Vec<_>>(),
        "bindings": inputs.bindings.iter().map(binding_json).collect::<Vec<_>>(),
        "allowedTools": allowed_tools,
        "allowedToolNames": allowed_names.into_iter().collect::<Vec<_>>(),
        "installedConnections": installed_connections_json(inputs),
    })
}

/// W3-27 reuse: TS `getConnectionAssignmentsForAgent` core.
/// Returns (installed connection ids, allowed connection ids,
/// allowed catalog ids, eligible catalog rows) for the given
/// candidate connections.
pub(crate) async fn connection_assignments_for_agent(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    connection_ids: &[Uuid],
) -> Result<
    (
        HashSet<Uuid>,
        HashSet<Uuid>,
        HashSet<Uuid>,
        Vec<ToolCatalogEntryRow>,
    ),
    ApiError,
> {
    let agent_installs = state
        .store
        .list_installs_for_agent_scope(company_id, agent_id)
        .await?;
    let installed_ids: HashSet<Uuid> = agent_installs.iter().map(|row| row.connection_id).collect();
    if connection_ids.is_empty() {
        return Ok((installed_ids, HashSet::new(), HashSet::new(), Vec::new()));
    }
    let scope_bindings = state
        .store
        .list_bindings_for_agent_scope(company_id, agent_id)
        .await?;
    let company_profiles = state.store.list_tool_profiles(company_id).await?;
    let profiles_by_id: HashMap<Uuid, ToolProfileRow> = company_profiles
        .iter()
        .map(|profile| (profile.id, profile.clone()))
        .collect();
    let candidate_profiles: Vec<ToolProfileRow> = profile_ids_in_binding_order(&scope_bindings)
        .iter()
        .filter_map(|id| profiles_by_id.get(id).cloned())
        .collect();
    let bindings = effective_profile_bindings(&scope_bindings, &candidate_profiles);
    let active_profiles: Vec<ToolProfileRow> = profile_ids_in_binding_order(&bindings)
        .iter()
        .filter_map(|id| profiles_by_id.get(id))
        .filter(|profile| profile.status == "active")
        .cloned()
        .collect();
    if active_profiles.is_empty() {
        return Ok((installed_ids, HashSet::new(), HashSet::new(), Vec::new()));
    }
    let mut entries: Vec<ToolProfileEntryRow> = Vec::new();
    for profile in &active_profiles {
        entries.extend(state.store.list_profile_entries(profile.id).await?);
    }
    entries.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut catalog: Vec<ToolCatalogEntryRow> = Vec::new();
    for conn_id in connection_ids {
        catalog.extend(
            state
                .store
                .list_tool_catalog_entries(company_id, *conn_id)
                .await?,
        );
    }
    catalog.retain(|entry| entry.status == "active");
    let connections_by_id: HashMap<Uuid, ToolConnectionRow> = state
        .store
        .list_tool_connections(company_id)
        .await?
        .into_iter()
        .map(|conn| (conn.id, conn))
        .collect();
    let mut installs_by_connection: HashMap<Uuid, Vec<ToolConnectionInstallRow>> = HashMap::new();
    let mut catalog_conn_ids: Vec<Uuid> = Vec::new();
    for entry in &catalog {
        if !catalog_conn_ids.contains(&entry.connection_id) {
            catalog_conn_ids.push(entry.connection_id);
        }
    }
    for conn_id in &catalog_conn_ids {
        let rows = state
            .store
            .list_connection_installs(company_id, *conn_id)
            .await?;
        installs_by_connection.insert(*conn_id, rows);
    }
    let managed_profiles = state
        .store
        .list_active_managed_profiles(company_id, &catalog_conn_ids)
        .await?;
    let managed_ids: Vec<Uuid> = managed_profiles.iter().map(|p| p.id).collect();
    let bound_profile_ids = state
        .store
        .profile_ids_with_bindings(company_id, &managed_ids)
        .await?;
    let inputs = EffectiveInputs {
        agent_id,
        bindings,
        active_profiles,
        entries,
        catalog,
        agent_ids: Vec::new(),
        agent_installs,
        installs_by_connection,
        connections_by_id,
        managed_profiles,
        bound_profile_ids,
    };
    let (eligible_rows, allowed_ids, _allowed_names) = compute_access(&inputs);
    let allowed_connections: HashSet<Uuid> = eligible_rows
        .iter()
        .filter(|entry| allowed_ids.contains(&entry.id))
        .map(|entry| entry.connection_id)
        .collect();
    Ok((
        installed_ids,
        allowed_connections,
        allowed_ids,
        eligible_rows,
    ))
}

// -- W3-18 routes: bind/unbind, effective access, installs -----------------

const BINDING_TARGET_TYPE_422: &str =
    "targetType must be one of: company, agent, project, routine, issue, gateway";
const BINDING_TARGET_ID_422: &str = "targetId is required and must be 1..200 characters";
const BINDING_PRIORITY_422: &str = "priority must be an integer between 0 and 10000";
const BINDING_METADATA_422: &str = "metadata must be an object";
const INSTALL_TARGET_TYPE_422: &str = "Invalid option: expected one of \"company\"|\"agent\"";
const CONNECTION_NOT_FOUND: &str = "Tool connection not found";

fn binding_target_type(body: &Value) -> Result<String, ApiError> {
    match body.get("targetType").and_then(Value::as_str) {
        Some(text)
            if matches!(
                text,
                "company" | "agent" | "project" | "routine" | "issue" | "gateway"
            ) =>
        {
            Ok(text.to_owned())
        }
        _ => Err(ApiError::validation(BINDING_TARGET_TYPE_422)),
    }
}

fn binding_target_id(body: &Value) -> Result<String, ApiError> {
    match body.get("targetId").and_then(Value::as_str) {
        Some(text) => {
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if (1..=200).contains(&len) {
                Ok(trimmed.to_owned())
            } else {
                Err(ApiError::validation(BINDING_TARGET_ID_422))
            }
        }
        _ => Err(ApiError::validation(BINDING_TARGET_ID_422)),
    }
}

/// TS target existence (`assertBindingTargetExists`, service.ts:324-400).
/// Gateway: table deferred to W3-21 (U4) — row written unchecked.
async fn assert_binding_target_exists(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    target_type: &str,
    target_id: &str,
) -> Result<(), ApiError> {
    let unprocessable = |msg: &str| ApiError::validation(msg.to_owned());
    match target_type {
        "company" => {
            if target_id != company_id.to_string() {
                return Err(unprocessable(
                    "Tool profile binding company target must match the profile company",
                ));
            }
            Ok(())
        }
        "agent" | "project" | "routine" | "issue" => {
            let label = match target_type {
                "agent" => "agent",
                "project" => "project",
                "routine" => "routine",
                _ => "issue",
            };
            let Some(target_uuid) = Uuid::parse_str(target_id).ok() else {
                return Err(unprocessable(&format!(
                    "Tool profile binding {label} target was not found"
                )));
            };
            let scope = crate::services::authorization::require_read_scope(actor)?;
            let found = match target_type {
                "agent" => state
                    .store
                    .get_agent(target_uuid)
                    .await
                    .ok()
                    .is_some_and(|agent| agent.company_id == company_id),
                "project" => {
                    state
                        .store
                        .get_project(target_uuid)
                        .await
                        .ok()
                        .is_some_and(|project| project.company_id == company_id)
                        && state
                            .store
                            .project_readable(company_id, &scope, target_uuid)
                            .await?
                }
                "routine" => state
                    .store
                    .get_routine(target_uuid)
                    .await
                    .ok()
                    .is_some_and(|row| {
                        row.get("companyId").and_then(Value::as_str)
                            == Some(company_id.to_string().as_str())
                    }),
                _ => {
                    state
                        .store
                        .get_issue(target_uuid)
                        .await
                        .ok()
                        .is_some_and(|issue| issue.company_id == company_id)
                        && !state
                            .store
                            .readable_issue_ids(company_id, &scope, &BTreeSet::from([target_uuid]))
                            .await?
                            .is_empty()
                }
            };
            if found {
                Ok(())
            } else {
                Err(unprocessable(&format!(
                    "Tool profile binding {label} target was not found"
                )))
            }
        }
        // gateway (U4): W3-21 owns the gateways table + check.
        _ => Ok(()),
    }
}

/// POST /companies/:companyId/tools/profiles/:profileId/bind
/// (Q3/Q4/Q5 order: gate -> body 422s -> parse -> load ->
/// target existence -> insert; dup -> coded 409).
async fn bind_profile_route(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, profile_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_id = path_uuid(&cid_raw)?;
    mutation_gate(&state, &actor, company_id, "resource not found").await?;
    let target_type = binding_target_type(&body)?;
    let target_id = binding_target_id(&body)?;
    let priority = match body.get("priority") {
        None | Some(Value::Null) => 100i64,
        Some(value) => match value.as_f64() {
            Some(n) if n.fract() == 0.0 && (0.0..=10000.0).contains(&n) => n as i64,
            _ => return Err(ApiError::validation(BINDING_PRIORITY_422)),
        },
    };
    let metadata = match body.get("metadata") {
        None | Some(Value::Null) => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => return Err(ApiError::validation(BINDING_METADATA_422)),
    };
    let profile = load_profile(&state, &profile_raw).await?;
    if profile.company_id != company_id {
        return Err(ApiError::not_found(PROFILE_NOT_FOUND));
    }
    assert_binding_target_exists(&state, &actor, company_id, &target_type, &target_id).await?;
    let created_by_user = board_actor_id(&actor);
    match state
        .store
        .create_profile_binding(
            company_id,
            profile.id,
            &target_type,
            &target_id,
            priority,
            &metadata,
            None,
            Some(&created_by_user),
        )
        .await
    {
        Ok(binding) => {
            log_profile_activity(
                &state,
                &actor,
                company_id,
                "tool_profile_binding.created",
                "tool_profile_binding",
                binding.id,
                json!({
                    "profileId": binding.profile_id,
                    "targetType": binding.target_type,
                    "targetId": binding.target_id,
                }),
            )
            .await?;
            Ok((StatusCode::CREATED, Json(binding_json(&binding))).into_response())
        }
        Err(paperclip_db::StoreError::Conflict(_)) => Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": TOOL_PROFILE_NAME_CONFLICT,
                "code": "tool_access_name_conflict",
            })),
        )
            .into_response()),
        Err(err) => Err(ApiError::from(err)),
    }
}

/// POST /companies/:companyId/tools/profiles/:profileId/unbind
/// (Q3/Q5: gate -> target 422s -> parse -> load -> delete;
/// `{unbound: 0}` is success).
async fn unbind_profile_route(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, profile_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_id = path_uuid(&cid_raw)?;
    mutation_gate(&state, &actor, company_id, "resource not found").await?;
    let target_type = binding_target_type(&body)?;
    let target_id = binding_target_id(&body)?;
    let profile = load_profile(&state, &profile_raw).await?;
    if profile.company_id != company_id {
        return Err(ApiError::not_found(PROFILE_NOT_FOUND));
    }
    let unbound = state
        .store
        .delete_profile_bindings(company_id, profile.id, &target_type, &target_id)
        .await?;
    log_profile_activity(
        &state,
        &actor,
        company_id,
        "tool_profile_binding.deleted",
        "tool_profile",
        profile.id,
        json!({
            "targetType": target_type,
            "targetId": target_id,
            "unbound": unbound,
        }),
    )
    .await?;
    Ok(Json(json!({ "unbound": unbound })).into_response())
}

/// GET /companies/:companyId/tools/profiles/effective/agents/:agentId
/// (Q8-Q12; TS getEffectiveProfilesForAgent + route gates).
/// Agent self-read is denied by the bounded board guard
/// (Q2 recorded divergence from TS assertBoardOrAgent).
async fn effective_agent_profiles(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid_raw, agent_raw)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    read_gate(&actor)?;
    let company_id = path_uuid(&cid_raw)?;
    actor.require_company(company_id)?;
    let agent_id = Uuid::parse_str(&agent_raw).ok().filter(|candidate| {
        // assertOptionalAgent fence is resolved against the
        // store below; parse failure collapses to the same 422.
        let _ = candidate;
        true
    });
    let agent_ok = match agent_id {
        Some(id) => state
            .store
            .get_agent(id)
            .await
            .ok()
            .is_some_and(|agent| agent.company_id == company_id),
        None => false,
    };
    if !agent_ok {
        return Err(ApiError::validation(
            "Tool profile effective agent must belong to the same company",
        ));
    }
    let agent_id = agent_id.expect("parsed and verified above");

    let scope_bindings = state
        .store
        .list_bindings_for_agent_scope(company_id, agent_id)
        .await?;
    let company_profiles = state.store.list_tool_profiles(company_id).await?;
    let profiles_by_id: HashMap<Uuid, ToolProfileRow> = company_profiles
        .iter()
        .map(|profile| (profile.id, profile.clone()))
        .collect();
    let candidate_profiles: Vec<ToolProfileRow> = profile_ids_in_binding_order(&scope_bindings)
        .iter()
        .filter_map(|id| profiles_by_id.get(id).cloned())
        .collect();
    let bindings = effective_profile_bindings(&scope_bindings, &candidate_profiles);
    let active_profiles: Vec<ToolProfileRow> = profile_ids_in_binding_order(&bindings)
        .iter()
        .filter_map(|id| profiles_by_id.get(id))
        .filter(|profile| profile.status == "active")
        .cloned()
        .collect();

    let agent_installs = state
        .store
        .list_installs_for_agent_scope(company_id, agent_id)
        .await?;
    let connections_by_id: HashMap<Uuid, ToolConnectionRow> = state
        .store
        .list_tool_connections(company_id)
        .await?
        .into_iter()
        .map(|conn| (conn.id, conn))
        .collect();

    if active_profiles.is_empty() {
        let inputs = EffectiveInputs {
            agent_id,
            bindings,
            active_profiles,
            entries: Vec::new(),
            catalog: Vec::new(),
            agent_ids: Vec::new(),
            agent_installs,
            installs_by_connection: HashMap::new(),
            connections_by_id,
            managed_profiles: Vec::new(),
            bound_profile_ids: HashSet::new(),
        };
        return Ok(Json(resolve_effective(&inputs)).into_response());
    }

    // Entries for active profiles, global (created_at, id) order.
    let mut entries: Vec<ToolProfileEntryRow> = Vec::new();
    for profile in &active_profiles {
        entries.extend(state.store.list_profile_entries(profile.id).await?);
    }
    entries.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    // Active company catalog in tool_name order (TS loadCatalog).
    let mut catalog: Vec<ToolCatalogEntryRow> = state
        .store
        .list_company_catalog_entries(company_id)
        .await?
        .into_iter()
        .filter(|entry| entry.status == "active")
        .collect();
    catalog.sort_by(|a, b| a.tool_name.cmp(&b.tool_name).then_with(|| a.id.cmp(&b.id)));
    let agent_ids = state.store.list_company_agent_ids(company_id).await?;

    // Boundary inputs: installs for every catalog connection.
    let installed_ids: HashSet<Uuid> = agent_installs.iter().map(|row| row.connection_id).collect();
    let mut installs_by_connection: HashMap<Uuid, Vec<ToolConnectionInstallRow>> = HashMap::new();
    let mut catalog_conn_ids: Vec<Uuid> = Vec::new();
    for entry in &catalog {
        if !catalog_conn_ids.contains(&entry.connection_id) {
            catalog_conn_ids.push(entry.connection_id);
        }
    }
    for conn_id in &catalog_conn_ids {
        let rows = state
            .store
            .list_connection_installs(company_id, *conn_id)
            .await?;
        installs_by_connection.insert(*conn_id, rows);
    }
    let managed_profiles = state
        .store
        .list_active_managed_profiles(company_id, &catalog_conn_ids)
        .await?;
    let managed_ids: Vec<Uuid> = managed_profiles.iter().map(|p| p.id).collect();
    let bound_profile_ids = state
        .store
        .profile_ids_with_bindings(company_id, &managed_ids)
        .await?;
    let _ = installed_ids;

    let inputs = EffectiveInputs {
        agent_id,
        bindings,
        active_profiles,
        entries,
        catalog,
        agent_ids,
        agent_installs,
        installs_by_connection,
        connections_by_id,
        managed_profiles,
        bound_profile_ids,
    };
    Ok(Json(resolve_effective(&inputs)).into_response())
}

/// GET /tool-connections/:connectionId/installs (Q6).
async fn get_connection_installs(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_raw): Path<String>,
) -> Result<Response, ApiError> {
    read_gate(&actor)?;
    let connection_id = parse_resource_id(&connection_raw)?;
    let Some(connection) = state.store.get_tool_connection_by_id(connection_id).await? else {
        return Err(ApiError::not_found(CONNECTION_NOT_FOUND));
    };
    actor
        .require_company(connection.company_id)
        .map_err(|e| masked(e, CONNECTION_NOT_FOUND))?;
    let installs = state
        .store
        .list_connection_installs(connection.company_id, connection.id)
        .await?;
    Ok(Json(json!({
        "connectionId": connection.id,
        "installs": installs.iter().map(install_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// PUT /tool-connections/:connectionId/installs (Q7): strict
/// top-level schema (400s), entry validation (422s, entry
/// order), Map last-wins dedup, full-replace diff via store.
/// Deferred loudly: app-profile cascade + config markers
/// (W3-20 configure), audit rows (W3-19), interaction guard
/// (W3-19), dual-configure/access gates (collapsed into
/// mutation_gate per Q2).
async fn put_connection_installs(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_raw): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    read_gate(&actor)?;
    let connection_id = parse_resource_id(&connection_raw)?;
    let Some(connection) = state.store.get_tool_connection_by_id(connection_id).await? else {
        return Err(ApiError::not_found(CONNECTION_NOT_FOUND));
    };
    let company_id = connection.company_id;
    mutation_gate(&state, &actor, company_id, CONNECTION_NOT_FOUND).await?;

    let bad_schema = |msg: &str| ApiError::bad_request(msg.to_owned());
    let Some(object) = body.as_object() else {
        return Err(bad_schema("installs input is required"));
    };
    for key in object.keys() {
        if key != "installs" {
            return Err(bad_schema(&format!(
                "Unrecognized key(s) in object: '{key}'"
            )));
        }
    }
    let Some(Value::Array(raw_installs)) = object.get("installs") else {
        return Err(bad_schema("installs must be an array"));
    };
    if raw_installs.len() > 1000 {
        return Err(bad_schema("Too big: expected array to have <=1000 items"));
    }
    // Entry validation + dedup (Map last-wins, first-position order).
    let mut deduped: Vec<(String, String)> = Vec::new();
    for entry in raw_installs {
        let Some(entry_obj) = entry.as_object() else {
            return Err(bad_schema("install entry must be an object"));
        };
        let target_type = match entry_obj.get("targetType").and_then(Value::as_str) {
            Some(text @ ("company" | "agent")) => text.to_owned(),
            _ => return Err(ApiError::validation(INSTALL_TARGET_TYPE_422)),
        };
        let target_id_raw = entry_obj.get("targetId").and_then(Value::as_str);
        let Some(target_id_text) = target_id_raw else {
            return Err(bad_schema("Invalid input: expected string"));
        };
        let target_id = target_id_text.trim().to_owned();
        let len = target_id.chars().count();
        if len == 0 {
            return Err(bad_schema(
                "Too small: expected string to have >=1 characters",
            ));
        }
        if len > 200 {
            return Err(bad_schema(
                "Too big: expected string to have <=200 characters",
            ));
        }
        if target_type == "company" {
            if target_id != company_id.to_string() {
                return Err(ApiError::validation(
                    "Tool connection install company target must match the connection company",
                ));
            }
        } else {
            let agent_ok = match Uuid::parse_str(&target_id) {
                Ok(id) => state
                    .store
                    .get_agent(id)
                    .await
                    .ok()
                    .is_some_and(|agent| agent.company_id == company_id),
                Err(_) => false,
            };
            if !agent_ok {
                return Err(ApiError::validation(
                    "Tool connection install agent target was not found in the connection company",
                ));
            }
        }
        match deduped.iter_mut().find(|(existing_type, existing_id)| {
            *existing_type == target_type && *existing_id == target_id
        }) {
            Some(slot) => slot.1 = target_id.clone(),
            None => deduped.push((target_type, target_id)),
        }
    }

    let created_by_user = board_actor_id(&actor);
    let installs = state
        .store
        .replace_connection_installs(
            company_id,
            connection.id,
            &deduped,
            None,
            Some(&created_by_user),
        )
        .await?;
    log_profile_activity(
        &state,
        &actor,
        company_id,
        "tool_connection.installs_synced",
        "tool_connection",
        connection.id,
        json!({
            "installs": installs
                .iter()
                .map(|row| json!({
                    "targetType": row.target_type,
                    "targetId": row.target_id,
                }))
                .collect::<Vec<_>>(),
        }),
    )
    .await?;
    Ok(Json(json!({
        "connectionId": connection.id,
        "installs": installs.iter().map(install_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

// -- decide core (W3-19, plan Q6-Q9) --------------------------------------
//
// Pure port of `decideInternal` + `loadContext`
// (tool-access-policy.ts:1079-1827). Handler-owned store
// reads; enforcement into live call paths stays inert
// until W3-21/W3-22 gateway consumption (Q14). Admitted-
// invocation and shared-rate options are stubbed empty
// (W3-22 owns them).

/// policy/test decide input (TS ToolAccessDecisionInput,
/// types/tool-access.ts:1758-1796 subset loadContext reads).
#[derive(Debug, Clone)]
pub(crate) struct DecideInput {
    pub(crate) company_id: Uuid,
    pub(crate) actor_type: String,
    pub(crate) actor_id: String,
    pub(crate) agent_id: Option<String>,
    pub(crate) run: Option<DecideRunContext>,
    pub(crate) application_id: Option<String>,
    pub(crate) connection_id: Option<String>,
    pub(crate) catalog_entry_id: Option<String>,
    pub(crate) provider_type: Option<String>,
    pub(crate) application_key: Option<String>,
    pub(crate) upstream_tool_name: Option<String>,
    pub(crate) risk_level: Option<String>,
    pub(crate) tool_name: String,
    pub(crate) arguments: Value,
    pub(crate) side_effecting: bool,
    pub(crate) consume_rate_limit: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct DecideRunContext {
    pub(crate) heartbeat_run_id: Option<String>,
    pub(crate) originating_agent_id: Option<String>,
    pub(crate) issue_id: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) routine_id: Option<String>,
    pub(crate) gateway_id: Option<String>,
    pub(crate) gateway_token_id: Option<String>,
    pub(crate) gateway_public_id: Option<String>,
    pub(crate) client_name: Option<String>,
}

/// TS ToolAccessContext (tool-access-policy.ts:76-101).
#[derive(Debug, Clone)]
struct DecideCtx {
    company_id: Uuid,
    actor_type: String,
    actor_id: String,
    agent_id: Option<String>,
    heartbeat_run_id: Option<String>,
    issue_id: Option<String>,
    project_id: Option<String>,
    routine_id: Option<String>,
    gateway_id: Option<String>,
    gateway_token_id: Option<String>,
    gateway_public_id: Option<String>,
    client_name: Option<String>,
    application_id: Option<String>,
    connection_id: Option<String>,
    catalog_entry_id: Option<String>,
    catalog_status: Option<String>,
    catalog_version_hash: Option<String>,
    catalog_schema_hash: Option<String>,
    provider_type: Option<String>,
    connection_transport: Option<String>,
    agent_access_configured: bool,
    application_key: Option<String>,
    upstream_tool_name: Option<String>,
    tool_name: String,
    risk_level: Option<String>,
    arguments_hash: String,
    arguments: Value,
}

/// TS `stableStringify` (:206-210): canonical JSON, object
/// keys sorted. Scalars via serde_json (JS number formatting
/// divergences are self-consistent inside Rust hashes).
pub(crate) fn stable_stringify(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(stable_stringify).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key.as_str()).unwrap_or_default(),
                        stable_stringify(&map[*key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_owned()),
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// JS truthiness for JSON values ({} and [] are truthy).
fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// TS `listValues` (policy-selector-index.ts:48-52):
/// scalar non-blank string -> [trimmed]; array -> string
/// items with trim>0 kept untrimmed; else [].
fn list_values(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.trim().to_owned()],
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// TS `nonBlankString` (:143-145): string with trim>0 kept
/// untrimmed, else None.
fn non_blank_string(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.trim().is_empty())
}

/// TS `asToolRiskLevel` (:422-435): exact enum strings only.
fn as_tool_risk_level(value: Option<&Value>) -> Option<&'static str> {
    match value.and_then(Value::as_str) {
        Some("low") => Some("low"),
        Some("medium") => Some("medium"),
        Some("high") => Some("high"),
        Some("critical") => Some("critical"),
        Some("read") => Some("read"),
        Some("write") => Some("write"),
        Some("destructive") => Some("destructive"),
        _ => None,
    }
}

fn as_tool_risk_level_str(value: &str) -> Option<&'static str> {
    as_tool_risk_level(Some(&Value::String(value.to_owned())))
}

/// TS `riskRank` (:485-491).
fn risk_rank(value: Option<&str>) -> i64 {
    match value {
        Some("read") | Some("low") => 1,
        Some("write") | Some("medium") => 2,
        Some("destructive") | Some("high") => 3,
        Some("critical") => 4,
        _ => 0,
    }
}

/// TS `boolCondition` (:493-495): boolean values pass,
/// anything else is None (no constraint).
fn bool_condition(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

/// JS Date.parse approximation: RFC3339, else date-only
/// (UTC midnight). Invalid -> None (TS isoDateOrNull).
fn parse_iso(text: &str) -> Option<OffsetDateTime> {
    if let Ok(parsed) = OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339)
    {
        return Some(parsed);
    }
    let date = time::Date::parse(
        text,
        &time::macros::format_description!("[year]-[month]-[day]"),
    )
    .ok()?;
    Some(date.with_hms(0, 0, 0).ok()?.assume_utc())
}

fn iso_ms(moment: OffsetDateTime) -> String {
    moment
        .format(&time::macros::format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}

/// UTC day of week, JS getUTCDay convention (Sunday=0).
fn utc_day(moment: OffsetDateTime) -> i64 {
    use time::Weekday;
    match moment.weekday() {
        Weekday::Sunday => 0,
        Weekday::Monday => 1,
        Weekday::Tuesday => 2,
        Weekday::Wednesday => 3,
        Weekday::Thursday => 4,
        Weekday::Friday => 5,
        Weekday::Saturday => 6,
    }
}

/// TS `readPath` (:238-248): dot-split traversal, arrays by
/// integer segment, missing -> None.
fn read_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in path.split('.') {
        current = match current {
            Value::Object(map) => map.get(segment)?,
            Value::Array(items) => {
                let index: usize = segment.parse().ok()?;
                items.get(index)?
            }
            _ => return None,
        };
    }
    Some(current)
}

fn value_str_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value
        .as_object()
        .and_then(|map| map.get(key))
        .and_then(Value::as_str)
}

/// TS SENSITIVE_KEY_RE (:135) hand-port: camel-split the
/// key, then a known secret phrase must sit at a
/// start/`_`/`-` boundary and end at end/`_`/`-`.
pub(crate) fn key_is_sensitive(key: &str) -> bool {
    let mut normalized = String::with_capacity(key.len() + 4);
    let chars: Vec<char> = key.chars().collect();
    for (i, &c) in chars.iter().enumerate() {
        if c.is_ascii_uppercase()
            && i > 0
            && (chars[i - 1].is_ascii_lowercase() || chars[i - 1].is_ascii_digit())
        {
            normalized.push('_');
        }
        normalized.push(c);
    }
    let lowered = normalized.to_lowercase();
    const PHRASES: [&str; 23] = [
        "api-key",
        "api_key",
        "apikey",
        "authorization",
        "bearer",
        "client-secret",
        "client_secret",
        "clientsecret",
        "cookie",
        "credential",
        "jwt",
        "password",
        "private-key",
        "private_key",
        "privatekey",
        "refresh-token",
        "refresh_token",
        "refreshtoken",
        "secret",
        "session-token",
        "session_token",
        "sessiontoken",
        "token",
    ];
    for phrase in PHRASES {
        let mut from = 0;
        while let Some(rel) = lowered[from..].find(phrase) {
            let start = from + rel;
            let end = start + phrase.len();
            let before_ok = start == 0 || matches!(lowered.as_bytes()[start - 1], b'_' | b'-');
            let after_ok = end == lowered.len() || matches!(lowered.as_bytes()[end], b'_' | b'-');
            if before_ok && after_ok {
                return true;
            }
            from = start + 1;
        }
    }
    false
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// TS SECRET_VALUE_RE (:137) hand-port (case-insensitive,
/// \b boundaries): sk-..., ghp_..., xox[baprs]-...,
/// bearer\s+... token runs of >= 12 class chars.
pub(crate) fn value_has_secret(text: &str) -> bool {
    let lower = text.to_lowercase();
    let bytes: Vec<char> = lower.chars().collect();
    let boundary_before = |pos: usize| pos == 0 || !is_word_char(bytes[pos - 1]);
    let run_matches = |start: usize, class: &dyn Fn(char) -> bool| -> bool {
        let mut end = start;
        while end < bytes.len() && class(bytes[end]) {
            end += 1;
        }
        // exists run length L>=12 with a word boundary after it
        let mut len = end - start;
        while len >= 12 {
            let at = start + len;
            let last_word = is_word_char(bytes[at - 1]);
            let boundary = if at >= bytes.len() {
                last_word
            } else {
                last_word != is_word_char(bytes[at])
            };
            if boundary {
                return true;
            }
            len -= 1;
        }
        false
    };
    let starts_with_at = |pos: usize, needle: &str| -> bool {
        let n: Vec<char> = needle.chars().collect();
        pos + n.len() <= bytes.len() && bytes[pos..pos + n.len()] == n[..]
    };
    for pos in 0..bytes.len() {
        if !boundary_before(pos) {
            continue;
        }
        if starts_with_at(pos, "sk-")
            && run_matches(pos + 3, &|c: char| {
                c.is_ascii_alphanumeric() || c == '_' || c == '-'
            })
        {
            return true;
        }
        if starts_with_at(pos, "ghp_")
            && run_matches(pos + 4, &|c: char| c.is_ascii_alphanumeric() || c == '_')
        {
            return true;
        }
        if starts_with_at(pos, "xox")
            && pos + 4 < bytes.len()
            && matches!(bytes[pos + 3], 'b' | 'a' | 'p' | 'r' | 's')
            && bytes[pos + 4] == '-'
            && run_matches(pos + 5, &|c: char| c.is_ascii_alphanumeric() || c == '-')
        {
            return true;
        }
        if starts_with_at(pos, "bearer") {
            let mut i = pos + 6;
            let ws_start = i;
            while i < bytes.len() && bytes[i].is_whitespace() {
                i += 1;
            }
            if i > ws_start
                && run_matches(i, &|c: char| {
                    c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-'
                })
            {
                return true;
            }
        }
    }
    false
}

pub(crate) struct Redaction {
    pub(crate) summary: Value,
    pub(crate) plan: Value,
    pub(crate) redacted: Value,
}

/// TS `summarizeAndRedact` (:348-386) verbatim shape.
pub(crate) fn summarize_and_redact(value: &Value) -> Redaction {
    fn visit(current: &Value, path: &str, fields: &mut Vec<String>) -> Value {
        match current {
            Value::String(text) => {
                if value_has_secret(text) {
                    fields.push(if path.is_empty() {
                        "$".to_owned()
                    } else {
                        path.to_owned()
                    });
                    return Value::String("[REDACTED]".to_owned());
                }
                if text.chars().count() > 500 {
                    let head: String = text.chars().take(500).collect();
                    return Value::String(format!("{head}...[truncated]"));
                }
                current.clone()
            }
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .take(50)
                    .enumerate()
                    .map(|(index, entry)| visit(entry, &format!("{path}[{index}]"), fields))
                    .collect(),
            ),
            Value::Object(map) => {
                let mut out = serde_json::Map::new();
                for (key, nested) in map {
                    let nested_path = if path.is_empty() {
                        key.clone()
                    } else {
                        format!("{path}.{key}")
                    };
                    if key_is_sensitive(key) {
                        fields.push(nested_path);
                        out.insert(key.clone(), Value::String("[REDACTED]".to_owned()));
                    } else {
                        out.insert(key.clone(), visit(nested, &nested_path, fields));
                    }
                }
                Value::Object(out)
            }
            other => other.clone(),
        }
    }
    let mut fields = Vec::new();
    let redacted = visit(value, "", &mut fields);
    let text = stable_stringify(&redacted);
    let summary_text = if text.chars().count() > 4000 {
        let head: String = text.chars().take(4000).collect();
        format!("{head}...[truncated]")
    } else {
        text.clone()
    };
    Redaction {
        summary: json!({
            "summary": summary_text,
            "sizeBytes": text.len(),
            "sha256": sha256_hex(&text),
            "redactedFields": fields.clone(),
        }),
        plan: json!({
            "redactedFieldCount": fields.len(),
            "redactedFields": fields,
        }),
        redacted,
    }
}

// Minimal JS-RegExp engine for `fieldMatches` evaluation
// (TS `new RegExp(pattern).test(actual)`, no flags). The
// workspace has no regex crate and W3-19 adds no
// dependencies, so this backtracking subset covers the
// policy-pattern surface: literals, classes, escapes,
// anchors, groups, alternation, greedy quantifiers,
// lookahead. Backreferences fail compilation (-> no
// match, TS write-time rejects them anyway). Compile
// failure or budget exhaustion -> false (TS catch).

#[derive(Debug, Clone, Copy, PartialEq)]
enum ReKind {
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

#[derive(Debug)]
enum ReNode {
    Empty,
    Char(char),
    AnyChar,
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
        kinds: Vec<ReKind>,
    },
    Start,
    End,
    Seq(Vec<ReNode>),
    Alt(Vec<ReNode>),
    Repeat(Box<ReNode>, u32, Option<u32>),
    LookAhead(Box<ReNode>, bool),
}

struct ReParser {
    chars: Vec<char>,
    pos: usize,
}

impl ReParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.peek();
        if c.is_some() {
            self.pos += 1;
        }
        c
    }

    fn parse_alt(&mut self) -> Option<ReNode> {
        let mut branches = vec![self.parse_seq()?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_seq()?);
        }
        if branches.len() == 1 {
            branches.pop()
        } else {
            Some(ReNode::Alt(branches))
        }
    }

    fn parse_seq(&mut self) -> Option<ReNode> {
        let mut nodes = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            nodes.push(self.parse_quantifier(atom)?);
        }
        match nodes.len() {
            0 => Some(ReNode::Empty),
            1 => nodes.pop(),
            _ => Some(ReNode::Seq(nodes)),
        }
    }

    fn parse_quantifier(&mut self, atom: ReNode) -> Option<ReNode> {
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                self.skip_lazy();
                Some(ReNode::Repeat(Box::new(atom), 0, None))
            }
            Some('+') => {
                self.pos += 1;
                self.skip_lazy();
                Some(ReNode::Repeat(Box::new(atom), 1, None))
            }
            Some('?') => {
                self.pos += 1;
                self.skip_lazy();
                Some(ReNode::Repeat(Box::new(atom), 0, Some(1)))
            }
            Some('{') => {
                let save = self.pos;
                match self.parse_bounds() {
                    Some((lo, hi)) => {
                        self.skip_lazy();
                        Some(ReNode::Repeat(Box::new(atom), lo, hi))
                    }
                    None => {
                        self.pos = save;
                        Some(atom)
                    }
                }
            }
            _ => Some(atom),
        }
    }

    fn skip_lazy(&mut self) {
        if self.peek() == Some('?') {
            self.pos += 1;
        }
    }

    fn parse_bounds(&mut self) -> Option<(u32, Option<u32>)> {
        // at '{'
        self.pos += 1;
        let lo = self.parse_uint()?;
        match self.peek()? {
            '}' => {
                self.pos += 1;
                Some((lo, Some(lo)))
            }
            ',' => {
                self.pos += 1;
                if self.peek() == Some('}') {
                    self.pos += 1;
                    Some((lo, None))
                } else {
                    let hi = self.parse_uint()?;
                    if self.peek() != Some('}') {
                        return None;
                    }
                    self.pos += 1;
                    if hi < lo { None } else { Some((lo, Some(hi))) }
                }
            }
            _ => None,
        }
    }

    fn parse_uint(&mut self) -> Option<u32> {
        let mut value: u32 = 0;
        let mut any = false;
        while let Some(c) = self.peek() {
            let digit = c.to_digit(10)?;
            value = value.checked_mul(10)?.checked_add(digit)?;
            any = true;
            self.pos += 1;
        }
        if any { Some(value) } else { None }
    }
}

impl ReParser {
    fn parse_atom(&mut self) -> Option<ReNode> {
        match self.bump()? {
            '(' => self.parse_group(),
            '[' => self.parse_class(),
            '.' => Some(ReNode::AnyChar),
            '^' => Some(ReNode::Start),
            '$' => Some(ReNode::End),
            '\\' => self.parse_escape(false),
            '*' | '+' | '?' => None,
            other => Some(ReNode::Char(other)),
        }
    }

    fn parse_group(&mut self) -> Option<ReNode> {
        let mut lookahead: Option<bool> = None;
        if self.peek() == Some('?') {
            self.pos += 1;
            match self.bump()? {
                ':' => {}
                '=' => lookahead = Some(false),
                '!' => lookahead = Some(true),
                'P' => {
                    if self.bump()? != '<' {
                        return None;
                    }
                    while self.bump().is_some_and(|c| c != '>') {}
                }
                '<' => while self.bump().is_some_and(|c| c != '>') {},
                _ => return None,
            }
        }
        let inner = self.parse_alt()?;
        if self.bump()? != ')' {
            return None;
        }
        match lookahead {
            Some(negated) => Some(ReNode::LookAhead(Box::new(inner), negated)),
            None => Some(inner),
        }
    }

    fn parse_class(&mut self) -> Option<ReNode> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut ranges: Vec<(char, char)> = Vec::new();
        let mut kinds: Vec<ReKind> = Vec::new();
        let mut first = true;
        loop {
            match self.peek()? {
                ']' if !first => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            first = false;
            let lo = self.parse_class_char(&mut kinds)?;
            if let Some(lo_c) = lo {
                if self.peek() == Some('-')
                    && self.chars.get(self.pos + 1).is_some_and(|c| *c != ']')
                {
                    self.pos += 1;
                    let hi = self.parse_class_char(&mut kinds)?;
                    match hi {
                        Some(hi_c) if hi_c >= lo_c => ranges.push((lo_c, hi_c)),
                        _ => return None,
                    }
                } else {
                    ranges.push((lo_c, lo_c));
                }
            }
        }
        Some(ReNode::Class {
            negated,
            ranges,
            kinds,
        })
    }

    /// One class item: Some(char) literal/range start, or
    /// None when a \d-style kind was consumed.
    fn parse_class_char(&mut self, kinds: &mut Vec<ReKind>) -> Option<Option<char>> {
        match self.bump()? {
            '\\' => match self.parse_escape(true)? {
                ReNode::Char(c) => Some(Some(c)),
                ReNode::Class { kinds: ks, .. } => {
                    kinds.extend(ks);
                    Some(None)
                }
                _ => None,
            },
            other => Some(Some(other)),
        }
    }

    fn parse_escape(&mut self, _in_class: bool) -> Option<ReNode> {
        let kind = |k: ReKind| ReNode::Class {
            negated: false,
            ranges: Vec::new(),
            kinds: vec![k],
        };
        match self.bump()? {
            'd' => Some(kind(ReKind::Digit)),
            'D' => Some(kind(ReKind::NotDigit)),
            'w' => Some(kind(ReKind::Word)),
            'W' => Some(kind(ReKind::NotWord)),
            's' => Some(kind(ReKind::Space)),
            'S' => Some(kind(ReKind::NotSpace)),
            'n' => Some(ReNode::Char('\n')),
            'r' => Some(ReNode::Char('\r')),
            't' => Some(ReNode::Char('\t')),
            'f' => Some(ReNode::Char('\u{c}')),
            'v' => Some(ReNode::Char('\u{b}')),
            '0' => Some(ReNode::Char('\0')),
            'x' => {
                let h1 = self.bump()?;
                let h2 = self.bump()?;
                let v = u32::from_str_radix(&format!("{h1}{h2}"), 16).ok()?;
                Some(ReNode::Char(char::from_u32(v)?))
            }
            'u' => {
                if self.peek() == Some('{') {
                    self.pos += 1;
                    let value = self.parse_uint_hex()?;
                    if self.bump()? != '}' {
                        return None;
                    }
                    Some(ReNode::Char(char::from_u32(value)?))
                } else {
                    let mut text = String::new();
                    for _ in 0..4 {
                        text.push(self.bump()?);
                    }
                    let v = u32::from_str_radix(&text, 16).ok()?;
                    Some(ReNode::Char(char::from_u32(v)?))
                }
            }
            '1'..='9' => None,
            other => Some(ReNode::Char(other)),
        }
    }

    fn parse_uint_hex(&mut self) -> Option<u32> {
        let mut value: u32 = 0;
        let mut any = false;
        while let Some(c) = self.peek() {
            let digit = c.to_digit(16)?;
            value = value.checked_mul(16)?.checked_add(digit)?;
            any = true;
            self.pos += 1;
        }
        if any { Some(value) } else { None }
    }
}

fn re_class_matches(negated: bool, ranges: &[(char, char)], kinds: &[ReKind], c: char) -> bool {
    let word = c.is_ascii_alphanumeric() || c == '_';
    let space = matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
    let mut hit = ranges.iter().any(|(lo, hi)| *lo <= c && c <= *hi);
    for kind in kinds {
        hit |= match kind {
            ReKind::Digit => c.is_ascii_digit(),
            ReKind::NotDigit => !c.is_ascii_digit(),
            ReKind::Word => word,
            ReKind::NotWord => !word,
            ReKind::Space => space,
            ReKind::NotSpace => !space,
        };
    }
    hit != negated
}

fn re_match(node: &ReNode, text: &[char], pos: usize, budget: &mut u32) -> Vec<usize> {
    if *budget == 0 {
        return Vec::new();
    }
    *budget -= 1;
    match node {
        ReNode::Empty => vec![pos],
        ReNode::Char(want) => {
            if text.get(pos) == Some(want) {
                vec![pos + 1]
            } else {
                Vec::new()
            }
        }
        ReNode::AnyChar => {
            if text
                .get(pos)
                .is_some_and(|c| !matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}'))
            {
                vec![pos + 1]
            } else {
                Vec::new()
            }
        }
        ReNode::Class {
            negated,
            ranges,
            kinds,
        } => match text.get(pos) {
            Some(c) if re_class_matches(*negated, ranges, kinds, *c) => vec![pos + 1],
            _ => Vec::new(),
        },
        ReNode::Start => {
            if pos == 0 {
                vec![pos]
            } else {
                Vec::new()
            }
        }
        ReNode::End => {
            if pos == text.len() {
                vec![pos]
            } else {
                Vec::new()
            }
        }
        ReNode::Seq(nodes) => {
            let mut positions = vec![pos];
            for child in nodes {
                let mut next: Vec<usize> = Vec::new();
                for p in &positions {
                    for end in re_match(child, text, *p, budget) {
                        if !next.contains(&end) {
                            next.push(end);
                        }
                    }
                }
                if next.is_empty() {
                    return Vec::new();
                }
                positions = next;
            }
            positions
        }
        ReNode::Alt(branches) => {
            let mut out: Vec<usize> = Vec::new();
            for branch in branches {
                for end in re_match(branch, text, pos, budget) {
                    if !out.contains(&end) {
                        out.push(end);
                    }
                }
            }
            out
        }
        ReNode::LookAhead(inner, negated) => {
            let hit = !re_match(inner, text, pos, budget).is_empty();
            if hit != *negated {
                vec![pos]
            } else {
                Vec::new()
            }
        }
        ReNode::Repeat(inner, min, max) => {
            let mut level = vec![pos];
            let mut out: Vec<usize> = Vec::new();
            if *min == 0 {
                out.push(pos);
            }
            let mut count: u32 = 0;
            loop {
                let mut next: Vec<usize> = Vec::new();
                for p in &level {
                    for end in re_match(inner, text, *p, budget) {
                        if !next.contains(&end) {
                            next.push(end);
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                count += 1;
                let fixpoint = next.len() == level.len() && next.iter().all(|e| level.contains(e));
                level = next;
                if count >= *min {
                    for end in &level {
                        if !out.contains(end) {
                            out.push(*end);
                        }
                    }
                }
                if max.is_some_and(|mx| count >= mx) || fixpoint {
                    break;
                }
            }
            out
        }
    }
}

/// TS `new RegExp(pattern).test(text)` (no flags):
/// unanchored search; compile failure -> false.
fn js_regex_test(pattern: &str, text: &str) -> bool {
    let mut parser = ReParser {
        chars: pattern.chars().collect(),
        pos: 0,
    };
    let Some(ast) = parser.parse_alt() else {
        return false;
    };
    if parser.pos != parser.chars.len() {
        return false;
    }
    let chars: Vec<char> = text.chars().collect();
    let mut budget: u32 = 200_000;
    for start in 0..=chars.len() {
        if !re_match(&ast, &chars, start, &mut budget).is_empty() {
            return true;
        }
        if budget == 0 {
            return false;
        }
    }
    false
}

/// TS `isSafePolicyRegex` (:740-746) hand-scan, verbatim
/// heuristics: length>256; backreference \[1-9];
/// unescaped `|`; nested-quantifier group.
fn is_safe_policy_regex(pattern: &str) -> bool {
    let chars: Vec<char> = pattern.chars().collect();
    if chars.len() > 256 {
        return false;
    }
    for (i, &c) in chars.iter().enumerate() {
        if c == '\\' && chars.get(i + 1).is_some_and(|n| ('1'..='9').contains(n)) {
            return false;
        }
        if c == '|' && (i == 0 || chars[i - 1] != '\\') {
            return false;
        }
    }
    for i in 0..chars.len() {
        if chars[i] != '(' {
            continue;
        }
        let mut j = i + 1;
        let mut saw_quantifier = false;
        let mut closed_at: Option<usize> = None;
        while j < chars.len() {
            match chars[j] {
                '\\' => j += 2,
                '(' => break,
                ')' => {
                    closed_at = Some(j);
                    break;
                }
                '+' | '*' => {
                    saw_quantifier = true;
                    j += 1;
                }
                _ => j += 1,
            }
        }
        if let Some(close) = closed_at
            && saw_quantifier
            && chars
                .get(close + 1)
                .is_some_and(|n| matches!(n, '+' | '*' | '{'))
        {
            return false;
        }
    }
    true
}

// -- conditions strict-schema validator (W3-19 Q5/Q6) --
//
// Hand port of toolPolicyConditionsSchema (validators
// :841-920). Returns zod-style (path, message) issues;
// paths dot-join keys and array indices (U8). Zod default
// messages are reproduced for the common shapes; the
// three refine messages are verbatim.

fn is_guid(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(i, &b)| {
        if matches!(i, 8 | 13 | 18 | 23) {
            b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

fn zod_received(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn cond_issue(issues: &mut Vec<(String, String)>, path: &str, message: String) {
    issues.push((path.to_owned(), message));
}

fn cond_expect_object<'a>(
    issues: &mut Vec<(String, String)>,
    value: &'a Value,
    path: &str,
) -> Option<&'a serde_json::Map<String, Value>> {
    match value.as_object() {
        Some(map) => Some(map),
        None => {
            cond_issue(
                issues,
                path,
                format!("Expected object, received {}", zod_received(value)),
            );
            None
        }
    }
}

fn cond_unknown_keys(
    issues: &mut Vec<(String, String)>,
    map: &serde_json::Map<String, Value>,
    allowed: &[&str],
    path: &str,
) {
    let unknown: Vec<&String> = map
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .collect();
    if !unknown.is_empty() {
        let listed = unknown
            .iter()
            .map(|key| format!("'{key}'"))
            .collect::<Vec<_>>()
            .join(", ");
        cond_issue(
            issues,
            path,
            format!("Unrecognized key(s) in object: {listed}"),
        );
    }
}

fn cond_trim_string(
    issues: &mut Vec<(String, String)>,
    value: &Value,
    path: &str,
    min: usize,
    max: usize,
) {
    let Some(text) = value.as_str() else {
        cond_issue(
            issues,
            path,
            format!("Expected string, received {}", zod_received(value)),
        );
        return;
    };
    let len = text.trim().chars().count();
    if len < min {
        cond_issue(
            issues,
            path,
            format!("String must contain at least {min} character(s)"),
        );
    } else if len > max {
        cond_issue(
            issues,
            path,
            format!("String must contain at most {max} character(s)"),
        );
    }
}

fn cond_guid(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    match value.as_str() {
        Some(text) if is_guid(text) => {}
        Some(_) => cond_issue(
            issues,
            path,
            "Invalid string: must be a valid UUID".to_owned(),
        ),
        None => cond_issue(
            issues,
            path,
            format!("Expected string, received {}", zod_received(value)),
        ),
    }
}

fn cond_enum(issues: &mut Vec<(String, String)>, value: &Value, path: &str, values: &[&str]) {
    if value.as_str().is_some_and(|text| values.contains(&text)) {
        return;
    }
    let received = match value.as_str() {
        Some(text) => format!("'{text}'"),
        None => stable_stringify(value),
    };
    let expected = values
        .iter()
        .map(|v| format!("'{v}'"))
        .collect::<Vec<_>>()
        .join(" | ");
    cond_issue(
        issues,
        path,
        format!("Invalid enum value. Expected {expected}, received {received}"),
    );
}

fn cond_bool(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    if !value.is_boolean() {
        cond_issue(
            issues,
            path,
            format!("Expected boolean, received {}", zod_received(value)),
        );
    }
}

fn cond_int_range(
    issues: &mut Vec<(String, String)>,
    value: &Value,
    path: &str,
    min: i64,
    max: i64,
) {
    let Some(number) = value.as_f64() else {
        cond_issue(
            issues,
            path,
            format!("Expected number, received {}", zod_received(value)),
        );
        return;
    };
    if number.fract() != 0.0 {
        cond_issue(issues, path, "Expected integer, received float".to_owned());
        return;
    }
    if number < min as f64 {
        cond_issue(
            issues,
            path,
            format!("Number must be greater than or equal to {min}"),
        );
    } else if number > max as f64 {
        cond_issue(
            issues,
            path,
            format!("Number must be less than or equal to {max}"),
        );
    }
}

fn cond_array_len<'a>(
    issues: &mut Vec<(String, String)>,
    value: &'a Value,
    path: &str,
    min: usize,
    max: usize,
) -> Option<&'a Vec<Value>> {
    let Some(items) = value.as_array() else {
        cond_issue(
            issues,
            path,
            format!("Expected array, received {}", zod_received(value)),
        );
        return None;
    };
    if items.len() < min {
        cond_issue(
            issues,
            path,
            format!("Array must contain at least {min} element(s)"),
        );
    } else if items.len() > max {
        cond_issue(
            issues,
            path,
            format!("Array must contain at most {max} element(s)"),
        );
    }
    Some(items)
}

fn cond_guid_array(issues: &mut Vec<(String, String)>, value: &Value, path: &str, max: usize) {
    if let Some(items) = cond_array_len(issues, value, path, 0, max) {
        for (index, item) in items.iter().enumerate() {
            cond_guid(issues, item, &format!("{path}.{index}"));
        }
    }
}

fn cond_trim_string_array(
    issues: &mut Vec<(String, String)>,
    value: &Value,
    path: &str,
    max_items: usize,
    max_len: usize,
) {
    if let Some(items) = cond_array_len(issues, value, path, 0, max_items) {
        for (index, item) in items.iter().enumerate() {
            cond_trim_string(issues, item, &format!("{path}.{index}"), 1, max_len);
        }
    }
}

fn cond_enum_array(
    issues: &mut Vec<(String, String)>,
    value: &Value,
    path: &str,
    max_items: usize,
    values: &[&str],
) {
    if let Some(items) = cond_array_len(issues, value, path, 0, max_items) {
        for (index, item) in items.iter().enumerate() {
            cond_enum(issues, item, &format!("{path}.{index}"), values);
        }
    }
}

fn cond_record_keys(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    match value.as_object() {
        Some(map) => {
            for key in map.keys() {
                let len = key.trim().chars().count();
                if len < 1 {
                    cond_issue(
                        issues,
                        &format!("{path}.{key}"),
                        "String must contain at least 1 character(s)".to_owned(),
                    );
                } else if len > 120 {
                    cond_issue(
                        issues,
                        &format!("{path}.{key}"),
                        "String must contain at most 120 character(s)".to_owned(),
                    );
                }
            }
        }
        None => cond_issue(
            issues,
            path,
            format!("Expected object, received {}", zod_received(value)),
        ),
    }
}

fn validate_argument_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let before = issues.len();
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &[
            "fieldEquals",
            "fieldNotEquals",
            "fieldIn",
            "fieldMatches",
            "fieldExists",
            "fieldAbsent",
        ],
        path,
    );
    for key in ["fieldEquals", "fieldNotEquals"] {
        if let Some(v) = map.get(key) {
            cond_record_keys(issues, v, &format!("{path}.{key}"));
        }
    }
    if let Some(v) = map.get("fieldIn") {
        let field_path = format!("{path}.fieldIn");
        cond_record_keys(issues, v, &field_path);
        if let Some(record) = v.as_object() {
            for (key, item) in record {
                cond_array_len(issues, item, &format!("{field_path}.{key}"), 1, 100);
            }
        }
    }
    if let Some(v) = map.get("fieldMatches") {
        let field_path = format!("{path}.fieldMatches");
        cond_record_keys(issues, v, &field_path);
        if let Some(record) = v.as_object() {
            for (key, item) in record {
                cond_trim_string(issues, item, &format!("{field_path}.{key}"), 1, 500);
            }
        }
    }
    for key in ["fieldExists", "fieldAbsent"] {
        if let Some(v) = map.get(key) {
            cond_trim_string_array(issues, v, &format!("{path}.{key}"), 100, 120);
        }
    }
    if issues.len() == before {
        let any_predicate = map.values().any(|nested| match nested {
            Value::Array(items) => !items.is_empty(),
            other => {
                js_truthy(other)
                    && match other {
                        Value::Object(o) => !o.is_empty(),
                        Value::String(s2) => !s2.is_empty(),
                        _ => false,
                    }
            }
        });
        if !any_predicate {
            cond_issue(
                issues,
                path,
                "Argument conditions must include at least one field predicate".to_owned(),
            );
        }
    }
}

fn validate_time_window_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let before = issues.len();
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &[
            "startAt",
            "endAt",
            "daysOfWeekUtc",
            "startHourUtc",
            "endHourUtc",
        ],
        path,
    );
    for key in ["startAt", "endAt"] {
        if let Some(v) = map.get(key) {
            let item_path = format!("{path}.{key}");
            match v.as_str() {
                Some(text) => {
                    let trimmed = text.trim();
                    let ok = trimmed.contains('T')
                        && OffsetDateTime::parse(
                            trimmed,
                            &time::format_description::well_known::Rfc3339,
                        )
                        .is_ok();
                    if !ok {
                        cond_issue(
                            issues,
                            &item_path,
                            "Invalid string: must be a valid date-time".to_owned(),
                        );
                    }
                }
                None => cond_issue(
                    issues,
                    &item_path,
                    format!("Expected string, received {}", zod_received(v)),
                ),
            }
        }
    }
    if let Some(v) = map.get("daysOfWeekUtc") {
        let item_path = format!("{path}.daysOfWeekUtc");
        if let Some(items) = cond_array_len(issues, v, &item_path, 0, 7) {
            for (index, item) in items.iter().enumerate() {
                cond_int_range(issues, item, &format!("{item_path}.{index}"), 0, 6);
            }
        }
    }
    if let Some(v) = map.get("startHourUtc") {
        cond_int_range(issues, v, &format!("{path}.startHourUtc"), 0, 23);
    }
    if let Some(v) = map.get("endHourUtc") {
        cond_int_range(issues, v, &format!("{path}.endHourUtc"), 0, 24);
    }
    if issues.len() == before {
        let has_bound = ["startAt", "endAt"]
            .iter()
            .any(|key| map.get(*key).is_some_and(js_truthy))
            || map.contains_key("startHourUtc")
            || map.contains_key("endHourUtc")
            || map
                .get("daysOfWeekUtc")
                .and_then(Value::as_array)
                .is_some_and(|items| !items.is_empty());
        if !has_bound {
            cond_issue(
                issues,
                path,
                "timeWindow must include at least one bound".to_owned(),
            );
        }
    }
}

const ACTOR_TYPES: [&str; 4] = ["agent", "user", "system", "plugin"];

fn validate_actor_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &["actorType", "actorTypes", "agentId", "agentIds"],
        path,
    );
    if let Some(v) = map.get("actorType") {
        cond_enum(issues, v, &format!("{path}.actorType"), &ACTOR_TYPES);
    }
    if let Some(v) = map.get("actorTypes") {
        cond_enum_array(issues, v, &format!("{path}.actorTypes"), 20, &ACTOR_TYPES);
    }
    if let Some(v) = map.get("agentId") {
        cond_guid(issues, v, &format!("{path}.agentId"));
    }
    if let Some(v) = map.get("agentIds") {
        cond_guid_array(issues, v, &format!("{path}.agentIds"), 100);
    }
}

fn validate_context_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &[
            "projectId",
            "projectIds",
            "routineId",
            "routineIds",
            "issueId",
            "issueIds",
            "requireIssue",
            "requireProject",
            "requireRoutine",
        ],
        path,
    );
    for key in ["projectId", "routineId", "issueId"] {
        if let Some(v) = map.get(key) {
            cond_guid(issues, v, &format!("{path}.{key}"));
        }
    }
    for key in ["projectIds", "routineIds", "issueIds"] {
        if let Some(v) = map.get(key) {
            cond_guid_array(issues, v, &format!("{path}.{key}"), 100);
        }
    }
    for key in ["requireIssue", "requireProject", "requireRoutine"] {
        if let Some(v) = map.get(key) {
            cond_bool(issues, v, &format!("{path}.{key}"));
        }
    }
}

fn validate_risk_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &["levels", "max", "isWrite", "isDestructive"],
        path,
    );
    if let Some(v) = map.get("levels") {
        cond_enum_array(issues, v, &format!("{path}.levels"), 20, &RISK_LEVELS);
    }
    if let Some(v) = map.get("max") {
        cond_enum(issues, v, &format!("{path}.max"), &RISK_LEVELS);
    }
    for key in ["isWrite", "isDestructive"] {
        if let Some(v) = map.get(key) {
            cond_bool(issues, v, &format!("{path}.{key}"));
        }
    }
}

fn validate_credential_scope_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &[
            "applicationId",
            "applicationIds",
            "connectionId",
            "connectionIds",
            "catalogEntryId",
            "catalogEntryIds",
            "applicationKey",
            "applicationKeys",
            "providerType",
            "providerTypes",
        ],
        path,
    );
    for key in ["applicationId", "connectionId", "catalogEntryId"] {
        if let Some(v) = map.get(key) {
            cond_guid(issues, v, &format!("{path}.{key}"));
        }
    }
    for key in ["applicationIds", "connectionIds", "catalogEntryIds"] {
        if let Some(v) = map.get(key) {
            cond_guid_array(issues, v, &format!("{path}.{key}"), 100);
        }
    }
    for key in ["applicationKey", "providerType"] {
        if let Some(v) = map.get(key) {
            cond_trim_string(issues, v, &format!("{path}.{key}"), 1, 160);
        }
    }
    for key in ["applicationKeys", "providerTypes"] {
        if let Some(v) = map.get(key) {
            cond_trim_string_array(issues, v, &format!("{path}.{key}"), 100, 160);
        }
    }
}

fn validate_trust_boundary_group(issues: &mut Vec<(String, String)>, value: &Value, path: &str) {
    let Some(map) = cond_expect_object(issues, value, path) else {
        return;
    };
    cond_unknown_keys(
        issues,
        map,
        &[
            "providerType",
            "providerTypes",
            "applicationKey",
            "applicationKeys",
            "remoteHttpOnly",
            "paperclipSelfOnly",
        ],
        path,
    );
    for key in ["providerType", "applicationKey"] {
        if let Some(v) = map.get(key) {
            cond_trim_string(issues, v, &format!("{path}.{key}"), 1, 160);
        }
    }
    for key in ["providerTypes", "applicationKeys"] {
        if let Some(v) = map.get(key) {
            cond_trim_string_array(issues, v, &format!("{path}.{key}"), 100, 160);
        }
    }
    for key in ["remoteHttpOnly", "paperclipSelfOnly"] {
        if let Some(v) = map.get(key) {
            cond_bool(issues, v, &format!("{path}.{key}"));
        }
    }
}

/// Full strict port of toolPolicyConditionsSchema
/// (validators :896-920) returning (path, message) issues.
fn validate_conditions_issues(conditions: &Value) -> Vec<(String, String)> {
    let mut issues: Vec<(String, String)> = Vec::new();
    let Some(map) = cond_expect_object(&mut issues, conditions, "") else {
        return issues;
    };
    cond_unknown_keys(
        &mut issues,
        map,
        &[
            "arguments",
            "args",
            "actor",
            "context",
            "risk",
            "credentialScope",
            "trustBoundary",
            "timeWindow",
        ],
        "",
    );
    if let Some(v) = map.get("arguments") {
        validate_argument_group(&mut issues, v, "arguments");
    }
    if let Some(v) = map.get("args") {
        validate_argument_group(&mut issues, v, "args");
    }
    if let Some(v) = map.get("actor") {
        validate_actor_group(&mut issues, v, "actor");
    }
    if let Some(v) = map.get("context") {
        validate_context_group(&mut issues, v, "context");
    }
    if let Some(v) = map.get("risk") {
        validate_risk_group(&mut issues, v, "risk");
    }
    if let Some(v) = map.get("credentialScope") {
        validate_credential_scope_group(&mut issues, v, "credentialScope");
    }
    if let Some(v) = map.get("trustBoundary") {
        validate_trust_boundary_group(&mut issues, v, "trustBoundary");
    }
    if let Some(v) = map.get("timeWindow") {
        validate_time_window_group(&mut issues, v, "timeWindow");
    }
    if issues.is_empty() && map.is_empty() {
        cond_issue(
            &mut issues,
            "",
            "Tool policy conditions must include at least one supported condition group".to_owned(),
        );
    }
    issues
}

/// TS `policyConditions` (:524-528): record with keys>0
/// else None.
fn policy_conditions(policy: &ToolPolicyRow) -> Option<Value> {
    match &policy.conditions {
        Some(Value::Object(map)) if !map.is_empty() => Some(Value::Object(map.clone())),
        _ => None,
    }
}

// -- selectors + conditions evaluation (W3-19 Q6) -------

fn selector_dim(
    selector: Option<&serde_json::Map<String, Value>>,
    single_key: &str,
    plural_key: &str,
    actual: Option<&str>,
) -> bool {
    let single = selector
        .and_then(|map| map.get(single_key))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let many = list_values(selector.and_then(|map| map.get(plural_key)));
    (single.is_none() || actual == single)
        && (many.is_empty() || actual.is_some_and(|a| many.iter().any(|m| m == a)))
}

/// TS `selectorMatches` (:437-467): 13 literal dimensions
/// ANDed, single∧plural, toolName any-of
/// [toolName, upstreamToolName]. No glob.
fn selector_matches(selector: Option<&Value>, ctx: &DecideCtx) -> bool {
    let map = selector.and_then(Value::as_object);
    let dim = |single: &str, plural: &str, actual: Option<&str>| {
        selector_dim(map, single, plural, actual)
    };
    let tool_single = map
        .and_then(|m| m.get("toolName"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let tool_many = list_values(map.and_then(|m| m.get("toolNames")));
    let tool_values: Vec<&str> = [
        Some(ctx.tool_name.as_str()),
        ctx.upstream_tool_name.as_deref(),
    ]
    .into_iter()
    .flatten()
    .filter(|s| !s.is_empty())
    .collect();
    let tool_ok = (tool_single.is_none()
        || tool_single.is_some_and(|single| tool_values.contains(&single)))
        && (tool_many.is_empty() || tool_many.iter().any(|m| tool_values.contains(&m.as_str())));
    tool_ok
        && dim("actorType", "actorTypes", Some(&ctx.actor_type))
        && dim("agentId", "agentIds", ctx.agent_id.as_deref())
        && dim("projectId", "projectIds", ctx.project_id.as_deref())
        && dim("routineId", "routineIds", ctx.routine_id.as_deref())
        && dim("issueId", "issueIds", ctx.issue_id.as_deref())
        && dim("gatewayId", "gatewayIds", ctx.gateway_id.as_deref())
        && dim(
            "applicationId",
            "applicationIds",
            ctx.application_id.as_deref(),
        )
        && dim(
            "connectionId",
            "connectionIds",
            ctx.connection_id.as_deref(),
        )
        && dim(
            "catalogEntryId",
            "catalogEntryIds",
            ctx.catalog_entry_id.as_deref(),
        )
        && dim(
            "applicationKey",
            "applicationKeys",
            ctx.application_key.as_deref(),
        )
        && dim(
            "providerType",
            "providerTypes",
            ctx.provider_type.as_deref(),
        )
        && dim("riskLevel", "riskLevels", ctx.risk_level.as_deref())
}

/// TS `timeWindowMatches` (:497-522), all UTC.
fn time_window_matches(window: &Value, now: OffsetDateTime) -> bool {
    let start_at = value_str_field(window, "startAt").and_then(parse_iso);
    let end_at = value_str_field(window, "endAt").and_then(parse_iso);
    if start_at.is_some_and(|start| now < start) {
        return false;
    }
    if end_at.is_some_and(|end| now > end) {
        return false;
    }
    let days: Vec<i64> = window
        .as_object()
        .and_then(|map| map.get("daysOfWeekUtc"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let n = item.as_f64()?;
                    if n.fract() == 0.0 && (0.0..=6.0).contains(&n) {
                        Some(n as i64)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if !days.is_empty() && !days.contains(&utc_day(now)) {
        return false;
    }
    let start_hour = window
        .as_object()
        .and_then(|map| map.get("startHourUtc"))
        .and_then(Value::as_f64);
    let end_hour = window
        .as_object()
        .and_then(|map| map.get("endHourUtc"))
        .and_then(Value::as_f64);
    if start_hour.is_some() || end_hour.is_some() {
        let start = start_hour.unwrap_or(0.0);
        let end = end_hour.unwrap_or(24.0);
        let hour = f64::from(now.hour());
        if start == end {
            return false;
        }
        if start < end {
            if !(start <= hour && hour < end) {
                return false;
            }
        } else if hour < start && hour >= end {
            return false;
        }
    }
    true
}

fn condition_record(value: Option<&Value>) -> Option<Value> {
    match value {
        Some(Value::Object(map)) if !map.is_empty() => Some(Value::Object(map.clone())),
        _ => None,
    }
}

fn stable_opt(value: Option<&Value>) -> Option<String> {
    value.map(stable_stringify)
}

/// TS `argumentFiltersMatch` (:250-295): null/allowAny
/// pass; populated checks fail closed; final gate needs
/// at least one recognized predicate present.
fn argument_filters_match(
    filters: Option<&Value>,
    arguments_hash: &str,
    arguments: &Value,
) -> bool {
    let Some(filters) = filters else {
        return true;
    };
    if !js_truthy(filters) {
        return true;
    }
    let Some(map) = filters.as_object() else {
        return false;
    };
    if map.get("allowAny").and_then(Value::as_bool) == Some(true) {
        return true;
    }
    let get = |key: &str| map.get(key);
    if let Some(exact) = get("exactHash").filter(|v| js_truthy(v))
        && exact.as_str() != Some(arguments_hash)
    {
        return false;
    }
    let allowed_hashes = get("allowedHashes").and_then(Value::as_array);
    if let Some(hashes) = allowed_hashes
        && !hashes.is_empty()
        && !hashes.iter().any(|h| h.as_str() == Some(arguments_hash))
    {
        return false;
    }
    if let Some(record) = get("fieldEquals").and_then(Value::as_object) {
        for (path, expected) in record {
            if stable_opt(read_path(arguments, path)) != Some(stable_stringify(expected)) {
                return false;
            }
        }
    }
    if let Some(record) = get("fieldNotEquals").and_then(Value::as_object) {
        for (path, expected) in record {
            if stable_opt(read_path(arguments, path)) == Some(stable_stringify(expected)) {
                return false;
            }
        }
    }
    if let Some(record) = get("fieldIn").and_then(Value::as_object) {
        for (path, allowed) in record {
            let actual = stable_opt(read_path(arguments, path));
            let Some(allowed_items) = allowed.as_array() else {
                return false;
            };
            if !allowed_items
                .iter()
                .any(|candidate| stable_opt(Some(candidate)) == actual)
            {
                return false;
            }
        }
    }
    if let Some(record) = get("fieldMatches").and_then(Value::as_object) {
        for (path, pattern_value) in record {
            let Some(actual) = read_path(arguments, path).and_then(Value::as_str) else {
                return false;
            };
            let pattern = match pattern_value {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return false,
            };
            if !js_regex_test(&pattern, actual) {
                return false;
            }
        }
    }
    for path in list_values(get("fieldExists")) {
        if read_path(arguments, &path).is_none() {
            return false;
        }
    }
    for path in list_values(get("fieldAbsent")) {
        if read_path(arguments, &path).is_some() {
            return false;
        }
    }
    get("exactHash").is_some_and(js_truthy)
        || allowed_hashes.is_some_and(|hashes| !hashes.is_empty())
        || get("fieldEquals").is_some_and(js_truthy)
        || get("fieldNotEquals").is_some_and(js_truthy)
        || get("fieldIn").is_some_and(js_truthy)
        || get("fieldMatches").is_some_and(js_truthy)
        || !list_values(get("fieldExists")).is_empty()
        || !list_values(get("fieldAbsent")).is_empty()
}

/// TS `argumentConditionMatches` (:473-483): policy-path
/// filters carry no hashes; empty subrecords drop out.
fn argument_condition_matches(record: &Value, ctx: &DecideCtx) -> bool {
    let mut filters = serde_json::Map::new();
    for key in ["fieldEquals", "fieldNotEquals", "fieldIn", "fieldMatches"] {
        if let Some(sub) = record.as_object().and_then(|map| map.get(key))
            && let Some(clean) = condition_record(Some(sub))
        {
            filters.insert(key.to_owned(), clean);
        }
    }
    for key in ["fieldExists", "fieldAbsent"] {
        let values = list_values(record.as_object().and_then(|map| map.get(key)));
        if !values.is_empty() {
            filters.insert(
                key.to_owned(),
                Value::Array(values.into_iter().map(Value::String).collect()),
            );
        }
    }
    argument_filters_match(
        Some(&Value::Object(filters)),
        &ctx.arguments_hash,
        &ctx.arguments,
    )
}

fn ctx_id_missing(id: Option<&str>) -> bool {
    id.is_none_or(|s| s.is_empty())
}

/// TS `evaluatePolicyConditions` (:534-638): fixed group
/// order arguments, actor, context, risk, credentialScope,
/// trustBoundary, timeWindow; first failure discards
/// partial matchedGroups. Returns (matched, groups).
fn evaluate_policy_conditions(
    conditions: Option<&Value>,
    ctx: &DecideCtx,
    now: OffsetDateTime,
) -> (bool, Vec<&'static str>) {
    let Some(map) = conditions.and_then(Value::as_object) else {
        return (true, Vec::new());
    };
    if map.is_empty() {
        return (true, Vec::new());
    }
    let mut groups: Vec<&'static str> = Vec::new();
    // (a) arguments (args alias only when arguments nullish;
    // empty/non-record arguments record skips the group).
    let raw_args = map
        .get("arguments")
        .filter(|v| !v.is_null())
        .or_else(|| map.get("args"));
    if let Some(record) = condition_record(raw_args) {
        if !argument_condition_matches(&record, ctx) {
            return (false, Vec::new());
        }
        groups.push("arguments");
    }
    // (b) actor: full selector over the group object.
    if let Some(actor) = map.get("actor").filter(|v| js_truthy(v)) {
        if !selector_matches(Some(actor), ctx) {
            return (false, Vec::new());
        }
        groups.push("actor");
    }
    // (c) context: requires (===true only), then selector.
    if let Some(context) = map.get("context").filter(|v| js_truthy(v)) {
        let field = |key: &str| context.as_object().and_then(|m| m.get(key));
        if bool_condition(field("requireIssue")) == Some(true)
            && ctx_id_missing(ctx.issue_id.as_deref())
        {
            return (false, Vec::new());
        }
        if bool_condition(field("requireProject")) == Some(true)
            && ctx_id_missing(ctx.project_id.as_deref())
        {
            return (false, Vec::new());
        }
        if bool_condition(field("requireRoutine")) == Some(true)
            && ctx_id_missing(ctx.routine_id.as_deref())
        {
            return (false, Vec::new());
        }
        if !selector_matches(Some(context), ctx) {
            return (false, Vec::new());
        }
        groups.push("context");
    }
    // (d) risk.
    if let Some(risk) = map.get("risk").filter(|v| js_truthy(v)) {
        let field = |key: &str| risk.as_object().and_then(|m| m.get(key));
        let levels: Vec<&'static str> = list_values(field("levels"))
            .iter()
            .filter_map(|level| as_tool_risk_level_str(level))
            .collect();
        let ctx_risk = ctx.risk_level.as_deref().filter(|s| !s.is_empty());
        if !levels.is_empty() && !ctx_risk.is_some_and(|risk_level| levels.contains(&risk_level)) {
            return (false, Vec::new());
        }
        if let Some(max) = as_tool_risk_level(field("max"))
            && risk_rank(ctx.risk_level.as_deref()) > risk_rank(Some(max))
        {
            return (false, Vec::new());
        }
        let derived_write = matches!(
            ctx.risk_level.as_deref(),
            Some("write" | "destructive" | "medium" | "high" | "critical")
        );
        if let Some(want) = bool_condition(field("isWrite"))
            && derived_write != want
        {
            return (false, Vec::new());
        }
        let derived_destructive = matches!(
            ctx.risk_level.as_deref(),
            Some("destructive" | "high" | "critical")
        );
        if let Some(want) = bool_condition(field("isDestructive"))
            && derived_destructive != want
        {
            return (false, Vec::new());
        }
        groups.push("risk");
    }
    // (e) credentialScope: full selector, then provider subset.
    if let Some(scope) = map.get("credentialScope").filter(|v| js_truthy(v)) {
        if !selector_matches(Some(scope), ctx) {
            return (false, Vec::new());
        }
        let subset = credential_subset(scope);
        if !store_selector_matches_subset(&subset, ctx) {
            return (false, Vec::new());
        }
        groups.push("credentialScope");
    }
    // (f) trustBoundary: subset selector + provider gates.
    if let Some(boundary) = map.get("trustBoundary").filter(|v| js_truthy(v)) {
        let subset = credential_subset(boundary);
        if !store_selector_matches_subset(&subset, ctx) {
            return (false, Vec::new());
        }
        let field = |key: &str| boundary.as_object().and_then(|m| m.get(key));
        if bool_condition(field("remoteHttpOnly")) == Some(true)
            && ctx.provider_type.as_deref() != Some("mcp_remote_http")
        {
            return (false, Vec::new());
        }
        if bool_condition(field("paperclipSelfOnly")) == Some(true)
            && ctx.provider_type.as_deref() != Some("paperclip_self")
        {
            return (false, Vec::new());
        }
        groups.push("trustBoundary");
    }
    // (g) timeWindow.
    if let Some(window) = map.get("timeWindow").filter(|v| js_truthy(v)) {
        if !time_window_matches(window, now) {
            return (false, Vec::new());
        }
        groups.push("timeWindow");
    }
    (true, groups)
}

/// The {applicationKey(s), providerType(s)} subset object
/// TS builds for credentialScope/trustBoundary checks.
fn credential_subset(group: &Value) -> Value {
    let get = |key: &str| {
        group
            .as_object()
            .and_then(|map| map.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    json!({
        "applicationKey": get("applicationKey"),
        "applicationKeys": get("applicationKeys"),
        "providerType": get("providerType"),
        "providerTypes": get("providerTypes"),
    })
}

fn store_selector_matches_subset(subset: &Value, ctx: &DecideCtx) -> bool {
    let map = subset.as_object();
    selector_dim(
        map,
        "applicationKey",
        "applicationKeys",
        ctx.application_key.as_deref(),
    ) && selector_dim(
        map,
        "providerType",
        "providerTypes",
        ctx.provider_type.as_deref(),
    )
}

/// TS `profileEntryMatches` (:695-704): single-dimension
/// equality (tool_name vs ctx.toolName only), then entry
/// conditions. No schema veto on this path.
fn profile_entry_matches(
    entry: &ToolProfileEntryRow,
    ctx: &DecideCtx,
    now: OffsetDateTime,
) -> bool {
    let uuid_eq = |id: Option<Uuid>, ctx_id: &Option<String>| id.map(|u| u.to_string()) == *ctx_id;
    let selected = match entry.selector_type.as_str() {
        "application" => uuid_eq(entry.application_id, &ctx.application_id),
        "connection" => uuid_eq(entry.connection_id, &ctx.connection_id),
        "catalog_entry" => uuid_eq(entry.catalog_entry_id, &ctx.catalog_entry_id),
        "tool_name" => entry.tool_name.as_deref() == Some(ctx.tool_name.as_str()),
        "risk_level" => entry.risk_level.as_deref() == ctx.risk_level.as_deref(),
        _ => false,
    };
    if !selected {
        return false;
    }
    let conditions = entry
        .conditions
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
        .filter(|v| v.is_object());
    evaluate_policy_conditions(conditions.as_ref(), ctx, now).0
}

/// TS `targetMatches` (:706-714).
fn target_matches(binding: &ToolProfileBindingRow, ctx: &DecideCtx) -> bool {
    let want = match binding.target_type.as_str() {
        "company" => Some(ctx.company_id.to_string()),
        "agent" => ctx.agent_id.clone(),
        "project" => ctx.project_id.clone(),
        "routine" => ctx.routine_id.clone(),
        "issue" => ctx.issue_id.clone(),
        "gateway" => ctx.gateway_id.clone(),
        _ => return false,
    };
    want.as_deref() == Some(binding.target_id.as_str())
}

// -- rate-limit / trust-rule / grant helpers (Q7/Q8) ----

/// CamelCase ToolPolicy row JSON (types :935-950).
pub(crate) fn policy_json(policy: &ToolPolicyRow) -> Value {
    json!({
        "id": policy.id.to_string(),
        "companyId": policy.company_id.to_string(),
        "name": policy.name,
        "description": policy.description,
        "policyType": policy.policy_type,
        "priority": policy.priority,
        "enabled": policy.enabled,
        "selectors": policy.selectors,
        "conditions": policy.conditions,
        "config": policy.config,
        "createdByAgentId": policy.created_by_agent_id.map(|u| u.to_string()),
        "createdByUserId": policy.created_by_user_id,
        "createdAt": policy.created_at,
        "updatedAt": policy.updated_at,
    })
}

fn rate_policy_version_hash(policy: &ToolPolicyRow) -> String {
    sha256_hex(&stable_stringify(&policy_json(policy)))
}

struct RateRule {
    limit: i64,
    window_seconds: i64,
    key_by: Vec<String>,
}

/// TS `rateLimitRule` (:716-729): raw = config.rateLimit
/// record else flat config; numeric limit/window > 0
/// floored; keyBy strings only.
fn rate_limit_rule(config: Option<&Value>) -> Option<RateRule> {
    let config_map = config.and_then(Value::as_object)?;
    let raw: &serde_json::Map<String, Value> = match config_map.get("rateLimit") {
        Some(Value::Object(nested)) => nested,
        _ => config_map,
    };
    let positive = |key: &str| -> Option<i64> {
        let n = raw.get(key).and_then(Value::as_f64)?;
        if n > 0.0 && n.is_finite() {
            Some(n.floor() as i64)
        } else {
            None
        }
    };
    let limit = positive("limit")?;
    let window_seconds = positive("windowSeconds")?;
    if limit <= 0 || window_seconds <= 0 {
        return None;
    }
    let key_by = raw
        .get("keyBy")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    Some(RateRule {
        limit,
        window_seconds,
        key_by,
    })
}

/// TS `windowKind` (:811-816).
fn rate_window_kind(window_seconds: i64) -> &'static str {
    if window_seconds <= 60 {
        "minute"
    } else if window_seconds <= 3600 {
        "hour"
    } else if window_seconds <= 86_400 {
        "day"
    } else {
        "month"
    }
}

/// TS `windowStart` (:818-820): epoch-aligned fixed bucket.
fn rate_window_start_ms(now_ms: i64, window_seconds: i64) -> i64 {
    let width = window_seconds * 1000;
    now_ms.div_euclid(width) * width
}

/// TS `rateBucket` (:822-831).
fn rate_bucket(rule: &RateRule, ctx: &DecideCtx) -> String {
    const DEFAULT_KEY_BY: [&str; 4] = ["company", "agent", "connection", "tool"];
    let parts: Vec<&str> = if rule.key_by.is_empty() {
        DEFAULT_KEY_BY.to_vec()
    } else {
        rule.key_by.iter().map(String::as_str).collect()
    };
    parts
        .into_iter()
        .map(|part| match part {
            "company" => format!("company:{}", ctx.company_id),
            "agent" => format!("agent:{}", ctx.agent_id.as_deref().unwrap_or("none")),
            "application" => format!(
                "application:{}",
                ctx.application_id.as_deref().unwrap_or("none")
            ),
            "connection" => format!(
                "connection:{}",
                ctx.connection_id.as_deref().unwrap_or("none")
            ),
            _ => format!("tool:{}", ctx.tool_name),
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// config.trustRule record clone (TS trustRuleConfig).
fn trust_rule_of(policy: &ToolPolicyRow) -> Option<Value> {
    policy
        .config
        .as_ref()
        .and_then(|config| config.as_object())
        .and_then(|map| map.get("trustRule"))
        .filter(|v| v.is_object())
        .cloned()
}

/// TS `trustRuleIsActive` (:310-319): revoked -> false;
/// parseable expiresAt <= now -> false; invalid expiry
/// stays active.
fn trust_rule_is_active(rule: &Value, now: OffsetDateTime) -> bool {
    if rule.get("revokedAt").is_some_and(js_truthy) {
        return false;
    }
    let expired = match rule.get("expiresAt") {
        Some(Value::String(text)) => {
            matches!(parse_iso(text), Some(expiry) if expiry <= now)
        }
        Some(Value::Number(n)) => n.as_f64().is_some_and(|ms| {
            matches!(
                OffsetDateTime::from_unix_timestamp_nanos((ms * 1_000_000.0) as i128),
                Ok(expiry) if expiry <= now
            )
        }),
        _ => false,
    };
    !expired
}

/// TS `trustRuleNeedsReview` (:297-308).
fn trust_rule_needs_review(rule: &Value, ctx: &DecideCtx) -> bool {
    if ctx_id_missing(ctx.catalog_entry_id.as_deref()) {
        return false;
    }
    if matches!(
        ctx.catalog_status.as_deref(),
        Some("quarantined") | Some("removed")
    ) {
        return true;
    }
    let stored_version = value_str_field(rule, "catalogVersionHash").filter(|s| !s.is_empty());
    let stored_schema = value_str_field(rule, "schemaHash").filter(|s| !s.is_empty());
    let version_differs = stored_version.is_some()
        && ctx
            .catalog_version_hash
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        && stored_version != ctx.catalog_version_hash.as_deref();
    let schema_differs = stored_schema.is_some()
        && ctx
            .catalog_schema_hash
            .as_deref()
            .is_some_and(|s| !s.is_empty())
        && stored_schema != ctx.catalog_schema_hash.as_deref();
    version_differs || schema_differs
}

const TOOL_GRANT_TARGET_SCOPE_KEYS: [&str; 11] = [
    "allow",
    "toolName",
    "toolNames",
    "catalogEntryId",
    "catalogEntryIds",
    "connectionId",
    "connectionIds",
    "applicationId",
    "applicationIds",
    "applicationKey",
    "applicationKeys",
];

/// TS `isToolTargetedGrant` (:846-848).
fn is_tool_targeted_grant(scope: &Value) -> bool {
    scope.as_object().is_some_and(|map| {
        map.keys()
            .any(|key| TOOL_GRANT_TARGET_SCOPE_KEYS.contains(&key.as_str()))
    })
}

/// TS `scopeAllowsTool` (:850-880): null/empty allow-all;
/// `allow` list must name the tool/connection/application;
/// remaining keys fail closed on unknown shapes, then
/// selector matching.
fn scope_allows_tool(scope: &Value, ctx: &DecideCtx) -> bool {
    if scope.is_null() {
        return true;
    }
    let Some(map) = scope.as_object() else {
        return false;
    };
    if map.is_empty() {
        return true;
    }
    if let Some(allow) = map.get("allow") {
        let values: Vec<&Value> = match allow {
            Value::String(_) => vec![allow],
            Value::Array(items) => items.iter().collect(),
            _ => return false,
        };
        if values.is_empty()
            || !values
                .iter()
                .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty()))
        {
            return false;
        }
        let mut targets: Vec<String> = vec![format!("tool:{}", ctx.tool_name)];
        if let Some(up) = ctx.upstream_tool_name.as_deref().filter(|s| !s.is_empty()) {
            targets.push(format!("tool:{up}"));
        }
        if let Some(conn) = ctx.connection_id.as_deref().filter(|s| !s.is_empty()) {
            targets.push(format!("connection:{conn}"));
        }
        if let Some(app) = ctx.application_id.as_deref().filter(|s| !s.is_empty()) {
            targets.push(format!("application:{app}"));
        }
        let named = values
            .iter()
            .filter_map(|v| v.as_str())
            .any(|v| targets.iter().any(|t| t == v));
        if !named {
            return false;
        }
    }
    const SINGULARS: [&str; 13] = [
        "actorType",
        "agentId",
        "projectId",
        "routineId",
        "issueId",
        "gatewayId",
        "applicationId",
        "connectionId",
        "catalogEntryId",
        "applicationKey",
        "providerType",
        "toolName",
        "riskLevel",
    ];
    for (key, value) in map {
        if key == "allow" {
            continue;
        }
        if SINGULARS.contains(&key.as_str()) {
            if !value.as_str().is_some_and(|s| !s.trim().is_empty()) {
                return false;
            }
        } else if key.ends_with('s') && SINGULARS.iter().any(|one| *one == &key[..key.len() - 1]) {
            let Some(items) = value.as_array() else {
                return false;
            };
            if items.is_empty()
                || !items
                    .iter()
                    .all(|item| item.as_str().is_some_and(|s| !s.trim().is_empty()))
            {
                return false;
            }
        } else {
            return false;
        }
    }
    let rest: Value = Value::Object(
        map.iter()
            .filter(|(key, _)| *key != "allow")
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect(),
    );
    selector_matches(Some(&rest), ctx)
}

// -- loadContext (W3-19 Q6 step 1) -----------------------

struct LoadedCtx {
    ctx: Option<DecideCtx>,
    redaction: Redaction,
    deny: Option<Value>,
}

fn early_deny(reason_code: &str, explanation: &str, redaction: &Redaction) -> Value {
    json!({
        "decision": "deny",
        "allowed": false,
        "reasonCode": reason_code,
        "explanation": explanation,
        "effectiveProfileIds": [],
        "matchedPolicyIds": [],
        "redactionPlan": redaction.plan,
    })
}

fn deny_ctx(redaction: &Redaction, reason_code: &str, explanation: &str) -> LoadedCtx {
    LoadedCtx {
        ctx: None,
        redaction: Redaction {
            summary: redaction.summary.clone(),
            plan: redaction.plan.clone(),
            redacted: redaction.redacted.clone(),
        },
        deny: Some(early_deny(reason_code, explanation, redaction)),
    }
}

fn truthy_id(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|s| !s.is_empty())
}

fn input_uuid(value: &Option<String>) -> Option<Uuid> {
    value.as_deref().and_then(|s| Uuid::parse_str(s).ok())
}

/// TS `toolRequestIdentityHash` (tool-content-guards
/// :93-102): sensitive arguments -> HMAC with the signing
/// secret (env; U2 default: without a secret the
/// redaction sha256 is used, self-consistent in-Rust).
pub(crate) fn tool_request_identity_hash(arguments: &Value, summary: &Value) -> String {
    let canonical = stable_stringify(arguments);
    let fallback = summary
        .get("sha256")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let secret = std::env::var("PAPERCLIP_TOOL_ACTION_SIGNING_SECRET")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let Some(secret) = secret else {
        return fallback;
    };
    let sensitive = value_has_secret(&canonical)
        || canonical.contains("X-Amz-Signature")
        || summary
            .get("redactedFields")
            .and_then(Value::as_array)
            .is_some_and(|fields| !fields.is_empty());
    if !sensitive {
        return sha256_hex(&canonical);
    }
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(b"paperclip:tool-request-identity:v1\0");
    mac.update(canonical.as_bytes());
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Port of `loadContext` (:1079-1295). Store reads are
/// handler-owned; early denies carry empty profile/policy
/// ids and bypass policies entirely.
async fn load_context(
    store: &paperclip_db::Store,
    input: &DecideInput,
    _now: OffsetDateTime,
) -> Result<LoadedCtx, paperclip_db::StoreError> {
    let arguments = if input.arguments.is_null() {
        json!({})
    } else {
        input.arguments.clone()
    };
    let redaction = summarize_and_redact(&arguments);
    let run = input.run.clone().unwrap_or_default();
    let mut agent_id: Option<String> = input.agent_id.clone().or_else(|| {
        if input.actor_type == "agent" {
            Some(input.actor_id.clone())
        } else {
            None
        }
    });
    let mut issue_id = run.issue_id.clone();
    let mut project_id = run.project_id.clone();
    let mut routine_id = run.routine_id.clone();

    // 1. Agent existence (agent actors only).
    if input.actor_type == "agent" {
        let lookup = agent_id.clone().unwrap_or_default();
        let found = match Uuid::parse_str(&lookup) {
            Ok(uuid) => store
                .get_agent(uuid)
                .await
                .ok()
                .filter(|agent| agent.company_id == input.company_id),
            Err(_) => None,
        };
        match found {
            Some(agent) => agent_id = Some(agent.id.to_string()),
            None => {
                return Ok(deny_ctx(
                    &redaction,
                    "deny_missing_agent",
                    "Authenticated agent was not found in the company.",
                ));
            }
        }
    }

    // 2. Originating-agent check (raw actorId compare).
    let originating = run.originating_agent_id.clone().filter(|s| !s.is_empty());
    if let Some(origin) = &originating
        && (input.actor_type != "agent" || &input.actor_id != origin)
    {
        return Ok(deny_ctx(
            &redaction,
            "deny_run_context_mismatch",
            "Run origin does not match the authenticated actor.",
        ));
    }

    // 3. Heartbeat-run snapshot validation.
    if truthy_id(&run.heartbeat_run_id) {
        let run_uuid = input_uuid(&run.heartbeat_run_id);
        let run_row = match run_uuid {
            Some(uuid) => store.get_run(uuid).await.ok(),
            None => None,
        };
        let Some(run_row) = run_row else {
            return Ok(deny_ctx(
                &redaction,
                "deny_run_context_mismatch",
                "Supplied run context does not match the authenticated actor.",
            ));
        };
        let agent_mismatch = run_row.company_id != input.company_id
            || (input.actor_type == "agent"
                && Some(run_row.agent_id.to_string())
                    != originating.clone().or_else(|| agent_id.clone()));
        if agent_mismatch {
            return Ok(deny_ctx(
                &redaction,
                "deny_run_context_mismatch",
                "Supplied run context does not match the authenticated actor.",
            ));
        }
        if originating.is_none() {
            agent_id = Some(run_row.agent_id.to_string());
        }
        let snapshot = match run_uuid {
            Some(uuid) => store.get_run_context_snapshot(uuid).await.ok().flatten(),
            None => None,
        };
        let snap_str = |key: &str| {
            snapshot
                .as_ref()
                .and_then(Value::as_object)
                .and_then(|map| map.get(key))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        // U3: Rust has no native_issue_id column; bound
        // issue = issue_id column, else trimmed snapshot
        // issueId, else trimmed snapshot taskId.
        let bound_issue = run_row
            .issue_id
            .map(|u| u.to_string())
            .or_else(|| {
                snap_str("issueId")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| {
                snap_str("taskId")
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            });
        let run_issue = non_blank_string(bound_issue);
        let run_project = non_blank_string(snap_str("projectId"));
        let run_routine = non_blank_string(snap_str("routineId"));
        let both_present_mismatch = |supplied: &Option<String>, stored: &Option<String>| {
            supplied.as_deref().is_some_and(|s| !s.is_empty())
                && stored.is_some()
                && supplied != stored
        };
        if both_present_mismatch(&issue_id, &run_issue)
            || both_present_mismatch(&project_id, &run_project)
            || both_present_mismatch(&routine_id, &run_routine)
        {
            return Ok(deny_ctx(
                &redaction,
                "deny_run_context_mismatch",
                "Supplied run context does not match the stored heartbeat context.",
            ));
        }
        if run_issue.is_some() {
            issue_id = run_issue;
        }
        if run_project.is_some() {
            project_id = run_project;
        }
        if run_routine.is_some() {
            routine_id = run_routine;
        }
    }

    // 4. Issue validation + project fill.
    if truthy_id(&issue_id) {
        let issue = match input_uuid(&issue_id) {
            Some(uuid) => store.get_issue(uuid).await.ok(),
            None => None,
        };
        let Some(issue) = issue.filter(|i| i.company_id == input.company_id) else {
            return Ok(deny_ctx(
                &redaction,
                "deny_company_boundary",
                "Issue context is outside the company.",
            ));
        };
        if truthy_id(&project_id) && project_id != issue.project_id.map(|u| u.to_string()) {
            return Ok(deny_ctx(
                &redaction,
                "deny_run_context_mismatch",
                "Project context does not match the issue context.",
            ));
        }
        if project_id.is_none() {
            project_id = issue.project_id.map(|u| u.to_string());
        }
    }

    // 5. Project validation.
    if truthy_id(&project_id) {
        let found = match input_uuid(&project_id) {
            Some(uuid) => store
                .get_project(uuid)
                .await
                .ok()
                .filter(|project| project.company_id == input.company_id),
            None => None,
        };
        if found.is_none() {
            return Ok(deny_ctx(
                &redaction,
                "deny_company_boundary",
                "Project context is outside the company.",
            ));
        }
    }

    // 6. Routine validation.
    if truthy_id(&routine_id) {
        let found = match input_uuid(&routine_id) {
            Some(uuid) => store.get_routine(uuid).await.ok().filter(|routine| {
                routine.get("companyId").and_then(Value::as_str)
                    == Some(input.company_id.to_string().as_str())
            }),
            None => None,
        };
        if found.is_none() {
            return Ok(deny_ctx(
                &redaction,
                "deny_company_boundary",
                "Routine context is outside the company.",
            ));
        }
    }

    // 7. Request-derived locals.
    let mut application_id = input.application_id.clone();
    let mut connection_id = input.connection_id.clone();
    let mut catalog_entry_id = input.catalog_entry_id.clone();
    let mut catalog_status: Option<String> = None;
    let mut catalog_version_hash: Option<String> = None;
    let mut catalog_schema_hash: Option<String> = None;
    let mut risk_level: Option<String> = input
        .risk_level
        .as_deref()
        .and_then(as_tool_risk_level_str)
        .map(str::to_owned);
    let mut upstream_tool_name = input.upstream_tool_name.clone();
    let mut application_key = input.application_key.clone();
    let mut connection_transport: Option<String> = None;
    let mut agent_access_configured = false;
    let mut application_type: Option<String> = None;

    // 8. Catalog-entry resolution.
    if truthy_id(&catalog_entry_id) {
        let entry = match input_uuid(&catalog_entry_id) {
            Some(uuid) => store
                .list_company_catalog_entries(input.company_id)
                .await?
                .into_iter()
                .find(|row| row.id == uuid),
            None => None,
        };
        let Some(entry) = entry else {
            return Ok(deny_ctx(
                &redaction,
                "deny_missing_tool",
                "Requested tool is not in the company catalog.",
            ));
        };
        connection_id = Some(entry.connection_id.to_string());
        risk_level = Some(entry.risk_level.clone());
        catalog_status = Some(entry.status.clone());
        catalog_version_hash = Some(entry.version_hash.clone());
        catalog_schema_hash = entry.schema_hash.clone();
        if entry.application_id.is_some() {
            application_id = entry.application_id.map(|u| u.to_string());
        }
        if upstream_tool_name.is_none() {
            upstream_tool_name = Some(entry.tool_name.clone());
        }
        catalog_entry_id = Some(entry.id.to_string());
    } else if truthy_id(&connection_id) {
        let entries = match input_uuid(&connection_id) {
            Some(uuid) => {
                store
                    .list_tool_catalog_entries(input.company_id, uuid)
                    .await?
            }
            None => Vec::new(),
        };
        if let Some(entry) = entries
            .into_iter()
            .find(|row| row.name == input.tool_name || row.tool_name == input.tool_name)
        {
            catalog_entry_id = Some(entry.id.to_string());
            if entry.application_id.is_some() {
                application_id = entry.application_id.map(|u| u.to_string());
            }
            risk_level = Some(entry.risk_level.clone());
            if upstream_tool_name.is_none() {
                upstream_tool_name = Some(entry.tool_name.clone());
            }
            catalog_status = Some(entry.status.clone());
            catalog_version_hash = Some(entry.version_hash.clone());
            catalog_schema_hash = entry.schema_hash.clone();
        }
    }

    // 9. Connection fill (overwrites applicationId).
    if truthy_id(&connection_id) {
        let conn = match input_uuid(&connection_id) {
            Some(uuid) => {
                store
                    .get_tool_connection_in_company(input.company_id, uuid)
                    .await?
            }
            None => None,
        };
        let Some(conn) = conn else {
            return Ok(deny_ctx(
                &redaction,
                "deny_company_boundary",
                "Connection is outside the company.",
            ));
        };
        if !conn.enabled || conn.status == "disabled" || conn.status == "archived" {
            return Ok(deny_ctx(
                &redaction,
                "deny_disabled_connection",
                "Connection is disabled.",
            ));
        }
        application_id = Some(conn.application_id.to_string());
        connection_transport = Some(conn.transport.clone());
        agent_access_configured = has_access_marker(&conn);
    }

    // 10. Application fill.
    if truthy_id(&application_id) {
        let app = match input_uuid(&application_id) {
            Some(uuid) => store.get_tool_application(input.company_id, uuid).await?,
            None => None,
        };
        let Some(app) = app else {
            return Ok(deny_ctx(
                &redaction,
                "deny_company_boundary",
                "Application is outside the company.",
            ));
        };
        if app.status == "disabled" {
            return Ok(deny_ctx(
                &redaction,
                "deny_disabled_application",
                "Application is disabled.",
            ));
        }
        if app.status == "archived" {
            return Ok(deny_ctx(
                &redaction,
                "deny_archived_application",
                "Application is archived.",
            ));
        }
        if application_key.is_none() {
            application_key = app.application_key.clone();
        }
        application_type = Some(app.type_.clone());
    }

    // 11. providerType derivation.
    let provider_type = input.provider_type.clone().or_else(|| {
        match (application_type.as_deref(), connection_transport.as_deref()) {
            (Some("mcp_http"), Some("mcp_remote")) => Some("mcp_remote_http".to_owned()),
            (Some("mcp_stdio"), Some("local_stdio")) => Some("mcp_local_stdio".to_owned()),
            _ => None,
        }
    });

    // 12. Success context.
    let arguments_hash = if input.side_effecting {
        tool_request_identity_hash(&arguments, &redaction.summary)
    } else {
        redaction
            .summary
            .get("sha256")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let ctx = DecideCtx {
        company_id: input.company_id,
        actor_type: input.actor_type.clone(),
        actor_id: input.actor_id.clone(),
        agent_id,
        heartbeat_run_id: run.heartbeat_run_id.clone(),
        issue_id,
        project_id,
        routine_id,
        gateway_id: run.gateway_id.clone(),
        gateway_token_id: run.gateway_token_id.clone(),
        gateway_public_id: run.gateway_public_id.clone(),
        client_name: run.client_name.clone(),
        application_id,
        connection_id,
        catalog_entry_id,
        catalog_status,
        catalog_version_hash,
        catalog_schema_hash,
        provider_type,
        connection_transport,
        agent_access_configured,
        application_key,
        upstream_tool_name,
        tool_name: input.tool_name.clone(),
        risk_level,
        arguments_hash,
        arguments,
    };
    Ok(LoadedCtx {
        ctx: Some(ctx),
        redaction,
        deny: None,
    })
}

// -- decide walk (W3-19 Q6-Q9) ---------------------------

#[allow(clippy::too_many_arguments)]
fn decide_value(
    kind: &str,
    reason_code: &str,
    explanation: &str,
    effective_profile_ids: &[String],
    matched_policy_ids: &[String],
    redaction: &Redaction,
    policy_explanation: Option<Value>,
    rate_limit_state: Option<Value>,
) -> Value {
    let mut obj = serde_json::Map::new();
    obj.insert("decision".to_owned(), Value::String(kind.to_owned()));
    obj.insert("allowed".to_owned(), Value::Bool(kind == "allow"));
    obj.insert(
        "reasonCode".to_owned(),
        Value::String(reason_code.to_owned()),
    );
    obj.insert(
        "explanation".to_owned(),
        Value::String(explanation.to_owned()),
    );
    obj.insert(
        "effectiveProfileIds".to_owned(),
        json!(effective_profile_ids),
    );
    obj.insert("matchedPolicyIds".to_owned(), json!(matched_policy_ids));
    obj.insert("redactionPlan".to_owned(), redaction.plan.clone());
    if let Some(pe) = policy_explanation {
        obj.insert("policyExplanation".to_owned(), pe);
    }
    if let Some(state) = rate_limit_state {
        obj.insert("rateLimitState".to_owned(), state);
    }
    Value::Object(obj)
}

struct ConnBoundary {
    installed_for_agent: bool,
    has_managed_profile: bool,
    requires_install: bool,
}

/// TS connectionAccessBoundary wrapper (:1341-1359) +
/// readConnectionAccessBoundaries inputs. None unless
/// agent actor with a connection.
async fn connection_boundary(
    store: &paperclip_db::Store,
    ctx: &DecideCtx,
) -> Result<Option<ConnBoundary>, paperclip_db::StoreError> {
    if ctx.actor_type != "agent" {
        return Ok(None);
    }
    let Some(conn_id) = ctx
        .connection_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return Ok(None);
    };
    let installs = store
        .list_connection_installs(ctx.company_id, conn_id)
        .await?;
    let agent_id = ctx.agent_id.as_deref();
    let installed = installs.iter().any(|install| {
        (install.target_type == "company" && install.target_id == ctx.company_id.to_string())
            || (install.target_type == "agent" && Some(install.target_id.as_str()) == agent_id)
    });
    let managed = store
        .list_active_managed_profiles(ctx.company_id, &[conn_id])
        .await?;
    let has_managed = !managed.is_empty();
    let bound = store
        .profile_ids_with_bindings(
            ctx.company_id,
            &managed.iter().map(|p| p.id).collect::<Vec<_>>(),
        )
        .await?;
    let has_unbound = has_managed && managed.iter().all(|p| !bound.contains(&p.id));
    let requires = connection_requires_install(
        ctx.connection_transport.as_deref(),
        !installs.is_empty(),
        ctx.agent_access_configured,
        has_unbound,
    );
    Ok(Some(ConnBoundary {
        installed_for_agent: installed,
        has_managed_profile: has_managed,
        requires_install: requires,
    }))
}

struct RateState {
    limited: bool,
    count: i64,
    bucket_key: String,
}

/// TS `enforceRateLimit` (:1378-1441): peek reads count
/// without writing; consume is the atomic upsert.
async fn enforce_rate_limit(
    store: &paperclip_db::Store,
    policy: &ToolPolicyRow,
    rule: &RateRule,
    ctx: &DecideCtx,
    consume: bool,
    now: OffsetDateTime,
) -> Result<RateState, paperclip_db::StoreError> {
    let now_ms = (now.unix_timestamp_nanos() / 1_000_000) as i64;
    let start_ms = rate_window_start_ms(now_ms, rule.window_seconds);
    let start_dt = OffsetDateTime::from_unix_timestamp(start_ms.div_euclid(1000)).unwrap_or(now);
    let reset_dt = start_dt + TimeDuration::seconds(rule.window_seconds);
    let kind = rate_window_kind(rule.window_seconds);
    let bucket_key = format!("{}:{}", policy.id, rate_bucket(rule, ctx));
    let window_start = iso_ms(start_dt);
    if consume {
        let remaining = store
            .consume_rate_counter(
                ctx.company_id,
                policy.id,
                &bucket_key,
                kind,
                &window_start,
                &iso_ms(reset_dt),
                rule.limit,
            )
            .await?;
        return Ok(match remaining {
            Some(remaining) => RateState {
                limited: false,
                count: (rule.limit - remaining).max(0),
                bucket_key,
            },
            None => RateState {
                limited: true,
                count: rule.limit,
                bucket_key,
            },
        });
    }
    let row = store
        .peek_rate_counter(ctx.company_id, policy.id, &bucket_key, kind, &window_start)
        .await?;
    let count = row
        .map(|row| (row.limit - row.remaining).max(0))
        .unwrap_or(0);
    Ok(RateState {
        limited: count >= rule.limit,
        count,
        bucket_key,
    })
}

fn profile_permits(
    profile: &ToolProfileRow,
    entries: &[ToolProfileEntryRow],
    ctx: &DecideCtx,
    now: OffsetDateTime,
) -> bool {
    let mut any_include = false;
    for entry in entries {
        if profile_entry_matches(entry, ctx, now) {
            if entry.effect == "exclude" {
                return false;
            }
            if entry.effect == "include" {
                any_include = true;
            }
        }
    }
    profile.default_action == "allow" || any_include
}

/// TS `explicitGrant` (:1361-1376) over
/// principal_permission_grants tools:use rows.
async fn explicit_grant(
    store: &paperclip_db::Store,
    ctx: &DecideCtx,
    tool_targeted_only: bool,
) -> Result<bool, paperclip_db::StoreError> {
    let (principal_type, principal_id): (&str, String) = match ctx.actor_type.as_str() {
        "agent" => match &ctx.agent_id {
            Some(id) => ("agent", id.clone()),
            None => return Ok(false),
        },
        "user" => ("user", ctx.actor_id.clone()),
        _ => return Ok(false),
    };
    if principal_id.is_empty() {
        return Ok(false);
    }
    let grants = store
        .list_principal_grants(ctx.company_id, principal_type, &principal_id)
        .await?;
    Ok(grants
        .iter()
        .filter(|grant| grant.get("permissionKey").and_then(Value::as_str) == Some("tools:use"))
        .any(|grant| {
            let scope = grant.get("scope").cloned().unwrap_or(Value::Null);
            (!tool_targeted_only || is_tool_targeted_grant(&scope))
                && scope_allows_tool(&scope, ctx)
        }))
}

async fn insert_trust_hit_audit(
    store: &paperclip_db::Store,
    ctx: &DecideCtx,
    policy_id: Uuid,
    hit_count: i64,
    redaction: &Redaction,
) -> Result<(), paperclip_db::StoreError> {
    store
        .insert_audit_event(
            ctx.company_id,
            &NewToolAccessAuditEvent {
                gateway_id: ctx
                    .gateway_id
                    .as_deref()
                    .and_then(|gateway| Uuid::parse_str(gateway).ok()),
                gateway_token_id: ctx
                    .gateway_token_id
                    .as_deref()
                    .and_then(|token| Uuid::parse_str(token).ok()),
                gateway_public_id: ctx.gateway_public_id.clone(),
                client_name: ctx.client_name.clone(),
                correlation_id: None,
                connection_id: ctx
                    .connection_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                catalog_entry_id: ctx
                    .catalog_entry_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                actor_type: ctx.actor_type.clone(),
                actor_id: Some(ctx.actor_id.clone()),
                action: "tool_access.trust_rule_used".to_owned(),
                outcome: "success".to_owned(),
                reason_code: Some("allow_trust_rule".to_owned()),
                details: json!({
                    "policyId": policy_id.to_string(),
                    "agentId": ctx.agent_id,
                    "issueId": ctx.issue_id,
                    "runId": ctx.heartbeat_run_id,
                    "toolName": ctx.tool_name,
                    "hitCount": hit_count,
                    "argumentsSummary": redaction.summary,
                }),
            },
        )
        .await?;
    Ok(())
}

pub(crate) struct DecideOutcome {
    pub(crate) decision: Value,
    ctx: Option<DecideCtx>,
    redaction: Redaction,
}

impl DecideOutcome {
    pub(crate) fn ctx_arguments_hash(&self) -> Option<String> {
        self.ctx.as_ref().map(|ctx| ctx.arguments_hash.clone())
    }

    pub(crate) fn ctx_catalog_version_hash(&self) -> Option<String> {
        self.ctx
            .as_ref()
            .and_then(|ctx| ctx.catalog_version_hash.clone())
    }

    pub(crate) fn ctx_catalog_schema_hash(&self) -> Option<String> {
        self.ctx
            .as_ref()
            .and_then(|ctx| ctx.catalog_schema_hash.clone())
    }
}

/// Whether a profile that holds for a call says by name that this tool is left
/// out. It counts also where nothing has to let the tool in (P122).
pub(crate) async fn is_left_out(
    store: &paperclip_db::Store,
    outcome: &DecideOutcome,
) -> Result<bool, paperclip_db::StoreError> {
    let (Some(ctx), Some(profiles)) = (
        &outcome.ctx,
        outcome.decision["effectiveProfileIds"].as_array(),
    ) else {
        return Ok(false);
    };
    let now = OffsetDateTime::now_utc();
    // People know it by its short name.
    let mut short = ctx.clone();
    if let Some(name) = &ctx.upstream_tool_name {
        short.tool_name.clone_from(name);
    }
    for id in profiles.iter().filter_map(Value::as_str) {
        let Ok(id) = Uuid::parse_str(id) else {
            continue;
        };
        let entries = store.list_profile_entries(id).await?;
        let is_out = |entry: &ToolProfileEntryRow| {
            entry.effect == "exclude"
                && [ctx, &short]
                    .iter()
                    .any(|ctx| profile_entry_matches(entry, ctx, now))
        };
        if entries.iter().any(is_out) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Port of `decide` wrapper + `decideInternal`
/// (:1607-1827) minus admitted/shared-rate options
/// (W3-22). `now` is threaded for timeWindow/trust/rate.
pub(crate) async fn decide_tool_access(
    store: &paperclip_db::Store,
    input: &DecideInput,
) -> Result<DecideOutcome, paperclip_db::StoreError> {
    let now = OffsetDateTime::now_utc();
    let loaded = load_context(store, input, now).await?;
    let redaction = loaded.redaction;
    let Some(ctx) = loaded.ctx else {
        return Ok(DecideOutcome {
            decision: loaded.deny.expect("deny decision when no ctx"),
            ctx: None,
            redaction,
        });
    };

    // Step 3: CAB plugin immediate deny (pre-profiles).
    let boundary = connection_boundary(store, &ctx).await?;
    if ctx.actor_type == "agent"
        && truthy_id(&ctx.connection_id)
        && ctx.connection_transport.as_deref() == Some("plugin")
        && !boundary.as_ref().is_some_and(|b| b.installed_for_agent)
    {
        let decision = decide_value(
            "deny",
            "deny_connection_not_installed",
            "This connection is not installed for this agent.",
            &[],
            &[],
            &redaction,
            None,
            None,
        );
        return Ok(DecideOutcome {
            decision,
            ctx: Some(ctx),
            redaction,
        });
    }
    let blocked = boundary
        .as_ref()
        .is_some_and(|b| b.requires_install && !b.installed_for_agent);

    // Step 5: effective profiles (decide flavor; gateway
    // rows absent pre-W3-21 so additive is always on, U9).
    let all_bindings = store
        .list_bindings_for_company_scope(ctx.company_id)
        .await?;
    let filtered: Vec<ToolProfileBindingRow> = all_bindings
        .iter()
        .filter(|binding| target_matches(binding, &ctx))
        .cloned()
        .collect();
    let all_profiles = store.list_tool_profiles(ctx.company_id).await?;
    // W3-21: gateway_only mode (TS effectiveProfiles :1320-1325)
    // selects narrowest bindings only; missing/other-company
    // gateway leaves additive mode on.
    let gateway_mode = match ctx.gateway_id.as_deref().filter(|id| !id.is_empty()) {
        Some(raw) => match Uuid::parse_str(raw) {
            Ok(gateway_id) => store
                .get_gateway_in_company(ctx.company_id, gateway_id)
                .await?
                .map(|gateway| gateway.default_profile_mode),
            Err(_) => None,
        },
        None => None,
    };
    let selection = if gateway_mode.as_deref() == Some("gateway_only") {
        narrowest_scope_bindings(&filtered)
    } else {
        effective_profile_bindings(&filtered, &all_profiles)
    };
    let by_id: HashMap<Uuid, &ToolProfileRow> = all_profiles.iter().map(|p| (p.id, p)).collect();
    let mut active_profiles: Vec<ToolProfileRow> = Vec::new();
    for profile_id in profile_ids_in_binding_order(&selection) {
        if let Some(profile) = by_id.get(&profile_id)
            && profile.status == "active"
        {
            active_profiles.push((*profile).clone());
        }
    }
    let effective_ids: Vec<String> = active_profiles.iter().map(|p| p.id.to_string()).collect();
    let mut entries_by_profile: Vec<Vec<ToolProfileEntryRow>> =
        Vec::with_capacity(active_profiles.len());
    for profile in &active_profiles {
        entries_by_profile.push(store.list_profile_entries(profile.id).await?);
    }

    // Step 6: permitting profiles.
    let permitting: Vec<bool> = if blocked {
        vec![false; active_profiles.len()]
    } else {
        active_profiles
            .iter()
            .zip(&entries_by_profile)
            .map(|(profile, entries)| profile_permits(profile, entries, &ctx, now))
            .collect()
    };
    let permitted_by_profile = permitting.iter().any(|flag| *flag);

    // Step 7: selector match + unsupported-conditions veto.
    let policies = store.list_enabled_policies(ctx.company_id).await?;
    let selected: Vec<&ToolPolicyRow> = policies
        .iter()
        .filter(|policy| selector_matches(Some(&policy.selectors), &ctx))
        .collect();
    for policy in &selected {
        if let Some(conditions) = policy_conditions(policy) {
            let issues = validate_conditions_issues(&conditions);
            if !issues.is_empty() {
                let explanation = json!({
                    "policyId": policy.id.to_string(),
                    "policyType": policy.policy_type,
                    "selectorMatched": true,
                    "conditionsError": issues
                        .iter()
                        .map(|(path, message)| json!({"path": path, "message": message}))
                        .collect::<Vec<_>>(),
                });
                let decision = decide_value(
                    "deny",
                    "deny_policy_block",
                    "Tool access denied because a matching policy uses unsupported runtime conditions.",
                    &effective_ids,
                    &[policy.id.to_string()],
                    &redaction,
                    Some(explanation),
                    None,
                );
                return Ok(DecideOutcome {
                    decision,
                    ctx: Some(ctx),
                    redaction,
                });
            }
        }
    }
    let mut matched_policies: Vec<(&ToolPolicyRow, Vec<&'static str>)> = Vec::new();
    for policy in &selected {
        let (matched, groups) =
            evaluate_policy_conditions(policy_conditions(policy).as_ref(), &ctx, now);
        if matched {
            matched_policies.push((policy, groups));
        }
    }
    let explicit_block: Option<&ToolPolicyRow> = matched_policies
        .iter()
        .find(|(policy, _)| policy.policy_type == "block")
        .map(|(policy, _)| *policy);
    let block_override = |redaction: &Redaction| {
        let block = explicit_block.expect("explicit block present");
        decide_value(
            "deny",
            "deny_policy_block",
            block
                .description
                .as_deref()
                .unwrap_or("Tool access is blocked by policy."),
            &effective_ids,
            &[block.id.to_string()],
            redaction,
            None,
            None,
        )
    };

    // Step 10: ordered walk, first terminal wins.
    let mut consumed: Vec<Value> = Vec::new();
    let mut outcome: Option<Value> = None;
    'walk: for (policy, groups) in &matched_policies {
        let policy_id = policy.id.to_string();
        let explanation = json!({
            "policyId": policy_id,
            "policyType": policy.policy_type,
            "selectorMatched": true,
            "conditionsMatched": groups,
        });
        match policy.policy_type.as_str() {
            "redact" | "validate" => {
                outcome = Some(decide_value(
                    "deny",
                    "deny_policy_block",
                    "Tool access denied because a matching policy uses unsupported runtime semantics.",
                    &effective_ids,
                    &[policy_id],
                    &redaction,
                    Some(explanation),
                    None,
                ));
                break 'walk;
            }
            "block" => {
                outcome = Some(decide_value(
                    "deny",
                    "deny_policy_block",
                    policy
                        .description
                        .as_deref()
                        .unwrap_or("Tool access is blocked by policy."),
                    &effective_ids,
                    &[policy_id],
                    &redaction,
                    Some(explanation),
                    None,
                ));
                break 'walk;
            }
            "rate_limit" => {
                let Some(rule) = rate_limit_rule(policy.config.as_ref()) else {
                    outcome = Some(decide_value(
                        "deny",
                        "deny_policy_block",
                        "Tool access denied because a matching rate-limit policy has invalid runtime config.",
                        &effective_ids,
                        &[policy_id],
                        &redaction,
                        Some(explanation),
                        None,
                    ));
                    break 'walk;
                };
                let state =
                    enforce_rate_limit(store, policy, &rule, &ctx, input.consume_rate_limit, now)
                        .await?;
                if state.limited {
                    let rate_state = json!({
                        "limited": true,
                        "count": state.count,
                        "limit": rule.limit,
                        "windowSeconds": rule.window_seconds,
                        "bucketKey": state.bucket_key,
                    });
                    outcome = Some(decide_value(
                        "rate_limited",
                        "rate_limited",
                        "Tool access rate limit exceeded.",
                        &effective_ids,
                        &[policy_id],
                        &redaction,
                        Some(explanation),
                        Some(rate_state),
                    ));
                    break 'walk;
                }
                if input.consume_rate_limit {
                    consumed.push(json!({
                        "policyId": policy_id,
                        "versionHash": rate_policy_version_hash(policy),
                        "bucketKey": state.bucket_key,
                    }));
                }
            }
            "trust_rule" => {
                if blocked {
                    continue 'walk;
                }
                let Some(rule) = trust_rule_of(policy) else {
                    continue 'walk;
                };
                if !trust_rule_is_active(&rule, now) {
                    continue 'walk;
                }
                if !argument_filters_match(
                    rule.get("argumentFilters"),
                    &ctx.arguments_hash,
                    &ctx.arguments,
                ) {
                    continue 'walk;
                }
                if explicit_block.is_some() {
                    outcome = Some(block_override(&redaction));
                    break 'walk;
                }
                if trust_rule_needs_review(&rule, &ctx) {
                    outcome = Some(decide_value(
                        "require_approval",
                        "requires_review_changed_tool",
                        "Tool definition changed or was quarantined after this trust rule was created; review is required.",
                        &effective_ids,
                        &[policy_id],
                        &redaction,
                        Some(explanation),
                        None,
                    ));
                    break 'walk;
                }
                if input.consume_rate_limit {
                    let hits = store.record_trust_rule_hit(policy.id, &iso_ms(now)).await?;
                    insert_trust_hit_audit(store, &ctx, policy.id, hits, &redaction).await?;
                }
                outcome = Some(decide_value(
                    "allow",
                    "allow_trust_rule",
                    policy
                        .description
                        .as_deref()
                        .unwrap_or("Tool access allowed by trust rule."),
                    &effective_ids,
                    &[policy_id],
                    &redaction,
                    Some(explanation),
                    None,
                ));
                break 'walk;
            }
            "require_approval" => {
                let config = policy.config.as_ref().and_then(Value::as_object);
                let source = config
                    .and_then(|map| map.get("source"))
                    .and_then(Value::as_str);
                if source == Some("app_gallery_finish") && !permitted_by_profile {
                    continue 'walk;
                }
                if source == Some("connection_intent") {
                    if !permitted_by_profile {
                        continue 'walk;
                    }
                    let intent_conn = config
                        .and_then(|map| map.get("connectionId"))
                        .and_then(Value::as_str);
                    let intent_agent = config
                        .and_then(|map| map.get("agentId"))
                        .and_then(Value::as_str);
                    if let (Some(intent_conn), Some(intent_agent)) = (intent_conn, intent_agent) {
                        let expected = format!("connection-intent:{intent_conn}:{intent_agent}");
                        let ok =
                            active_profiles
                                .iter()
                                .zip(&permitting)
                                .any(|(profile, permitted)| {
                                    *permitted
                                        && profile.profile_key == expected
                                        && is_connection_access_profile(profile, Some(intent_conn))
                                });
                        if !ok {
                            continue 'walk;
                        }
                    }
                }
                if blocked {
                    outcome = Some(if explicit_block.is_some() {
                        block_override(&redaction)
                    } else {
                        decide_value(
                            "deny",
                            "deny_connection_not_installed",
                            "This connection is not installed for this agent.",
                            &effective_ids,
                            &[],
                            &redaction,
                            None,
                            None,
                        )
                    });
                    break 'walk;
                }
                if source == Some("connection_intent") && explicit_block.is_some() {
                    outcome = Some(block_override(&redaction));
                    break 'walk;
                }
                outcome = Some(decide_value(
                    "require_approval",
                    "requires_approval_policy",
                    policy
                        .description
                        .as_deref()
                        .unwrap_or("Tool access requires approval."),
                    &effective_ids,
                    &[policy_id],
                    &redaction,
                    Some(explanation),
                    None,
                ));
                break 'walk;
            }
            "allow" => {
                outcome = Some(decide_value(
                    "allow",
                    "allow_policy",
                    "Tool access allowed by policy.",
                    &effective_ids,
                    &[policy_id],
                    &redaction,
                    Some(explanation),
                    None,
                ));
                break 'walk;
            }
            _ => continue 'walk,
        }
    }

    // Steps 11-14: grant fallback, install denial,
    // profile allow, deny_default.
    if outcome.is_none() {
        let governed = ctx.actor_type == "agent"
            && truthy_id(&ctx.connection_id)
            && (boundary
                .as_ref()
                .is_some_and(|b| b.requires_install || b.has_managed_profile)
                || active_profiles.iter().any(|profile| {
                    is_connection_access_profile(profile, ctx.connection_id.as_deref())
                })
                || entries_by_profile.iter().flatten().any(|entry| {
                    entry.connection_id.map(|u| u.to_string()) == ctx.connection_id
                        || profile_entry_matches(entry, &ctx, now)
                }));
        let granted = explicit_grant(store, &ctx, governed).await?;
        outcome = Some(if granted {
            decide_value(
                "allow",
                "allow_explicit_grant",
                "Tool access allowed by explicit grant.",
                &effective_ids,
                &[],
                &redaction,
                None,
                None,
            )
        } else if blocked {
            decide_value(
                "deny",
                "deny_connection_not_installed",
                "This connection is not installed for this agent.",
                &effective_ids,
                &[],
                &redaction,
                None,
                None,
            )
        } else if permitting.iter().any(|flag| *flag) {
            decide_value(
                "allow",
                "allow_profile",
                "Tool access allowed by effective profile.",
                &effective_ids,
                &[],
                &redaction,
                None,
                None,
            )
        } else {
            decide_value(
                "deny",
                "deny_default",
                "No effective tool profile, grant, or allow policy permits this call.",
                &effective_ids,
                &[],
                &redaction,
                None,
                None,
            )
        });
    }

    // Wrapper: attach consumedRateAdmissions iff non-empty.
    let mut decision = outcome.expect("walk or post-loop always decides");
    if !consumed.is_empty() {
        let mut obj = decision.as_object().cloned().unwrap_or_default();
        let mut explanation = obj
            .get("policyExplanation")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        explanation.insert("consumedRateAdmissions".to_owned(), Value::Array(consumed));
        obj.insert("policyExplanation".to_owned(), Value::Object(explanation));
        decision = Value::Object(obj);
    }
    Ok(DecideOutcome {
        decision,
        ctx: Some(ctx),
        redaction,
    })
}

// -- policy route bodies + shape asserts (W3-19 Q4/Q5) --

const POLICY_NAME_422: &str = "name must be 1..160 characters";
const POLICY_DESCRIPTION_422: &str = "description must be at most 4000 characters";
const POLICY_TYPE_422: &str = "Invalid option: expected one of \"allow\"|\"block\"|\"require_approval\"|\"trust_rule\"|\"rate_limit\"";
const POLICY_PRIORITY_422: &str = "priority must be an integer between 0 and 10000";
const POLICY_ENABLED_422: &str = "enabled must be a boolean";
const POLICY_SELECTORS_422: &str = "selectors must be an object";
const POLICY_CONDITIONS_422: &str = "conditions must be an object";
const POLICY_CONFIG_422: &str = "config must be an object";
const POLICY_AT_LEAST_ONE_422: &str = "At least one tool policy field is required";
const POLICY_IDS_422: &str = "policyIds must be an array of 1..500 resource identifiers";
const POLICY_REASON_422: &str = "reason must be at most 1000 characters";

const TOOL_POLICY_TYPES: [&str; 5] = [
    "allow",
    "block",
    "require_approval",
    "trust_rule",
    "rate_limit",
];

fn body_object(body: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("Request body must be an object"))
}

fn req_trim_string(
    body: &serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    message: &str,
) -> Result<String, ApiError> {
    match body.get(key).and_then(Value::as_str) {
        Some(text) => {
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if (min..=max).contains(&len) {
                Ok(trimmed.to_owned())
            } else {
                Err(ApiError::validation(message))
            }
        }
        None => Err(ApiError::validation(message)),
    }
}

fn opt_trim_nullable(
    body: &serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
    message: &str,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if (min..=max).contains(&len) {
                Ok(Some(trimmed.to_owned()))
            } else {
                Err(ApiError::validation(message))
            }
        }
        Some(_) => Err(ApiError::validation(message)),
    }
}

fn opt_guid_nullable(
    body: &serde_json::Map<String, Value>,
    key: &str,
    message: &str,
) -> Result<Option<String>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if is_guid(text) => Ok(Some(text.clone())),
        _ => Err(ApiError::validation(message)),
    }
}

fn int_in_range(value: &Value, min: i64, max: i64) -> Option<i64> {
    let n = value.as_f64()?;
    if n.fract() == 0.0 && n >= min as f64 && n <= max as f64 {
        Some(n as i64)
    } else {
        None
    }
}

fn record_or_null(
    body: &serde_json::Map<String, Value>,
    key: &str,
    message: &str,
) -> Result<Option<Value>, ApiError> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v.clone())),
        Some(_) => Err(ApiError::validation(message)),
    }
}

struct PolicyCreateBody {
    name: String,
    description: Option<String>,
    policy_type: String,
    priority: i64,
    enabled: bool,
    selectors: Value,
    conditions: Option<Value>,
    config: Option<Value>,
}

fn create_policy_body(body: &Value) -> Result<PolicyCreateBody, ApiError> {
    let map = body_object(body)?;
    let name = req_trim_string(map, "name", 1, 160, POLICY_NAME_422)?;
    let description = match map.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        Some(_) => return Err(ApiError::validation(POLICY_DESCRIPTION_422)),
    };
    let policy_type = match map.get("policyType").and_then(Value::as_str) {
        Some(text) if TOOL_POLICY_TYPES.contains(&text) => text.to_owned(),
        _ => return Err(ApiError::validation(POLICY_TYPE_422)),
    };
    let priority = match map.get("priority") {
        None => 100,
        Some(v) => {
            int_in_range(v, 0, 10_000).ok_or_else(|| ApiError::validation(POLICY_PRIORITY_422))?
        }
    };
    let enabled = match map.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(_) => return Err(ApiError::validation(POLICY_ENABLED_422)),
    };
    let selectors = match map.get("selectors") {
        None => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => return Err(ApiError::validation(POLICY_SELECTORS_422)),
    };
    let conditions = record_or_null(map, "conditions", POLICY_CONDITIONS_422)?;
    let config = record_or_null(map, "config", POLICY_CONFIG_422)?;
    Ok(PolicyCreateBody {
        name,
        description,
        policy_type,
        priority,
        enabled,
        selectors,
        conditions,
        config,
    })
}

fn update_policy_body(body: &Value) -> Result<paperclip_db::ToolPolicyPatch, ApiError> {
    let map = body_object(body)?;
    const KNOWN: [&str; 8] = [
        "name",
        "description",
        "policyType",
        "priority",
        "enabled",
        "selectors",
        "conditions",
        "config",
    ];
    let present = KNOWN.iter().filter(|key| map.contains_key(**key)).count();
    if present == 0 {
        return Err(ApiError::validation(POLICY_AT_LEAST_ONE_422));
    }
    let mut patch = paperclip_db::ToolPolicyPatch::default();
    if map.contains_key("name") {
        patch.name = Some(req_trim_string(map, "name", 1, 160, POLICY_NAME_422)?);
    }
    if map.contains_key("description") {
        patch.description = Some(match map.get("description") {
            Some(Value::Null) => None,
            Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
            _ => return Err(ApiError::validation(POLICY_DESCRIPTION_422)),
        });
    }
    if map.contains_key("policyType") {
        patch.policy_type = Some(match map.get("policyType").and_then(Value::as_str) {
            Some(text) if TOOL_POLICY_TYPES.contains(&text) => text.to_owned(),
            _ => return Err(ApiError::validation(POLICY_TYPE_422)),
        });
    }
    if map.contains_key("priority") {
        patch.priority = Some(
            map.get("priority")
                .and_then(|v| int_in_range(v, 0, 10_000))
                .ok_or_else(|| ApiError::validation(POLICY_PRIORITY_422))?,
        );
    }
    if map.contains_key("enabled") {
        patch.enabled = Some(match map.get("enabled") {
            Some(Value::Bool(b)) => *b,
            _ => return Err(ApiError::validation(POLICY_ENABLED_422)),
        });
    }
    if map.contains_key("selectors") {
        patch.selectors = Some(match map.get("selectors") {
            Some(v @ Value::Object(_)) => v.clone(),
            _ => return Err(ApiError::validation(POLICY_SELECTORS_422)),
        });
    }
    if map.contains_key("conditions") {
        patch.conditions = Some(record_or_null(map, "conditions", POLICY_CONDITIONS_422)?);
    }
    if map.contains_key("config") {
        patch.config = Some(record_or_null(map, "config", POLICY_CONFIG_422)?);
    }
    Ok(patch)
}

fn duplicate_policy_body(body: &Value) -> Result<Option<String>, ApiError> {
    let map = body_object(body)?;
    match map.get("name") {
        None => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            let len = trimmed.chars().count();
            if (1..=160).contains(&len) {
                Ok(Some(trimmed.to_owned()))
            } else {
                Err(ApiError::validation(POLICY_NAME_422))
            }
        }
        Some(_) => Err(ApiError::validation(POLICY_NAME_422)),
    }
}

fn reorder_policy_body(body: &Value) -> Result<Vec<Uuid>, ApiError> {
    let map = body_object(body)?;
    let Some(items) = map.get("policyIds").and_then(Value::as_array) else {
        return Err(ApiError::validation(POLICY_IDS_422));
    };
    if items.is_empty() || items.len() > 500 {
        return Err(ApiError::validation(POLICY_IDS_422));
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item.as_str().and_then(|text| Uuid::parse_str(text).ok()) {
            Some(uuid) => out.push(uuid),
            None => return Err(ApiError::validation(POLICY_IDS_422)),
        }
    }
    Ok(out)
}

fn revoke_policy_body(body: &Value) -> Result<Option<String>, ApiError> {
    let map = body_object(body)?;
    opt_trim_nullable(map, "reason", 0, 1000, POLICY_REASON_422)
}

/// TS write-time rate config check (:777-795): raw
/// numbers > 0 (no flooring).
fn rate_config_writes_valid(config: &Option<Value>) -> bool {
    let Some(map) = config.as_ref().and_then(Value::as_object) else {
        return false;
    };
    let raw = match map.get("rateLimit") {
        Some(Value::Object(nested)) => nested,
        _ => map,
    };
    let positive = |key: &str| {
        raw.get(key)
            .and_then(Value::as_f64)
            .is_some_and(|n| n > 0.0 && n.is_finite())
    };
    positive("limit") && positive("windowSeconds")
}

/// Service shape asserts (:731-795), verbatim messages.
/// Returns the hand-built 422 response when violated.
fn policy_shape_error(
    policy_type: &str,
    conditions: &Option<Value>,
    config: &Option<Value>,
) -> Option<Response> {
    let plain = |message: &str| {
        Some(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"error": message})),
            )
                .into_response(),
        )
    };
    if policy_type == "trust_rule" {
        return plain(
            "Trust rules are managed through the trust-rule promotion and revoke endpoints",
        );
    }
    if policy_type == "redact" || policy_type == "validate" {
        return plain(&format!(
            "Tool policy type '{policy_type}' is not supported at runtime"
        ));
    }
    let normalized = conditions
        .as_ref()
        .filter(|v| matches!(v, Value::Object(map) if !map.is_empty()));
    if let Some(conds) = normalized {
        let issues = validate_conditions_issues(conds);
        if !issues.is_empty() {
            return Some(
                (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({
                        "error": "Tool policy conditions include unsupported runtime semantics",
                        "details": {"issues": issues
                            .iter()
                            .map(|(path, message)| json!({"path": path, "message": message}))
                            .collect::<Vec<_>>()},
                    })),
                )
                    .into_response(),
            );
        }
        for group_key in ["arguments", "args"] {
            let patterns = conds
                .as_object()
                .and_then(|map| map.get(group_key))
                .and_then(Value::as_object)
                .and_then(|group| group.get("fieldMatches"))
                .and_then(Value::as_object);
            if let Some(patterns) = patterns {
                for pattern in patterns.values() {
                    if let Some(text) = pattern.as_str()
                        && !is_safe_policy_regex(text)
                    {
                        return plain(
                            "Tool policy fieldMatches includes an unsafe regular expression",
                        );
                    }
                }
            }
        }
    }
    let has_config = matches!(config, Some(Value::Object(map)) if !map.is_empty());
    if policy_type != "rate_limit" && has_config {
        return plain(&format!(
            "Tool policy type '{policy_type}' does not support config"
        ));
    }
    if policy_type == "rate_limit" && !rate_config_writes_valid(config) {
        return plain("Rate-limit policy config requires positive numeric limit and windowSeconds");
    }
    None
}

fn is_safe_key(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | ':' | '-'))
}

struct PolicyTestBody {
    input: DecideInput,
    write_audit_event: bool,
}

/// toolPolicyTestRequestSchema (:1093-1124) house port.
/// Unknown keys stripped (TS non-strict objects); the
/// schema carries no providerType/applicationKey/
/// upstreamToolName/riskLevel on request, so those stay
/// unset over HTTP (decide-internal callers only).
fn policy_test_body(body: &Value) -> Result<PolicyTestBody, ApiError> {
    let guid_err =
        |field: &str| ApiError::validation(format!("{field} must be a resource identifier"));
    let map = body_object(body)?;
    match map.get("companyId") {
        Some(Value::String(text)) if is_guid(text) => {}
        _ => return Err(guid_err("companyId")),
    }
    let actor_map = map
        .get("actor")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::validation("actor is required and must be an object"))?;
    let actor_type = match actor_map.get("actorType").and_then(Value::as_str) {
        Some(text) if ACTOR_TYPES.contains(&text) => text.to_owned(),
        _ => {
            return Err(ApiError::validation(
                "Invalid option: expected one of \"agent\"|\"user\"|\"system\"|\"plugin\"",
            ));
        }
    };
    let actor_id = req_trim_string(
        actor_map,
        "actorId",
        1,
        240,
        "actorId must be 1..240 characters",
    )?;
    let agent_id = opt_guid_nullable(
        actor_map,
        "agentId",
        "agentId must be a resource identifier",
    )?;

    let mut run_context = DecideRunContext::default();
    match map.get("runContext") {
        None | Some(Value::Null) => {}
        Some(Value::Object(rc)) => {
            run_context.heartbeat_run_id = opt_guid_nullable(
                rc,
                "heartbeatRunId",
                "heartbeatRunId must be a resource identifier",
            )?;
            run_context.issue_id =
                opt_guid_nullable(rc, "issueId", "issueId must be a resource identifier")?;
            run_context.project_id =
                opt_guid_nullable(rc, "projectId", "projectId must be a resource identifier")?;
            run_context.routine_id =
                opt_guid_nullable(rc, "routineId", "routineId must be a resource identifier")?;
            run_context.gateway_id =
                opt_guid_nullable(rc, "gatewayId", "gatewayId must be a resource identifier")?;
            run_context.gateway_token_id = opt_guid_nullable(
                rc,
                "gatewayTokenId",
                "gatewayTokenId must be a resource identifier",
            )?;
            if let Some(public) = opt_trim_nullable(
                rc,
                "gatewayPublicId",
                1,
                120,
                "gatewayPublicId must be 1..120 characters",
            )? {
                if !is_safe_key(&public) {
                    return Err(ApiError::validation("gatewayPublicId must be a valid key"));
                }
                run_context.gateway_public_id = Some(public);
            }
            if let Some(subject) = opt_trim_nullable(
                rc,
                "clientSubjectType",
                1,
                1000,
                "clientSubjectType is invalid",
            )? && !["gateway_client", "heartbeat_run", "board_user", "agent"]
                .contains(&subject.as_str())
            {
                return Err(ApiError::validation("clientSubjectType is invalid"));
            }
            let _ = opt_trim_nullable(
                rc,
                "clientSubjectId",
                1,
                240,
                "clientSubjectId must be 1..240 characters",
            )?;
            run_context.client_name = opt_trim_nullable(
                rc,
                "clientName",
                1,
                160,
                "clientName must be 1..160 characters",
            )?;
            if let Some(v) = rc.get("externalClient")
                && !v.is_boolean()
                && !v.is_null()
            {
                return Err(ApiError::validation("externalClient must be a boolean"));
            }
        }
        Some(_) => return Err(ApiError::validation("runContext must be an object")),
    }

    let request_map = map
        .get("request")
        .and_then(Value::as_object)
        .ok_or_else(|| ApiError::validation("request is required and must be an object"))?;
    let application_id = opt_guid_nullable(
        request_map,
        "applicationId",
        "applicationId must be a resource identifier",
    )?;
    let connection_id = opt_guid_nullable(
        request_map,
        "connectionId",
        "connectionId must be a resource identifier",
    )?;
    let catalog_entry_id = opt_guid_nullable(
        request_map,
        "catalogEntryId",
        "catalogEntryId must be a resource identifier",
    )?;
    let tool_name = req_trim_string(
        request_map,
        "toolName",
        1,
        240,
        "toolName must be 1..240 characters",
    )?;
    let arguments = request_map.get("arguments").cloned().unwrap_or(Value::Null);
    let _ = opt_trim_nullable(
        request_map,
        "idempotencyKey",
        1,
        512,
        "idempotencyKey must be 1..512 characters",
    )?;
    let opt_bool = |source: &serde_json::Map<String, Value>, key: &str| -> Result<bool, ApiError> {
        match source.get(key) {
            None => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(ApiError::validation(format!("{key} must be a boolean"))),
        }
    };
    let side_effecting = opt_bool(request_map, "sideEffecting")?;
    let consume_rate_limit = opt_bool(map, "consumeRateLimit")?;
    let write_audit_event = opt_bool(map, "writeAuditEvent")?;

    Ok(PolicyTestBody {
        input: DecideInput {
            company_id: Uuid::nil(),
            actor_type,
            actor_id,
            agent_id,
            run: Some(run_context),
            application_id,
            connection_id,
            catalog_entry_id,
            provider_type: None,
            application_key: None,
            upstream_tool_name: None,
            risk_level: None,
            tool_name,
            arguments,
            side_effecting,
            consume_rate_limit,
        },
        write_audit_event,
    })
}

fn audit_event_json(row: &ToolAccessAuditEventRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "gatewayId": row.gateway_id,
        "gatewayTokenId": row.gateway_token_id,
        "gatewayPublicId": row.gateway_public_id,
        "clientName": row.client_name,
        "correlationId": row.correlation_id,
        "connectionId": row.connection_id.map(|u| u.to_string()),
        "catalogEntryId": row.catalog_entry_id.map(|u| u.to_string()),
        "actorType": row.actor_type,
        "actorId": row.actor_id,
        "action": row.action,
        "outcome": row.outcome,
        "reasonCode": row.reason_code,
        "details": row.details,
        "createdAt": row.created_at,
    })
}

/// TS `writeAudit` first row (:1855-1882). The
/// toolCallEvents second row is deferred to W3-22
/// (Q9): callers emit `toolCallEvent: null`.
pub(crate) async fn write_policy_decision_audit(
    store: &paperclip_db::Store,
    company_id: Uuid,
    input: &DecideInput,
    outcome: &DecideOutcome,
) -> Result<ToolAccessAuditEventRow, paperclip_db::StoreError> {
    let decision = &outcome.decision;
    let outcome_str = |key: &str| decision.get(key).and_then(Value::as_str).map(str::to_owned);
    let (
        gateway_id_raw,
        gateway_token_id_raw,
        gateway_public_id,
        client_name,
        connection_id,
        catalog_entry_id,
        actor_type,
        actor_id,
        agent_id,
        issue_id,
        run_id,
        tool_name,
        risk_level,
        application_id,
        application_key,
        provider_type,
        upstream_tool_name,
    ) = match &outcome.ctx {
        Some(ctx) => (
            ctx.gateway_id.clone(),
            ctx.gateway_token_id.clone(),
            ctx.gateway_public_id.clone(),
            ctx.client_name.clone(),
            ctx.connection_id.clone(),
            ctx.catalog_entry_id.clone(),
            ctx.actor_type.clone(),
            ctx.actor_id.clone(),
            ctx.agent_id.clone(),
            ctx.issue_id.clone(),
            ctx.heartbeat_run_id.clone(),
            ctx.tool_name.clone(),
            ctx.risk_level.clone(),
            ctx.application_id.clone(),
            ctx.application_key.clone(),
            ctx.provider_type.clone(),
            ctx.upstream_tool_name.clone(),
        ),
        None => {
            // loadContext denied before a full ctx
            // existed: project the input best-effort
            // (TS re-loads context in writeAudit; the
            // denied-path projection is UNVERIFIED).
            let run = input.run.clone().unwrap_or_default();
            (
                run.gateway_id.clone(),
                run.gateway_token_id.clone(),
                run.gateway_public_id.clone(),
                run.client_name.clone(),
                input.connection_id.clone(),
                input.catalog_entry_id.clone(),
                input.actor_type.clone(),
                input.actor_id.clone(),
                input.agent_id.clone().or_else(|| {
                    if input.actor_type == "agent" {
                        Some(input.actor_id.clone())
                    } else {
                        None
                    }
                }),
                run.issue_id.clone(),
                run.heartbeat_run_id.clone(),
                input.tool_name.clone(),
                input.risk_level.clone(),
                input.application_id.clone(),
                input.application_key.clone(),
                input.provider_type.clone(),
                input.upstream_tool_name.clone(),
            )
        }
    };
    let details = json!({
        "decision": outcome_str("decision"),
        "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or(json!([])),
        "effectiveProfileIds": decision.get("effectiveProfileIds").cloned().unwrap_or(json!([])),
        "applicationId": application_id,
        "applicationKey": application_key,
        "providerType": provider_type,
        "upstreamToolName": upstream_tool_name,
        "agentId": agent_id,
        "issueId": issue_id,
        "runId": run_id,
        "toolName": tool_name,
        "riskLevel": risk_level,
        "argumentsSummary": outcome.redaction.summary,
        "redactionPlan": outcome.redaction.plan,
        "policyExplanation": decision.get("policyExplanation").cloned().unwrap_or(Value::Null),
        "rateLimitState": decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
    });
    store
        .insert_audit_event(
            company_id,
            &NewToolAccessAuditEvent {
                gateway_id: gateway_id_raw
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                gateway_token_id: gateway_token_id_raw
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                gateway_public_id,
                client_name,
                correlation_id: None,
                connection_id: connection_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                catalog_entry_id: catalog_entry_id
                    .as_deref()
                    .and_then(|s| Uuid::parse_str(s).ok()),
                actor_type,
                actor_id: Some(actor_id),
                action: "tool_access.policy_decision".to_owned(),
                outcome: if decision.get("allowed").and_then(Value::as_bool) == Some(true) {
                    "success".to_owned()
                } else {
                    "denied".to_owned()
                },
                reason_code: outcome_str("reasonCode"),
                details,
            },
        )
        .await
}

// -- policy routes (W3-19 Q3/Q4/Q10) ---------------------

fn policy_store_not_found(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::NotFound(_) => ApiError::not_found("Tool policy not found"),
        other => other.into(),
    }
}

async fn list_tool_policies(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    read_gate(&actor)?;
    actor.require_company(cid)?;
    let policies = state.store.list_policies(cid).await?;
    Ok(Json(json!({
        "policies": policies.iter().map(policy_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

async fn list_tool_trust_rules(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    read_gate(&actor)?;
    actor.require_company(cid)?;
    let rules = state.store.list_trust_rules(cid).await?;
    Ok(Json(json!({
        "trustRules": rules.iter().map(policy_json).collect::<Vec<_>>(),
    }))
    .into_response())
}

/// The tasks and projects a policy's selectors or conditions name.
fn named_work(value: &Value, issues: &mut BTreeSet<Uuid>, projects: &mut BTreeSet<Uuid>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                let named = match key.as_str() {
                    "issueId" | "issueIds" => &mut *issues,
                    "projectId" | "projectIds" => &mut *projects,
                    _ => {
                        named_work(value, issues, projects);
                        continue;
                    }
                };
                let ids = value
                    .as_array()
                    .map_or(std::slice::from_ref(value), Vec::as_slice);
                named.extend(
                    ids.iter()
                        .filter_map(|id| Uuid::parse_str(id.as_str()?).ok()),
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                named_work(item, issues, projects);
            }
        }
        _ => {}
    }
}

/// A policy may be pointed only at work its author can open (D81).
/// Missing and hidden answer the same; what it already names stays.
async fn assert_policy_names_readable_work(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    named: &[&Value],
    kept: &[&Value],
) -> Result<(), ApiError> {
    let collect = |values: &[&Value]| {
        let (mut issues, mut projects) = (BTreeSet::new(), BTreeSet::new());
        for value in values {
            named_work(value, &mut issues, &mut projects);
        }
        (issues, projects)
    };
    let (issues, projects) = collect(named);
    let (old_issues, old_projects) = collect(kept);
    let issues: BTreeSet<Uuid> = issues.difference(&old_issues).copied().collect();
    let projects: BTreeSet<Uuid> = projects.difference(&old_projects).copied().collect();
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let readable_issues = state
        .store
        .readable_issue_ids(company_id, &scope, &issues)
        .await?;
    let readable_projects = state
        .store
        .readable_project_ids(company_id, &scope, &projects)
        .await?;
    if readable_issues.len() < issues.len() || readable_projects.len() < projects.len() {
        return Err(ApiError::validation(
            "A tool policy can only name tasks and projects you can open",
        ));
    }
    Ok(())
}

async fn create_tool_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let parsed = create_policy_body(&body)?;
    if let Some(response) =
        policy_shape_error(&parsed.policy_type, &parsed.conditions, &parsed.config)
    {
        return Ok(response);
    }
    let named: Vec<&Value> = std::iter::once(&parsed.selectors)
        .chain(&parsed.conditions)
        .collect();
    assert_policy_names_readable_work(&state, &actor, cid, &named, &[]).await?;
    let created_by_user_id = board_actor_id(&actor);
    let policy = state
        .store
        .create_policy(
            cid,
            &paperclip_db::NewToolPolicy {
                name: parsed.name,
                description: parsed.description,
                policy_type: parsed.policy_type,
                priority: parsed.priority,
                enabled: parsed.enabled,
                selectors: parsed.selectors,
                conditions: parsed.conditions,
                config: parsed.config,
                created_by_agent_id: None,
                created_by_user_id: Some(created_by_user_id),
            },
        )
        .await?;
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_policy.created",
        "tool_policy",
        policy.id,
        json!({
            "name": policy.name,
            "policyType": policy.policy_type,
            "priority": policy.priority,
        }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(policy_json(&policy))).into_response())
}

async fn reorder_tool_policies(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let ordered_ids = reorder_policy_body(&body)?;
    let mut seen: HashSet<Uuid> = HashSet::new();
    for id in &ordered_ids {
        if !seen.insert(*id) {
            return Err(ApiError::bad_request(
                "policyIds must not contain duplicates",
            ));
        }
    }
    let outcome = state.store.reorder_policies(cid, &ordered_ids).await?;
    match outcome {
        paperclip_db::ReorderPoliciesOutcome::Applied(rows) => {
            log_profile_activity(
                &state,
                &actor,
                cid,
                "tool_policy.reordered",
                "tool_policy",
                cid,
                json!({
                    "policyIds": ordered_ids
                        .iter()
                        .map(|id| id.to_string())
                        .collect::<Vec<_>>(),
                    "priorityStep": 100,
                }),
            )
            .await?;
            Ok(Json(json!({
                "policies": rows.iter().map(policy_json).collect::<Vec<_>>(),
            }))
            .into_response())
        }
        paperclip_db::ReorderPoliciesOutcome::Missing(missing) => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "All reordered policies must belong to the company",
                "details": {"missingPolicyIds": missing
                    .iter()
                    .map(|id| id.to_string())
                    .collect::<Vec<_>>()},
            })),
        )
            .into_response()),
        paperclip_db::ReorderPoliciesOutcome::Incomplete { expected, received } => Ok((
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "error": "Reorder must include every non-trust policy for the company",
                "details": {
                    "expectedPolicyCount": expected,
                    "receivedPolicyCount": received,
                },
            })),
        )
            .into_response()),
    }
}

async fn duplicate_tool_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, policy_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let source_id = parse_resource_id(&policy_id)?;
    let requested_name = duplicate_policy_body(&body)?;
    let created_by_user_id = board_actor_id(&actor);
    let policy = state
        .store
        .duplicate_policy(
            cid,
            source_id,
            requested_name.as_deref(),
            None,
            Some(&created_by_user_id),
        )
        .await
        .map_err(policy_store_not_found)?;
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_policy.duplicated",
        "tool_policy",
        policy.id,
        json!({
            "sourcePolicyId": source_id.to_string(),
            "name": policy.name,
            "enabled": policy.enabled,
            "priority": policy.priority,
        }),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(policy_json(&policy))).into_response())
}

async fn patch_tool_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, policy_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let target_id = parse_resource_id(&policy_id)?;
    let patch = update_policy_body(&body)?;
    let existing = state
        .store
        .find_generic_policy(cid, target_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool policy not found"))?;
    let merged_type = patch
        .policy_type
        .clone()
        .unwrap_or_else(|| existing.policy_type.clone());
    let merged_conditions = match &patch.conditions {
        Some(value) => value.clone(),
        None => existing.conditions.clone(),
    };
    let merged_config = match &patch.config {
        Some(value) => value.clone(),
        None => existing.config.clone(),
    };
    if let Some(response) = policy_shape_error(&merged_type, &merged_conditions, &merged_config) {
        return Ok(response);
    }
    let new_conditions = patch.conditions.iter().flatten();
    let named: Vec<&Value> = patch.selectors.iter().chain(new_conditions).collect();
    let kept: Vec<&Value> = std::iter::once(&existing.selectors)
        .chain(&existing.conditions)
        .collect();
    assert_policy_names_readable_work(&state, &actor, cid, &named, &kept).await?;
    let policy = state
        .store
        .update_policy(target_id, &patch)
        .await
        .map_err(policy_store_not_found)?;
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_policy.updated",
        "tool_policy",
        policy.id,
        json!({
            "name": policy.name,
            "policyType": policy.policy_type,
            "enabled": policy.enabled,
            "priority": policy.priority,
        }),
    )
    .await?;
    Ok(Json(policy_json(&policy)).into_response())
}

async fn delete_tool_policy(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, policy_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let target_id = parse_resource_id(&policy_id)?;
    let existing = state
        .store
        .find_generic_policy(cid, target_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool policy not found"))?;
    let deleted = state
        .store
        .delete_policy(existing.id)
        .await?
        .ok_or_else(|| ApiError::not_found("Tool policy not found"))?;
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_policy.deleted",
        "tool_policy",
        deleted.id,
        json!({
            "name": deleted.name,
            "policyType": deleted.policy_type,
        }),
    )
    .await?;
    Ok(Json(policy_json(&deleted)).into_response())
}

async fn revoke_tool_trust_rule(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, policy_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    mutation_gate(&state, &actor, cid, "resource not found").await?;
    let target_id = parse_resource_id(&policy_id)?;
    let reason = revoke_policy_body(&body)?;
    let revoked_by_user_id = board_actor_id(&actor);
    let policy = state
        .store
        .revoke_trust_rule(
            cid,
            target_id,
            reason.as_deref(),
            None,
            Some(&revoked_by_user_id),
        )
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::not_found("Tool trust rule not found")
            }
            other => other.into(),
        })?;
    state
        .store
        .insert_audit_event(
            cid,
            &NewToolAccessAuditEvent {
                gateway_id: None,
                gateway_token_id: None,
                gateway_public_id: None,
                client_name: None,
                correlation_id: None,
                connection_id: None,
                catalog_entry_id: None,
                actor_type: "user".to_owned(),
                actor_id: Some(revoked_by_user_id),
                action: "tool_access.trust_rule_revoked".to_owned(),
                outcome: "success".to_owned(),
                reason_code: Some("trust_rule_revoked".to_owned()),
                details: json!({
                    "policyId": policy.id.to_string(),
                    "reason": reason,
                }),
            },
        )
        .await?;
    log_profile_activity(
        &state,
        &actor,
        cid,
        "tool_trust_rule.revoked",
        "tool_policy",
        policy.id,
        json!({"reason": reason}),
    )
    .await?;
    Ok(Json(policy_json(&policy)).into_response())
}

/// A run, task or project the caller may not read is tested like one
/// that does not exist.
async fn forget_hidden_context(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    run: &mut DecideRunContext,
) -> Result<(), ApiError> {
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let missing = || Some(Uuid::nil().to_string());
    if let Some(id) = input_uuid(&run.heartbeat_run_id)
        && state
            .store
            .readable_run_ids(company_id, &scope, &BTreeSet::from([id]))
            .await?
            .is_empty()
    {
        run.heartbeat_run_id = missing();
    }
    if let Some(id) = input_uuid(&run.issue_id)
        && state
            .store
            .readable_issue_ids(company_id, &scope, &BTreeSet::from([id]))
            .await?
            .is_empty()
    {
        run.issue_id = missing();
    }
    if let Some(id) = input_uuid(&run.project_id)
        && !state.store.project_readable(company_id, &scope, id).await?
    {
        run.project_id = missing();
    }
    Ok(())
}

async fn policy_test(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    read_gate(&actor)?;
    actor.require_company(cid)?;
    let parsed = policy_test_body(&body)?;
    let mut input = parsed.input;
    input.company_id = cid;
    if let Some(run) = &mut input.run {
        forget_hidden_context(&state, &actor, cid, run).await?;
    }
    let outcome = decide_tool_access(&state.store, &input).await?;
    let audit_event = if parsed.write_audit_event {
        let row = write_policy_decision_audit(&state.store, cid, &input, &outcome).await?;
        // W3-22: pair the legacy audit row with a tool_call_events
        // policy_decision row (TS policy writeAudit pairing) and
        // surface it as toolCallEvent. Serializer is the minimal
        // house shape (full feed shape lands with the audit route).
        let decision = &outcome.decision;
        let kind = decision
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or("deny")
            .to_owned();
        let outcome_name = match kind.as_str() {
            "allow" => "success",
            "require_approval" => "pending",
            "defer_runtime" => "timeout",
            _ => "denied",
        };
        let summary = summarize_and_redact(&input.arguments).summary;
        let parse_opt = |raw: &Option<String>| raw.as_ref().and_then(|v| Uuid::parse_str(v).ok());
        let (
            agent_id,
            run_id,
            issue_id,
            gateway_id,
            gateway_token_id,
            application_id,
            connection_id,
            catalog_entry_id,
        ) = match &outcome.ctx {
            Some(ctx) => (
                parse_opt(&ctx.agent_id),
                parse_opt(&ctx.heartbeat_run_id),
                parse_opt(&ctx.issue_id),
                parse_opt(&ctx.gateway_id),
                parse_opt(&ctx.gateway_token_id),
                parse_opt(&ctx.application_id),
                parse_opt(&ctx.connection_id),
                parse_opt(&ctx.catalog_entry_id),
            ),
            None => {
                let run = input.run.clone().unwrap_or_default();
                (
                    parse_opt(&input.agent_id),
                    parse_opt(&run.heartbeat_run_id),
                    parse_opt(&run.issue_id),
                    parse_opt(&run.gateway_id),
                    parse_opt(&run.gateway_token_id),
                    parse_opt(&input.application_id),
                    parse_opt(&input.connection_id),
                    parse_opt(&input.catalog_entry_id),
                )
            }
        };
        let event = state
            .store
            .insert_call_event(&paperclip_db::NewToolCallEvent {
                company_id: cid,
                event_type: "policy_decision".to_owned(),
                actor_type: input.actor_type.clone(),
                actor_id: Some(input.actor_id.clone()),
                agent_id,
                run_id,
                issue_id,
                gateway_id,
                gateway_token_id,
                gateway_public_id: input
                    .run
                    .as_ref()
                    .and_then(|run| run.gateway_public_id.clone()),
                client_subject_type: None,
                client_subject_id: None,
                client_name: input.run.as_ref().and_then(|run| run.client_name.clone()),
                mcp_session_id: None,
                correlation_id: None,
                application_id,
                connection_id,
                catalog_entry_id,
                invocation_id: None,
                action_request_id: None,
                runtime_slot_id: None,
                tool_name: Some(input.tool_name.clone()),
                decision: Some(kind.clone()),
                matched_policy_ids: json!([]),
                reason_code: decision
                    .get("reasonCode")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                policy_explanation: decision
                    .get("explanation")
                    .map(|e| json!({ "explanation": e })),
                credential_scope_summary: None,
                header_policy_summary: None,
                outcome: outcome_name.to_owned(),
                latency_ms: None,
                arguments_summary: Some(summary.clone()),
                request_hash: summary
                    .get("sha256")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                request_summary: Some(summary),
                result_hash: None,
                result_summary: None,
                result_size_bytes: None,
                redaction_plan: None,
                rate_limit_state: decision
                    .get("rateLimitState")
                    .cloned()
                    .filter(|v| !v.is_null()),
                metadata: Some(json!({ "legacyAuditEventId": row.id.to_string() })),
                error_code: None,
                error_message: None,
            })
            .await?;
        json!({
            "legacyAuditEvent": audit_event_json(&row),
            "toolCallEvent": {
                "id": event.id.to_string(),
                "companyId": event.company_id.to_string(),
                "eventType": event.event_type,
                "outcome": event.outcome,
                "decision": event.decision,
                "toolName": event.tool_name,
                "createdAt": event.created_at,
            },
        })
    } else {
        Value::Null
    };
    Ok(Json(json!({
        "decision": outcome.decision,
        "auditEvent": audit_event,
    }))
    .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, Store};
    use paperclip_domain::{AdapterType, AgentRole};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const AT: &str = "2026-06-01T12:00:00.000Z";
    const LATER: &str = "2026-06-10T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-profiles-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_router() -> (Router, AppState) {
        let store = Store::connect_memory().await.expect("memory store");
        let state = AppState::new(store, local_config());
        let router = Router::new().merge(routes()).with_state(state.clone());
        (router, state)
    }

    async fn send(router: Router, req: Request<Body>) -> (StatusCode, Value) {
        let response = router.oneshot(req).await.expect("oneshot");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn request(method: Method, uri: &str, body: Option<Value>, board: bool) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        let payload = match &body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        let mut req = builder.body(Body::from(payload)).expect("request");
        if board {
            req.extensions_mut().insert(ConnectInfo(peer(1)));
        }
        req
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn seed_connection(state: &AppState, cid: Uuid) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-{}", Uuid::new_v4())),
                    name: "App".to_owned(),
                    type_: "rest_api".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("app");
        let conn_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, status, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        (app.id, conn_id)
    }

    async fn seed_catalog_entry(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        name: &str,
        first_seen_at: &str,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries \
             (id, company_id, connection_id, name, tool_name, version_hash, \
              first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, 'vh', ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(name)
        .bind(name)
        .bind(first_seen_at)
        .bind(first_seen_at)
        .bind(first_seen_at)
        .bind(first_seen_at)
        .execute(state.store.pool())
        .await
        .expect("seed catalog");
        id
    }

    async fn activity_count(state: &AppState, action: &str, entity: Uuid) -> i64 {
        sqlx::query_scalar::<_, i64>(
            "SELECT COUNT(*) FROM activity_log WHERE action = ? AND entity_id = ?",
        )
        .bind(action)
        .bind(entity.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("count activity")
    }

    // -- W3-19 decide-core test helpers -------------------

    fn decide_input(company_id: Uuid, tool_name: &str) -> DecideInput {
        DecideInput {
            company_id,
            actor_type: "user".to_owned(),
            actor_id: "user-1".to_owned(),
            agent_id: None,
            run: None,
            application_id: None,
            connection_id: None,
            catalog_entry_id: None,
            provider_type: None,
            application_key: None,
            upstream_tool_name: None,
            risk_level: None,
            tool_name: tool_name.to_owned(),
            arguments: json!({}),
            side_effecting: false,
            consume_rate_limit: false,
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_decide_policy(
        state: &AppState,
        cid: Uuid,
        name: &str,
        policy_type: &str,
        priority: i64,
        selectors: Value,
        conditions: Option<Value>,
        config: Option<Value>,
    ) -> Uuid {
        state
            .store
            .create_policy(
                cid,
                &paperclip_db::NewToolPolicy {
                    name: name.to_owned(),
                    description: None,
                    policy_type: policy_type.to_owned(),
                    priority,
                    enabled: true,
                    selectors,
                    conditions,
                    config,
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("decide policy")
            .id
    }

    async fn seed_allow_profile(state: &AppState, cid: Uuid, key: &str, tool_name: &str) -> Uuid {
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: key.to_owned(),
                    name: key.to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "tool_name".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: None,
                        tool_name: Some(tool_name.to_owned()),
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("decide profile");
        state
            .store
            .create_profile_binding(
                cid,
                profile.id,
                "company",
                &cid.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("decide binding");
        profile.id
    }

    async fn seed_enabled_connection(
        state: &AppState,
        cid: Uuid,
        transport: &str,
        status: &str,
        enabled: i64,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-{}", Uuid::new_v4())),
                    name: format!("App-{}", Uuid::new_v4()),
                    type_: "rest_api".to_owned(),
                    status: "active".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("app");
        let conn_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, status, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, ?, ?, ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(transport)
        .bind(status)
        .bind(enabled)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed enabled connection");
        (app.id, conn_id)
    }

    async fn seed_grant(
        state: &AppState,
        cid: Uuid,
        principal_type: &str,
        principal_id: &str,
        scope: Option<Value>,
    ) {
        sqlx::query(
            "INSERT INTO principal_permission_grants \
             (id, company_id, principal_type, principal_id, permission_key, scope, \
              created_at, updated_at) VALUES (?, ?, ?, ?, 'tools:use', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(principal_type)
        .bind(principal_id)
        .bind(scope.map(|s| s.to_string()))
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed grant");
    }

    async fn seed_install(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        target_type: &str,
        target_id: &str,
    ) {
        sqlx::query(
            "INSERT INTO tool_connection_installs \
             (id, company_id, connection_id, target_type, target_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(target_type)
        .bind(target_id)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed install");
    }

    async fn seed_run(state: &AppState, cid: Uuid, agent: Uuid, snapshot: Value) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs \
             (id, company_id, agent_id, scope_kind, context_snapshot, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .bind(snapshot.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    #[tokio::test]
    async fn decide_first_match_and_reorder_flip() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19A").await;
        let allow_id =
            seed_decide_policy(&state, cid, "AllowP", "allow", 100, json!({}), None, None).await;
        let block_id =
            seed_decide_policy(&state, cid, "BlockP", "block", 200, json!({}), None, None).await;
        let input = decide_input(cid, "send_email");
        let first = decide_tool_access(&state.store, &input)
            .await
            .expect("decide 1");
        assert_eq!(first.decision["decision"], json!("allow"));
        assert_eq!(first.decision["reasonCode"], json!("allow_policy"));
        assert_eq!(
            first.decision["explanation"],
            json!("Tool access allowed by policy.")
        );
        assert_eq!(
            first.decision["matchedPolicyIds"],
            json!([allow_id.to_string()])
        );

        let applied = state
            .store
            .reorder_policies(cid, &[block_id, allow_id])
            .await
            .expect("reorder");
        assert!(matches!(
            applied,
            paperclip_db::ReorderPoliciesOutcome::Applied(_)
        ));
        let second = decide_tool_access(&state.store, &input)
            .await
            .expect("decide 2");
        assert_eq!(second.decision["decision"], json!("deny"));
        assert_eq!(second.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            second.decision["explanation"],
            json!("Tool access is blocked by policy.")
        );
        assert_eq!(
            second.decision["matchedPolicyIds"],
            json!([block_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_selector_glob_literal_and_upstream() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19B").await;
        seed_allow_profile(&state, cid, "prof-b", "send_email").await;
        // Glob-looking selector is literal: '*send*' never
        // matches 'send_email' (TS test :664).
        seed_decide_policy(
            &state,
            cid,
            "GlobP",
            "block",
            1,
            json!({"toolName": "*send*"}),
            None,
            None,
        )
        .await;
        let input = decide_input(cid, "send_email");
        let got = decide_tool_access(&state.store, &input)
            .await
            .expect("decide glob");
        assert_eq!(got.decision["decision"], json!("allow"));
        assert_eq!(got.decision["reasonCode"], json!("allow_profile"));
        assert_eq!(got.decision["matchedPolicyIds"], json!([]));

        // Upstream any-of: toolNames hits upstreamToolName.
        let cid2 = seed_company(&state, "W19C").await;
        let policy_id = seed_decide_policy(
            &state,
            cid2,
            "UpP",
            "require_approval",
            1,
            json!({"toolNames": ["todo.add"]}),
            None,
            None,
        )
        .await;
        let mut input2 = decide_input(cid2, "mcp.smoke-fixture:todo-add");
        input2.upstream_tool_name = Some("todo.add".to_owned());
        let got2 = decide_tool_access(&state.store, &input2)
            .await
            .expect("decide upstream");
        assert_eq!(got2.decision["decision"], json!("require_approval"));
        assert_eq!(
            got2.decision["reasonCode"],
            json!("requires_approval_policy")
        );
        assert_eq!(
            got2.decision["matchedPolicyIds"],
            json!([policy_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_selector_single_plural_and_null_actual() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19D").await;
        // Single AND plural must both hold: plural misses.
        seed_decide_policy(
            &state,
            cid,
            "AndP",
            "block",
            1,
            json!({"toolName": "send_email", "toolNames": ["other"]}),
            None,
            None,
        )
        .await;
        // Null actual (user actor has no agentId) fails a
        // present agentId selector dimension.
        seed_decide_policy(
            &state,
            cid,
            "AgentP",
            "block",
            2,
            json!({"agentId": Uuid::new_v4().to_string()}),
            None,
            None,
        )
        .await;
        let input = decide_input(cid, "send_email");
        let got = decide_tool_access(&state.store, &input)
            .await
            .expect("decide and/null");
        assert_eq!(got.decision["reasonCode"], json!("deny_default"));
        assert_eq!(got.decision["matchedPolicyIds"], json!([]));

        // Empty selector matches everything.
        let cid2 = seed_company(&state, "W19E").await;
        let empty_id =
            seed_decide_policy(&state, cid2, "EmptyP", "block", 1, json!({}), None, None).await;
        let got2 = decide_tool_access(&state.store, &decide_input(cid2, "anything"))
            .await
            .expect("decide empty selector");
        assert_eq!(got2.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got2.decision["matchedPolicyIds"],
            json!([empty_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_conditions_groups_matched_and_skip() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19F").await;
        let allow_id = seed_decide_policy(
            &state,
            cid,
            "CondP",
            "allow",
            10,
            json!({}),
            Some(json!({
                "arguments": {"fieldEquals": {"body": "safe"}},
                "risk": {"levels": ["write"]}
            })),
            None,
        )
        .await;
        let mut input = decide_input(cid, "send_email");
        input.risk_level = Some("write".to_owned());
        input.arguments = json!({"body": "safe"});
        let got = decide_tool_access(&state.store, &input)
            .await
            .expect("decide conditions match");
        assert_eq!(got.decision["reasonCode"], json!("allow_policy"));
        assert_eq!(
            got.decision["matchedPolicyIds"],
            json!([allow_id.to_string()])
        );
        assert_eq!(
            got.decision["policyExplanation"]["conditionsMatched"],
            json!(["arguments", "risk"])
        );

        // Mismatch = silent skip (not veto): same policy,
        // unsafe argument -> falls through to deny_default.
        input.arguments = json!({"body": "unsafe"});
        let skipped = decide_tool_access(&state.store, &input)
            .await
            .expect("decide conditions mismatch");
        assert_eq!(skipped.decision["reasonCode"], json!("deny_default"));
        assert_eq!(skipped.decision["matchedPolicyIds"], json!([]));
    }

    #[tokio::test]
    async fn decide_unsupported_conditions_veto_beats_allow() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19G").await;
        seed_decide_policy(&state, cid, "EarlyAllow", "allow", 1, json!({}), None, None).await;
        // Legacy `args` shape with unknown key `body` fails
        // the strict conditions schema -> global veto.
        let veto_id = seed_decide_policy(
            &state,
            cid,
            "LegacyCond",
            "allow",
            2,
            json!({}),
            Some(json!({"args": {"body": "safe"}})),
            None,
        )
        .await;
        let got = decide_tool_access(&state.store, &decide_input(cid, "send_email"))
            .await
            .expect("decide veto");
        assert_eq!(got.decision["decision"], json!("deny"));
        assert_eq!(got.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got.decision["explanation"],
            json!(
                "Tool access denied because a matching policy uses unsupported runtime conditions."
            )
        );
        assert_eq!(
            got.decision["matchedPolicyIds"],
            json!([veto_id.to_string()])
        );
        let errors = got.decision["policyExplanation"]["conditionsError"]
            .as_array()
            .expect("conditionsError array");
        assert!(!errors.is_empty());
        assert_eq!(errors[0]["path"], json!("args"));
        assert!(
            errors[0]["message"]
                .as_str()
                .expect("message")
                .contains("Unrecognized")
        );
    }

    #[tokio::test]
    async fn decide_legacy_types_fail_closed() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19H").await;
        seed_allow_profile(&state, cid, "prof-h", "tool_a").await;
        seed_allow_profile(&state, cid, "prof-h2", "tool_b").await;
        seed_allow_profile(&state, cid, "prof-h3", "tool_c").await;
        let redact_id = seed_decide_policy(
            &state,
            cid,
            "LegacyRedact",
            "redact",
            1,
            json!({"toolName": "tool_a"}),
            None,
            None,
        )
        .await;
        let validate_id = seed_decide_policy(
            &state,
            cid,
            "LegacyValidate",
            "validate",
            1,
            json!({"toolName": "tool_b"}),
            None,
            None,
        )
        .await;
        let rate_id = seed_decide_policy(
            &state,
            cid,
            "LegacyRate",
            "rate_limit",
            1,
            json!({"toolName": "tool_c"}),
            None,
            Some(json!({"limit": 0, "windowSeconds": 60})),
        )
        .await;

        let got_a = decide_tool_access(&state.store, &decide_input(cid, "tool_a"))
            .await
            .expect("decide redact");
        assert_eq!(got_a.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got_a.decision["explanation"],
            json!(
                "Tool access denied because a matching policy uses unsupported runtime semantics."
            )
        );
        assert_eq!(
            got_a.decision["matchedPolicyIds"],
            json!([redact_id.to_string()])
        );

        let got_b = decide_tool_access(&state.store, &decide_input(cid, "tool_b"))
            .await
            .expect("decide validate");
        assert_eq!(got_b.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got_b.decision["matchedPolicyIds"],
            json!([validate_id.to_string()])
        );

        let got_c = decide_tool_access(&state.store, &decide_input(cid, "tool_c"))
            .await
            .expect("decide bad rate");
        assert_eq!(got_c.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got_c.decision["explanation"],
            json!(
                "Tool access denied because a matching rate-limit policy has invalid runtime config."
            )
        );
        assert_eq!(
            got_c.decision["matchedPolicyIds"],
            json!([rate_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_rate_limit_peek_and_consume() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19I").await;
        let policy_id = seed_decide_policy(
            &state,
            cid,
            "RateP",
            "rate_limit",
            1,
            json!({}),
            None,
            Some(json!({"limit": 1, "windowSeconds": 60, "keyBy": ["agent", "tool"]})),
        )
        .await;
        let peek_input = decide_input(cid, "send_email");
        for _ in 0..2 {
            let peeked = decide_tool_access(&state.store, &peek_input)
                .await
                .expect("decide peek");
            assert_eq!(peeked.decision["reasonCode"], json!("deny_default"));
        }

        let mut consume_input = decide_input(cid, "send_email");
        consume_input.consume_rate_limit = true;
        let first = decide_tool_access(&state.store, &consume_input)
            .await
            .expect("decide consume 1");
        assert_eq!(first.decision["reasonCode"], json!("deny_default"));
        let admissions = first.decision["policyExplanation"]["consumedRateAdmissions"]
            .as_array()
            .expect("consumed admissions");
        assert_eq!(admissions.len(), 1);
        assert_eq!(admissions[0]["policyId"], json!(policy_id.to_string()));
        assert!(
            admissions[0]["bucketKey"]
                .as_str()
                .expect("bucketKey")
                .starts_with(&policy_id.to_string())
        );

        let second = decide_tool_access(&state.store, &consume_input)
            .await
            .expect("decide consume 2");
        assert_eq!(second.decision["decision"], json!("rate_limited"));
        assert_eq!(second.decision["reasonCode"], json!("rate_limited"));
        assert_eq!(
            second.decision["explanation"],
            json!("Tool access rate limit exceeded.")
        );
        assert_eq!(
            second.decision["matchedPolicyIds"],
            json!([policy_id.to_string()])
        );
        assert_eq!(second.decision["rateLimitState"]["limited"], json!(true));
        assert_eq!(second.decision["rateLimitState"]["count"], json!(1));
        assert_eq!(second.decision["rateLimitState"]["limit"], json!(1));
        assert_eq!(
            second.decision["rateLimitState"]["windowSeconds"],
            json!(60)
        );
    }

    #[tokio::test]
    async fn decide_trust_rule_allow_hit_expired_changed() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19J").await;
        let trust_id = seed_decide_policy(
            &state,
            cid,
            "TrustP",
            "trust_rule",
            1,
            json!({}),
            None,
            Some(json!({"trustRule": {"hitCount": 0}})),
        )
        .await;
        let input = decide_input(cid, "send_email");
        let got = decide_tool_access(&state.store, &input)
            .await
            .expect("decide trust");
        assert_eq!(got.decision["reasonCode"], json!("allow_trust_rule"));
        assert_eq!(
            got.decision["explanation"],
            json!("Tool access allowed by trust rule.")
        );
        assert_eq!(
            got.decision["matchedPolicyIds"],
            json!([trust_id.to_string()])
        );

        // Consuming records the hit + trust audit row.
        let mut consume_input = decide_input(cid, "send_email");
        consume_input.consume_rate_limit = true;
        let consumed = decide_tool_access(&state.store, &consume_input)
            .await
            .expect("decide trust consume");
        assert_eq!(consumed.decision["reasonCode"], json!("allow_trust_rule"));
        let stored = state
            .store
            .find_policy(trust_id)
            .await
            .expect("find trust")
            .expect("trust row");
        let config = stored.config.expect("trust config");
        assert_eq!(config["trustRule"]["hitCount"], json!(1));
        assert!(config["trustRule"]["lastHitAt"].as_str().is_some());
        let events = state
            .store
            .list_audit_events(cid, 10)
            .await
            .expect("audit events");
        assert!(
            events
                .iter()
                .any(|event| event.action == "tool_access.trust_rule_used")
        );

        // Expired trust rule is inactive -> skipped.
        let cid2 = seed_company(&state, "W19K").await;
        seed_decide_policy(
            &state,
            cid2,
            "ExpiredTrust",
            "trust_rule",
            1,
            json!({}),
            None,
            Some(json!({"trustRule": {"expiresAt": "2020-01-01T00:00:00.000Z"}})),
        )
        .await;
        let expired = decide_tool_access(&state.store, &decide_input(cid2, "send_email"))
            .await
            .expect("decide expired trust");
        assert_eq!(expired.decision["reasonCode"], json!("deny_default"));

        // Revoked trust rule is inactive -> skipped.
        let cid3 = seed_company(&state, "W19L").await;
        seed_decide_policy(
            &state,
            cid3,
            "RevokedTrust",
            "trust_rule",
            1,
            json!({}),
            None,
            Some(json!({"trustRule": {"revokedAt": "2026-01-01T00:00:00.000Z"}})),
        )
        .await;
        let revoked = decide_tool_access(&state.store, &decide_input(cid3, "send_email"))
            .await
            .expect("decide revoked trust");
        assert_eq!(revoked.decision["reasonCode"], json!("deny_default"));

        // Changed catalog version -> needs review.
        let cid4 = seed_company(&state, "W19M").await;
        let (_app, conn) = seed_enabled_connection(&state, cid4, "mcp_remote", "active", 1).await;
        let entry_id = seed_catalog_entry(&state, cid4, conn, "send_email", AT).await;
        let changed_id = seed_decide_policy(
            &state,
            cid4,
            "ChangedTrust",
            "trust_rule",
            1,
            json!({}),
            None,
            Some(json!({"trustRule": {"catalogVersionHash": "other-hash"}})),
        )
        .await;
        let mut changed_input = decide_input(cid4, "send_email");
        changed_input.catalog_entry_id = Some(entry_id.to_string());
        let changed = decide_tool_access(&state.store, &changed_input)
            .await
            .expect("decide changed trust");
        assert_eq!(changed.decision["decision"], json!("require_approval"));
        assert_eq!(
            changed.decision["reasonCode"],
            json!("requires_review_changed_tool")
        );
        assert_eq!(
            changed.decision["matchedPolicyIds"],
            json!([changed_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_explicit_block_scoped_overrides() {
        let (_router, state) = local_router().await;
        // Trust + later block -> block wins (priority inverted).
        let cid = seed_company(&state, "W19N").await;
        seed_decide_policy(
            &state,
            cid,
            "TrustFirst",
            "trust_rule",
            10,
            json!({}),
            None,
            Some(json!({"trustRule": {}})),
        )
        .await;
        let block_id = seed_decide_policy(
            &state,
            cid,
            "BlockLater",
            "block",
            20,
            json!({}),
            None,
            None,
        )
        .await;
        let got = decide_tool_access(&state.store, &decide_input(cid, "send_email"))
            .await
            .expect("decide trust vs block");
        assert_eq!(got.decision["reasonCode"], json!("deny_policy_block"));
        assert_eq!(
            got.decision["matchedPolicyIds"],
            json!([block_id.to_string()])
        );
        assert!(got.decision.get("policyExplanation").is_none());

        // Allow beats later block (first-match priority).
        let cid2 = seed_company(&state, "W19O").await;
        let allow_id = seed_decide_policy(
            &state,
            cid2,
            "AllowFirst",
            "allow",
            5,
            json!({}),
            None,
            None,
        )
        .await;
        seed_decide_policy(
            &state,
            cid2,
            "BlockLater2",
            "block",
            20,
            json!({}),
            None,
            None,
        )
        .await;
        let got2 = decide_tool_access(&state.store, &decide_input(cid2, "send_email"))
            .await
            .expect("decide allow vs block");
        assert_eq!(got2.decision["reasonCode"], json!("allow_policy"));
        assert_eq!(
            got2.decision["matchedPolicyIds"],
            json!([allow_id.to_string()])
        );

        // Plain require_approval is NOT overridden by block.
        let cid3 = seed_company(&state, "W19P").await;
        let req_id = seed_decide_policy(
            &state,
            cid3,
            "ReqFirst",
            "require_approval",
            10,
            json!({}),
            None,
            None,
        )
        .await;
        seed_decide_policy(
            &state,
            cid3,
            "BlockLater3",
            "block",
            20,
            json!({}),
            None,
            None,
        )
        .await;
        let got3 = decide_tool_access(&state.store, &decide_input(cid3, "send_email"))
            .await
            .expect("decide require vs block");
        assert_eq!(
            got3.decision["reasonCode"],
            json!("requires_approval_policy")
        );
        assert_eq!(
            got3.decision["matchedPolicyIds"],
            json!([req_id.to_string()])
        );
    }

    #[tokio::test]
    async fn decide_grant_governed_targeted_only() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19Q").await;
        let agent = seed_agent(&state, cid).await;
        let other_agent = seed_agent(&state, cid).await;
        let (_app, conn) = seed_enabled_connection(&state, cid, "rest_api", "active", 1).await;
        // Install exists for another agent only: the
        // connection requires install for this agent, so
        // the grant fallback is governed (targeted-only).
        seed_install(&state, cid, conn, "agent", &other_agent.to_string()).await;
        let mut input = decide_input(cid, "send_email");
        input.actor_type = "agent".to_owned();
        input.actor_id = agent.to_string();
        input.agent_id = Some(agent.to_string());
        input.connection_id = Some(conn.to_string());

        // Unscoped grant cannot satisfy governed fallback.
        seed_grant(&state, cid, "agent", &agent.to_string(), None).await;
        let unscoped = decide_tool_access(&state.store, &input)
            .await
            .expect("decide governed unscoped grant");
        assert_eq!(
            unscoped.decision["reasonCode"],
            json!("deny_connection_not_installed")
        );

        // Tool-targeted grant beats the install denial
        // (grants are unique per principal+key: update the
        // seeded row's scope).
        sqlx::query(
            "UPDATE principal_permission_grants SET scope = ? \
             WHERE company_id = ? AND principal_id = ? AND permission_key = 'tools:use'",
        )
        .bind(json!({"toolName": "send_email"}).to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .execute(state.store.pool())
        .await
        .expect("retarget grant");
        let targeted = decide_tool_access(&state.store, &input)
            .await
            .expect("decide governed targeted grant");
        assert_eq!(
            targeted.decision["reasonCode"],
            json!("allow_explicit_grant")
        );
        assert_eq!(
            targeted.decision["explanation"],
            json!("Tool access allowed by explicit grant.")
        );
        assert_eq!(targeted.decision["matchedPolicyIds"], json!([]));
    }

    #[tokio::test]
    async fn decide_install_precedence_and_plugin_deny() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19R").await;
        let agent = seed_agent(&state, cid).await;
        let (_app, conn) = seed_enabled_connection(&state, cid, "plugin", "active", 1).await;
        seed_decide_policy(&state, cid, "AllowP", "allow", 1, json!({}), None, None).await;
        let mut input = decide_input(cid, "send_email");
        input.actor_type = "agent".to_owned();
        input.actor_id = agent.to_string();
        input.agent_id = Some(agent.to_string());
        input.connection_id = Some(conn.to_string());

        // Plugin transport + not installed: immediate deny
        // before profiles/policies (explicit allow no bypass).
        let denied = decide_tool_access(&state.store, &input)
            .await
            .expect("decide plugin uninstalled");
        assert_eq!(
            denied.decision["reasonCode"],
            json!("deny_connection_not_installed")
        );
        assert_eq!(denied.decision["effectiveProfileIds"], json!([]));
        assert_eq!(denied.decision["matchedPolicyIds"], json!([]));

        seed_install(&state, cid, conn, "agent", &agent.to_string()).await;
        let allowed = decide_tool_access(&state.store, &input)
            .await
            .expect("decide plugin installed");
        assert_eq!(allowed.decision["reasonCode"], json!("allow_policy"));
    }

    #[tokio::test]
    async fn decide_early_denies() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19S").await;

        // Missing agent.
        let mut missing = decide_input(cid, "send_email");
        missing.actor_type = "agent".to_owned();
        missing.actor_id = Uuid::new_v4().to_string();
        let got = decide_tool_access(&state.store, &missing)
            .await
            .expect("decide missing agent");
        assert_eq!(got.decision["decision"], json!("deny"));
        assert_eq!(got.decision["allowed"], json!(false));
        assert_eq!(got.decision["reasonCode"], json!("deny_missing_agent"));
        assert_eq!(
            got.decision["explanation"],
            json!("Authenticated agent was not found in the company.")
        );
        assert_eq!(got.decision["effectiveProfileIds"], json!([]));

        // Run owned by another agent.
        let agent_a = seed_agent(&state, cid).await;
        let agent_b = seed_agent(&state, cid).await;
        let run_id = seed_run(&state, cid, agent_a, json!({})).await;
        let mut spoof = decide_input(cid, "send_email");
        spoof.actor_type = "agent".to_owned();
        spoof.actor_id = agent_b.to_string();
        spoof.agent_id = Some(agent_b.to_string());
        spoof.run = Some(DecideRunContext {
            heartbeat_run_id: Some(run_id.to_string()),
            ..Default::default()
        });
        let got = decide_tool_access(&state.store, &spoof)
            .await
            .expect("decide run spoof");
        assert_eq!(
            got.decision["reasonCode"],
            json!("deny_run_context_mismatch")
        );
        assert_eq!(
            got.decision["explanation"],
            json!("Supplied run context does not match the authenticated actor.")
        );

        // Supplied issue vs stored snapshot issue.
        let stored_issue = Uuid::new_v4();
        let run_id2 = seed_run(
            &state,
            cid,
            agent_a,
            json!({"issueId": stored_issue.to_string()}),
        )
        .await;
        let mut spoof2 = decide_input(cid, "send_email");
        spoof2.actor_type = "agent".to_owned();
        spoof2.actor_id = agent_a.to_string();
        spoof2.agent_id = Some(agent_a.to_string());
        spoof2.run = Some(DecideRunContext {
            heartbeat_run_id: Some(run_id2.to_string()),
            issue_id: Some(Uuid::new_v4().to_string()),
            ..Default::default()
        });
        let got = decide_tool_access(&state.store, &spoof2)
            .await
            .expect("decide issue spoof");
        assert_eq!(
            got.decision["reasonCode"],
            json!("deny_run_context_mismatch")
        );
        assert_eq!(
            got.decision["explanation"],
            json!("Supplied run context does not match the stored heartbeat context.")
        );

        // Disabled connection.
        let (_app, conn_off) = seed_enabled_connection(&state, cid, "rest_api", "active", 0).await;
        let mut off_input = decide_input(cid, "send_email");
        off_input.connection_id = Some(conn_off.to_string());
        let got = decide_tool_access(&state.store, &off_input)
            .await
            .expect("decide disabled connection");
        assert_eq!(
            got.decision["reasonCode"],
            json!("deny_disabled_connection")
        );
        assert_eq!(
            got.decision["explanation"],
            json!("Connection is disabled.")
        );

        // Disabled application (distinct from archived).
        let (app_id, conn_on) = seed_enabled_connection(&state, cid, "rest_api", "active", 1).await;
        sqlx::query("UPDATE tool_applications SET status = 'disabled' WHERE id = ?")
            .bind(app_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("disable app");
        let mut app_input = decide_input(cid, "send_email");
        app_input.connection_id = Some(conn_on.to_string());
        let got = decide_tool_access(&state.store, &app_input)
            .await
            .expect("decide disabled application");
        assert_eq!(
            got.decision["reasonCode"],
            json!("deny_disabled_application")
        );
        assert_eq!(
            got.decision["explanation"],
            json!("Application is disabled.")
        );
    }

    #[test]
    fn decide_pure_regex_safety_and_redaction_pins() {
        // isSafePolicyRegex verbatim heuristics (:740).
        assert!(!is_safe_policy_regex("^(a+)+$"));
        assert!(!is_safe_policy_regex("^(a|aa)*b$"));
        assert!(!is_safe_policy_regex("a|b"));
        assert!(!is_safe_policy_regex(&"x".repeat(257)));
        assert!(is_safe_policy_regex("^safe$"));
        assert!(!is_safe_policy_regex(r"tool\.(read|write)"));
        assert!(is_safe_policy_regex(r"^tool\.[a-z]+$"));

        // fieldMatches engine basics.
        assert!(js_regex_test("^safe$", "safe"));
        assert!(!js_regex_test("^safe$", "unsafe"));
        assert!(js_regex_test("sa.e", "xxsafe yy"));
        assert!(js_regex_test("[a-c]+$", "xxabc"));
        assert!(!js_regex_test("[a-c]+$", "xxabd"));
        assert!(!js_regex_test("(", "x"));

        // Redaction: sensitive key + secret value.
        let redacted = summarize_and_redact(&json!({
            "apiKey": "not-a-real-secret-value",
            "note": "prefix sk-abcdefghijklmnop suffix",
            "keep": "visible"
        }));
        assert_eq!(redacted.redacted["apiKey"], json!("[REDACTED]"));
        assert_eq!(redacted.redacted["note"], json!("[REDACTED]"));
        assert_eq!(redacted.redacted["keep"], json!("visible"));
        assert_eq!(redacted.plan["redactedFieldCount"], json!(2));
        assert_eq!(redacted.plan["redactedFields"], json!(["apiKey", "note"]));
    }

    #[tokio::test]
    async fn policy_crud_shapes_statuses_and_422s() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W19T").await;
        let base = format!("/api/companies/{cid}/tools/policies");

        let (status, body) = send(router.clone(), request(Method::GET, &base, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["policies"], json!([]));

        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({"name": "P1", "policyType": "allow"})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["name"], json!("P1"));
        assert_eq!(created["priority"], json!(100));
        assert_eq!(created["enabled"], json!(true));
        assert_eq!(created["selectors"], json!({}));
        assert_eq!(created["policyType"], json!("allow"));
        let policy_id = created["id"].as_str().expect("id").to_owned();

        // Duplicate name -> 409 verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({"name": "P1", "policyType": "block"})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("A tool policy with that name already exists")
        );

        // trust_rule via generic create -> 422 managed message.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({"name": "T1", "policyType": "trust_rule"})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Trust rules are managed through the trust-rule promotion and revoke endpoints")
        );

        // Non-rate_limit with config -> 422 verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({"name": "B1", "policyType": "block", "config": {"x": 1}})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Tool policy type 'block' does not support config")
        );

        // rate_limit without positive limit/window -> 422.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({"name": "R1", "policyType": "rate_limit", "config": {}})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Rate-limit policy config requires positive numeric limit and windowSeconds")
        );

        // Unsupported conditions -> 422 with details.issues.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({
                    "name": "C1",
                    "policyType": "allow",
                    "conditions": {"args": {"body": "safe"}}
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Tool policy conditions include unsupported runtime semantics")
        );
        assert_eq!(body["details"]["issues"][0]["path"], json!("args"));
        assert!(
            body["details"]["issues"][0]["message"]
                .as_str()
                .expect("issue message")
                .contains("Unrecognized")
        );

        // Unsafe regex -> 422 verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({
                    "name": "RX1",
                    "policyType": "allow",
                    "conditions": {"arguments": {"fieldMatches": {"x": "^(a+)+$"}}}
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Tool policy fieldMatches includes an unsafe regular expression")
        );

        // PATCH: priority update; empty patch refine; bad id 400.
        let patch_url = format!("{base}/{policy_id}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &patch_url,
                Some(json!({"priority": 55})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["priority"], json!(55));

        let (status, body) = send(
            router.clone(),
            request(Method::PATCH, &patch_url, Some(json!({})), true),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("At least one tool policy field is required")
        );

        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("{base}/not-a-uuid"),
                Some(json!({"priority": 1})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("Expected a resource identifier"));

        // Cross-company PATCH -> masked generic 404.
        let other_cid = seed_company(&state, "W19U").await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("/api/companies/{other_cid}/tools/policies/{policy_id}"),
                Some(json!({"priority": 1})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Tool policy not found"));

        // DELETE returns bare row; second delete 404s.
        let (status, body) = send(
            router.clone(),
            request(Method::DELETE, &patch_url, None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], json!(policy_id));
        let (status, _) = send(
            router.clone(),
            request(Method::DELETE, &patch_url, None, true),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn policy_duplicate_and_reorder_routes() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W19V").await;
        let base = format!("/api/companies/{cid}/tools/policies");

        let create =
            |name: &str, policy_type: &str| json!({"name": name, "policyType": policy_type});
        let (_, first) = send(
            router.clone(),
            request(Method::POST, &base, Some(create("Alpha", "allow")), true),
        )
        .await;
        let (_, second) = send(
            router.clone(),
            request(Method::POST, &base, Some(create("Beta", "block")), true),
        )
        .await;
        let first_id = first["id"].as_str().expect("first id").to_owned();
        let second_id = second["id"].as_str().expect("second id").to_owned();

        // Duplicate: "<name> copy", priority+1, enabled=false.
        let (status, dup) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/{first_id}/duplicate"),
                Some(json!({})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{dup}");
        assert_eq!(dup["name"], json!("Alpha copy"));
        assert_eq!(dup["enabled"], json!(false));
        assert_eq!(dup["priority"], json!(101));
        assert_eq!(dup["policyType"], json!("allow"));
        let dup_id = dup["id"].as_str().expect("dup id").to_owned();

        let (status, dup2) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/{first_id}/duplicate"),
                Some(json!({})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{dup2}");
        assert_eq!(dup2["name"], json!("Alpha copy 2"));
        let dup2_id = dup2["id"].as_str().expect("dup2 id").to_owned();

        // Reorder in sent order -> priorities 100,200,300,400.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/reorder"),
                Some(json!({"policyIds": [second_id, first_id, dup_id, dup2_id]})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let names: Vec<Value> = body["policies"]
            .as_array()
            .expect("policies")
            .iter()
            .map(|row| row["name"].clone())
            .collect();
        assert_eq!(
            names,
            vec![
                json!("Beta"),
                json!("Alpha"),
                json!("Alpha copy"),
                json!("Alpha copy 2")
            ]
        );
        let priorities: Vec<Value> = body["policies"]
            .as_array()
            .expect("policies")
            .iter()
            .map(|row| row["priority"].clone())
            .collect();
        assert_eq!(
            priorities,
            vec![json!(100), json!(200), json!(300), json!(400)]
        );
        assert_eq!(
            activity_count(&state, "tool_policy.reordered", cid).await,
            1
        );

        // Duplicate ids -> 400 verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/reorder"),
                Some(json!({"policyIds": [first_id.clone(), first_id]})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("policyIds must not contain duplicates")
        );

        // Foreign id -> 422 with missingPolicyIds details.
        let other_cid = seed_company(&state, "W19W").await;
        let foreign = seed_decide_policy(
            &state,
            other_cid,
            "Foreign",
            "allow",
            1,
            json!({}),
            None,
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/reorder"),
                Some(json!({"policyIds": [
                    second_id, first_id.clone(), dup_id.clone(), dup2_id.clone(),
                    foreign.to_string()
                ]})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("All reordered policies must belong to the company")
        );
        assert_eq!(
            body["details"]["missingPolicyIds"],
            json!([foreign.to_string()])
        );

        // Incomplete set -> 422 with count details.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("{base}/reorder"),
                Some(json!({"policyIds": [first_id]})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Reorder must include every non-trust policy for the company")
        );
        assert_eq!(body["details"]["expectedPolicyCount"], json!(4));
        assert_eq!(body["details"]["receivedPolicyCount"], json!(1));
    }

    #[tokio::test]
    async fn trust_rules_list_and_revoke_routes() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W19X").await;
        let trust_id = seed_decide_policy(
            &state,
            cid,
            "TrustRule",
            "trust_rule",
            1,
            json!({}),
            None,
            Some(json!({"trustRule": {"hitCount": 3}})),
        )
        .await;
        let generic_id =
            seed_decide_policy(&state, cid, "Generic", "allow", 1, json!({}), None, None).await;

        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/trust-rules"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["trustRules"].as_array().expect("trustRules").len(), 1);
        assert_eq!(body["trustRules"][0]["id"], json!(trust_id.to_string()));

        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/policies"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["policies"].as_array().expect("policies").len(), 1);
        assert_eq!(body["policies"][0]["id"], json!(generic_id.to_string()));

        // Revoke: soft, 200 bare, reason stamped, audit row.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/trust-rules/{trust_id}/revoke"),
                Some(json!({"reason": "Tool scope changed"})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["enabled"], json!(false));
        assert_eq!(
            body["config"]["trustRule"]["revocationReason"],
            json!("Tool scope changed")
        );
        assert_eq!(body["config"]["trustRule"]["hitCount"], json!(3));
        assert!(body["config"]["trustRule"]["revokedAt"].as_str().is_some());
        let events = state.store.list_audit_events(cid, 10).await.expect("audit");
        let revoke_event = events
            .iter()
            .find(|event| event.action == "tool_access.trust_rule_revoked")
            .expect("revoke audit row");
        assert_eq!(revoke_event.outcome, "success");
        assert_eq!(
            revoke_event.reason_code.as_deref(),
            Some("trust_rule_revoked")
        );
        assert_eq!(revoke_event.details["reason"], json!("Tool scope changed"));

        // Revoke a generic policy -> 404 verbatim.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/trust-rules/{generic_id}/revoke"),
                Some(json!({})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Tool trust rule not found"));
    }

    #[tokio::test]
    async fn policy_test_route_decisions_and_audit() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "W19Y").await;
        seed_allow_profile(&state, cid, "prof-y", "send_email").await;
        let url = format!("/api/companies/{cid}/tools/policy/test");
        let test_body = |extra: Value| {
            let mut body = json!({
                "companyId": cid.to_string(),
                "actor": {"actorType": "user", "actorId": "user-1"},
                "request": {"toolName": "send_email"},
            });
            body.as_object_mut()
                .expect("body object")
                .extend(extra.as_object().expect("extra object").clone());
            body
        };

        // No writeAuditEvent -> auditEvent null.
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &url, Some(test_body(json!({}))), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["decision"]["reasonCode"], json!("allow_profile"));
        assert_eq!(body["decision"]["allowed"], json!(true));
        assert_eq!(body["auditEvent"], Value::Null);

        // writeAuditEvent -> legacy row, secret redacted,
        // toolCallEvent null (deferred W3-22).
        let mut with_secret = test_body(json!({"writeAuditEvent": true}));
        with_secret["request"]["arguments"] =
            json!({"apiKey": "sk-abcdefghijklmnop", "body": "hi"});
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &url, Some(with_secret), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let legacy = &body["auditEvent"]["legacyAuditEvent"];
        assert_eq!(legacy["action"], json!("tool_access.policy_decision"));
        assert_eq!(legacy["outcome"], json!("success"));
        assert_eq!(legacy["reasonCode"], json!("allow_profile"));
        let call_event = &body["auditEvent"]["toolCallEvent"];
        assert_eq!(call_event["eventType"], json!("policy_decision"));
        assert_eq!(call_event["outcome"], json!("success"));
        assert_eq!(call_event["decision"], json!("allow"));
        assert_eq!(call_event["toolName"], json!("send_email"));
        assert_eq!(call_event["companyId"], json!(cid.to_string()));
        assert!(call_event["id"].as_str().is_some_and(|d| !d.is_empty()));
        assert!(
            call_event["createdAt"]
                .as_str()
                .is_some_and(|d| !d.is_empty())
        );
        let serialized = body.to_string();
        assert!(!serialized.contains("sk-abcdefghijklmnop"), "{body}");
        assert!(serialized.contains("[REDACTED]"), "{body}");
        assert_eq!(
            legacy["details"]["argumentsSummary"]["redactedFields"],
            json!(["apiKey"])
        );

        // Plugin connection + uninstalled agent actor (in
        // body) -> immediate install deny as a 200 decision.
        let agent = seed_agent(&state, cid).await;
        let (_app, conn) = seed_enabled_connection(&state, cid, "plugin", "active", 1).await;
        let mut plugin_body = test_body(json!({}));
        plugin_body["actor"] = json!({"actorType": "agent", "actorId": agent.to_string()});
        plugin_body["request"]["connectionId"] = json!(conn.to_string());
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &url, Some(plugin_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["decision"]["decision"], json!("deny"));
        assert_eq!(
            body["decision"]["reasonCode"],
            json!("deny_connection_not_installed")
        );

        seed_install(&state, cid, conn, "agent", &agent.to_string()).await;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &url, Some(plugin_body), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["decision"]["reasonCode"], json!("allow_profile"));
    }

    #[tokio::test]
    async fn policy_routes_viewer_agent_gates() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W19Z").await;
        let agent = seed_agent(&state, cid).await;

        // Viewer: GET passes read gate, mutations 403.
        let viewer = member_with_role(&state, cid, "viewer", "ViewerZ").await;
        let result = list_tool_policies(
            State(state.clone()),
            session_board(viewer, vec![cid]),
            Path(cid.to_string()),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["policies"], json!([]));

        let result = create_tool_policy(
            State(state.clone()),
            session_board(viewer, vec![cid]),
            Path(cid.to_string()),
            Json(json!({"name": "Nope", "policyType": "allow"})),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], json!("Permission denied"));

        // Agent actor: denied at the board gate.
        let agent_actor = Actor::Agent {
            agent_id: agent,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let result = list_tool_policies(
            State(state.clone()),
            agent_actor.clone(),
            Path(cid.to_string()),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let result = policy_test(
            State(state.clone()),
            agent_actor,
            Path(cid.to_string()),
            Json(json!({
                "companyId": cid.to_string(),
                "actor": {"actorType": "user", "actorId": "user-1"},
                "request": {"toolName": "send_email"},
            })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn decide_gateway_only_hides_additive_app_profile() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "W21A").await;
        let (app_id, conn) = seed_enabled_connection(&state, cid, "rest_api", "active", 1).await;
        let _ = app_id;

        // Gateway's own profile: default deny, no entries.
        let gateway_profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: "gw-own".to_owned(),
                    name: "gw-own".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("gateway profile");
        let gateway = state
            .store
            .create_named_gateway(
                cid,
                &paperclip_db::NewToolMcpGateway {
                    name: "GW".to_owned(),
                    slug: "gw".to_owned(),
                    display_slug: "gw".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    profile_id: gateway_profile.id,
                    default_profile_mode: "gateway_only".to_owned(),
                    context_scope_type: "none".to_owned(),
                    context_scope_id: None,
                    agent_id: None,
                    project_id: None,
                    issue_id: None,
                    approval_issue_id: None,
                    auth_config: json!({}),
                    header_policy: json!({}),
                    metadata_policy: json!({}),
                    on_demand_tools_config: json!({}),
                    metadata: json!({}),
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("gateway");

        // Additive app profile (connection-access) bound at
        // company tier, includes the tool.
        let app_profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: format!("app:{conn}"),
                    name: "app-prof".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({
                        "source": "app_gallery_finish",
                        "connectionId": conn.to_string(),
                    }),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "tool_name".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: None,
                        tool_name: Some("send_email".to_owned()),
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("app profile");
        state
            .store
            .create_profile_binding(
                cid,
                app_profile.id,
                "company",
                &cid.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("app binding");

        let mut plain = decide_input(cid, "send_email");
        plain.connection_id = Some(conn.to_string());
        let no_gateway = decide_tool_access(&state.store, &plain)
            .await
            .expect("decide without gateway");
        assert_eq!(no_gateway.decision["reasonCode"], json!("allow_profile"));

        let mut with_gateway = plain.clone();
        with_gateway.run = Some(DecideRunContext {
            gateway_id: Some(gateway.id.to_string()),
            ..Default::default()
        });
        let gated = decide_tool_access(&state.store, &with_gateway)
            .await
            .expect("decide with gateway_only gateway");
        assert_eq!(gated.decision["reasonCode"], json!("deny_default"));
        assert_eq!(
            gated.decision["effectiveProfileIds"],
            json!([gateway_profile.id.to_string()])
        );
    }

    #[tokio::test]
    async fn create_shape_conflict_and_activity() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PA").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        let body = json!({
            "profileKey": "key-1",
            "name": "Profile One",
            "entries": [{ "selectorType": "connection", "connectionId": conn.to_string() }],
        });
        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(body.clone()),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        assert_eq!(created["profileKey"], json!("key-1"));
        assert_eq!(created["entries"].as_array().expect("entries").len(), 1);
        assert!(created["summary"].is_object());
        assert_eq!(created["newToolsPendingCount"], json!(0));
        let profile_id = Uuid::parse_str(created["id"].as_str().expect("id")).expect("uuid");
        assert_eq!(
            activity_count(&state, "tool_profile.created", profile_id).await,
            1
        );
        // Duplicate name → coded 409.
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(body),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            json!("A tool access record with that name already exists")
        );
        assert_eq!(body["code"], json!("tool_access_name_conflict"));
    }

    #[tokio::test]
    async fn entry_shape_and_ref_errors() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PB").await;
        let other = seed_company(&state, "PB2").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        let (_app2, foreign_conn) = seed_connection(&state, other).await;
        let foreign_catalog = seed_catalog_entry(&state, other, foreign_conn, "fx", AT).await;
        let mk = |entries: Value| json!({ "profileKey": "k1", "name": "P", "entries": entries });
        // Shape: connection selector without connectionId → 400 exact.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(mk(json!([{ "selectorType": "connection" }]))),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("Connection profile entries require connectionId")
        );
        // Unknown connection → 404.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(mk(json!([{
                    "selectorType": "connection",
                    "connectionId": Uuid::new_v4().to_string()
                }]))),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Tool connection not found"));
        // Foreign catalog entry → 422.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(mk(json!([{
                    "selectorType": "catalog_entry",
                    "catalogEntryId": foreign_catalog.to_string()
                }]))),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Tool profile catalog entry selector must belong to the same company")
        );
        // Missing application → 404.
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(mk(json!([{
                    "selectorType": "application",
                    "applicationId": Uuid::new_v4().to_string()
                }]))),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Tool application not found"));
        let _ = conn;
    }

    #[tokio::test]
    async fn summary_and_configuration_shapes() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PC").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        seed_catalog_entry(&state, cid, conn, "tool_a", AT).await;
        // app:{conn} managed-key profile (created directly in store).
        state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: format!("app:{conn}"),
                    name: "App Profile".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({ "source": "app_gallery_finish", "connectionId": conn.to_string() }),
                    entries: vec![NewToolProfileEntry {
                        selector_type: "connection".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: Some(conn),
                        catalog_entry_id: None,
                        tool_name: None,
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("seed app profile");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/profiles/summary"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["profiles"].as_array().expect("profiles array");
        assert_eq!(items.len(), 1);
        let keys: std::collections::HashSet<&str> = items[0]
            .as_object()
            .expect("item")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            keys,
            HashSet::from([
                "id",
                "name",
                "status",
                "updatedAt",
                "newToolsPendingCount",
                "summary"
            ])
        );
        assert_eq!(items[0]["summary"]["allowedToolCount"], json!(1));
        assert_eq!(items[0]["summary"]["totalToolCount"], json!(1));
        assert_eq!(items[0]["summary"]["accessMode"], json!("selected"));

        let (status, body) = send(
            router,
            request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/profile-configuration"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let profiles = body["profiles"].as_array().expect("profiles array");
        assert_eq!(profiles.len(), 1);
        assert!(
            profiles[0].get("summary").is_none(),
            "no summary keys: {profiles:?}"
        );
        assert!(profiles[0].get("newToolsPendingCount").is_none());
        assert_eq!(profiles[0]["entries"].as_array().expect("entries").len(), 1);
    }

    #[tokio::test]
    async fn entry_patch_and_delete_round_trip() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PD").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        let (status, created) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/profiles"),
                Some(json!({ "profileKey": "k1", "name": "P" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        let profile_id = created["id"].as_str().expect("profile id").to_owned();
        let (status, entry) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-profiles/{profile_id}/entries"),
                Some(json!({
                    "selectorType": "connection",
                    "connectionId": conn.to_string()
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{entry}");
        let entry_id = entry["id"].as_str().expect("entry id").to_owned();
        let (status, patched) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("/api/tool-profile-entries/{entry_id}"),
                Some(json!({ "effect": "exclude" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{patched}");
        assert_eq!(patched["effect"], json!("exclude"));
        assert_eq!(
            patched["connectionId"],
            json!(conn.to_string()),
            "merged keep"
        );
        let (status, deleted) = send(
            router,
            request(
                Method::DELETE,
                &format!("/api/tool-profile-entries/{entry_id}"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{deleted}");
        assert_eq!(deleted["id"], json!(entry_id));
    }

    #[tokio::test]
    async fn new_tools_review_route_flow() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PE").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        let seed_row = seed_catalog_entry(&state, cid, conn, "seed_tool", AT).await;
        let fresh = seed_catalog_entry(&state, cid, conn, "new_tool", LATER).await;
        state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "k1".to_owned(),
                    name: "P".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![NewToolProfileEntry {
                        selector_type: "catalog_entry".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: Some(seed_row),
                        tool_name: None,
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("seed profile");
        sqlx::query("UPDATE tool_profiles SET created_at = ? WHERE profile_key = 'k1'")
            .bind(AT)
            .execute(state.store.pool())
            .await
            .expect("pin created_at");
        let profile_id = state
            .store
            .list_tool_profiles(cid)
            .await
            .expect("list")
            .into_iter()
            .next()
            .expect("one profile")
            .id;
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-profiles/{profile_id}/new-tools"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["pendingCount"], json!(1));
        assert_eq!(body["tools"][0]["catalogEntryId"], json!(fresh.to_string()));
        assert_eq!(body["tools"][0]["toolName"], json!("new_tool"));

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-profiles/{profile_id}/new-tools/review"),
                Some(json!({ "decisions": [{ "catalogEntryId": fresh.to_string(), "decision": "keep_blocked" }] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["keptBlockedCount"], json!(1));
        assert_eq!(body["allowedCount"], json!(0));
        // Second review: nothing pending → 400 exact.
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &format!("/api/tool-profiles/{profile_id}/new-tools/review"),
                Some(json!({ "decisions": [{ "catalogEntryId": fresh.to_string(), "decision": "allow" }] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("No new tools are pending review for this profile")
        );
    }

    #[tokio::test]
    async fn non_uuid_profile_id_400_and_delete_guards() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "PF").await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                "/api/tool-profiles/not-a-uuid/new-tools",
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], json!("Expected a resource identifier"));

        let source = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "k1".to_owned(),
                    name: "Source".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("source");
        let target = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "k2".to_owned(),
                    name: "Target".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("target");
        // force+reassign → 400 exact.
        let (status, body) = send(
            router.clone(),
            request(
                Method::DELETE,
                &format!("/api/tool-profiles/{}", source.id),
                Some(json!({ "force": true, "reassignToProfileId": target.id.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            json!("Use either force or reassignToProfileId when deleting a tool profile, not both")
        );
        // Company-default guard → 422 exact (seed company binding).
        sqlx::query(
            "INSERT INTO tool_profile_bindings \
             (id, company_id, profile_id, target_type, target_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'company', ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(source.id.to_string())
        .bind(cid.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed default binding");
        let (status, body) = send(
            router,
            request(
                Method::DELETE,
                &format!("/api/tool-profiles/{}", source.id),
                Some(json!({})),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!(
                "Cannot delete the company default tool profile. Reassign the default profile or pass force=true to delete it."
            )
        );
    }

    async fn finish(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = result.unwrap_or_else(ApiError::into_response);
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn session_board(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn member_with_role(state: &AppState, cid: Uuid, role: &str, tag: &str) -> Uuid {
        let user = state
            .store
            .create_user(
                tag,
                &format!("{}-{}@x.io", tag.to_lowercase(), Uuid::new_v4()),
                None,
            )
            .await
            .expect("user");
        state
            .store
            .ensure_membership(cid, "user", &user.id.to_string(), Some(role))
            .await
            .expect("membership");
        user.id
    }

    #[tokio::test]
    async fn direct_handler_gates_viewer_owner_agent_cross_company() {
        let (_router, state) = local_router().await;
        let cid = seed_company(&state, "PG").await;
        let other_cid = seed_company(&state, "PG2").await;
        let agent = state
            .store
            .create_agent(
                cid,
                "Agent A",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id;
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "k1".to_owned(),
                    name: "P".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("profile");
        let create_body = json!({ "profileKey": "k2", "name": "Second" });

        // Viewer member: mutation denied.
        let viewer = member_with_role(&state, cid, "viewer", "Viewer").await;
        let result = create_profile(
            State(state.clone()),
            session_board(viewer, vec![cid]),
            Path(cid.to_string()),
            Json(create_body.clone()),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Owner member: tools:admin fallback allows.
        let owner = member_with_role(&state, cid, "owner", "Owner").await;
        let result = create_profile(
            State(state.clone()),
            session_board(owner, vec![cid]),
            Path(cid.to_string()),
            Json(create_body),
        )
        .await;
        let (status, body) = finish(result).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");

        // Agent actor: denied.
        let agent_actor = Actor::Agent {
            agent_id: agent,
            company_id: cid,
            responsible_user_id: "local-board".to_owned(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let result = duplicate_profile(
            State(state.clone()),
            agent_actor,
            Path(profile.id.to_string()),
            Json(json!({ "name": "Copy" })),
        )
        .await;
        let (status, _) = finish(result).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Foreign-company owner: masked 404 identical to unknown id.
        let outsider = member_with_role(&state, other_cid, "owner", "Outsider").await;
        let foreign = patch_profile(
            State(state.clone()),
            session_board(outsider, vec![other_cid]),
            Path(profile.id.to_string()),
            Json(json!({ "name": "Nope" })),
        )
        .await;
        let (status, foreign_body) = finish(foreign).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{foreign_body}");
        let unknown = patch_profile(
            State(state),
            session_board(outsider, vec![other_cid]),
            Path(Uuid::new_v4().to_string()),
            Json(json!({ "name": "Nope" })),
        )
        .await;
        let (_, unknown_body) = finish(unknown).await;
        assert_eq!(foreign_body, unknown_body);
        assert_eq!(foreign_body, json!({ "error": "Tool profile not found" }));
    }

    async fn seed_agent(state: &AppState, cid: Uuid) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                "Agent A",
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter"),
                &json!({}),
                None,
                false,
            )
            .await
            .expect("agent")
            .id
    }

    fn entry(
        selector_type: &str,
        effect: &str,
        connection_id: Option<Uuid>,
        tool_name: Option<&str>,
    ) -> NewToolProfileEntry {
        NewToolProfileEntry {
            selector_type: selector_type.to_owned(),
            effect: effect.to_owned(),
            application_id: None,
            connection_id,
            catalog_entry_id: None,
            tool_name: tool_name.map(str::to_owned),
            risk_level: None,
            conditions: None,
        }
    }

    #[tokio::test]
    async fn bind_unbind_and_installs_routes() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "BD").await;
        let (_app, conn) = seed_connection(&state, cid).await;
        let agent_id = seed_agent(&state, cid).await;
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "default".to_owned(),
                    name: "Default".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("profile");
        let base = format!("/api/companies/{cid}/tools/profiles/{}/bind", profile.id);
        let unbind_url = format!("/api/companies/{cid}/tools/profiles/{}/unbind", profile.id);

        // Validation 422s in frozen order.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({ "targetType": "nope", "targetId": "x" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m.contains("targetType must be one of")),
            "{body}"
        );
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({ "targetType": "agent", "targetId": "  " })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({
                    "targetType": "agent",
                    "targetId": agent_id.to_string(),
                    "priority": 10001
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m.contains("priority must be an integer")),
            "{body}"
        );
        // Target existence 422s.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({ "targetType": "company", "targetId": Uuid::new_v4().to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m.contains("must match the profile company")),
            "{body}"
        );
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &base,
                Some(json!({ "targetType": "agent", "targetId": Uuid::new_v4().to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m.contains("agent target was not found")),
            "{body}"
        );

        // Happy bind 201 + duplicate coded 409.
        let bind_body = json!({ "targetType": "agent", "targetId": agent_id.to_string() });
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &base, Some(bind_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["profileId"], json!(profile.id.to_string()));
        assert_eq!(body["priority"], json!(100));
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &base, Some(bind_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], json!(TOOL_PROFILE_NAME_CONFLICT));
        assert_eq!(body["code"], json!("tool_access_name_conflict"));

        // Unbind 1 then 0 (success), activity rows logged.
        let unbind_body = json!({ "targetType": "agent", "targetId": agent_id.to_string() });
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &unbind_url, Some(unbind_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["unbound"], json!(1));
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &unbind_url, Some(unbind_body), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["unbound"], json!(0));
        assert_eq!(
            activity_count(&state, "tool_profile_binding.created", profile.id).await,
            0,
            "created activity keys on binding id"
        );

        // Installs PUT schema errors.
        let installs_url = format!("/api/tool-connections/{conn}/installs");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PUT,
                &installs_url,
                Some(json!({ "installs": [], "bogus": 1 })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body["error"]
                .as_str()
                .is_some_and(|m| m.contains("Unrecognized key")),
            "{body}"
        );
        let many: Vec<Value> = (0..1001)
            .map(|_| json!({ "targetType": "company", "targetId": cid.to_string() }))
            .collect();
        let (status, body) = send(
            router.clone(),
            request(
                Method::PUT,
                &installs_url,
                Some(json!({ "installs": many })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PUT,
                &installs_url,
                Some(json!({ "installs": [{ "targetType": "bogus", "targetId": "x" }] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::PUT,
                &installs_url,
                Some(json!({ "installs": [{ "targetType": "company", "targetId": Uuid::new_v4().to_string() }] })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

        // Valid PUT snapshot (agent before company), retain ids.
        let put_body = json!({
            "installs": [
                { "targetType": "company", "targetId": cid.to_string() },
                { "targetType": "agent", "targetId": agent_id.to_string() }
            ]
        });
        let (status, body) = send(
            router.clone(),
            request(Method::PUT, &installs_url, Some(put_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connectionId"], json!(conn.to_string()));
        let first_ids: Vec<&str> = body["installs"]
            .as_array()
            .expect("installs")
            .iter()
            .map(|row| row["id"].as_str().expect("id"))
            .collect();
        assert_eq!(body["installs"][0]["targetType"], json!("agent"));
        assert_eq!(body["installs"][1]["targetType"], json!("company"));
        let (status, body2) = send(
            router.clone(),
            request(Method::PUT, &installs_url, Some(put_body), true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        let second_ids: Vec<&str> = body2["installs"]
            .as_array()
            .expect("installs")
            .iter()
            .map(|row| row["id"].as_str().expect("id"))
            .collect();
        assert_eq!(first_ids, second_ids, "retained install ids preserved");

        // GET installs + 404/400 shapes.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, &installs_url, None, true),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["installs"].as_array().expect("installs").len(), 2);
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-connections/{}/installs", Uuid::new_v4()),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], json!("Tool connection not found"));
        let (status, _) = send(
            router,
            request(
                Method::GET,
                "/api/tool-connections/nope/installs",
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn effective_access_lane() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "EF").await;
        let agent_id = seed_agent(&state, cid).await;
        let (_app1, conn1) = seed_connection(&state, cid).await;
        // Second connection with a distinct application name
        // (seed_connection hardcodes "App", unique per company).
        let conn2 = {
            let app2 = state
                .store
                .create_tool_application(
                    cid,
                    &NewToolApplicationFull {
                        application_key: Some(format!("app-{}", Uuid::new_v4())),
                        name: "App2".to_owned(),
                        type_: "rest_api".to_owned(),
                        status: "active".to_owned(),
                        description: None,
                        plugin_id: None,
                        owner_agent_id: None,
                        owner_user_id: None,
                        metadata: "{}".to_owned(),
                    },
                )
                .await
                .expect("app2");
            let conn_id = Uuid::now_v7();
            sqlx::query(
                "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
                 transport, status, created_at, updated_at) \
                 VALUES (?, ?, ?, 'Conn2', ?, 'mcp_remote', 'active', ?, ?)",
            )
            .bind(conn_id.to_string())
            .bind(cid.to_string())
            .bind(app2.id.to_string())
            .bind(format!("conn/{conn_id}"))
            .bind(AT)
            .bind(AT)
            .execute(state.store.pool())
            .await
            .expect("seed connection 2");
            conn_id
        };
        seed_catalog_entry(&state, cid, conn1, "alpha", AT).await;
        seed_catalog_entry(&state, cid, conn1, "beta", AT).await;
        seed_catalog_entry(&state, cid, conn2, "gamma", AT).await;

        let company_profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "co".to_owned(),
                    name: "Company".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![entry("tool_name", "include", None, Some("alpha"))],
                },
            )
            .await
            .expect("company profile");
        state
            .store
            .create_profile_binding(
                cid,
                company_profile.id,
                "company",
                &cid.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("bind company");
        let agent_profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "ag".to_owned(),
                    name: "Agent".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![
                        entry("tool_name", "include", None, Some("beta")),
                        entry("tool_name", "exclude", None, Some("beta")),
                    ],
                },
            )
            .await
            .expect("agent profile");
        state
            .store
            .create_profile_binding(
                cid,
                agent_profile.id,
                "agent",
                &agent_id.to_string(),
                50,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("bind agent");

        let url = format!("/api/companies/{cid}/tools/profiles/effective/agents/{agent_id}");
        // Agent tier wins narrowest; beta excluded by own profile.
        let (status, body) = send(router.clone(), request(Method::GET, &url, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["agentId"], json!(agent_id.to_string()));
        assert_eq!(
            body["profiles"].as_array().expect("profiles").len(),
            1,
            "{body}"
        );
        assert_eq!(
            body["profiles"][0]["id"],
            json!(agent_profile.id.to_string())
        );
        assert_eq!(body["profiles"][0]["profileKey"], json!("ag"));
        assert_eq!(body["allowedToolNames"], json!([]), "{body}");
        assert_eq!(body["bindings"].as_array().expect("bindings").len(), 1);
        assert_eq!(body["entries"].as_array().expect("entries").len(), 2);

        // App profile appends additively with its connection tools.
        let app_profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: format!("app:{conn2}"),
                    name: "App2".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({ "source": "tool_connection_install", "connectionId": conn2 }),
                    entries: vec![entry("connection", "include", Some(conn2), None)],
                },
            )
            .await
            .expect("app profile");
        state
            .store
            .create_profile_binding(
                cid,
                app_profile.id,
                "company",
                &cid.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("bind app");
        let (status, body) = send(router.clone(), request(Method::GET, &url, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["profiles"].as_array().expect("profiles").len(),
            2,
            "{body}"
        );
        assert_eq!(body["allowedToolNames"], json!(["gamma"]), "{body}");
        assert_eq!(body["allowedTools"][0]["toolName"], json!("gamma"));

        // Marker makes uninstalled conn2 require install -> blocked.
        sqlx::query("UPDATE tool_connections SET config = ? WHERE id = ?")
            .bind(r#"{"agentAccessConfigured":true}"#)
            .bind(conn2.to_string())
            .execute(state.store.pool())
            .await
            .expect("marker");
        let (status, body) = send(router.clone(), request(Method::GET, &url, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(
            body["allowedToolNames"],
            json!([]),
            "boundary blocks: {body}"
        );

        // Installing conn2 for the agent unblocks + lists it.
        state
            .store
            .replace_connection_installs(
                cid,
                conn2,
                &[("agent".to_owned(), agent_id.to_string())],
                None,
                None,
            )
            .await
            .expect("install conn2");
        let (status, body) = send(router.clone(), request(Method::GET, &url, None, true)).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["allowedToolNames"], json!(["gamma"]), "{body}");
        let installed = body["installedConnections"].as_array().expect("installed");
        assert_eq!(installed.len(), 1);
        assert_eq!(installed[0]["id"], json!(conn2.to_string()));
        assert_eq!(installed[0]["installs"][0]["targetType"], json!("agent"));

        // Unknown agent -> 422 verbatim.
        let (status, body) = send(
            router,
            request(
                Method::GET,
                &format!(
                    "/api/companies/{cid}/tools/profiles/effective/agents/{}",
                    Uuid::new_v4()
                ),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            json!("Tool profile effective agent must belong to the same company")
        );
    }
}
