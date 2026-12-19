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
//! Bounded guard (frozen decision 1): masked-404 company fence;
//! mutations require instance-admin/local-implicit OR
//! `tools:manage_profiles` OR `tools:admin` (TS tools:admin
//! fallback). Agent actors are denied — the delegated-agent
//! management guard is deferred. Dual `connections:configure`
//! authorization, per-row filtering, and the 0159 gateway
//! RESTRICT FK are recorded divergences.

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{
    DeleteToolProfileOutcome, NewToolProfile, NewToolProfileEntry, ReviewNewToolsOutcome,
    TOOL_PROFILE_NAME_CONFLICT, ToolCatalogEntryRow, ToolProfileBindingRow, ToolProfileEntryRow,
    ToolProfilePatch, ToolProfileRow, pending_catalog_entries,
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::permission_held;

const PROFILE_NOT_FOUND: &str = "Tool profile not found";
const ENTRY_NOT_FOUND: &str = "Tool profile entry not found";
const CONNECTION_NOT_FOUND: &str = "Tool connection not found";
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
            "/api/tool-profiles/{id}/entries",
            axum::routing::post(create_entry),
        )
        .route(
            "/api/tool-profile-entries/{id}",
            axum::routing::patch(patch_entry).delete(delete_entry),
        )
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

fn profile_json(row: &ToolProfileRow) -> Value {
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

fn entry_json(row: &ToolProfileEntryRow) -> Value {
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

fn binding_json(row: &ToolProfileBindingRow) -> Value {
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
}
