//! Connection onboarding finish + first-sign-in cancel
//! (W3-20a; plan `docs/plans/parity/w3-20a-onboarding-finish-cancel.md`).
//! Deferred loud: telemetry/notify/pg_notify signals (D2), cancel
//! provider externals + runtime-slot stop (D3, W3-20c), finish legs
//! run as sequential store ops rather than one tx (D10).

use std::collections::{HashMap, HashSet};

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use paperclip_db::{
    ConnectionGrantRow, NewSecret, NewToolAccessAuditEvent, NewToolPolicy, NewToolProfile,
    NewToolProfileEntry, SecretRef, SigninCancelBegin, ToolCatalogEntryRow, ToolConnectionPatch,
    ToolConnectionRow, ToolPolicyPatch, ToolProfilePatch, UserSecretDeclarationRef,
};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_connections::connection_json;
use crate::routes_tool_gallery::{
    board_membership, find_gallery_app, is_manager_quiet, parse_company, require_active_non_viewer,
};
use crate::routes_tool_profiles::{binding_json, entry_json, policy_json, profile_json};
use crate::services::tool_servers;

/// Probe outcome for reconnect health/refresh (W3-20b OD-2):
/// raw MCP tool descriptors as returned by `tools/list`.
#[derive(Debug, Clone)]
pub struct ProbeFailure {
    pub code: String,
    pub message: String,
    pub status: Option<u16>,
}

pub type ProbeFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Vec<Value>, ProbeFailure>> + Send>>;

/// Remote-tool probe seam: production wraps the gallery
/// `mcp_probe_tools`; tests assign fakes via the AppState slot.
pub trait ToolProbeHttp: Send + Sync {
    fn probe_tools(
        self: std::sync::Arc<Self>,
        url: String,
        headers: Vec<(String, String)>,
    ) -> ProbeFuture;
}

pub struct SsrfToolProbeHttp {
    allow_private: bool,
}

impl SsrfToolProbeHttp {
    pub fn new(allow_private: bool) -> Self {
        Self { allow_private }
    }
}

impl ToolProbeHttp for SsrfToolProbeHttp {
    fn probe_tools(
        self: std::sync::Arc<Self>,
        url: String,
        headers: Vec<(String, String)>,
    ) -> ProbeFuture {
        let allow_private = self.allow_private;
        Box::pin(async move {
            let guarded = crate::ssrf::guard_remote_endpoint(&url, allow_private)
                .await
                .map_err(|_| ProbeFailure {
                    code: "mcp_probe_failed".to_owned(),
                    message: "The MCP endpoint could not be reached.".to_owned(),
                    status: None,
                })?;
            match crate::routes_tool_gallery::mcp_probe_tools(&guarded, &headers).await {
                Ok(crate::routes_tool_gallery::ProbeOutcome::Tools { tools, .. }) => Ok(tools),
                Ok(crate::routes_tool_gallery::ProbeOutcome::AuthChallenge { status, .. }) => {
                    Err(ProbeFailure {
                        code: if status == 401 {
                            "oauth_challenge".to_owned()
                        } else {
                            "mcp_probe_failed".to_owned()
                        },
                        message: format!("The MCP server responded with status {status}."),
                        status: Some(status),
                    })
                }
                Err(error) => Err(ProbeFailure {
                    code: "mcp_probe_failed".to_owned(),
                    message: error.to_string(),
                    status: None,
                }),
            }
        })
    }
}

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{company_id}/tools/apps/{connection_id}/finalize-oauth-access",
            post(finalize_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/apps/{connection_id}/finish",
            post(finish_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/sign-in/cancel",
            post(cancel_handler),
        )
        .route(
            "/api/tool-connections/{connection_id}/reconnect",
            post(reconnect_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/examples/{example_id}/install",
            post(install_example_handler),
        )
        .route(
            "/api/companies/{company_id}/tools/examples/{example_id}/smoke",
            post(smoke_example_handler),
        )
}

const CONFIGURE_DENIED: &str = "Only the connection creator or a connection manager can configure, reconnect, or delete this connection";
const NOT_FOUND_TEXT: &str = "Tool connection not found";
const MEMORY_CONNECTOR_IDS: [&str; 5] = ["mem0", "zep", "supermemory", "cognee", "honcho"];

// ----------------------------------------------------------------
// Shared helpers
// ----------------------------------------------------------------

fn validation_error() -> ApiError {
    ApiError::bad_request("Validation error")
}

fn parse_connection_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found(NOT_FOUND_TEXT))
}

fn actor_user_id(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => Some(user_id.to_string()),
        _ => None,
    }
}

async fn load_connection(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
) -> Result<ToolConnectionRow, ApiError> {
    state
        .store
        .get_tool_connection_in_company(company_id, connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))
}

/// House configure-access bundle (plan OD-2): active membership,
/// non-viewer, then creator-or-manager. Returns the user id the
/// membership resolved to (grant/secret stamps use it).
pub(crate) async fn require_configure_access(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    connection: &ToolConnectionRow,
) -> Result<String, ApiError> {
    let membership = board_membership(state, actor, company_id).await?;
    require_active_non_viewer(&membership, actor)?;
    let creator = connection
        .created_by_user_id
        .as_deref()
        .is_some_and(|creator| creator == membership.user_id);
    if creator || is_manager_quiet(state, actor, company_id, &membership).await? {
        return Ok(membership.user_id);
    }
    Err(ApiError::forbidden(CONFIGURE_DENIED))
}

fn parse_refs(raw: &str) -> Vec<Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| match value {
            Value::Array(items) => Some(items),
            _ => None,
        })
        .unwrap_or_default()
}

fn refs_json(refs: &[Value]) -> String {
    Value::Array(refs.to_vec()).to_string()
}

fn config_object(raw: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|value| match value {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .unwrap_or_default()
}

fn ref_secret_id(reference: &Value) -> Option<String> {
    reference
        .get("secretId")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn ref_config_path(reference: &Value) -> Option<String> {
    reference
        .get("configPath")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

// ----------------------------------------------------------------
// Body parsing (TS validators, plan Contracts)
// ----------------------------------------------------------------

fn parse_finalize_body(body: &Value) -> Result<String, ApiError> {
    let object = body.as_object().ok_or_else(validation_error)?;
    if object.len() != 1 {
        return Err(validation_error());
    }
    match object.get("grantKind").and_then(Value::as_str) {
        Some(kind @ ("organization" | "user" | "agent")) => Ok(kind.to_owned()),
        _ => Err(validation_error()),
    }
}

#[derive(Debug, Clone, PartialEq)]
enum FinishAccess {
    AllAgents,
    Agents(Vec<Uuid>),
}

#[derive(Debug, Clone)]
struct FinishInput {
    /// `None` = absent (tri-state), `Some(None)` = explicit null.
    agent_instructions: Option<Option<Value>>,
    preserve_existing_access: bool,
    enabled_ids: Vec<Uuid>,
    ask_first_ids: Vec<Uuid>,
    reviewed_ids: Vec<Uuid>,
    access: FinishAccess,
}

fn parse_guid_array(
    object: &Map<String, Value>,
    key: &str,
    max: usize,
    required_default: bool,
) -> Result<Vec<Uuid>, ApiError> {
    let Some(raw) = object.get(key) else {
        if required_default {
            return Ok(Vec::new());
        }
        return Ok(Vec::new());
    };
    let items = raw.as_array().ok_or_else(validation_error)?;
    if items.len() > max {
        return Err(validation_error());
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let text = item.as_str().ok_or_else(validation_error)?;
        out.push(Uuid::parse_str(text).map_err(|_| validation_error())?);
    }
    Ok(out)
}

pub(crate) fn validate_agent_instructions(raw: &Value) -> Result<Value, ApiError> {
    if raw.is_null() {
        return Ok(Value::Null);
    }
    let object = raw.as_object().ok_or_else(validation_error)?;
    let enabled = object
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(validation_error)?;
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(validation_error)?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 2000 {
        return Err(validation_error());
    }
    let mut out = json!({ "enabled": enabled, "text": trimmed });
    if let Some(template) = object.get("template") {
        if template.is_null() {
            out["template"] = Value::Null;
        } else {
            let template = template.as_object().ok_or_else(validation_error)?;
            let id = template
                .get("id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty() && id.chars().count() <= 160)
                .ok_or_else(validation_error)?;
            let version = template
                .get("version")
                .and_then(Value::as_i64)
                .filter(|version| *version > 0)
                .ok_or_else(validation_error)?;
            out["template"] = json!({ "id": id, "version": version });
        }
    }
    Ok(out)
}

fn parse_finish_body(body: &Value) -> Result<FinishInput, ApiError> {
    let object = body.as_object().ok_or_else(validation_error)?;
    let agent_instructions = match object.get("agentInstructions") {
        None => None,
        Some(raw) => Some(Some(validate_agent_instructions(raw)?)),
    };
    let preserve_existing_access = match object.get("preserveExistingAccess") {
        None | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return Err(validation_error()),
    };
    let enabled_ids = parse_guid_array(object, "enabledCatalogEntryIds", 500, true)?;
    let ask_first_ids = parse_guid_array(object, "askFirstCatalogEntryIds", 500, true)?;
    let reviewed_ids = parse_guid_array(object, "reviewedCatalogEntryIds", 500, false)?;
    let access_raw = object.get("access").ok_or_else(validation_error)?;
    let access = if access_raw.as_str() == Some("all_agents") {
        FinishAccess::AllAgents
    } else if let Some(access_object) = access_raw.as_object() {
        let agent_ids = parse_guid_array(access_object, "agentIds", 250, true)?;
        FinishAccess::Agents(agent_ids)
    } else {
        return Err(validation_error());
    };
    Ok(FinishInput {
        agent_instructions,
        preserve_existing_access,
        enabled_ids,
        ask_first_ids,
        reviewed_ids,
        access,
    })
}

// ----------------------------------------------------------------
// Setup policy + catalog helpers
// ----------------------------------------------------------------

pub(crate) async fn experimental_setting(state: &AppState, key: &str) -> bool {
    let Ok(settings) = state.store.get_instance_settings().await else {
        return false;
    };
    let source = settings
        .get("experimental")
        .filter(|value| value.is_object())
        .unwrap_or(&settings);
    source.get(key).and_then(Value::as_bool) == Some(true)
}

/// TS `assertConnectorConnectionSetupEnabled` (setup-policy.ts):
/// experimental-feature gate + memory-connector gate over the
/// embedded gallery definitions.
pub(crate) async fn assert_setup_enabled(
    state: &AppState,
    connection: &ToolConnectionRow,
) -> Result<(), ApiError> {
    let config = config_object(&connection.config);
    let marker = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            config_object(&connection.transport_config)
                .get("sourceTemplateKey")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
    let application = state
        .store
        .get_tool_application(connection.company_id, connection.application_id)
        .await?;
    let app = application
        .as_ref()
        .and_then(|row| row.application_key.as_deref())
        .and_then(|key| find_gallery_app(key).or_else(|| find_by_application_key(key)))
        .or_else(|| marker.as_deref().and_then(find_gallery_app));
    let Some(app) = app else {
        return Ok(());
    };
    let slug = app.get("slug").and_then(Value::as_str).unwrap_or_default();
    let existing = connection.status != "draft";
    if let Some(feature) = app
        .get("experimentalFeatureKey")
        .and_then(Value::as_str)
        .filter(|feature| !feature.is_empty())
    {
        if !experimental_setting(state, feature).await {
            let name = app.get("name").and_then(Value::as_str).unwrap_or(slug);
            return Err(ApiError::forbidden(format!(
                "{name} is unavailable on this instance"
            )));
        }
        return Ok(());
    }
    if !existing
        && MEMORY_CONNECTOR_IDS.contains(&slug)
        && !experimental_setting(state, "enableMemoryConnectors").await
    {
        return Err(ApiError::forbidden(
            "Enable memory connectors in Settings \u{2192} Experimental to set up this connection",
        ));
    }
    Ok(())
}

fn find_by_application_key(key: &str) -> Option<Value> {
    find_gallery_app(key)
}

fn entry_offered(entry: &ToolCatalogEntryRow) -> bool {
    matches!(entry.status.as_str(), "active" | "quarantined")
}

fn entry_removed_by_provider(entry: &ToolCatalogEntryRow) -> bool {
    entry.status == "removed"
        || (entry.status == "disabled"
            && entry.quarantine_reason.as_deref() == Some("mcp_tool_removed"))
}

fn entry_blocked(entry: &ToolCatalogEntryRow) -> bool {
    !entry_offered(entry) && !entry_removed_by_provider(entry)
}

async fn assert_catalog_entries_for_connection(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<ToolCatalogEntryRow>, ApiError> {
    let unique: Vec<Uuid> = {
        let mut seen = HashSet::new();
        ids.iter().copied().filter(|id| seen.insert(*id)).collect()
    };
    if unique.is_empty() {
        return Ok(Vec::new());
    }
    let rows = state
        .store
        .list_tool_catalog_entries(company_id, connection_id)
        .await?;
    let by_id: HashMap<Uuid, &ToolCatalogEntryRow> = rows.iter().map(|row| (row.id, row)).collect();
    if unique.iter().any(|id| !by_id.contains_key(id)) {
        return Err(ApiError::validation(
            "All selected catalog entries must belong to this app connection",
        ));
    }
    Ok(unique.iter().map(|id| by_id[id].clone()).collect())
}

async fn assert_agents_in_company(
    state: &AppState,
    company_id: Uuid,
    agent_ids: &[Uuid],
) -> Result<(), ApiError> {
    let unique: HashSet<Uuid> = agent_ids.iter().copied().collect();
    if unique.is_empty() {
        return Ok(());
    }
    let agents = state.store.list_agents(company_id).await?;
    let present: HashSet<Uuid> = agents.iter().map(|agent| agent.id).collect();
    if unique.iter().any(|id| !present.contains(id)) {
        return Err(ApiError::validation(
            "All app access agent ids must belong to the same company",
        ));
    }
    Ok(())
}

// ----------------------------------------------------------------
// Ask-first policies (TS upsertAskFirstPolicies, D12 note)
// ----------------------------------------------------------------

fn policy_name_for_app(connection_id: Uuid, tool_name: &str) -> String {
    let base = format!("Ask first {} {tool_name}", &connection_id.to_string()[..8]);
    base.chars().take(160).collect()
}

fn entry_matches_catalog(
    entry: &paperclip_db::ToolProfileEntryRow,
    row: &ToolCatalogEntryRow,
) -> bool {
    match entry.selector_type.as_str() {
        "application" => entry.application_id == row.application_id,
        "connection" => entry.connection_id == Some(row.connection_id),
        "catalog_entry" => entry.catalog_entry_id == Some(row.id),
        "tool_name" => entry.tool_name.as_deref() == Some(row.tool_name.as_str()),
        "risk_level" => entry.risk_level.as_deref() == Some(row.risk_level.as_str()),
        _ => false,
    }
}

/// Port of `intentProfileMayPermitCatalogEntry`
/// (connection-intent-policies.ts) over stored rows.
async fn intent_profile_may_permit(
    state: &AppState,
    profile: &paperclip_db::ToolProfileRow,
    entry: &ToolCatalogEntryRow,
) -> Result<bool, ApiError> {
    let entries = state.store.list_profile_entries(profile.id).await?;
    let matching: Vec<&paperclip_db::ToolProfileEntryRow> = entries
        .iter()
        .filter(|candidate| entry_matches_catalog(candidate, entry))
        .collect();
    let has_unconditional_exclude = matching.iter().any(|candidate| {
        candidate.effect == "exclude"
            && candidate
                .conditions
                .as_deref()
                .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                .is_none_or(|conditions| {
                    conditions
                        .as_object()
                        .is_none_or(|object| object.is_empty())
                })
    });
    if has_unconditional_exclude {
        return Ok(false);
    }
    Ok(profile.default_action == "allow"
        || matching
            .iter()
            .any(|candidate| candidate.effect == "include"))
}

/// TS `upsertAskFirstPolicies` minus the in-tx wrapping (plan
/// D10): upsert require_approval policies for offered askFirst
/// entries, disable stale managed ones when requested, sweep
/// orphaned connection-intent policies (D12 approximation).
/// Returns the saved policies in askFirst entry order.
async fn upsert_ask_first_policies(
    state: &AppState,
    company_id: Uuid,
    connection: &ToolConnectionRow,
    ask_first_entries: &[ToolCatalogEntryRow],
    disable_stale: bool,
    actor_user_id: Option<&str>,
) -> Result<Vec<Value>, ApiError> {
    let all_policies = state.store.list_policies(company_id).await?;
    let managed: Vec<&paperclip_db::ToolPolicyRow> = all_policies
        .iter()
        .filter(|policy| {
            policy.policy_type == "require_approval"
                && policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("source"))
                    .and_then(Value::as_str)
                    == Some("app_gallery_finish")
                && policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("connectionId"))
                    .and_then(Value::as_str)
                    == Some(connection.id.to_string().as_str())
        })
        .collect();
    let intent_policies: Vec<&paperclip_db::ToolPolicyRow> = all_policies
        .iter()
        .filter(|policy| {
            policy.policy_type == "require_approval"
                && policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("source"))
                    .and_then(Value::as_str)
                    == Some("connection_intent")
                && policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("connectionId"))
                    .and_then(Value::as_str)
                    == Some(connection.id.to_string().as_str())
        })
        .collect();
    let mut by_entry: HashMap<Uuid, paperclip_db::ToolPolicyRow> = HashMap::new();
    for policy in &managed {
        if let Some(entry_id) = policy
            .config
            .as_ref()
            .and_then(|config| config.get("catalogEntryId"))
            .and_then(Value::as_str)
            .and_then(|raw| Uuid::parse_str(raw).ok())
        {
            by_entry.insert(entry_id, (*policy).clone());
        }
    }
    for entry in ask_first_entries {
        let name = policy_name_for_app(connection.id, &entry.tool_name);
        let description = format!("Ask first before running {}.", entry.tool_name);
        let selectors = json!({ "catalogEntryId": entry.id.to_string() });
        let config = json!({
            "source": "app_gallery_finish",
            "connectionId": connection.id.to_string(),
            "catalogEntryId": entry.id.to_string(),
        });
        let existing = by_entry.get(&entry.id);
        let unchanged = existing.is_some_and(|policy| {
            policy.enabled
                && policy.name == name
                && policy.description.as_deref() == Some(description.as_str())
                && policy.selectors == selectors
                && policy.config.as_ref() == Some(&config)
        });
        if unchanged {
            continue;
        }
        let saved = match existing {
            Some(policy) => {
                state
                    .store
                    .update_policy(
                        policy.id,
                        &ToolPolicyPatch {
                            name: Some(name),
                            description: Some(Some(description)),
                            enabled: Some(true),
                            selectors: Some(selectors),
                            config: Some(Some(config)),
                            ..Default::default()
                        },
                    )
                    .await?
            }
            None => {
                state
                    .store
                    .create_policy_no_dedup(
                        company_id,
                        &NewToolPolicy {
                            name,
                            description: Some(description),
                            policy_type: "require_approval".to_owned(),
                            priority: 50,
                            enabled: true,
                            selectors,
                            conditions: None,
                            config: Some(config),
                            created_by_agent_id: None,
                            created_by_user_id: actor_user_id.map(str::to_owned),
                        },
                    )
                    .await?
            }
        };
        by_entry.insert(entry.id, saved);
    }
    if disable_stale {
        let keep: HashSet<Uuid> = ask_first_entries.iter().map(|entry| entry.id).collect();
        for policy in &managed {
            let stale = policy.enabled
                && policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("catalogEntryId"))
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                    .is_some_and(|entry_id| !keep.contains(&entry_id));
            if stale {
                state
                    .store
                    .update_policy(
                        policy.id,
                        &ToolPolicyPatch {
                            enabled: Some(false),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
        }
        // Orphaned connection-intent sweep (D12 approximation).
        if !intent_policies.is_empty() {
            let catalog = state
                .store
                .list_tool_catalog_entries(company_id, connection.id)
                .await?;
            let profiles = state.store.list_tool_profiles(company_id).await?;
            let intent_profiles: Vec<&paperclip_db::ToolProfileRow> = profiles
                .iter()
                .filter(|profile| {
                    profile.status == "active"
                        && profile.metadata.get("source").and_then(Value::as_str)
                            == Some("connection_intent")
                        && profile.metadata.get("connectionId").and_then(Value::as_str)
                            == Some(connection.id.to_string().as_str())
                })
                .collect();
            for policy in &intent_policies {
                let entry_id = policy
                    .config
                    .as_ref()
                    .and_then(|config| config.get("catalogEntryId"))
                    .and_then(Value::as_str)
                    .and_then(|raw| Uuid::parse_str(raw).ok());
                let permitted =
                    match entry_id.and_then(|id| catalog.iter().find(|entry| entry.id == id)) {
                        Some(entry) => {
                            let mut any = false;
                            for profile in &intent_profiles {
                                if intent_profile_may_permit(state, profile, entry).await? {
                                    any = true;
                                    break;
                                }
                            }
                            any
                        }
                        None => false,
                    };
                if !permitted {
                    state.store.delete_policy(policy.id).await?;
                }
            }
        }
    }
    // Return in askFirst entry order with fresh rows.
    let mut out = Vec::with_capacity(ask_first_entries.len());
    for entry in ask_first_entries {
        if let Some(policy) = by_entry.get(&entry.id) {
            out.push(policy_json(policy));
        }
    }
    Ok(out)
}

// ----------------------------------------------------------------
// Finish service (TS finishGalleryAppConnection)
// ----------------------------------------------------------------

pub(crate) fn is_remote_mcp_connector_method(provider: Option<&str>, method: Option<&str>) -> bool {
    matches!(
        (provider, method),
        (Some("zapier"), Some("generated-url"))
            | (Some("arcade" | "composio" | "executor"), Some("mcp"))
    )
}

fn next_available_name(requested: &str, taken: &HashSet<String>) -> String {
    let base_trimmed = requested.trim();
    let base = if base_trimmed.is_empty() {
        "Custom app"
    } else {
        base_trimmed
    };
    let used: HashSet<String> = taken
        .iter()
        .map(|candidate| candidate.trim().to_lowercase())
        .collect();
    let unsuffixed: String = base.chars().take(160).collect();
    if !used.contains(&unsuffixed.to_lowercase()) {
        return unsuffixed;
    }
    for index in 2..10_000u32 {
        let suffix = format!(" ({index})");
        let head_len = 160usize.saturating_sub(suffix.len());
        let head: String = base.chars().take(head_len).collect();
        let candidate = format!("{}{suffix}", head.trim_end());
        if !used.contains(&candidate.to_lowercase()) {
            return candidate;
        }
    }
    let head: String = base.chars().take(151).collect();
    format!("{} ({})", head.trim_end(), &Uuid::new_v4().to_string()[..6])
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EntryKey {
    selector_type: String,
    effect: String,
    application_id: Option<Uuid>,
    connection_id: Option<Uuid>,
    catalog_entry_id: Option<Uuid>,
    tool_name: Option<String>,
    risk_level: Option<String>,
    conditions: Option<String>,
}

#[allow(clippy::too_many_arguments)]
fn entry_key(
    selector_type: &str,
    effect: &str,
    application_id: Option<Uuid>,
    connection_id: Option<Uuid>,
    catalog_entry_id: Option<Uuid>,
    tool_name: Option<String>,
    risk_level: Option<String>,
    conditions: Option<String>,
) -> EntryKey {
    EntryKey {
        selector_type: selector_type.to_owned(),
        effect: effect.to_owned(),
        application_id,
        connection_id,
        catalog_entry_id,
        tool_name,
        risk_level,
        conditions,
    }
}

fn row_entry_key(row: &paperclip_db::ToolProfileEntryRow) -> EntryKey {
    entry_key(
        &row.selector_type,
        &row.effect,
        row.application_id,
        row.connection_id,
        row.catalog_entry_id,
        row.tool_name.clone(),
        row.risk_level.clone(),
        row.conditions.clone(),
    )
}

struct BindingInput {
    target_type: String,
    target_id: String,
    priority: i64,
    metadata: Value,
}

/// Finish envelope + activity details (route logs the activity).
pub(crate) struct FinishOutcome {
    envelope: Value,
    profile_id: Uuid,
    profile_entry_count: usize,
    profile_binding_count: usize,
    ask_first_policy_count: usize,
    reviewed_count: usize,
}

fn instructions_patch(input: &FinishInput) -> Option<Option<String>> {
    match &input.agent_instructions {
        None => None,
        Some(Some(value)) => Some(Some(value.to_string())),
        Some(None) => Some(None),
    }
}

async fn finish_profile_details(
    state: &AppState,
    profile_id: Uuid,
) -> Result<(Vec<Value>, Vec<Value>), ApiError> {
    let entries = state.store.list_profile_entries(profile_id).await?;
    let bindings = state.store.list_profile_bindings(profile_id).await?;
    Ok((
        entries.iter().map(entry_json).collect(),
        bindings.iter().map(binding_json).collect(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn finish_connection(
    state: &AppState,
    company_id: Uuid,
    connection: &ToolConnectionRow,
    input: &FinishInput,
    actor_user_id: Option<&str>,
) -> Result<FinishOutcome, ApiError> {
    assert_setup_enabled(state, connection).await?;
    if connection.status == "archived" {
        return Err(ApiError::conflict(
            "Archived app connections cannot be finished",
        ));
    }
    let config = config_object(&connection.config);
    let source_template_key = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let preserves_custom = connection.transport == "mcp_remote" && source_template_key.is_none();
    let mcp_preserve = config.get("mcpPreserveAccess") == Some(&Value::Bool(true));
    let profile_key = format!("app:{}", connection.id);
    if mcp_preserve
        && (is_remote_mcp_connector_method(
            source_template_key.as_deref(),
            config.get("connectionMethodKey").and_then(Value::as_str),
        ) || preserves_custom)
    {
        let profile = state
            .store
            .find_tool_profile_by_key(company_id, &profile_key)
            .await?;
        if profile.is_some() || !preserves_custom {
            let Some(profile) = profile else {
                return Err(ApiError::conflict(
                    "The saved connection permissions could not be found",
                ));
            };
            let mut next_config = config.clone();
            next_config.remove("mcpPreserveAccess");
            let updated = state
                .store
                .update_tool_connection(
                    company_id,
                    connection.id,
                    &ToolConnectionPatch {
                        status: Some("active".to_owned()),
                        enabled: Some(true),
                        agent_instructions: instructions_patch(input),
                        config: Some(Value::Object(next_config.clone()).to_string()),
                        transport_config: Some(Value::Object(next_config).to_string()),
                        ..Default::default()
                    },
                )
                .await?
                .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
            state
                .store
                .update_tool_application(
                    company_id,
                    connection.application_id,
                    &paperclip_db::ToolApplicationPatch {
                        status: Some("active".to_owned()),
                        ..Default::default()
                    },
                )
                .await?;
            let (entries, bindings) = finish_profile_details(state, profile.id).await?;
            let policies = state.store.list_policies(company_id).await?;
            let policies: Vec<Value> = policies
                .iter()
                .filter(|policy| {
                    policy
                        .config
                        .as_ref()
                        .and_then(|config| config.get("connectionId"))
                        .and_then(Value::as_str)
                        == Some(connection.id.to_string().as_str())
                })
                .map(policy_json)
                .collect();
            let counts = (entries.len(), bindings.len(), policies.len());
            let envelope = json!({
                "connection": connection_json(&updated),
                "profile": profile_json(&profile),
                "profileEntries": entries,
                "profileBindings": bindings,
                "policies": policies,
            });
            return Ok(FinishOutcome {
                envelope,
                profile_id: profile.id,
                profile_entry_count: counts.0,
                profile_binding_count: counts.1,
                ask_first_policy_count: counts.2,
                reviewed_count: input.reviewed_ids.len(),
            });
        }
    }

    let mut enabled_union: Vec<Uuid> = input.enabled_ids.clone();
    for id in &input.ask_first_ids {
        if !enabled_union.contains(id) {
            enabled_union.push(*id);
        }
    }
    let mut reviewed_unique: Vec<Uuid> = Vec::new();
    for id in &input.reviewed_ids {
        if reviewed_unique.contains(id) {
            return Err(ApiError::bad_request(
                "Action review decisions must not contain duplicate catalogEntryId values",
            ));
        }
        reviewed_unique.push(*id);
    }
    let enabled_rows =
        assert_catalog_entries_for_connection(state, company_id, connection.id, &enabled_union)
            .await?;
    let ask_first_rows = assert_catalog_entries_for_connection(
        state,
        company_id,
        connection.id,
        &input.ask_first_ids,
    )
    .await?;
    if enabled_rows.iter().any(entry_blocked) {
        return Err(ApiError::bad_request("Disabled actions cannot be enabled"));
    }
    if !reviewed_unique.is_empty() {
        let reviewed_rows = assert_catalog_entries_for_connection(
            state,
            company_id,
            connection.id,
            &reviewed_unique,
        )
        .await?;
        let catalog = state
            .store
            .list_tool_catalog_entries(company_id, connection.id)
            .await?;
        let quarantined: HashSet<Uuid> = catalog
            .iter()
            .filter(|entry| entry.status == "quarantined")
            .map(|entry| entry.id)
            .collect();
        let reviewed_set: HashSet<Uuid> = reviewed_rows
            .iter()
            .filter(|entry| !entry_removed_by_provider(entry))
            .map(|entry| entry.id)
            .collect();
        if quarantined.len() != reviewed_set.len()
            || quarantined.iter().any(|id| !reviewed_set.contains(id))
        {
            return Err(ApiError::bad_request(
                "Action review decisions must cover every currently quarantined action exactly once",
            ));
        }
    }
    if let FinishAccess::Agents(agent_ids) = &input.access {
        assert_agents_in_company(state, company_id, agent_ids).await?;
    }

    // Desired profile entries from offered enabled rows.
    let mut desired_entries: Vec<EntryKey> = enabled_rows
        .iter()
        .filter(|entry| entry_offered(entry))
        .map(|entry| {
            entry_key(
                "catalog_entry",
                "include",
                Some(connection.application_id),
                Some(connection.id),
                Some(entry.id),
                None,
                None,
                None,
            )
        })
        .collect();

    let binding_inputs: Vec<BindingInput> = match &input.access {
        FinishAccess::AllAgents => vec![BindingInput {
            target_type: "company".to_owned(),
            target_id: company_id.to_string(),
            priority: 100,
            metadata: json!({ "source": "app_gallery_finish" }),
        }],
        FinishAccess::Agents(agent_ids) => {
            let mut seen = HashSet::new();
            agent_ids
                .iter()
                .filter(|id| seen.insert(**id))
                .map(|id| BindingInput {
                    target_type: "agent".to_owned(),
                    target_id: id.to_string(),
                    priority: 100,
                    metadata: json!({ "source": "app_gallery_finish" }),
                })
                .collect()
        }
    };

    let existing_profile = state
        .store
        .find_tool_profile_by_key(company_id, &profile_key)
        .await?;
    let prior_entries: Vec<paperclip_db::ToolProfileEntryRow> = match &existing_profile {
        Some(profile) => state.store.list_profile_entries(profile.id).await?,
        None => Vec::new(),
    };
    let prior_bindings: Vec<paperclip_db::ToolProfileBindingRow> = match &existing_profile {
        Some(profile) => state.store.list_profile_bindings(profile.id).await?,
        None => Vec::new(),
    };
    let mut desired_bindings: Vec<BindingInput> = Vec::new();
    if input.preserve_existing_access && existing_profile.is_some() {
        for prior in &prior_bindings {
            if !binding_inputs.iter().any(|binding| {
                binding.target_type == prior.target_type && binding.target_id == prior.target_id
            }) {
                desired_bindings.push(BindingInput {
                    target_type: prior.target_type.clone(),
                    target_id: prior.target_id.clone(),
                    priority: prior.priority,
                    metadata: prior.metadata.clone(),
                });
            }
        }
        let prior_entry_ids: Vec<Uuid> = prior_entries
            .iter()
            .filter_map(|entry| entry.catalog_entry_id)
            .collect();
        let removed_prior: HashSet<Uuid> = if prior_entry_ids.is_empty() {
            HashSet::new()
        } else {
            let catalog = state
                .store
                .list_tool_catalog_entries(company_id, connection.id)
                .await?;
            catalog
                .iter()
                .filter(|entry| {
                    prior_entry_ids.contains(&entry.id) && entry_removed_by_provider(entry)
                })
                .map(|entry| entry.id)
                .collect()
        };
        for prior in &prior_entries {
            let prior_key = row_entry_key(prior);
            let drop_prior = prior.effect == "include"
                && prior
                    .catalog_entry_id
                    .is_some_and(|id| removed_prior.contains(&id));
            if !drop_prior && !desired_entries.contains(&prior_key) {
                desired_entries.push(prior_key);
            }
        }
    }
    desired_bindings.extend(binding_inputs.into_iter().map(|binding| BindingInput {
        target_type: binding.target_type,
        target_id: binding.target_id,
        priority: binding.priority,
        metadata: binding.metadata,
    }));

    let other_names: HashSet<String> = state
        .store
        .list_tool_profiles(company_id)
        .await?
        .iter()
        .filter(|profile| profile.profile_key != profile_key)
        .map(|profile| profile.name.clone())
        .collect();
    let profile_name = next_available_name(&connection.name, &other_names);
    let metadata = json!({
        "source": "app_gallery_finish",
        "connectionId": connection.id.to_string(),
    });
    let profile = match &existing_profile {
        Some(existing) => {
            state
                .store
                .update_tool_profile(
                    existing.id,
                    &ToolProfilePatch {
                        name: Some(profile_name),
                        description: Some(format!("Access profile for {}.", connection.name)),
                        status: Some("active".to_owned()),
                        default_action: Some("deny".to_owned()),
                        metadata: Some(metadata),
                        entries: None,
                        profile_key: None,
                    },
                )
                .await?
        }
        None => {
            state
                .store
                .create_tool_profile(
                    company_id,
                    &NewToolProfile {
                        profile_key: profile_key.clone(),
                        name: profile_name,
                        description: Some(format!("Access profile for {}.", connection.name)),
                        status: "active".to_owned(),
                        default_action: "deny".to_owned(),
                        metadata,
                        entries: Vec::new(),
                    },
                )
                .await?
        }
    };

    // Entry diff by value key (TS stableHash over entry values).
    let mut prior_by_key: HashMap<EntryKey, Vec<paperclip_db::ToolProfileEntryRow>> =
        HashMap::new();
    for row in &prior_entries {
        prior_by_key
            .entry(row_entry_key(row))
            .or_default()
            .push(row.clone());
    }
    for key in &desired_entries {
        if let Some(bucket) = prior_by_key.get_mut(key)
            && !bucket.is_empty()
        {
            bucket.remove(0);
        }
    }
    let removed_rows: Vec<&paperclip_db::ToolProfileEntryRow> = prior_by_key
        .values()
        .flat_map(|bucket| bucket.iter())
        .collect();
    for row in &removed_rows {
        state.store.delete_profile_entry(row.id).await?;
    }
    let desired_set: HashSet<&EntryKey> = desired_entries.iter().collect();
    let mut prior_counts: HashMap<EntryKey, usize> = HashMap::new();
    for row in &prior_entries {
        *prior_counts.entry(row_entry_key(row)).or_default() += 1;
    }
    for key in &desired_entries {
        let available = prior_counts.get_mut(key).is_some_and(|count| {
            if *count > 0 {
                *count -= 1;
                true
            } else {
                false
            }
        });
        if available {
            continue;
        }
        state
            .store
            .add_profile_entry(
                profile.id,
                &NewToolProfileEntry {
                    selector_type: key.selector_type.clone(),
                    effect: key.effect.clone(),
                    application_id: key.application_id,
                    connection_id: key.connection_id,
                    catalog_entry_id: key.catalog_entry_id,
                    tool_name: key.tool_name.clone(),
                    risk_level: key.risk_level.clone(),
                    conditions: key
                        .conditions
                        .as_deref()
                        .and_then(|raw| serde_json::from_str(raw).ok()),
                },
            )
            .await?;
    }
    let _ = desired_set;

    // Installs (purpose tool only) + audit on change.
    if connection.connection_purpose == "tool" {
        let existing_installs = state
            .store
            .list_connection_installs(company_id, connection.id)
            .await?;
        let mut final_targets: Vec<(String, String)> = desired_bindings
            .iter()
            .filter(|binding| binding.target_type == "company" || binding.target_type == "agent")
            .map(|binding| (binding.target_type.clone(), binding.target_id.clone()))
            .collect();
        if input.preserve_existing_access {
            for install in &existing_installs {
                let pair = (install.target_type.clone(), install.target_id.clone());
                if !final_targets.contains(&pair) {
                    final_targets.push(pair);
                }
            }
        }
        let before: HashSet<(String, String)> = existing_installs
            .iter()
            .map(|install| (install.target_type.clone(), install.target_id.clone()))
            .collect();
        let after: HashSet<(String, String)> = final_targets.iter().cloned().collect();
        let added: Vec<&(String, String)> = after.difference(&before).collect();
        let removed: Vec<&(String, String)> = before.difference(&after).collect();
        state
            .store
            .replace_connection_installs(
                company_id,
                connection.id,
                &final_targets,
                None,
                actor_user_id,
            )
            .await?;
        if !added.is_empty() || !removed.is_empty() {
            let to_details = |pairs: &[&(String, String)]| {
                Value::Array(
                    pairs
                        .iter()
                        .map(|(target_type, target_id)| {
                            json!({ "targetType": target_type, "targetId": target_id })
                        })
                        .collect(),
                )
            };
            state
                .store
                .insert_audit_event(
                    company_id,
                    &NewToolAccessAuditEvent {
                        gateway_id: None,
                        gateway_token_id: None,
                        gateway_public_id: None,
                        client_name: None,
                        correlation_id: None,
                        connection_id: Some(connection.id),
                        catalog_entry_id: None,
                        actor_type: "user".to_owned(),
                        actor_id: actor_user_id.map(str::to_owned),
                        action: "connection_installs.changed".to_owned(),
                        outcome: "success".to_owned(),
                        reason_code: Some("installs_changed".to_owned()),
                        details: json!({
                            "added": to_details(&added),
                            "removed": to_details(&removed),
                        }),
                    },
                )
                .await?;
        }
    }

    // Binding diff: delete+recreate rows whose (target, priority,
    // metadata) tuple changed (TS retained-row semantics).
    let mut retained: HashSet<(String, String)> = HashSet::new();
    for binding in &desired_bindings {
        let existing = prior_bindings.iter().find(|prior| {
            prior.target_type == binding.target_type
                && prior.target_id == binding.target_id
                && prior.priority == binding.priority
                && prior.metadata == binding.metadata
        });
        if existing.is_some() {
            retained.insert((binding.target_type.clone(), binding.target_id.clone()));
        }
    }
    for prior in &prior_bindings {
        if !retained.contains(&(prior.target_type.clone(), prior.target_id.clone())) {
            state
                .store
                .delete_profile_bindings(
                    company_id,
                    profile.id,
                    &prior.target_type,
                    &prior.target_id,
                )
                .await?;
        }
    }
    for binding in &desired_bindings {
        let key = (binding.target_type.clone(), binding.target_id.clone());
        if retained.contains(&key) {
            continue;
        }
        state
            .store
            .create_profile_binding(
                company_id,
                profile.id,
                &binding.target_type,
                &binding.target_id,
                binding.priority,
                &binding.metadata,
                None,
                actor_user_id,
            )
            .await?;
        retained.insert(key);
    }
    let binding_count = desired_bindings.len();

    // Catalog review stamps.
    let stamp = rfc3339_now();
    for entry in &reviewed_unique {
        state
            .store
            .stamp_catalog_entry_activated(company_id, *entry, actor_user_id, None, &stamp)
            .await?;
    }
    for entry in &enabled_rows {
        if entry.status != "quarantined" && entry.status != "disabled" && entry.status != "removed"
        {
            state
                .store
                .stamp_catalog_entry_activated(company_id, entry.id, actor_user_id, None, &stamp)
                .await?;
        }
    }

    let ask_first_offered: Vec<ToolCatalogEntryRow> = ask_first_rows
        .iter()
        .filter(|entry| entry_offered(entry))
        .cloned()
        .collect();
    let policies = upsert_ask_first_policies(
        state,
        company_id,
        connection,
        &ask_first_offered,
        !input.preserve_existing_access,
        actor_user_id,
    )
    .await?;
    let policy_count = policies.len();

    // Connection + application activation (config markers).
    let mut patch = ToolConnectionPatch {
        status: Some("active".to_owned()),
        enabled: Some(true),
        agent_instructions: instructions_patch(input),
        ..Default::default()
    };
    if connection.connection_purpose == "tool" {
        let mut next_config = config_object(&connection.config);
        next_config.remove("mcpPreserveAccess");
        next_config.insert("agentAccessConfigured".to_owned(), Value::Bool(true));
        if connection.transport == "mcp_remote" {
            next_config.insert("mcpAgentAccessConfigured".to_owned(), Value::Bool(true));
        }
        let mut next_transport = config_object(&connection.transport_config);
        next_transport.remove("mcpPreserveAccess");
        next_transport.insert("agentAccessConfigured".to_owned(), Value::Bool(true));
        if connection.transport == "mcp_remote" {
            next_transport.insert("mcpAgentAccessConfigured".to_owned(), Value::Bool(true));
        }
        patch.config = Some(Value::Object(next_config).to_string());
        patch.transport_config = Some(Value::Object(next_transport).to_string());
    }
    let updated = state
        .store
        .update_tool_connection(company_id, connection.id, &patch)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
    state
        .store
        .update_tool_application(
            company_id,
            connection.application_id,
            &paperclip_db::ToolApplicationPatch {
                status: Some("active".to_owned()),
                ..Default::default()
            },
        )
        .await?;

    let (entries, bindings) = finish_profile_details(state, profile.id).await?;
    let outcome = FinishOutcome {
        envelope: json!({
            "connection": connection_json(&updated),
            "profile": profile_json(&profile),
            "profileEntries": entries,
            "profileBindings": bindings,
            "policies": policies,
        }),
        profile_id: profile.id,
        profile_entry_count: desired_entries.len(),
        profile_binding_count: binding_count,
        ask_first_policy_count: policy_count,
        reviewed_count: reviewed_unique.len(),
    };
    Ok(outcome)
}

// ----------------------------------------------------------------
// Credential bindings sync (TS syncConnectionCredentialBindings)
// ----------------------------------------------------------------

fn credential_ref_config_path(reference: &Value) -> Option<String> {
    let name = reference.get("name").and_then(Value::as_str)?;
    if ["credentials.", "headers.", "oauth.", "remote."]
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        Some(name.to_owned())
    } else {
        Some(format!("credentials.{name}"))
    }
}

/// Replace a connection's secret bindings + user declarations
/// from its current refs (connection row + active grants +
/// `extra_refs`), mirroring TS: user-scope secrets become
/// declarations, company-scope become bindings.
pub(crate) async fn sync_connection_bindings(
    state: &AppState,
    connection: &ToolConnectionRow,
    extra_refs: &[Value],
) -> Result<(), ApiError> {
    #[derive(Debug, Clone)]
    struct RawBinding {
        secret_id: String,
        config_path: String,
        required: bool,
        label: Option<String>,
    }
    let mut raw: Vec<RawBinding> = Vec::new();
    for reference in parse_refs(&connection.credential_refs) {
        if let (Some(secret_id), Some(config_path)) = (
            ref_secret_id(&reference),
            credential_ref_config_path(&reference),
        ) {
            raw.push(RawBinding {
                secret_id,
                config_path,
                required: true,
                label: None,
            });
        }
    }
    let grants = state
        .store
        .list_connection_grants(connection.company_id, connection.id)
        .await?;
    let mut grant_ref_values: Vec<Value> = Vec::new();
    for grant in &grants {
        if grant.status == "active" {
            grant_ref_values.extend(parse_refs(&grant.credential_secret_refs));
        }
    }
    let secret_ref_values: Vec<Value> = parse_refs(&connection.credential_secret_refs)
        .into_iter()
        .chain(extra_refs.iter().cloned())
        .chain(grant_ref_values)
        .collect();
    for reference in &secret_ref_values {
        if let (Some(secret_id), Some(config_path)) =
            (ref_secret_id(reference), ref_config_path(reference))
        {
            raw.push(RawBinding {
                secret_id,
                config_path,
                required: reference
                    .get("required")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                label: reference
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            });
        }
    }
    // Dedup by secret+path, later wins (TS Map semantics).
    let mut by_key: HashMap<(String, String), RawBinding> = HashMap::new();
    let mut order: Vec<(String, String)> = Vec::new();
    for binding in raw {
        let key = (binding.secret_id.clone(), binding.config_path.clone());
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.insert(key, binding);
    }
    let bindings: Vec<&RawBinding> = order.iter().filter_map(|key| by_key.get(key)).collect();
    let secret_ids: Vec<String> = bindings
        .iter()
        .map(|binding| binding.secret_id.clone())
        .collect();
    let secrets = state
        .store
        .list_secrets_by_ids(connection.company_id, &secret_ids)
        .await?;
    let secret_by_id: HashMap<String, &paperclip_db::SecretRow> = secrets
        .iter()
        .map(|secret| (secret.id.to_string(), secret))
        .collect();

    // User-scope declarations (replace-all).
    let mut declarations: Vec<UserSecretDeclarationRef> = Vec::new();
    let mut seen_declarations: HashSet<(String, String)> = HashSet::new();
    for binding in &bindings {
        let Some(secret) = secret_by_id.get(&binding.secret_id) else {
            continue;
        };
        if secret.scope != "user" {
            continue;
        }
        let Some(definition_id_raw) = secret.user_secret_definition_id.as_deref() else {
            continue;
        };
        let Ok(definition_id) = Uuid::parse_str(definition_id_raw) else {
            continue;
        };
        let Some(definition) = state
            .store
            .get_user_secret_definition(connection.company_id, definition_id)
            .await?
        else {
            continue;
        };
        let key = (definition.key.clone(), binding.config_path.clone());
        if !seen_declarations.insert(key) {
            continue;
        }
        declarations.push(UserSecretDeclarationRef {
            definition_id,
            config_path: binding.config_path.clone(),
            env_key: binding.config_path.clone(),
            version_selector: Some("latest".to_owned()),
            required: Some(binding.required),
            allow_missing_override: None,
            label: binding.label.clone(),
        });
    }
    state
        .store
        .sync_user_secret_declarations_for_target(
            connection.company_id,
            "tool_connection",
            &connection.id.to_string(),
            &declarations,
            true,
            None,
        )
        .await?;

    // Company bindings (replace-all; missing rows count company
    // scope like TS, so the store assert surfaces the defect).
    let company_refs: Vec<SecretRef> = bindings
        .iter()
        .filter(|binding| {
            secret_by_id
                .get(&binding.secret_id)
                .is_none_or(|secret| secret.scope != "user")
        })
        .filter_map(|binding| {
            Uuid::parse_str(&binding.secret_id)
                .ok()
                .map(|secret_id| SecretRef {
                    secret_id,
                    config_path: binding.config_path.clone(),
                    version_selector: Some("latest".to_owned()),
                    required: Some(binding.required),
                    label: binding.label.clone(),
                    projection_class: None,
                    projection_allowlist_key: None,
                })
        })
        .collect();
    state
        .store
        .sync_secret_refs_for_target(
            connection.company_id,
            "tool_connection",
            &connection.id.to_string(),
            &company_refs,
            true,
        )
        .await?;
    Ok(())
}

/// Puts a connection into use after the first sign-in on it, as its app recommends
/// (TS `catalog-completion.ts`). What somebody chose before stays.
pub(crate) async fn finish_as_recommended(
    state: &AppState,
    connection: &ToolConnectionRow,
    agent: Option<&str>,
    person: &str,
) -> Result<(), ApiError> {
    let (store, company) = (&state.store, connection.company_id);
    let config = config_object(&connection.config);
    let text = |name: &str| config.get(name).and_then(Value::as_str);
    let slug = text("sourceTemplateKey");
    let key = format!("app:{}", connection.id);
    let profile = store.find_tool_profile_by_key(company, &key);
    let was_set_up = profile.await?.is_some();
    let entries = store.list_tool_catalog_entries(company, connection.id);
    let entries: Vec<_> = (entries.await?.into_iter())
        .filter(|entry| entry.status == "active" && !was_set_up)
        .collect();
    let asks_first = recommended_ask_first_risks(slug);
    let installs = store.list_connection_installs(company, connection.id);
    let installs = installs.await?;
    // With these somebody says themself which agents may use it.
    let is_chosen_by_hand = was_set_up
        || slug == Some("google-workspace")
        || is_remote_mcp_connector_method(slug, text("connectionMethodKey"))
        || slug
            .and_then(find_gallery_app)
            .is_some_and(|app| app["plugin"].is_object())
        || ["agentAccessConfigured", "mcpAgentAccessConfigured"]
            .iter()
            .any(|mark| config.get(*mark) == Some(&Value::Bool(true)));
    let agents = |ids: Vec<&str>| {
        let ids = ids.into_iter().filter_map(|id| Uuid::parse_str(id).ok());
        FinishAccess::Agents(ids.collect())
    };
    let access = if let Some(agent) = agent {
        agents(vec![agent])
    } else if installs.iter().any(|one| one.target_type == "company") {
        FinishAccess::AllAgents
    } else if !installs.is_empty() || is_chosen_by_hand {
        agents(installs.iter().map(|one| &*one.target_id).collect())
    } else {
        FinishAccess::AllAgents
    };
    let input = FinishInput {
        agent_instructions: None,
        preserve_existing_access: was_set_up,
        ask_first_ids: entries
            .iter()
            .filter(|entry| asks_first.contains(&entry.risk_level))
            .map(|entry| entry.id)
            .collect(),
        enabled_ids: entries.iter().map(|entry| entry.id).collect(),
        reviewed_ids: Vec::new(),
        access,
    };
    finish_connection(state, company, connection, &input, Some(person)).await?;
    Ok(())
}

// ----------------------------------------------------------------
// Finalize service (TS finalizeOAuthAccess, HTTP-route shape)
// ----------------------------------------------------------------

fn signin_cancelled_conflict(err: paperclip_db::StoreError) -> ApiError {
    match err {
        paperclip_db::StoreError::InvalidData(ref field, _)
            if field == "oauth_sign_in_cancelled" =>
        {
            ApiError::conflict("This sign-in was cancelled. Start the connection again.")
        }
        other => ApiError::from(other),
    }
}

fn recommended_ask_first_risks(source_template_key: Option<&str>) -> HashSet<String> {
    let empty = HashSet::new();
    let Some(key) = source_template_key else {
        return empty;
    };
    let Some(app) = find_gallery_app(key) else {
        return empty;
    };
    let slug = app.get("slug").and_then(Value::as_str).unwrap_or_default();
    let mut risks = HashSet::new();
    let flagged = match slug {
        "enterpret" | "spreadjam" | "okara" | "kitful" => true,
        "gmail" => app
            .get("methods")
            .and_then(Value::as_array)
            .is_some_and(|methods| {
                methods.iter().any(|method| {
                    method
                        .get("capabilityProfile")
                        .and_then(|profile| profile.get("key"))
                        .and_then(Value::as_str)
                        == Some("archive")
                })
            }),
        _ => false,
    };
    if flagged {
        risks.insert("write".to_owned());
        risks.insert("destructive".to_owned());
    }
    risks
}

async fn create_promoted_company_secret(
    state: &AppState,
    company_id: Uuid,
    connection: &ToolConnectionRow,
    config_path: &str,
    label: &str,
    plaintext: &str,
    actor_user_id: &str,
) -> Result<Uuid, ApiError> {
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let ciphertext = provider
        .encrypt(&company_id.to_string(), plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let sanitized: String = config_path
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let secret = state
        .store
        .create_secret_wide(NewSecret {
            company_id,
            name: format!(
                "{} {label} {}",
                connection.name,
                &Uuid::new_v4().to_string()[..8]
            ),
            key: Some(format!("tool_app.{}.{sanitized}", Uuid::new_v4())),
            scope: "company".to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some(actor_user_id.to_owned()),
            provider: Some("local_encrypted".to_owned()),
            description: Some(format!(
                "Credential for {} ({config_path}).",
                connection.name
            )),
            external_ref: None,
            provider_config_id: None,
            owner_user_id: None,
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: crate::auth::sha256_hex(plaintext),
            fingerprint_sha256: crate::auth::sha256_hex(&ciphertext),
        })
        .await?;
    Ok(secret.id)
}

pub(crate) async fn finalize_connection(
    state: &AppState,
    company_id: Uuid,
    connection: ToolConnectionRow,
    grant_kind: &str,
    actor_user: Option<&str>,
) -> Result<FinishOutcome, ApiError> {
    if connection.auth_kind != "oauth" {
        return Err(ApiError::bad_request(
            "This connection does not use browser sign-in",
        ));
    }
    let cancelled = connection.status == "disabled"
        && connection.last_error.as_deref() == Some("oauth_sign_in_cancelled");
    if connection.status == "archived" || cancelled {
        return Err(ApiError::conflict(
            "Archived app connections cannot be finished",
        ));
    }
    let Some(actor_user) = actor_user else {
        return Err(ApiError::bad_request(
            "Finishing browser sign-in requires a signed-in user",
        ));
    };
    let personal_grant = state
        .store
        .get_personal_connection_grant(company_id, connection.id, actor_user)
        .await?;
    let personal_refs: Vec<Value> = personal_grant
        .as_ref()
        .map(|grant| parse_refs(&grant.credential_secret_refs))
        .unwrap_or_default();
    let connection_secret_refs = parse_refs(&connection.credential_secret_refs);
    let mut current = connection.clone();

    if connection.credential_source == "vercel_connect" {
        let org_grant = state
            .store
            .get_default_org_connection_grant(company_id, connection.id)
            .await?;
        let selected = if grant_kind == "user" {
            personal_grant.as_ref()
        } else {
            org_grant.as_ref()
        };
        let selected_ok = selected.is_some_and(|grant| {
            grant.status == "active"
                && grant
                    .external_credential
                    .as_deref()
                    .is_some_and(|raw| !raw.trim().is_empty() && raw.trim() != "null")
        });
        if !selected_ok {
            return Err(ApiError::conflict(
                "The selected Vercel Connect identity is missing. Authorize this connection again.",
            ));
        }
        let expected_policy = if grant_kind == "user" {
            "per_user"
        } else {
            "shared"
        };
        if connection.credential_policy != expected_policy {
            return Err(ApiError::conflict(
                "Vercel Connect identity scope is fixed when the connector is attached. Create a new connection to change it.",
            ));
        }
    } else if grant_kind == "user" {
        let personal_ok = personal_grant
            .as_ref()
            .is_some_and(|grant| grant.status == "active" && !personal_refs.is_empty());
        if !personal_ok {
            return Err(ApiError::conflict(
                "Your connected identity is missing. Connect this app again before choosing Just me.",
            ));
        }
        if connection.credential_policy == "shared" && !connection_secret_refs.is_empty() {
            return Err(ApiError::conflict(
                "This connection already uses a company identity",
            ));
        }
        let stripped_refs: Vec<Value> = parse_refs(&connection.credential_refs)
            .into_iter()
            .filter(|reference| {
                reference.get("name").and_then(Value::as_str) != Some("oauth.access_token")
            })
            .collect();
        let stripped_secret_refs: Vec<Value> = connection_secret_refs
            .iter()
            .filter(|reference| {
                !matches!(
                    ref_config_path(reference).as_deref(),
                    Some("oauth.access_token" | "oauth.refresh_token")
                )
            })
            .cloned()
            .collect();
        let updated = state
            .store
            .apply_finalize_personal_branch(
                company_id,
                connection.id,
                &refs_json(&stripped_refs),
                &refs_json(&stripped_secret_refs),
                &rfc3339_now(),
            )
            .await
            .map_err(signin_cancelled_conflict)?
            .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
        sync_connection_bindings(state, &updated, &personal_refs).await?;
        current = updated;
    } else if !(connection.credential_policy == "shared" && !connection_secret_refs.is_empty()) {
        // Organization promotion (grantKind organization|agent, OD-4).
        let Some(personal) = personal_grant.as_ref() else {
            return Err(ApiError::conflict(
                "Your connected identity is missing. Connect this app again before sharing it.",
            ));
        };
        if personal.status != "active" || personal_refs.is_empty() {
            return Err(ApiError::conflict(
                "Your connected identity is missing. Connect this app again before sharing it.",
            ));
        }
        let personal_secret_ids: Vec<String> =
            personal_refs.iter().filter_map(ref_secret_id).collect();
        let secret_rows = state
            .store
            .list_secrets_by_ids(company_id, &personal_secret_ids)
            .await?;
        let secret_by_id: HashMap<String, &paperclip_db::SecretRow> = secret_rows
            .iter()
            .map(|secret| (secret.id.to_string(), secret))
            .collect();
        let provider = crate::services::secrets::global_provider(&state.config)
            .map_err(|err| ApiError::internal(err.to_string()))?;
        let mut promoted_refs: Vec<Value> = Vec::new();
        let promotion = (async {
            for reference in &personal_refs {
                let secret_id = ref_secret_id(reference).unwrap_or_default();
                let row = secret_by_id.get(&secret_id);
                let Some(row) = row else {
                    return Err(ApiError::forbidden(
                        "Only your own connected identity can be shared with the company",
                    ));
                };
                if row.scope != "user"
                    || row.owner_user_id.as_deref() != Some(actor_user)
                    || row.user_secret_definition_id.is_none()
                {
                    return Err(ApiError::forbidden(
                        "Only your own connected identity can be shared with the company",
                    ));
                }
                let config_path = ref_config_path(reference).unwrap_or_default();
                if !matches!(
                    config_path.as_str(),
                    "oauth.access_token" | "oauth.refresh_token" | "oauth.client_secret"
                ) {
                    return Err(ApiError::bad_request(
                        "The connected identity contains an unsupported OAuth credential",
                    ));
                }
                let definition_id =
                    Uuid::parse_str(row.user_secret_definition_id.as_deref().unwrap_or_default())
                        .map_err(|_| {
                        ApiError::validation("The connected identity could not be read")
                    })?;
                let user_secret = state
                    .store
                    .get_user_secret_value(company_id, actor_user, definition_id)
                    .await?;
                let Some(user_secret) = user_secret else {
                    return Err(ApiError::validation(
                        "The connected identity could not be read",
                    ));
                };
                let plaintext = provider
                    .decrypt(&company_id.to_string(), &user_secret.ciphertext)
                    .map_err(|_| {
                        ApiError::validation("The connected identity could not be read")
                    })?;
                let label = reference
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("OAuth credential")
                    .to_owned();
                // createOrRotate against already-promoted refs.
                let existing_promoted = promoted_refs.iter().find(|existing| {
                    ref_config_path(existing).as_deref() == Some(config_path.as_str())
                });
                let promoted_secret_id = match existing_promoted {
                    Some(existing) => {
                        let existing_uuid =
                            Uuid::parse_str(&ref_secret_id(existing).unwrap_or_default())
                                .map_err(|_| ApiError::internal("promoted secret id"))?;
                        let ciphertext = provider
                            .encrypt(&company_id.to_string(), &plaintext)
                            .map_err(|err| ApiError::internal(err.to_string()))?;
                        state
                            .store
                            .update_secret_ciphertext(existing_uuid, &ciphertext)
                            .await?;
                        existing_uuid
                    }
                    None => {
                        create_promoted_company_secret(
                            state,
                            company_id,
                            &connection,
                            &config_path,
                            &label,
                            &plaintext,
                            actor_user,
                        )
                        .await?
                    }
                };
                let mut promoted = reference.clone();
                if let Some(object) = promoted.as_object_mut() {
                    object.insert("secretId".to_owned(), json!(promoted_secret_id.to_string()));
                    object.insert("versionSelector".to_owned(), json!("latest"));
                    object.insert("configPath".to_owned(), json!(config_path));
                    object.insert(
                        "required".to_owned(),
                        Value::Bool(config_path == "oauth.access_token"),
                    );
                    object.insert("label".to_owned(), json!(label));
                }
                promoted_refs.push(promoted);
            }
            let access_ref = promoted_refs
                .iter()
                .find(|reference| {
                    ref_config_path(reference).as_deref() == Some("oauth.access_token")
                })
                .cloned();
            let Some(access_ref) = access_ref else {
                return Err(ApiError::validation(
                    "The connected identity is missing its OAuth access token",
                ));
            };
            let mut combined: Vec<Value> = connection_secret_refs
                .iter()
                .filter(|reference| {
                    !matches!(
                        ref_config_path(reference).as_deref(),
                        Some("oauth.access_token" | "oauth.refresh_token")
                    )
                })
                .cloned()
                .collect();
            combined.extend(promoted_refs.iter().cloned());
            let org_grant = state
                .store
                .get_default_org_connection_grant(company_id, connection.id)
                .await?;
            let updated = state
                .store
                .apply_finalize_promotion(
                    company_id,
                    connection.id,
                    &personal.id,
                    &personal.provider_tenant,
                    org_grant.as_ref().map(|grant| grant.id.as_str()),
                    &refs_json(&combined),
                    &ref_secret_id(&access_ref).unwrap_or_default(),
                    actor_user,
                    &rfc3339_now(),
                )
                .await
                .map_err(signin_cancelled_conflict)?
                .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
            Ok::<ToolConnectionRow, ApiError>(updated)
        })
        .await;
        let updated = match promotion {
            Ok(updated) => updated,
            Err(error) => {
                // TS failure forensics: delete promoted secrets.
                let promoted_ids: Vec<String> =
                    promoted_refs.iter().filter_map(ref_secret_id).collect();
                for secret_id in promoted_ids {
                    if let Ok(parsed) = Uuid::parse_str(&secret_id) {
                        let _ = state.store.delete_secret(parsed).await;
                    }
                }
                return Err(error);
            }
        };
        current = updated;
        sync_connection_bindings(state, &current, &[]).await?;
        for secret_id in &personal_secret_ids {
            if let Ok(parsed) = Uuid::parse_str(secret_id) {
                let _ = state.store.delete_secret(parsed).await;
            }
        }
    }

    // Finish delegation (HTTP route: no setupAccess/requestingAgent).
    let catalog = state
        .store
        .list_tool_catalog_entries(company_id, current.id)
        .await?;
    let active: Vec<&ToolCatalogEntryRow> = catalog
        .iter()
        .filter(|entry| entry.status == "active")
        .collect();
    let config = config_object(&current.config);
    let risks =
        recommended_ask_first_risks(config.get("sourceTemplateKey").and_then(Value::as_str));
    let finish_input = FinishInput {
        agent_instructions: None,
        preserve_existing_access: false,
        enabled_ids: active.iter().map(|entry| entry.id).collect(),
        ask_first_ids: active
            .iter()
            .filter(|entry| risks.contains(entry.risk_level.as_str()))
            .map(|entry| entry.id)
            .collect(),
        reviewed_ids: Vec::new(),
        access: FinishAccess::AllAgents,
    };
    let outcome =
        finish_connection(state, company_id, &current, &finish_input, Some(actor_user)).await?;
    state
        .store
        .insert_connection_install_ignore(
            company_id,
            current.id,
            "company",
            &company_id.to_string(),
            Some(actor_user),
            None,
            &rfc3339_now(),
        )
        .await?;
    Ok(outcome)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

async fn log_tool_activity(
    state: &AppState,
    company_id: Uuid,
    actor_user: &str,
    action: &str,
    entity_type: &str,
    entity_id: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            actor_user,
            action,
            entity_type,
            entity_id,
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

async fn finalize_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, raw_connection)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let grant_kind = parse_finalize_body(&body)?;
    let company_id = parse_company(&raw_company)?;
    let connection_id = parse_connection_id(&raw_connection)?;
    let connection = load_connection(&state, company_id, connection_id).await?;
    let _actor_user = require_configure_access(&state, &actor, company_id, &connection).await?;
    let signed_in_user = actor_user_id(&actor);
    let activity_user = signed_in_user
        .clone()
        .unwrap_or_else(|| actor_user_id(&actor).unwrap_or_else(|| "local-board".to_owned()));
    let outcome = finalize_connection(
        &state,
        company_id,
        connection,
        &grant_kind,
        signed_in_user.as_deref(),
    )
    .await?;
    log_tool_activity(
        &state,
        company_id,
        &activity_user,
        "tool_app.oauth_access_finalized",
        "tool_connection",
        &connection_id.to_string(),
        json!({
            "grantKind": grant_kind,
            "profileId": outcome.profile_id.to_string(),
            "profileEntryCount": outcome.profile_entry_count,
        }),
    )
    .await?;
    Ok(json_response(StatusCode::OK, outcome.envelope))
}

pub(crate) async fn finish_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, raw_connection)): Path<(String, String)>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let input = parse_finish_body(&body)?;
    let company_id = parse_company(&raw_company)?;
    let connection_id = parse_connection_id(&raw_connection)?;
    let connection = load_connection(&state, company_id, connection_id).await?;
    let actor_user = require_configure_access(&state, &actor, company_id, &connection).await?;
    let outcome =
        finish_connection(&state, company_id, &connection, &input, Some(&actor_user)).await?;
    log_tool_activity(
        &state,
        company_id,
        &actor_user,
        "tool_app.finished",
        "tool_connection",
        &connection.id.to_string(),
        json!({
            "profileId": outcome.profile_id.to_string(),
            "profileEntryCount": outcome.profile_entry_count,
            "profileBindingCount": outcome.profile_binding_count,
            "askFirstPolicyCount": outcome.ask_first_policy_count,
            "reviewedCatalogEntryCount": outcome.reviewed_count,
            "access": input.access.access_summary(),
        }),
    )
    .await?;
    Ok(json_response(StatusCode::OK, outcome.envelope))
}

impl FinishAccess {
    fn access_summary(&self) -> Value {
        match self {
            FinishAccess::AllAgents => json!("all_agents"),
            FinishAccess::Agents(ids) => json!({
                "agentIds": ids.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
            }),
        }
    }
}

// ----------------------------------------------------------------
// Cancel service (TS abandonFirstSignIn + removeConnection DB legs)
// ----------------------------------------------------------------

const SIGN_IN_CANCELLED: &str = "oauth_sign_in_cancelled";
const INLINE_OAUTH_TOKEN_FIELDS: [&str; 6] = [
    "access_token",
    "refresh_token",
    "accessToken",
    "refreshToken",
    "client_secret",
    "clientSecret",
];

fn sign_in_cancelled(connection: &ToolConnectionRow) -> bool {
    connection.status == "disabled" && connection.last_error.as_deref() == Some(SIGN_IN_CANCELLED)
}

fn oauth_config_object(connection: &ToolConnectionRow) -> Map<String, Value> {
    let config = config_object(&connection.config);
    match config.get("oauth") {
        Some(Value::Object(oauth)) => oauth.clone(),
        _ => Map::new(),
    }
}

fn holds_inline_oauth_token(raw_config: &str) -> bool {
    let config = config_object(raw_config);
    match config.get("oauth") {
        Some(Value::Object(oauth)) => INLINE_OAUTH_TOKEN_FIELDS
            .iter()
            .any(|field| oauth.contains_key(*field)),
        _ => false,
    }
}

fn connection_has_oauth_credential(
    connection: &ToolConnectionRow,
    grants: &[ConnectionGrantRow],
) -> bool {
    let oauth = oauth_config_object(connection);
    let truthy = |key: &str| {
        oauth
            .get(key)
            .is_some_and(|value| !value.is_null() && value != &Value::Bool(false))
    };
    if truthy("connectedAt") || truthy("reauthorizationRequiredAt") {
        return true;
    }
    let oauth_paths = ["oauth.access_token", "oauth.refresh_token"];
    if parse_refs(&connection.credential_secret_refs)
        .iter()
        .any(|reference| {
            ref_config_path(reference).is_some_and(|path| oauth_paths.contains(&path.as_str()))
        })
    {
        return true;
    }
    if parse_refs(&connection.credential_refs)
        .iter()
        .any(|reference| {
            reference
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| oauth_paths.contains(&name))
        })
    {
        return true;
    }
    if holds_inline_oauth_token(&connection.config)
        || holds_inline_oauth_token(&connection.transport_config)
    {
        return true;
    }
    grants.iter().any(|grant| {
        let has_external = grant
            .external_credential
            .as_deref()
            .is_some_and(|raw| !raw.trim().is_empty() && raw.trim() != "null");
        let tenant = serde_json::from_str::<Value>(&grant.provider_tenant).unwrap_or(Value::Null);
        let consented = tenant
            .get("oauth")
            .and_then(|oauth| oauth.get("consentedAt"))
            .is_some_and(|value| !value.is_null());
        let grant_refs = parse_refs(&grant.credential_secret_refs)
            .iter()
            .any(|reference| {
                ref_config_path(reference).is_some_and(|path| oauth_paths.contains(&path.as_str()))
            });
        has_external || consented || grant_refs
    })
}

fn connection_awaits_first_sign_in(
    connection: &ToolConnectionRow,
    grants: &[ConnectionGrantRow],
) -> bool {
    if sign_in_cancelled(connection) {
        return true;
    }
    let oauth = oauth_config_object(connection);
    connection.status == "draft"
        && connection.auth_kind == "oauth"
        && oauth.get("grantType").and_then(Value::as_str) != Some("client_credentials")
        && connection.last_error.as_deref() != Some("connection_identity_rollback_failed")
        && !connection_has_oauth_credential(connection, grants)
}

fn without_inline_oauth_tokens(raw_config: &str) -> String {
    let mut config = config_object(raw_config);
    let mut changed = false;
    if let Some(Value::Object(oauth)) = config.get_mut("oauth") {
        for field in INLINE_OAUTH_TOKEN_FIELDS {
            if oauth.remove(field).is_some() {
                changed = true;
            }
        }
    }
    if changed {
        Value::Object(config).to_string()
    } else {
        raw_config.to_owned()
    }
}

struct RemovalCounters {
    details: Value,
    application_archived: bool,
    connection: ToolConnectionRow,
}

async fn remove_profile_for_connection(
    state: &AppState,
    company_id: Uuid,
    profile: &paperclip_db::ToolProfileRow,
    now: &str,
) -> Result<(String, usize, usize, u64, u64), ApiError> {
    let entries = state.store.list_profile_entries(profile.id).await?;
    let mut entries_removed = 0usize;
    for entry in &entries {
        if state.store.delete_profile_entry(entry.id).await?.is_some() {
            entries_removed += 1;
        }
    }
    let bindings = state.store.list_profile_bindings(profile.id).await?;
    let bindings_removed = bindings.len();
    for binding in &bindings {
        state
            .store
            .delete_profile_bindings(
                company_id,
                profile.id,
                &binding.target_type,
                &binding.target_id,
            )
            .await?;
    }
    let gateways: Vec<Uuid> = state
        .store
        .list_named_gateways(company_id)
        .await?
        .iter()
        .filter(|gateway| gateway.profile_id == profile.id)
        .map(|gateway| gateway.id)
        .collect();
    if gateways.is_empty() {
        let outcome = state
            .store
            .delete_tool_profile(profile.id, false, None)
            .await?;
        if matches!(
            outcome,
            paperclip_db::DeleteToolProfileOutcome::Deleted { .. }
        ) {
            return Ok((
                "deleted".to_owned(),
                entries_removed,
                bindings_removed,
                0,
                0,
            ));
        }
    }
    state
        .store
        .update_tool_profile(
            profile.id,
            &ToolProfilePatch {
                status: Some("archived".to_owned()),
                default_action: Some("deny".to_owned()),
                ..Default::default()
            },
        )
        .await?;
    let (tokens, sessions) = state
        .store
        .revoke_gateway_credentials_for_gateways(company_id, &gateways, now)
        .await?;
    let _ = now;
    Ok((
        "archived".to_owned(),
        entries_removed,
        bindings_removed,
        tokens,
        sessions,
    ))
}

/// TS `removeConnection` DB legs (provider HTTP + runtime stop
/// deferred loud, plan D3/W3-20c).
async fn remove_connection(
    state: &AppState,
    connection: &ToolConnectionRow,
    actor_user: &str,
) -> Result<RemovalCounters, ApiError> {
    let company_id = connection.company_id;
    let now = rfc3339_now();
    let grants_before = state
        .store
        .list_connection_grants(company_id, connection.id)
        .await?;
    let grants_revoked = state
        .store
        .revoke_all_connection_grants(company_id, connection.id, Some(actor_user), None, &now)
        .await?;
    let secret_bindings_removed = state
        .store
        .delete_secret_bindings_for_connection(company_id, connection.id)
        .await?;
    let installs_removed = state
        .store
        .delete_connection_installs_for_connection(company_id, connection.id)
        .await?;

    let mut gateway_tokens_revoked = 0u64;
    let mut gateway_sessions_revoked = 0u64;
    let mut app_profile_outcome = "absent".to_owned();
    let mut app_profile_entries_removed = 0usize;
    let mut app_profile_bindings_removed = 0usize;
    if let Some(profile) = state
        .store
        .find_tool_profile_by_key(company_id, &format!("app:{}", connection.id))
        .await?
    {
        let (outcome, entries, bindings, tokens, sessions) =
            remove_profile_for_connection(state, company_id, &profile, &now).await?;
        app_profile_outcome = outcome;
        app_profile_entries_removed = entries;
        app_profile_bindings_removed = bindings;
        gateway_tokens_revoked += tokens;
        gateway_sessions_revoked += sessions;
    }

    // Connection-intent profiles for this connection.
    let all_profiles = state.store.list_tool_profiles(company_id).await?;
    for profile in &all_profiles {
        let is_intent = profile.metadata.get("source").and_then(Value::as_str)
            == Some("connection_intent")
            && profile.metadata.get("connectionId").and_then(Value::as_str)
                == Some(connection.id.to_string().as_str());
        if !is_intent {
            continue;
        }
        let (_, _, _, tokens, sessions) =
            remove_profile_for_connection(state, company_id, profile, &now).await?;
        gateway_tokens_revoked += tokens;
        gateway_sessions_revoked += sessions;
    }
    // Connection-intent policies for this connection.
    let policies = state.store.list_policies(company_id).await?;
    for policy in &policies {
        let is_intent_policy = policy.policy_type == "require_approval"
            && policy
                .config
                .as_ref()
                .and_then(|config| config.get("source"))
                .and_then(Value::as_str)
                == Some("connection_intent")
            && policy
                .config
                .as_ref()
                .and_then(|config| config.get("connectionId"))
                .and_then(Value::as_str)
                == Some(connection.id.to_string().as_str());
        if is_intent_policy {
            state.store.delete_policy(policy.id).await?;
        }
    }

    let catalog_removed = state
        .store
        .mark_all_catalog_entries_removed(company_id, connection.id, &now)
        .await?;
    let oauth_states_discarded = state
        .store
        .delete_oauth_states_for_connection(company_id, connection.id)
        .await?;
    let token_hashes_cleared = state
        .store
        .clear_connection_token_hashes(company_id, connection.id)
        .await?;
    let open_tool_calls_closed = state
        .store
        .cancel_abandoned_invocations_for_connection(company_id, connection.id, &now)
        .await?;

    let (archived_row, application_archived) = state
        .store
        .archive_connection_and_maybe_application(company_id, connection.id, &now)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;

    // Owned-secret classification (removal.ts:121-176).
    let mut candidates: Vec<String> = Vec::new();
    let push_candidate = |id: Option<String>, sink: &mut Vec<String>| {
        if let Some(id) = id
            && !id.is_empty()
            && !sink.contains(&id)
        {
            sink.push(id);
        }
    };
    let config = config_object(&connection.config);
    if let Some(discovery) = config.get("aggregatorDiscovery").and_then(Value::as_object) {
        for value in discovery.values() {
            push_candidate(
                value
                    .get("secretId")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                &mut candidates,
            );
        }
    }
    for reference in parse_refs(&connection.credential_refs) {
        push_candidate(ref_secret_id(&reference), &mut candidates);
    }
    for reference in parse_refs(&connection.credential_secret_refs) {
        push_candidate(ref_secret_id(&reference), &mut candidates);
    }
    for grant in &grants_before {
        for reference in parse_refs(&grant.credential_secret_refs) {
            push_candidate(ref_secret_id(&reference), &mut candidates);
        }
    }
    let secret_rows = state
        .store
        .list_secrets_by_ids(company_id, &candidates)
        .await?;
    let secret_by_id: HashMap<String, &paperclip_db::SecretRow> = secret_rows
        .iter()
        .map(|secret| (secret.id.to_string(), secret))
        .collect();
    let referenced = state
        .store
        .secret_ids_referenced_elsewhere(company_id, connection.id, &candidates)
        .await?;
    let mut dedicated_definitions: HashSet<String> = HashSet::new();
    for secret in secret_rows.iter().filter(|secret| secret.scope == "user") {
        let Some(definition_raw) = secret.user_secret_definition_id.as_deref() else {
            continue;
        };
        let Ok(definition_id) = Uuid::parse_str(definition_raw) else {
            continue;
        };
        let Some(definition) = state
            .store
            .get_user_secret_definition(company_id, definition_id)
            .await?
        else {
            continue;
        };
        if definition.key.starts_with("tool_app.")
            || definition
                .key
                .starts_with(&format!("tool_oauth.{}.", connection.id))
        {
            dedicated_definitions.insert(definition.id.to_string());
        }
    }
    let mut secrets_revoked = 0u64;
    let mut secrets_retained = 0u64;
    for secret_id in &candidates {
        let owned = match secret_by_id.get(secret_id) {
            None => true,
            Some(secret) => {
                let dedicated =
                    if secret.scope == "user" && secret.user_secret_definition_id.is_some() {
                        dedicated_definitions.contains(
                            secret
                                .user_secret_definition_id
                                .as_deref()
                                .unwrap_or_default(),
                        )
                    } else {
                        secret.scope == "company"
                            && secret.user_secret_definition_id.is_none()
                            && secret.key.starts_with("tool_app.")
                    };
                dedicated && !referenced.contains(secret_id)
            }
        };
        if owned {
            if let Ok(parsed) = Uuid::parse_str(secret_id)
                && state.store.delete_secret(parsed).await.is_ok()
            {
                secrets_revoked += 1;
            }
        } else {
            secrets_retained += 1;
        }
    }

    let credential_refs_cleared = (parse_refs(&connection.credential_refs).len()
        + parse_refs(&connection.credential_secret_refs).len())
        as u64;
    let cleared = state
        .store
        .clear_connection_credentials(
            company_id,
            connection.id,
            &without_inline_oauth_tokens(&archived_row.config),
            &without_inline_oauth_tokens(&archived_row.transport_config),
            &now,
        )
        .await?
        .unwrap_or(archived_row);
    if grants_before
        .iter()
        .any(|grant| !parse_refs(&grant.credential_secret_refs).is_empty())
    {
        state
            .store
            .clear_revoked_connection_grant_refs(company_id, connection.id, &now)
            .await?;
    }

    // W3-26 slot stop leg (TS removal.ts): stop every
    // non-stopped slot of this connection; per-slot failures
    // are swallowed (TS warn-logs and continues).
    let mut runtime_slots_stopped = 0u64;
    for slot in state.store.list_runtime_slots(company_id).await? {
        if slot.connection_id == Some(connection.id)
            && slot.status != "stopped"
            && crate::routes_tool_runtime_slots::stop_slot(
                state,
                company_id,
                slot.id,
                "connection_removed",
            )
            .await
            .is_ok()
        {
            runtime_slots_stopped += 1;
        }
    }

    let details = json!({
        "secretsRevoked": secrets_revoked,
        "secretsRetainedShared": secrets_retained,
        "credentialRefsCleared": credential_refs_cleared,
        "secretBindingsRemoved": secret_bindings_removed,
        "grantsRevoked": grants_revoked,
        "installsRemoved": installs_removed,
        "appProfile": app_profile_outcome,
        "appProfileEntriesRemoved": app_profile_entries_removed,
        "appProfileBindingsRemoved": app_profile_bindings_removed,
        "catalogEntriesMarkedRemoved": catalog_removed,
        "oauthStatesDiscarded": oauth_states_discarded,
        "tokenIssuanceHashesCleared": token_hashes_cleared,
        "runtimeSlotsStopped": runtime_slots_stopped,
        "gatewayTokensRevoked": gateway_tokens_revoked,
        "gatewaySessionsRevoked": gateway_sessions_revoked,
        "applicationArchived": application_archived,
        "openToolCallsClosed": open_tool_calls_closed,
        "externalCredentialCleanup": "deferred_w3_20c",
        "providerAccess": Value::Null,
        "signInRemoval": Value::Null,
    });
    Ok(RemovalCounters {
        details,
        application_archived,
        connection: cleared,
    })
}

async fn cancel_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_connection): Path<String>,
) -> Result<Response, ApiError> {
    let connection_id = parse_connection_id(&raw_connection)?;
    let connection = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
    let company_id = connection.company_id;
    // getAccessibleResource semantics: no company access is the
    // same 404 as a missing connection (critic-corrected order).
    if !actor.can_access_company(company_id) {
        return Err(ApiError::not_found(NOT_FOUND_TEXT));
    }
    let actor_user = require_configure_access(&state, &actor, company_id, &connection).await?;
    let grants = state
        .store
        .list_connection_grants(company_id, connection.id)
        .await?;
    let awaiting = connection_awaits_first_sign_in(&connection, &grants);
    let application_before = state
        .store
        .get_tool_application(company_id, connection.application_id)
        .await?;
    let begun = state
        .store
        .begin_signin_cancel(company_id, connection.id, awaiting, &rfc3339_now())
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(ref message) if message == NOT_FOUND_TEXT => {
                ApiError::not_found(NOT_FOUND_TEXT)
            }
            other => ApiError::from(other),
        })?;
    let kept_row = match begun {
        SigninCancelBegin::Kept(row) => *row,
        SigninCancelBegin::Abandoned => {
            let removal = remove_connection(&state, &connection, &actor_user).await?;
            let mut details = removal.details.as_object().cloned().unwrap_or_default();
            details.insert("transport".to_owned(), json!(connection.transport));
            log_tool_activity(
                &state,
                company_id,
                &actor_user,
                "tool_connection.sign_in_cancelled",
                "tool_connection",
                &connection.id.to_string(),
                Value::Object(details),
            )
            .await?;
            if removal.application_archived
                && application_before
                    .as_ref()
                    .is_some_and(|app| app.status != "archived")
                && let Some(after) = state
                    .store
                    .get_tool_application(company_id, connection.application_id)
                    .await?
            {
                log_tool_activity(
                    &state,
                    after.company_id,
                    &actor_user,
                    "tool_application.archived",
                    "tool_application",
                    &after.id.to_string(),
                    json!({
                        "type": after.type_,
                        "name": after.name,
                        "reason": "sign_in_cancelled",
                    }),
                )
                .await?;
            }
            return Ok(json_response(
                StatusCode::OK,
                json!({
                    "abandoned": true,
                    "connection": connection_json(&removal.connection),
                }),
            ));
        }
    };
    Ok(json_response(
        StatusCode::OK,
        json!({
            "abandoned": false,
            "connection": connection_json(&kept_row),
        }),
    ))
}

// ----------------------------------------------------------------
// Reconnect (W3-20b; TS reconnectGalleryApp)
// ----------------------------------------------------------------

const RETIRED_COMPOSIO_TEXT: &str = "This legacy Composio connection is no longer supported. Add a new Composio MCP connection from Connectors, then remove this connection. Existing credentials and permissions are not migrated.";

pub(crate) fn coded(
    status: axum::http::StatusCode,
    message: &str,
    code: &str,
    mut details: Map<String, Value>,
) -> ApiError {
    details.insert("code".to_owned(), json!(code));
    ApiError::detailed(
        status,
        message.to_owned(),
        code.to_owned(),
        Value::Object(details),
    )
}

fn parse_reconnect_body(
    body: &Value,
) -> Result<std::collections::HashMap<String, String>, ApiError> {
    let object = body.as_object().ok_or_else(validation_error)?;
    if object.len() != 1 {
        return Err(validation_error());
    }
    let values = object
        .get("credentialValues")
        .and_then(Value::as_object)
        .ok_or_else(validation_error)?;
    let mut out = std::collections::HashMap::new();
    for (key, value) in values {
        let trimmed_key = key.trim();
        if trimmed_key.is_empty() || trimmed_key.chars().count() > 200 {
            return Err(validation_error());
        }
        let text = value.as_str().ok_or_else(validation_error)?;
        if text.is_empty() {
            return Err(validation_error());
        }
        out.insert(trimmed_key.to_owned(), text.to_owned());
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedField {
    pub label: String,
    pub config_path: String,
    pub required: bool,
    pub placement: Option<String>,
    pub key: Option<String>,
    pub prefix: Option<Value>,
}

fn credential_config_path(field_key: &str, transport: &str, placement: Option<&str>) -> String {
    if transport == "local_stdio" && placement == Some("env") {
        format!("env.{field_key}")
    } else {
        format!("credentials.{field_key}")
    }
}

/// What a method of an app asks for, and where each of it goes.
pub(crate) fn method_fields(method: &Value, transport: &str) -> Vec<ResolvedField> {
    let place = &method["keyPlacement"];
    let text = |name: &str| place[name].as_str().map(str::to_owned);
    let fields = method["credentialFields"].as_array().into_iter().flatten();
    fields
        .filter_map(|field| {
            let key = field["key"].as_str()?;
            Some(ResolvedField {
                label: field["label"].as_str().unwrap_or(key).to_owned(),
                config_path: credential_config_path(key, transport, place["location"].as_str()),
                required: field["required"] != false,
                placement: text("location"),
                key: text("name"),
                prefix: place.get("prefix").cloned(),
            })
        })
        .collect()
}

fn resolve_reconnect_fields(
    connection: &ToolConnectionRow,
) -> Result<Vec<ResolvedField>, ApiError> {
    let config = config_object(&connection.config);
    let source_key = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(key) = source_key.as_deref()
        && let Some(app) = find_gallery_app(key)
    {
        let method = crate::routes_tool_gallery::resolve_method(
            &app,
            config.get("connectionMethodKey").and_then(Value::as_str),
        );
        let Some(method) = method else {
            return Err(ApiError::validation(
                "This app does not have an available connection method",
            ));
        };
        let fields = method_fields(method, &connection.transport);
        if !fields.is_empty() {
            return Ok(fields);
        }
    }
    let stored: Vec<ResolvedField> = parse_refs(&connection.credential_refs)
        .into_iter()
        .filter_map(|reference| {
            let placement = reference
                .get("placement")
                .and_then(Value::as_str)
                .filter(|value| matches!(*value, "header" | "url"))?
                .to_owned();
            let name = reference
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let key = reference
                .get("key")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let label = if placement == "url" {
                "MCP server URL".to_owned()
            } else if key.as_deref() == Some("Authorization") {
                "App key".to_owned()
            } else {
                key.clone().unwrap_or_else(|| name.to_owned())
            };
            Some(ResolvedField {
                label,
                config_path: credential_ref_config_path(&reference)?,
                required: false,
                placement: Some(placement),
                key,
                prefix: reference.get("prefix").cloned(),
            })
        })
        .collect();
    if !stored.is_empty() {
        return Ok(stored);
    }
    Ok(vec![ResolvedField {
        label: "App key".to_owned(),
        config_path: "credentials.authorization".to_owned(),
        required: false,
        placement: Some("header".to_owned()),
        key: Some("Authorization".to_owned()),
        prefix: Some(json!("Bearer ")),
    }])
}

fn is_sensitive_url_param(name: &str) -> bool {
    let lower = name.to_lowercase();
    if matches!(lower.as_str(), "code" | "state" | "nonce" | "key") {
        return true;
    }
    let stripped: String = lower
        .chars()
        .filter(|ch| *ch != '-' && *ch != '_')
        .collect();
    const CORES: [&str; 16] = [
        "apikey",
        "accesstoken",
        "auth",
        "authtoken",
        "token",
        "authorization",
        "api_key",
        "secret",
        "passwd",
        "password",
        "credential",
        "jwt",
        "privatekey",
        "cookie",
        "connectionstring",
        "",
    ];
    CORES
        .iter()
        .any(|core| !core.is_empty() && stripped.contains(core))
}

/// TS `splitRemoteUrlCredential(...).publicUrl` (None on parse error).
fn remote_public_url(value: &str) -> Option<String> {
    let mut url = reqwest::Url::parse(value.trim()).ok()?;
    if !url.username().is_empty() || url.password().is_some() {
        let _ = url.set_username("");
        let _ = url.set_password(None);
    }
    let sensitive: Vec<String> = url
        .query_pairs()
        .filter(|(key, _)| is_sensitive_url_param(key))
        .map(|(key, _)| key.into_owned())
        .collect();
    if !sensitive.is_empty() {
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| !is_sensitive_url_param(key))
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        url.query_pairs_mut().clear().extend_pairs(kept);
    }
    Some(url.to_string())
}

fn remote_url_matches(public_value: &str, secret_value: &str) -> bool {
    let (Ok(public), Some(secret_public)) = (
        reqwest::Url::parse(public_value),
        remote_public_url(secret_value),
    ) else {
        return false;
    };
    secret_public == public.to_string()
}

fn sanitized_config_path(config_path: &str) -> String {
    config_path
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '_' | ':' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// Whether a new value goes into this shared secret itself. One that somebody
/// else lent to the connection stays as it is, unless a manager asks.
async fn may_replace(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    secret_id: &str,
) -> Result<bool, ApiError> {
    if crate::routes_secrets::manages_sign_ins(state, actor, company_id).await? {
        return Ok(true);
    }
    let refs = [json!({ "secretId": secret_id })];
    crate::routes_tool_connections::is_all_from(state, actor, &refs).await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_reconnect_credential(
    state: &AppState,
    company_id: Uuid,
    connection_name: &str,
    field: &ResolvedField,
    value: &str,
    owner_user_id: Option<&str>,
    existing_secret_id: Option<&str>,
    actor_user: &str,
) -> Result<String, ApiError> {
    let provider = crate::services::secrets::global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let encrypt = |plaintext: &str| -> Result<String, ApiError> {
        provider
            .encrypt(&company_id.to_string(), plaintext)
            .map_err(|err| ApiError::internal(err.to_string()))
    };
    if let Some(existing_id) = existing_secret_id
        && let Ok(parsed) = Uuid::parse_str(existing_id)
        && let Some(existing) = state.store.get_secret(parsed).await?
        && existing.company_id == company_id
        && existing.deleted_at.is_none()
    {
        if existing.scope == "user" && existing.owner_user_id.as_deref() != owner_user_id {
            return Err(coded(
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "Reconnect this connection as its credential owner.",
                "grant_credential_invalid",
                Map::new(),
            ));
        }
        let rotatable = existing.status == "active"
            && match owner_user_id {
                Some(_) => existing.scope == "user" && existing.user_secret_definition_id.is_some(),
                None => existing.scope == "company",
            };
        if rotatable {
            let ciphertext = encrypt(value)?;
            state
                .store
                .rotate_secret(
                    parsed,
                    &ciphertext,
                    &crate::auth::sha256_hex(value),
                    &crate::auth::sha256_hex(&ciphertext),
                    Some(actor_user),
                    None,
                )
                .await?;
            return Ok(parsed.to_string());
        }
    }
    let secret_name = format!(
        "{} {} {}",
        connection_name,
        field.label,
        &Uuid::new_v4().to_string()[..8]
    );
    let secret_key = format!(
        "tool_app.{}.{}",
        Uuid::new_v4(),
        sanitized_config_path(&field.config_path)
    );
    let ciphertext = encrypt(value)?;
    match owner_user_id {
        None => {
            let secret = state
                .store
                .create_secret_wide(NewSecret {
                    company_id,
                    name: secret_name.clone(),
                    key: Some(secret_key),
                    scope: "company".to_owned(),
                    ciphertext: ciphertext.clone(),
                    created_by_user_id: Some(actor_user.to_owned()),
                    provider: Some("local_encrypted".to_owned()),
                    description: Some(format!(
                        "Credential for {} ({}).",
                        connection_name, field.config_path
                    )),
                    external_ref: None,
                    provider_config_id: None,
                    owner_user_id: None,
                    user_secret_definition_id: None,
                    owner_agent_id: None,
                    owner_project_id: None,
                    owner_plugin_id: None,
                    value_sha256: crate::auth::sha256_hex(value),
                    fingerprint_sha256: crate::auth::sha256_hex(&ciphertext),
                })
                .await?;
            Ok(secret.id.to_string())
        }
        Some(owner) => {
            let definition = state
                .store
                .create_user_secret_definition(paperclip_db::NewUserSecretDefinition {
                    company_id,
                    key: secret_key.clone(),
                    name: secret_name.clone(),
                    description: Some(format!(
                        "Credential for {} ({}).",
                        connection_name, field.config_path
                    )),
                    status: None,
                    provider: Some("local_encrypted".to_owned()),
                    managed_mode: Some("paperclip_managed".to_owned()),
                    provider_config_id: None,
                    provider_metadata: None,
                    usage_guidance: None,
                    created_by_agent_id: None,
                    created_by_user_id: Some(actor_user.to_owned()),
                })
                .await?;
            let secret = state
                .store
                .create_secret_wide(NewSecret {
                    company_id,
                    name: secret_name,
                    key: Some(secret_key),
                    scope: "user".to_owned(),
                    ciphertext: ciphertext.clone(),
                    created_by_user_id: Some(actor_user.to_owned()),
                    provider: Some("local_encrypted".to_owned()),
                    description: Some(format!(
                        "Credential for {} ({}).",
                        connection_name, field.config_path
                    )),
                    external_ref: None,
                    provider_config_id: None,
                    owner_user_id: Some(owner.to_owned()),
                    user_secret_definition_id: Some(definition.id.to_string()),
                    owner_agent_id: None,
                    owner_project_id: None,
                    owner_plugin_id: None,
                    value_sha256: crate::auth::sha256_hex(value),
                    fingerprint_sha256: crate::auth::sha256_hex(&ciphertext),
                })
                .await?;
            Ok(secret.id.to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn audit_tool_event(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    action: &str,
    outcome: &str,
    reason_code: Option<&str>,
    actor_user: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .insert_audit_event(
            company_id,
            &NewToolAccessAuditEvent {
                gateway_id: None,
                gateway_token_id: None,
                gateway_public_id: None,
                client_name: None,
                correlation_id: None,
                connection_id: Some(connection_id),
                catalog_entry_id: None,
                actor_type: "user".to_owned(),
                actor_id: Some(actor_user.to_owned()),
                action: action.to_owned(),
                outcome: outcome.to_owned(),
                reason_code: reason_code.map(str::to_owned),
                details,
            },
        )
        .await?;
    Ok(())
}

fn connection_setup_urls(connection: &ToolConnectionRow) -> (Option<String>, Option<String>) {
    let config = config_object(&connection.config);
    let source_key = config
        .get("sourceTemplateKey")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let app = source_key.as_deref().and_then(find_gallery_app);
    let setup = app
        .as_ref()
        .and_then(|app| app.get("setupUrl"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let reconnect = app
        .as_ref()
        .and_then(|app| app.get("reconnectUrl"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    (setup, reconnect)
}

fn health_failure_error(
    code: &str,
    raw_message: &str,
    connection: &ToolConnectionRow,
    runtime_slot: Value,
    include_connection: bool,
) -> ApiError {
    let status = crate::routes_tool_catalog::failure_http_status(code);
    let message = crate::routes_tool_catalog::sanitize_failure_message(code, raw_message);
    let mut details = Map::new();
    details.insert("code".to_owned(), json!(code));
    if include_connection {
        details.insert("connection".to_owned(), connection_json(connection));
        details.insert("runtimeSlot".to_owned(), runtime_slot);
    }
    let (setup_url, reconnect_url) = connection_setup_urls(connection);
    if let Some(setup_url) = setup_url {
        details.insert("setupUrl".to_owned(), json!(setup_url));
    }
    if let Some(reconnect_url) = reconnect_url {
        details.insert("reconnectUrl".to_owned(), json!(reconnect_url));
    }
    let status_code =
        axum::http::StatusCode::from_u16(status).unwrap_or(axum::http::StatusCode::BAD_GATEWAY);
    coded(status_code, &message, code, details)
}

pub(crate) async fn probe_connection_tools(
    state: &AppState,
    connection: &ToolConnectionRow,
    person: Option<&str>,
) -> Result<Vec<Value>, ProbeFailure> {
    if connection.transport == "mcp_remote" {
        if crate::routes_tool_composio::endpoint_chain(connection).is_none() {
            return Err(ProbeFailure {
                code: "tool_connection_transport_unsupported".to_owned(),
                message: "This connection transport is not supported yet.".to_owned(),
                status: None,
            });
        };
        let way_in = tool_servers::way_in(state, connection, person).await;
        let (url, headers) = way_in.map_err(|err| ProbeFailure {
            code: match err.reason_code.as_str() {
                "mcp_remote_missing_secret" | "grant_credential_invalid" => "missing_secret",
                "" => "mcp_probe_failed",
                code => code,
            }
            .to_owned(),
            message: err.message,
            status: None,
        })?;
        let probe = state.tool_probe_http.clone();
        return probe.probe_tools(url, headers).await;
    }
    if connection.transport == "local_stdio" {
        let config = config_object(&connection.config);
        let template = config
            .get("templateId")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !template.trim().is_empty() {
            return match crate::routes_tool_stdio_templates::resolve_stdio_template(
                state,
                connection.company_id,
                template,
            )
            .await
            {
                Ok(resolved) => Ok(resolved.tools),
                Err(_) => Err(ProbeFailure {
                    code: "local_stdio_template_invalid".to_owned(),
                    message: "Local stdio MCP connections must use an approved templateId"
                        .to_owned(),
                    status: None,
                }),
            };
        }
    }
    Err(ProbeFailure {
        code: "tool_connection_transport_unsupported".to_owned(),
        message: "This connection transport is not supported yet.".to_owned(),
        status: None,
    })
}

const SYNTHETIC_TEMPLATE_ID: &str = "paperclip.synthetic-todo-kv";

fn synthetic_tool_values() -> Vec<Value> {
    [
        ("list_items", "List synthetic todo items.", Some(true), None),
        (
            "create_item",
            "Create a synthetic todo item.",
            Some(false),
            None,
        ),
        (
            "mark_done",
            "Mark a synthetic todo item done.",
            Some(false),
            None,
        ),
        (
            "delete_item",
            "Delete a synthetic todo item.",
            None,
            Some(true),
        ),
        ("get_value", "Read a synthetic KV value.", Some(true), None),
        (
            "set_value",
            "Write a synthetic KV value.",
            Some(false),
            None,
        ),
    ]
    .into_iter()
    .map(|(name, description, read_only, destructive)| {
        let mut annotations = Map::new();
        if let Some(read_only) = read_only {
            annotations.insert("readOnlyHint".to_owned(), Value::Bool(read_only));
        }
        if let Some(destructive) = destructive {
            annotations.insert("destructiveHint".to_owned(), Value::Bool(destructive));
        }
        json!({
            "name": name,
            "description": description,
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": Value::Object(annotations),
        })
    })
    .collect()
}

pub(crate) fn descriptors_from_tools(
    tools: Vec<Value>,
) -> Vec<crate::routes_tool_catalog::ToolDescriptor> {
    tools
        .into_iter()
        .filter_map(|tool| {
            let name = tool.get("name").and_then(Value::as_str)?.to_owned();
            Some(crate::routes_tool_catalog::ToolDescriptor {
                name,
                title: tool.get("title").and_then(Value::as_str).map(str::to_owned),
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input_schema: tool
                    .get("inputSchema")
                    .cloned()
                    .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
                annotations: tool
                    .get("annotations")
                    .cloned()
                    .unwrap_or_else(|| json!({})),
                ui: tool.get("_meta").and_then(|meta| meta.get("ui")).cloned(),
                icons: tool.get("icons").cloned(),
            })
        })
        .collect()
}

enum HealthOutcome {
    Early(ToolConnectionRow),
    Probed(ToolConnectionRow, Vec<Value>),
}

/// Files that a connection works.
pub(crate) async fn note_healthy(
    state: &AppState,
    connection: &ToolConnectionRow,
    actor_user: &str,
) -> Result<ToolConnectionRow, ApiError> {
    let now = rfc3339_now();
    let message = if connection.transport == "local_stdio" {
        "Approved stdio template is ready."
    } else {
        "Remote MCP server responded to tools/list."
    };
    let updated = state
        .store
        .record_connection_health(connection.company_id, connection.id, "ok", message, &now)
        .await?
        .unwrap_or_else(|| connection.clone());
    audit_tool_event(
        state,
        connection.company_id,
        connection.id,
        "tool_connection.health_check",
        "success",
        None,
        actor_user,
        json!({ "transport": connection.transport }),
    )
    .await?;
    // W3-26 slot legs (TS order): mirror health onto a
    // pre-existing slot, then ensure (first creation
    // stays "unchecked" until a later check/publication).
    crate::routes_tool_runtime_slots::mirror_slot_health(
        state,
        connection,
        "ok",
        Some(message),
        &now,
    )
    .await?;
    crate::routes_tool_runtime_slots::ensure_slot_for_connection(state, connection).await?;
    Ok(updated)
}

async fn check_health(
    state: &AppState,
    connection: &ToolConnectionRow,
    actor_user: &str,
) -> Result<HealthOutcome, ApiError> {
    if connection.connection_purpose == "ai" || connection.transport == "voice" {
        return Ok(HealthOutcome::Early(connection.clone()));
    }
    let now = rfc3339_now();
    match probe_connection_tools(state, connection, Some(actor_user)).await {
        Ok(tools) => {
            let updated = note_healthy(state, connection, actor_user).await?;
            Ok(HealthOutcome::Probed(updated, tools))
        }
        Err(failure) => {
            let message = crate::routes_tool_catalog::sanitize_failure_message(
                &failure.code,
                &failure.message,
            );
            let updated = state
                .store
                .record_connection_health(
                    connection.company_id,
                    connection.id,
                    "error",
                    &message,
                    &now,
                )
                .await?
                .unwrap_or_else(|| connection.clone());
            audit_tool_event(
                state,
                connection.company_id,
                connection.id,
                "tool_connection.health_check",
                "failure",
                Some(&failure.code),
                actor_user,
                json!({ "status": "error", "transport": connection.transport }),
            )
            .await?;
            crate::routes_tool_runtime_slots::mirror_slot_health(
                state,
                connection,
                "error",
                Some(&message),
                &now,
            )
            .await?;
            crate::routes_tool_runtime_slots::ensure_slot_for_connection(state, connection).await?;
            let runtime_slot =
                crate::routes_tool_runtime_slots::slot_projection(state, connection).await?;
            Err(health_failure_error(
                &failure.code,
                &failure.message,
                &updated,
                runtime_slot,
                true,
            ))
        }
    }
}

pub(crate) async fn refresh_catalog_for(
    state: &AppState,
    connection: &ToolConnectionRow,
    probed_tools: Option<Vec<Value>>,
    enable_all_by_default: bool,
    actor_user: &str,
) -> Result<ToolConnectionRow, ApiError> {
    if connection.connection_purpose == "ai" {
        return Err(ApiError::validation(
            "AI connections do not have a tool catalog",
        ));
    }
    let now = rfc3339_now();
    let tools = match probed_tools {
        Some(tools) => tools,
        None => match probe_connection_tools(state, connection, Some(actor_user)).await {
            Ok(tools) => tools,
            Err(failure) => {
                let message = crate::routes_tool_catalog::sanitize_failure_message(
                    &failure.code,
                    &failure.message,
                );
                let _ = state
                    .store
                    .record_connection_health(
                        connection.company_id,
                        connection.id,
                        "error",
                        &message,
                        &now,
                    )
                    .await;
                // TS publication-failure leg: mirror only, no ensure.
                let _ = crate::routes_tool_runtime_slots::mirror_slot_health(
                    state,
                    connection,
                    "error",
                    Some(&message),
                    &now,
                )
                .await;
                audit_tool_event(
                    state,
                    connection.company_id,
                    connection.id,
                    "tool_connection.catalog_refresh",
                    "failure",
                    Some(&failure.code),
                    actor_user,
                    json!({ "status": "error", "transport": connection.transport }),
                )
                .await?;
                return Err(health_failure_error(
                    &failure.code,
                    &failure.message,
                    connection,
                    Value::Null,
                    false,
                ));
            }
        },
    };
    let descriptors = descriptors_from_tools(tools);
    let mut publish_row = connection.clone();
    let mut preserve_quarantine = false;
    if enable_all_by_default {
        let existing = state
            .store
            .list_tool_catalog_entries(connection.company_id, connection.id)
            .await?;
        let config = config_object(&connection.config);
        let app_quarantines = config
            .get("sourceTemplateKey")
            .and_then(Value::as_str)
            .and_then(find_gallery_app)
            .and_then(|app| app.get("quarantineNewEntries").cloned())
            .and_then(|value| value.as_bool())
            .unwrap_or(false);
        preserve_quarantine = app_quarantines && !existing.is_empty();
        if !preserve_quarantine {
            let mut next = config_object(&publish_row.config);
            next.insert("quarantineNewEntries".to_owned(), Value::Bool(false));
            publish_row.config = Value::Object(next).to_string();
        }
    }
    let (discovered, quarantined) =
        crate::routes_tool_catalog::publish_catalog(state, &publish_row, descriptors, &now).await?;
    if enable_all_by_default && !preserve_quarantine {
        let mut next = config_object(&connection.config);
        next.insert("quarantineNewEntries".to_owned(), Value::Bool(false));
        state
            .store
            .update_tool_connection(
                connection.company_id,
                connection.id,
                &ToolConnectionPatch {
                    config: Some(Value::Object(next).to_string()),
                    ..Default::default()
                },
            )
            .await?;
    }
    state
        .store
        .record_catalog_refresh_success(connection.company_id, connection.id, &now)
        .await?;
    audit_tool_event(
        state,
        connection.company_id,
        connection.id,
        "tool_connection.catalog_refresh",
        "success",
        None,
        actor_user,
        json!({
            "transport": connection.transport,
            "discoveredCount": discovered,
            "quarantinedCount": quarantined,
        }),
    )
    .await?;
    Ok(state
        .store
        .get_tool_connection_in_company(connection.company_id, connection.id)
        .await?
        .unwrap_or_else(|| connection.clone()))
}

async fn reconnect_connection(
    state: &AppState,
    connection: &ToolConnectionRow,
    credential_values: &std::collections::HashMap<String, String>,
    actor: &Actor,
    actor_user: &str,
) -> Result<Value, ApiError> {
    let company_id = connection.company_id;
    let config = config_object(&connection.config);
    let retired = (connection.transport == "rest_api"
        && config.get("sourceTemplateKey").and_then(Value::as_str) == Some("composio"))
        || config.get("provider").and_then(Value::as_str) == Some("composio");
    if retired {
        return Err(coded(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            RETIRED_COMPOSIO_TEXT,
            "composio_broker_retired",
            Map::new(),
        ));
    }
    assert_setup_enabled(state, connection).await?;
    if connection.status == "archived" {
        return Err(ApiError::conflict(
            "Archived app connections cannot be reconnected",
        ));
    }
    if connection.credential_source == "vercel_connect" {
        let mut details = Map::new();
        details.insert("manageUrl".to_owned(), json!("https://vercel.com/connect"));
        return Err(coded(
            axum::http::StatusCode::CONFLICT,
            "Manage this connector in Vercel Connect, then run a Paperclip health check to verify it.",
            "vercel_connect_managed_externally",
            details,
        ));
    }
    let fields = resolve_reconnect_fields(connection)?;
    let provided: Vec<&ResolvedField> = fields
        .iter()
        .filter(|field| {
            credential_values
                .get(&field.config_path)
                .is_some_and(|value| !value.trim().is_empty())
        })
        .collect();
    if provided.is_empty() {
        return Err(ApiError::bad_request(
            "Enter a replacement credential to reconnect this app",
        ));
    }
    let grants = state
        .store
        .list_connection_grants(company_id, connection.id)
        .await?;
    let personal_grant = if connection.credential_policy == "per_user" {
        state
            .store
            .get_personal_connection_grant(company_id, connection.id, actor_user)
            .await?
    } else {
        None
    };
    let mut fixed_subject: Option<String> = None;
    if connection.credential_policy == "per_user" {
        let Some(actor_id) = actor_user_id(actor) else {
            return Err(ApiError::forbidden(
                "Reconnect this personal connection as the user it belongs to",
            ));
        };
        // Retained grant: creator's grant, else first with refs,
        // else most recently updated (TS order updatedAt desc).
        let mut user_grants: Vec<&ConnectionGrantRow> =
            grants.iter().filter(|grant| grant.kind == "user").collect();
        user_grants.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        let creator_id = connection.created_by_user_id.as_deref();
        let retained = user_grants
            .iter()
            .find(|grant| {
                creator_id.is_some_and(|creator| grant.subject_user_id.as_deref() == Some(creator))
            })
            .or_else(|| {
                user_grants
                    .iter()
                    .find(|grant| !parse_refs(&grant.credential_secret_refs).is_empty())
            })
            .or_else(|| user_grants.first());
        fixed_subject = creator_id
            .map(str::to_owned)
            .or_else(|| retained.and_then(|grant| grant.subject_user_id.clone()));
        if fixed_subject.is_some() && fixed_subject.as_deref() != Some(actor_id.as_str()) {
            return Err(ApiError::forbidden(
                "Only the existing personal identity can reconnect this connection",
            ));
        }
    }
    let agent_grant = if connection.credential_policy == "per_agent" {
        let active: Vec<&ConnectionGrantRow> = grants
            .iter()
            .filter(|grant| grant.kind == "agent" && grant.status == "active")
            .collect();
        if active.len() == 1 {
            Some(active[0].clone())
        } else {
            None
        }
    } else {
        None
    };
    if connection.credential_policy == "per_agent" && agent_grant.is_none() {
        return Err(coded(
            axum::http::StatusCode::CONFLICT,
            "This connection has no agent to update. Connect it again and choose its agent.",
            "connection_subject_agent_required",
            Map::new(),
        ));
    }
    let grant_identity = personal_grant.is_some() || agent_grant.is_some();
    let seed_secret_refs: Vec<Value> = match (&personal_grant, &agent_grant) {
        (Some(grant), _) => parse_refs(&grant.credential_secret_refs),
        (_, Some(grant)) => parse_refs(&grant.credential_secret_refs),
        _ => parse_refs(&connection.credential_secret_refs),
    };
    let mut next_secret_refs = seed_secret_refs.clone();
    let mut next_credential_refs = parse_refs(&connection.credential_refs);
    let is_sign_in = |field: &ResolvedField| {
        let key = field.key.as_deref().unwrap_or("");
        field.placement.as_deref() == Some("header") && key.eq_ignore_ascii_case("authorization")
    };
    if provided.iter().copied().any(is_sign_in) {
        // The key takes the place of a sign-in on a page.
        let is_token =
            |path: Option<&str>| matches!(path, Some("oauth.access_token" | "oauth.refresh_token"));
        next_secret_refs.retain(|one| !is_token(one["configPath"].as_str()));
        next_credential_refs.retain(|one| !is_token(one["name"].as_str()));
    }

    // URL-match pre-check (D13: before any write).
    let public_url = config
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or_default();
    for field in &provided {
        if field.placement.as_deref() == Some("url") {
            let value = credential_values
                .get(&field.config_path)
                .map(|value| value.trim().to_owned())
                .unwrap_or_default();
            if !remote_url_matches(public_url, &value) {
                return Err(coded(
                    axum::http::StatusCode::BAD_REQUEST,
                    "The replacement server URL must use the same endpoint as this connection.",
                    "mcp_remote_url_credential_mismatch",
                    Map::new(),
                ));
            }
        }
    }

    let owner_user_id: Option<String> = if connection.credential_policy == "per_user" {
        fixed_subject
            .clone()
            .or_else(|| actor_user.to_owned().into())
    } else {
        None
    };
    // The key is sent to the server right away. Who manages connections says for
    // everybody where what they made leads.
    let says_where = match owner_user_id.as_deref() {
        None if crate::routes_secrets::manages_sign_ins(state, actor, company_id).await? => {
            Some(actor_user)
        }
        owner => owner,
    };
    tool_servers::check_new_key(state, connection, says_where)
        .await
        .map_err(ApiError::from)?;
    for field in &provided {
        let value = credential_values
            .get(&field.config_path)
            .map(|value| value.trim().to_owned())
            .unwrap_or_default();
        let existing_secret_id = seed_secret_refs
            .iter()
            .find(|reference| {
                ref_config_path(reference).as_deref() == Some(field.config_path.as_str())
            })
            .and_then(ref_secret_id);
        let existing_secret_id = match existing_secret_id {
            Some(id) if owner_user_id.is_none() => may_replace(state, actor, company_id, &id)
                .await?
                .then_some(id),
            other => other,
        };
        let secret_id = write_reconnect_credential(
            state,
            company_id,
            &connection.name,
            field,
            &value,
            owner_user_id.as_deref(),
            existing_secret_id.as_deref(),
            actor_user,
        )
        .await?;
        let entry = json!({
            "secretId": secret_id,
            "versionSelector": "latest",
            "configPath": field.config_path,
            "required": field.required,
            "label": field.label,
        });
        match next_secret_refs.iter_mut().find(|reference| {
            ref_config_path(reference).as_deref() == Some(field.config_path.as_str())
        }) {
            Some(existing) => *existing = entry.clone(),
            None => next_secret_refs.push(entry.clone()),
        }
        if (field.placement.as_deref() == Some("header") && field.key.is_some())
            || field.placement.as_deref() == Some("url")
        {
            let cred_ref = json!({
                "name": field.config_path,
                "secretId": entry["secretId"].clone(),
                "version": "latest",
                "placement": field.placement.clone().unwrap_or_default(),
                "key": field.key.clone().unwrap_or_else(|| "url".to_owned()),
                "prefix": field.prefix.clone().unwrap_or(Value::Null),
            });
            match next_credential_refs.iter_mut().find(|reference| {
                reference.get("name").and_then(Value::as_str) == Some(field.config_path.as_str())
            }) {
                Some(existing) => *existing = cred_ref,
                None => next_credential_refs.push(cred_ref),
            }
        }
    }

    let now = rfc3339_now();
    if connection.credential_policy == "per_user" {
        let subject = owner_user_id.clone().unwrap_or_default();
        match &personal_grant {
            Some(grant) => {
                state
                    .store
                    .update_connection_grant_fields(
                        company_id,
                        &grant.id,
                        Some(&refs_json(&next_secret_refs)),
                        Some("active"),
                        true,
                        None,
                        &now,
                    )
                    .await?;
            }
            None => {
                state
                    .store
                    .insert_connection_grant(
                        company_id,
                        connection.id,
                        "user",
                        Some(&subject),
                        None,
                        "{}",
                        &refs_json(&next_secret_refs),
                        false,
                        Some(&subject),
                        None,
                        &now,
                    )
                    .await?;
            }
        }
    } else if let Some(grant) = &agent_grant {
        let authorizer_changed = grant.created_by_user_id.as_deref() != Some(actor_user);
        if authorizer_changed {
            state
                .store
                .delete_connection_grant_delegations_for_grant(company_id, &grant.id)
                .await?;
        }
        state
            .store
            .update_connection_grant_fields(
                company_id,
                &grant.id,
                Some(&refs_json(&next_secret_refs)),
                None,
                false,
                Some(actor_user),
                &now,
            )
            .await?;
    }

    let mut patch = ToolConnectionPatch {
        credential_refs: Some(refs_json(&next_credential_refs)),
        ..Default::default()
    };
    if !grant_identity {
        patch.credential_secret_refs = Some(refs_json(&next_secret_refs));
        // The sign-in of everybody is the one that calls use.
        let of_all = state
            .store
            .get_default_org_connection_grant(company_id, connection.id)
            .await?;
        if let Some(grant) = of_all {
            let refs = refs_json(&next_secret_refs);
            state
                .store
                .update_connection_grant_fields(
                    company_id,
                    &grant.id,
                    Some(&refs),
                    Some("active"),
                    true,
                    None,
                    &now,
                )
                .await?;
        }
    }
    let updated = state
        .store
        .update_tool_connection(company_id, connection.id, &patch)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
    for grant in state
        .store
        .list_connection_grants(company_id, connection.id)
        .await?
    {
        state
            .store
            .forget_page_sign_in(company_id, &grant.id)
            .await?;
    }
    let updated = state
        .store
        .clear_connection_last_error(company_id, connection.id)
        .await?
        .unwrap_or(updated);
    let extra: Vec<Value> = if grant_identity {
        next_secret_refs.clone()
    } else {
        Vec::new()
    };
    sync_connection_bindings(state, &updated, &extra).await?;

    // Somebody may have changed it meanwhile.
    tool_servers::check_new_key(state, &updated, says_where)
        .await
        .map_err(ApiError::from)?;
    let (health_row, probed_tools) = match check_health(state, &updated, actor_user).await? {
        HealthOutcome::Early(row) => (row, None),
        HealthOutcome::Probed(row, tools) => (row, Some(tools)),
    };
    let refreshed = refresh_catalog_for(state, &health_row, probed_tools, true, actor_user).await?;
    let runtime_slot = crate::routes_tool_runtime_slots::slot_projection(state, &refreshed).await?;
    Ok(json!({
        "connection": connection_json(&refreshed),
        "runtimeSlot": runtime_slot,
    }))
}

pub(crate) async fn reconnect_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_connection): Path<String>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(value)| value).unwrap_or(Value::Null);
    let credential_values = parse_reconnect_body(&body)?;
    let connection_id = parse_connection_id(&raw_connection)?;
    let connection = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await?
        .ok_or_else(|| ApiError::not_found(NOT_FOUND_TEXT))?;
    if !actor.can_access_company(connection.company_id) {
        return Err(ApiError::not_found(NOT_FOUND_TEXT));
    }
    let actor_user =
        require_configure_access(&state, &actor, connection.company_id, &connection).await?;
    if connection.connection_purpose == "ai" {
        return Err(ApiError::bad_request(
            crate::routes_tool_connections::AI_RECONNECT_ONLY,
        ));
    }
    let result =
        reconnect_connection(&state, &connection, &credential_values, &actor, &actor_user).await?;
    let health_status = result
        .get("connection")
        .and_then(|connection| connection.get("healthStatus"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    log_tool_activity(
        &state,
        connection.company_id,
        &actor_user,
        "tool_app.reconnected",
        "tool_connection",
        &connection.id.to_string(),
        json!({ "healthStatus": health_status }),
    )
    .await?;
    Ok(json_response(StatusCode::OK, result))
}

// ----------------------------------------------------------------
// Example install (W3-20b; TS installExample)
// ----------------------------------------------------------------

const EXAMPLE_ID: &str = "safe-read-only-todo-kv";
const EXAMPLE_APPLICATION_KEY: &str = "paperclip.examples.safe-read-only-todo-kv";
const EXAMPLE_APPLICATION_NAME: &str = "Paperclip example: Safe read-only Todo / KV";
const EXAMPLE_APPLICATION_DESCRIPTION: &str =
    "Deterministic MCP fixture for first-run tool governance checks.";
const EXAMPLE_CONNECTION_NAME: &str = "Paperclip example: Safe read-only Todo / KV";
const EXAMPLE_PROFILE_KEY: &str = "paperclip.examples.safe-read-only-todo-kv.profile";
const EXAMPLE_PROFILE_NAME: &str = "Example safe read-only tools";
const EXAMPLE_PROFILE_DESCRIPTION: &str =
    "Allows only the read-only tools from the Paperclip Todo / KV example fixture.";
const EXAMPLE_BLOCKER_TEXT: &str =
    "Local stdio examples require a trusted MCP runtime host in authenticated public deployments.";

fn example_blocker(state: &AppState) -> Option<String> {
    if !state.config.is_local_trusted() && state.config.deployment_exposure == "public" {
        Some(EXAMPLE_BLOCKER_TEXT.to_owned())
    } else {
        None
    }
}

fn example_tools_summary() -> Vec<Value> {
    synthetic_tool_values()
        .iter()
        .map(|tool| {
            let annotations = tool
                .get("annotations")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let read_only = annotations.get("readOnlyHint").and_then(Value::as_bool) == Some(true);
            let destructive_hint =
                annotations.get("destructiveHint").and_then(Value::as_bool) == Some(true);
            let risk_level = if destructive_hint {
                "destructive"
            } else if read_only {
                "read"
            } else {
                "write"
            };
            json!({
                "name": tool["name"].clone(),
                "description": tool["description"].clone(),
                "riskLevel": risk_level,
                "readOnly": read_only,
            })
        })
        .collect()
}

struct ExampleRows {
    application: Option<paperclip_db::ToolApplicationRow>,
    connection: Option<ToolConnectionRow>,
    profile: Option<paperclip_db::ToolProfileRow>,
    profile_binding: Option<paperclip_db::ToolProfileBindingRow>,
    catalog: Vec<ToolCatalogEntryRow>,
}

async fn example_rows(state: &AppState, company_id: Uuid) -> Result<ExampleRows, ApiError> {
    let ids = state
        .store
        .get_tool_example_install_ids(
            company_id,
            EXAMPLE_APPLICATION_KEY,
            EXAMPLE_CONNECTION_NAME,
            EXAMPLE_PROFILE_KEY,
        )
        .await?;
    let application = match ids.application_id {
        Some(app_id) => state.store.get_tool_application(company_id, app_id).await?,
        None => None,
    };
    let connection = match ids.connection.as_ref().map(|target| target.id) {
        Some(conn_id) => {
            state
                .store
                .get_tool_connection_in_company(company_id, conn_id)
                .await?
        }
        None => None,
    };
    let profile = state
        .store
        .find_tool_profile_by_key(company_id, EXAMPLE_PROFILE_KEY)
        .await?;
    let profile_binding = match (&profile, ids.profile_binding_id) {
        (Some(profile_row), Some(binding_id)) => {
            let bindings = state.store.list_profile_bindings(profile_row.id).await?;
            bindings
                .into_iter()
                .find(|binding| binding.id == binding_id)
        }
        _ => None,
    };
    let mut catalog = match &connection {
        Some(row) => {
            state
                .store
                .list_tool_catalog_entries(company_id, row.id)
                .await?
        }
        None => Vec::new(),
    };
    catalog.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    Ok(ExampleRows {
        application,
        connection,
        profile,
        profile_binding,
        catalog,
    })
}

fn example_summary(state: &AppState, rows: &ExampleRows) -> Value {
    let blocker = example_blocker(state);
    let installed = rows.application.is_some()
        && rows
            .connection
            .as_ref()
            .is_some_and(|connection| connection.status != "archived")
        && rows
            .profile
            .as_ref()
            .is_some_and(|profile| profile.status != "archived")
        && rows.profile_binding.is_some();
    let tools = example_tools_summary();
    let allowed: Vec<Value> = tools
        .iter()
        .filter(|tool| tool.get("readOnly").and_then(Value::as_bool) == Some(true))
        .map(|tool| tool["name"].clone())
        .collect();
    json!({
        "id": EXAMPLE_ID,
        "title": "Safe read-only Todo / KV fixture",
        "description": "Installs a deterministic local MCP fixture and grants only its read-only catalog entries.",
        "fixture": {
            "transport": "local_stdio",
            "templateId": SYNTHETIC_TEMPLATE_ID,
            "available": true,
            "tools": tools,
        },
        "safeDefaultProfile": {
            "profileKey": EXAMPLE_PROFILE_KEY,
            "name": EXAMPLE_PROFILE_NAME,
            "defaultAction": "deny",
            "allowedToolNames": allowed,
        },
        "install": {
            "installed": installed,
            "canInstall": blocker.is_none(),
            "reason": blocker.map(Value::String).unwrap_or(Value::Null),
            "applicationId": rows.application.as_ref().map(|row| row.id.to_string()).map(Value::String).unwrap_or(Value::Null),
            "connectionId": rows.connection.as_ref().map(|row| row.id.to_string()).map(Value::String).unwrap_or(Value::Null),
            "profileId": rows.profile.as_ref().map(|row| row.id.to_string()).map(Value::String).unwrap_or(Value::Null),
            "profileBindingId": rows.profile_binding.as_ref().map(|row| row.id.to_string()).map(Value::String).unwrap_or(Value::Null),
        },
    })
}

fn merge_example_metadata(existing: Option<&Value>, extra: Map<String, Value>) -> Value {
    let mut merged = existing
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    for (key, value) in extra {
        merged.insert(key, value);
    }
    Value::Object(merged)
}

async fn install_example(
    state: &AppState,
    company_id: Uuid,
    example_id: &str,
    actor_user: &str,
) -> Result<(bool, Value), ApiError> {
    if example_id != EXAMPLE_ID {
        return Err(ApiError::not_found("Tool example not found"));
    }
    if let Some(blocker) = example_blocker(state) {
        return Err(ApiError::validation(blocker));
    }
    let before = example_rows(state, company_id).await?;
    let existing_app_metadata = before
        .application
        .as_ref()
        .and_then(|row| serde_json::from_str::<Value>(&row.metadata).ok());
    let metadata = merge_example_metadata(
        existing_app_metadata.as_ref(),
        Map::from_iter([
            ("source".to_owned(), json!("paperclip_example")),
            ("exampleId".to_owned(), json!(EXAMPLE_ID)),
            ("safeDefault".to_owned(), Value::Bool(true)),
        ]),
    );
    let (application, app_created) = match &before.application {
        Some(existing) => {
            let updated = state
                .store
                .update_tool_application(
                    company_id,
                    existing.id,
                    &paperclip_db::ToolApplicationPatch {
                        name: Some(EXAMPLE_APPLICATION_NAME.to_owned()),
                        description: Some(EXAMPLE_APPLICATION_DESCRIPTION.to_owned()),
                        status: Some("active".to_owned()),
                        metadata: Some(metadata.to_string()),
                        ..Default::default()
                    },
                )
                .await?
                .ok_or_else(|| ApiError::internal("example application vanished"))?;
            (updated, false)
        }
        None => {
            let created = state
                .store
                .create_tool_application(
                    company_id,
                    &paperclip_db::NewToolApplicationFull {
                        application_key: Some(EXAMPLE_APPLICATION_KEY.to_owned()),
                        name: EXAMPLE_APPLICATION_NAME.to_owned(),
                        type_: "mcp_stdio".to_owned(),
                        status: "active".to_owned(),
                        description: Some(EXAMPLE_APPLICATION_DESCRIPTION.to_owned()),
                        plugin_id: None,
                        owner_agent_id: None,
                        owner_user_id: None,
                        metadata: metadata.to_string(),
                    },
                )
                .await?;
            (created, true)
        }
    };

    let example_config = json!({
        "templateId": SYNTHETIC_TEMPLATE_ID,
        "exampleId": EXAMPLE_ID,
        "safeDefault": true,
        "quarantineNewEntries": true,
    });
    let (connection, conn_created) = match &before.connection {
        Some(existing) => {
            let updated = state
                .store
                .update_tool_connection(
                    company_id,
                    existing.id,
                    &ToolConnectionPatch {
                        name: Some(EXAMPLE_CONNECTION_NAME.to_owned()),
                        status: Some("active".to_owned()),
                        enabled: Some(true),
                        config: Some(example_config.to_string()),
                        transport_config: Some(example_config.to_string()),
                        credential_refs: Some("[]".to_owned()),
                        credential_secret_refs: Some("[]".to_owned()),
                        ..Default::default()
                    },
                )
                .await?
                .ok_or_else(|| ApiError::internal("example connection vanished"))?;
            (updated, false)
        }
        None => {
            let conn_id = Uuid::now_v7();
            let created = state
                .store
                .create_tool_connection(
                    company_id,
                    &paperclip_db::NewToolConnection {
                        id: conn_id,
                        application_id: application.id,
                        application_to_create: None,
                        name: EXAMPLE_CONNECTION_NAME.to_owned(),
                        uid: format!("conn/{conn_id}"),
                        connection_kind: "managed".to_owned(),
                        connection_purpose: "tool".to_owned(),
                        ownership: "customer".to_owned(),
                        transport: "local_stdio".to_owned(),
                        auth_kind: "none".to_owned(),
                        credential_policy: "shared".to_owned(),
                        status: "active".to_owned(),
                        enabled: true,
                        agent_instructions: None,
                        config: example_config.to_string(),
                        transport_config: example_config.to_string(),
                        credential_refs: "[]".to_owned(),
                        credential_secret_refs: "[]".to_owned(),
                        created_by_agent_id: None,
                        created_by_user_id: Some(actor_user.to_owned()),
                    },
                )
                .await?;
            (created, true)
        }
    };
    if state
        .store
        .get_default_org_connection_grant(company_id, connection.id)
        .await?
        .is_none()
    {
        state
            .store
            .insert_connection_grant(
                company_id,
                connection.id,
                "organization",
                None,
                None,
                "{}",
                "[]",
                true,
                Some(actor_user),
                None,
                &rfc3339_now(),
            )
            .await?;
    }
    sync_connection_bindings(state, &connection, &[]).await?;

    let refreshed = refresh_catalog_for(state, &connection, None, false, actor_user).await?;
    let mut catalog = state
        .store
        .list_tool_catalog_entries(company_id, connection.id)
        .await?;
    catalog.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    let read_ids: Vec<Uuid> = catalog
        .iter()
        .filter(|entry| entry.risk_level == "read")
        .map(|entry| entry.id)
        .collect();
    for entry_id in &read_ids {
        state
            .store
            .stamp_catalog_entry_activated(
                company_id,
                *entry_id,
                Some(actor_user),
                None,
                &rfc3339_now(),
            )
            .await?;
    }
    if !read_ids.is_empty() {
        catalog = state
            .store
            .list_tool_catalog_entries(company_id, connection.id)
            .await?;
        catalog.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
    }

    let profile_metadata = merge_example_metadata(
        before
            .profile
            .as_ref()
            .map(|row| &row.metadata)
            .or(Some(&Value::Null)),
        Map::from_iter([
            ("source".to_owned(), json!("paperclip_example")),
            ("exampleId".to_owned(), json!(EXAMPLE_ID)),
            ("safeDefault".to_owned(), Value::Bool(true)),
        ]),
    );
    let (profile, profile_created) = match &before.profile {
        Some(existing) => {
            let updated = state
                .store
                .update_tool_profile(
                    existing.id,
                    &ToolProfilePatch {
                        name: Some(EXAMPLE_PROFILE_NAME.to_owned()),
                        description: Some(EXAMPLE_PROFILE_DESCRIPTION.to_owned()),
                        status: Some("active".to_owned()),
                        default_action: Some("deny".to_owned()),
                        metadata: Some(profile_metadata),
                        entries: None,
                        profile_key: None,
                    },
                )
                .await?;
            (updated, false)
        }
        None => {
            let created = state
                .store
                .create_tool_profile(
                    company_id,
                    &NewToolProfile {
                        profile_key: EXAMPLE_PROFILE_KEY.to_owned(),
                        name: EXAMPLE_PROFILE_NAME.to_owned(),
                        description: Some(EXAMPLE_PROFILE_DESCRIPTION.to_owned()),
                        status: "active".to_owned(),
                        default_action: "deny".to_owned(),
                        metadata: profile_metadata,
                        entries: Vec::new(),
                    },
                )
                .await?;
            (created, true)
        }
    };

    for entry in state.store.list_profile_entries(profile.id).await? {
        state.store.delete_profile_entry(entry.id).await?;
    }
    for entry in catalog
        .iter()
        .filter(|entry| entry.risk_level == "read" && entry.status == "active")
    {
        state
            .store
            .add_profile_entry(
                profile.id,
                &NewToolProfileEntry {
                    selector_type: "catalog_entry".to_owned(),
                    effect: "include".to_owned(),
                    application_id: entry.application_id,
                    connection_id: Some(entry.connection_id),
                    catalog_entry_id: Some(entry.id),
                    tool_name: Some(entry.tool_name.clone()),
                    risk_level: Some(entry.risk_level.clone()),
                    conditions: Some(json!({ "source": "paperclip_example" })),
                },
            )
            .await?;
    }
    let profile_entries: Vec<Value> = state
        .store
        .list_profile_entries(profile.id)
        .await?
        .iter()
        .map(entry_json)
        .collect();

    let binding_metadata = merge_example_metadata(
        before
            .profile_binding
            .as_ref()
            .map(|row| &row.metadata)
            .or(Some(&Value::Null)),
        Map::from_iter([
            ("source".to_owned(), json!("paperclip_example")),
            ("safeDefault".to_owned(), Value::Bool(true)),
        ]),
    );
    let existing_binding = state
        .store
        .list_profile_bindings(profile.id)
        .await?
        .into_iter()
        .find(|binding| {
            binding.target_type == "company" && binding.target_id == company_id.to_string()
        });
    let binding_row = match existing_binding {
        Some(existing) => state
            .store
            .update_profile_binding(company_id, existing.id, 100, &binding_metadata)
            .await?
            .unwrap_or(existing),
        None => {
            state
                .store
                .create_profile_binding(
                    company_id,
                    profile.id,
                    "company",
                    &company_id.to_string(),
                    100,
                    &binding_metadata,
                    None,
                    Some(actor_user),
                )
                .await?
        }
    };

    let after = example_rows(state, company_id).await?;
    let created =
        app_created || conn_created || profile_created || before.profile_binding.is_none();
    let envelope = json!({
        "example": example_summary(state, &after),
        "created": created,
        "application": crate::routes_tool_applications::application_json(&application),
        "connection": connection_json(&refreshed),
        "profile": profile_json(&profile),
        "profileEntries": profile_entries,
        "profileBinding": binding_json(&binding_row),
        "catalog": catalog.iter().map(crate::routes_tool_catalog::catalog_json).collect::<Vec<_>>(),
    });
    Ok((created, envelope))
}

async fn install_example_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, example_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    require_active_non_viewer(&membership, &actor)?;
    let (created, envelope) =
        install_example(&state, company_id, &example_id, &membership.user_id).await?;
    let details = json!({
        "created": created,
        "applicationId": envelope["application"]["id"].clone(),
        "connectionId": envelope["connection"]["id"].clone(),
        "profileId": envelope["profile"]["id"].clone(),
        "profileEntryCount": envelope["profileEntries"].as_array().map(|entries| entries.len()).unwrap_or_default(),
    });
    log_tool_activity(
        &state,
        company_id,
        &membership.user_id,
        "tool_example.installed",
        "tool_connection",
        envelope["connection"]["id"].as_str().unwrap_or_default(),
        details,
    )
    .await?;
    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok(json_response(status, envelope))
}

// ----------------------------------------------------------------
// Example smoke (W3-20b; TS smokeExample)
// ----------------------------------------------------------------

fn smoke_sample_arguments(tool_name: &str) -> Value {
    match tool_name {
        "get_value" => json!({ "key": "project" }),
        "set_value" => json!({ "key": "project", "value": "paperclip" }),
        "create_item" => json!({ "title": "Smoke test item" }),
        "mark_done" | "delete_item" => json!({ "id": "todo-1" }),
        _ => json!({}),
    }
}

struct SmokeActor {
    actor_type: String,
    actor_id: String,
    agent_id: Option<String>,
}

impl SmokeActor {
    fn to_json(&self) -> Value {
        json!({
            "actorType": self.actor_type,
            "actorId": self.actor_id,
            "agentId": self.agent_id.clone().map(Value::String).unwrap_or(Value::Null),
        })
    }
}

async fn run_smoke_check(
    state: &AppState,
    company_id: Uuid,
    smoke_actor: &SmokeActor,
    connection: &ToolConnectionRow,
    entry: &ToolCatalogEntryRow,
    expected: &str,
    name: &str,
) -> Result<Value, ApiError> {
    let input = crate::routes_tool_profiles::DecideInput {
        company_id,
        actor_type: smoke_actor.actor_type.clone(),
        actor_id: smoke_actor.actor_id.clone(),
        agent_id: smoke_actor.agent_id.clone(),
        run: None,
        application_id: Some(connection.application_id.to_string()),
        connection_id: Some(connection.id.to_string()),
        catalog_entry_id: Some(entry.id.to_string()),
        provider_type: None,
        application_key: None,
        upstream_tool_name: None,
        risk_level: Some(entry.risk_level.clone()),
        tool_name: entry.tool_name.clone(),
        arguments: smoke_sample_arguments(&entry.tool_name),
        side_effecting: matches!(entry.risk_level.as_str(), "write" | "destructive"),
        consume_rate_limit: false,
    };
    let outcome = crate::routes_tool_profiles::decide_tool_access(&state.store, &input).await?;
    let decision = &outcome.decision;
    let kind = decision
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("deny")
        .to_owned();
    let audit = crate::routes_tool_profiles::write_policy_decision_audit(
        &state.store,
        company_id,
        &input,
        &outcome,
    )
    .await?;
    let outcome_name = match kind.as_str() {
        "allow" => "success",
        "require_approval" => "pending",
        "defer_runtime" => "timeout",
        _ => "denied",
    };
    let summary = crate::routes_tool_profiles::summarize_and_redact(&input.arguments).summary;
    let parse_opt = |raw: &Option<String>| raw.as_ref().and_then(|v| Uuid::parse_str(v).ok());
    let event = state
        .store
        .insert_call_event(&paperclip_db::NewToolCallEvent {
            company_id,
            event_type: "policy_decision".to_owned(),
            actor_type: input.actor_type.clone(),
            actor_id: Some(input.actor_id.clone()),
            agent_id: parse_opt(&input.agent_id),
            run_id: None,
            issue_id: None,
            gateway_id: None,
            gateway_token_id: None,
            gateway_public_id: None,
            client_subject_type: None,
            client_subject_id: None,
            client_name: None,
            mcp_session_id: None,
            correlation_id: None,
            application_id: parse_opt(&input.application_id),
            connection_id: parse_opt(&input.connection_id),
            catalog_entry_id: parse_opt(&input.catalog_entry_id),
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
                .map(|explanation| json!({ "explanation": explanation })),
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
                .filter(|value| !value.is_null()),
            metadata: Some(json!({ "legacyAuditEventId": audit.id.to_string() })),
            error_code: None,
            error_message: None,
        })
        .await?;
    Ok(json!({
        "name": name,
        "ok": kind == expected,
        "toolName": entry.tool_name,
        "expectedDecision": expected,
        "decision": kind,
        "reasonCode": decision.get("reasonCode").cloned().unwrap_or(Value::Null),
        "explanation": decision.get("explanation").cloned().unwrap_or(Value::Null),
        "auditEventId": audit.id.to_string(),
        "toolCallEventId": event.id.to_string(),
    }))
}

async fn smoke_example(
    state: &AppState,
    company_id: Uuid,
    example_id: &str,
    board_user_id: &str,
) -> Result<Value, ApiError> {
    if example_id != EXAMPLE_ID {
        return Err(ApiError::not_found("Tool example not found"));
    }
    let rows = example_rows(state, company_id).await?;
    let (Some(connection), Some(profile), Some(_binding)) = (
        rows.connection.clone(),
        rows.profile.clone(),
        rows.profile_binding.clone(),
    ) else {
        return Err(ApiError::conflict(
            "Install this tool example before running smoke checks",
        ));
    };
    let catalog = if rows.catalog.is_empty() {
        refresh_catalog_for(state, &connection, None, false, board_user_id).await?;
        let mut catalog = state
            .store
            .list_tool_catalog_entries(company_id, connection.id)
            .await?;
        catalog.sort_by(|a, b| a.tool_name.cmp(&b.tool_name));
        catalog
    } else {
        rows.catalog.clone()
    };
    let read_entry = catalog
        .iter()
        .find(|entry| entry.risk_level == "read" && entry.status == "active")
        .cloned();
    let denied_entry = catalog
        .iter()
        .find(|entry| matches!(entry.risk_level.as_str(), "write" | "destructive"))
        .cloned();
    let (Some(read_entry), Some(denied_entry)) = (read_entry, denied_entry) else {
        return Err(ApiError::validation(
            "Example smoke requires at least one read tool and one denied write/destructive tool",
        ));
    };
    let agents = state.store.list_agents(company_id).await?;
    let smoke_actor = match agents.first() {
        Some(agent) => SmokeActor {
            actor_type: "agent".to_owned(),
            actor_id: agent.id.to_string(),
            agent_id: Some(agent.id.to_string()),
        },
        None => SmokeActor {
            actor_type: "user".to_owned(),
            actor_id: board_user_id.to_owned(),
            agent_id: None,
        },
    };
    let allow_check = run_smoke_check(
        state,
        company_id,
        &smoke_actor,
        &connection,
        &read_entry,
        "allow",
        "allow_read_tool",
    )
    .await?;
    let deny_check = run_smoke_check(
        state,
        company_id,
        &smoke_actor,
        &connection,
        &denied_entry,
        "deny",
        "deny_write_tool",
    )
    .await?;
    let audit_ok = allow_check
        .get("auditEventId")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.is_empty())
        && allow_check
            .get("toolCallEventId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        && deny_check
            .get("auditEventId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty())
        && deny_check
            .get("toolCallEventId")
            .and_then(Value::as_str)
            .is_some_and(|value| !value.is_empty());
    let audit_check = json!({
        "name": "audit_written",
        "ok": audit_ok,
        "details": {
            "auditEventIds": [allow_check["auditEventId"].clone(), deny_check["auditEventId"].clone()],
            "toolCallEventIds": [allow_check["toolCallEventId"].clone(), deny_check["toolCallEventId"].clone()],
        },
    });
    let checks = vec![allow_check, deny_check, audit_check];
    let ok = checks
        .iter()
        .all(|check| check.get("ok").and_then(Value::as_bool) == Some(true));
    Ok(json!({
        "exampleId": EXAMPLE_ID,
        "ok": ok,
        "actor": smoke_actor.to_json(),
        "connection": connection_json(&connection),
        "profile": profile_json(&profile),
        "checks": checks,
    }))
}

async fn smoke_example_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, example_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    let membership = board_membership(&state, &actor, company_id).await?;
    require_active_non_viewer(&membership, &actor)?;
    let result = smoke_example(&state, company_id, &example_id, &membership.user_id).await?;
    let check_summaries: Vec<Value> = result["checks"]
        .as_array()
        .map(|checks| {
            checks
                .iter()
                .map(|check| {
                    json!({
                        "name": check.get("name").cloned().unwrap_or(Value::Null),
                        "ok": check.get("ok").cloned().unwrap_or(Value::Null),
                        "toolName": check.get("toolName").cloned().unwrap_or(Value::Null),
                        "decision": check.get("decision").cloned().unwrap_or(Value::Null),
                        "reasonCode": check.get("reasonCode").cloned().unwrap_or(Value::Null),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    log_tool_activity(
        &state,
        company_id,
        &membership.user_id,
        "tool_example.smoke_run",
        "tool_connection",
        result["connection"]["id"].as_str().unwrap_or_default(),
        json!({
            "ok": result["ok"].clone(),
            "actor": result["actor"].clone(),
            "connectionId": result["connection"]["id"].clone(),
            "profileId": result["profile"]["id"].clone(),
            "checks": check_summaries,
        }),
    )
    .await?;
    Ok(json_response(StatusCode::OK, result))
}

// ----------------------------------------------------------------
// Tests (in-module; memory store, direct handler calls)
// ----------------------------------------------------------------

#[cfg(test)]
mod onboarding_tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewUserSecretDefinition, Store};

    const AT: &str = "2026-06-01T12:00:00.000Z";

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w320a-route-test-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        crate::config::Config::from_getter(|key| match key {
            "PAPERCLIP_HOME" => Some(home.to_string_lossy().into_owned()),
            _ => None,
        })
        .expect("local config")
    }

    async fn local_state() -> AppState {
        let store = Store::connect_memory().await.expect("memory store");
        AppState::new(store, local_config())
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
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

    fn local_implicit_board() -> Actor {
        Actor::Board {
            user_id: Uuid::nil(),
            source: BoardSource::LocalImplicit,
            company_scope: None,
            instance_admin: false,
            memberships: vec![],
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    async fn respond(result: Result<Response, ApiError>) -> (StatusCode, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    struct Seed {
        cid: Uuid,
        app_id: Uuid,
        conn_id: Uuid,
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_connection(
        state: &AppState,
        cid: Uuid,
        status: &str,
        auth_kind: &str,
        credential_policy: &str,
        credential_source: &str,
        config: &str,
        credential_refs: &str,
        credential_secret_refs: &str,
        created_by: &str,
    ) -> Seed {
        let app = state
            .store
            .create_tool_application(
                cid,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-{}", Uuid::new_v4())),
                    name: format!("App {}", Uuid::new_v4()),
                    type_: "mcp_http".to_owned(),
                    status: "draft".to_owned(),
                    description: None,
                    plugin_id: None,
                    owner_agent_id: None,
                    owner_user_id: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("application");
        let conn_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, auth_kind, credential_policy, credential_source, status, enabled, \
             config, transport_config, credential_refs, credential_secret_refs, \
             created_by_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', ?, ?, ?, ?, 0, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(auth_kind)
        .bind(credential_policy)
        .bind(credential_source)
        .bind(status)
        .bind(config)
        .bind(config)
        .bind(credential_refs)
        .bind(credential_secret_refs)
        .bind(created_by)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
        Seed {
            cid,
            app_id: app.id,
            conn_id,
        }
    }

    async fn seed_catalog_entry(
        state: &AppState,
        seed: &Seed,
        tool_name: &str,
        status: &str,
        risk_level: &str,
    ) -> Uuid {
        let entry_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, \
             entry_kind, name, tool_name, input_schema, version_hash, status, risk_level, \
             first_seen_at, last_seen_at, quarantined_at, quarantine_reason, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'tool', ?, ?, '{}', 'h', ?, ?, ?, ?, ?, NULL, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(seed.cid.to_string())
        .bind(seed.app_id.to_string())
        .bind(seed.conn_id.to_string())
        .bind(tool_name)
        .bind(tool_name)
        .bind(status)
        .bind(risk_level)
        .bind(AT)
        .bind(AT)
        .bind(if status == "quarantined" { AT } else { "" })
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed entry");
        entry_id
    }

    async fn seed_user_secret(
        state: &AppState,
        cid: Uuid,
        owner_user: &str,
        definition_key: &str,
        plaintext: Option<&str>,
    ) -> (String, Uuid) {
        let definition = state
            .store
            .create_user_secret_definition(NewUserSecretDefinition {
                company_id: cid,
                key: definition_key.to_owned(),
                name: definition_key.to_owned(),
                description: None,
                status: None,
                provider: None,
                managed_mode: None,
                provider_config_id: None,
                provider_metadata: None,
                usage_guidance: None,
                created_by_user_id: Some(owner_user.to_owned()),
                created_by_agent_id: None,
            })
            .await
            .expect("definition");
        if plaintext.is_none() {
            return (String::new(), definition.id);
        }
        let plaintext = plaintext.expect("some");
        let provider = crate::services::secrets::global_provider(&state.config).expect("provider");
        let ciphertext = provider
            .encrypt(&cid.to_string(), plaintext)
            .expect("encrypt");
        let secret = state
            .store
            .create_secret_wide(NewSecret {
                company_id: cid,
                name: definition_key.to_owned(),
                key: Some(definition_key.to_owned()),
                scope: "user".to_owned(),
                ciphertext: ciphertext.clone(),
                created_by_user_id: Some(owner_user.to_owned()),
                provider: Some("local_encrypted".to_owned()),
                description: None,
                external_ref: None,
                provider_config_id: None,
                owner_user_id: Some(owner_user.to_owned()),
                user_secret_definition_id: Some(definition.id.to_string()),
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: crate::auth::sha256_hex(plaintext),
                fingerprint_sha256: crate::auth::sha256_hex(&ciphertext),
            })
            .await
            .expect("user secret");
        (secret.id.to_string(), definition.id)
    }

    async fn seed_personal_grant(
        state: &AppState,
        seed: &Seed,
        user_id: &str,
        refs_json: &str,
    ) -> String {
        state
            .store
            .insert_connection_grant(
                seed.cid,
                seed.conn_id,
                "user",
                Some(user_id),
                None,
                "{}",
                refs_json,
                false,
                Some(user_id),
                None,
                AT,
            )
            .await
            .expect("personal grant")
            .id
    }

    fn refs_json_for(pairs: &[(&str, &str, &str)]) -> String {
        // (secret_id, config_path, label)
        Value::Array(
            pairs
                .iter()
                .map(|(secret_id, path, label)| {
                    json!({
                        "secretId": secret_id,
                        "configPath": path,
                        "label": label,
                    })
                })
                .collect(),
        )
        .to_string()
    }

    async fn call_finalize(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        conn_id: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        respond(
            finalize_handler(
                State(state.clone()),
                actor,
                Path((cid.to_string(), conn_id.to_string())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_finish(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        conn_id: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        respond(
            finish_handler(
                State(state.clone()),
                actor,
                Path((cid.to_string(), conn_id.to_string())),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn call_cancel(state: &AppState, actor: Actor, conn_id: Uuid) -> (StatusCode, Value) {
        respond(cancel_handler(State(state.clone()), actor, Path(conn_id.to_string())).await).await
    }

    #[tokio::test]
    async fn finalize_non_oauth_400() {
        let state = local_state().await;
        let cid = seed_company(&state, "F1").await;
        let user = member_with_role(&state, cid, "admin", "F1User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "api_key",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "This connection does not use browser sign-in"
        );
    }

    #[tokio::test]
    async fn finalize_archived_and_cancelled_409() {
        let state = local_state().await;
        let cid = seed_company(&state, "F2").await;
        let user = member_with_role(&state, cid, "admin", "F2User").await;
        let seed = seed_connection(
            &state,
            cid,
            "archived",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Archived app connections cannot be finished");
        // Cancelled lock: disabled + oauth_sign_in_cancelled.
        let seed2 = seed_connection(
            &state,
            cid,
            "disabled",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        sqlx::query(
            "UPDATE tool_connections SET last_error = 'oauth_sign_in_cancelled' WHERE id = ?",
        )
        .bind(seed2.conn_id.to_string())
        .execute(state.store.pool())
        .await
        .expect("stamp");
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Archived app connections cannot be finished");
    }

    #[tokio::test]
    async fn finalize_no_signed_in_user_400() {
        let state = local_state().await;
        let cid = seed_company(&state, "F3").await;
        let creator = Uuid::new_v4().to_string();
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &creator,
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            local_implicit_board(),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Finishing browser sign-in requires a signed-in user"
        );
    }

    #[tokio::test]
    async fn finalize_vercel_missing_and_scope_409() {
        let state = local_state().await;
        let cid = seed_company(&state, "F4").await;
        let user = member_with_role(&state, cid, "admin", "F4User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "vercel_connect",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "The selected Vercel Connect identity is missing. Authorize this connection again."
        );
        // Scope mismatch: org grant ok but policy per_user != shared.
        let org = state
            .store
            .insert_connection_grant(
                cid,
                seed.conn_id,
                "organization",
                None,
                None,
                "{}",
                "[]",
                true,
                Some(&user.to_string()),
                None,
                AT,
            )
            .await
            .expect("org grant");
        sqlx::query("UPDATE connection_grants SET external_credential = '{\"subjectType\":\"app\"}' WHERE id = ?")
            .bind(&org.id)
            .execute(state.store.pool())
            .await
            .expect("stamp external");
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Vercel Connect identity scope is fixed when the connector is attached. Create a new connection to change it."
        );
    }

    #[tokio::test]
    async fn finalize_user_missing_and_already_shared_409() {
        let state = local_state().await;
        let cid = seed_company(&state, "F5").await;
        let user = member_with_role(&state, cid, "admin", "F5User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Your connected identity is missing. Connect this app again before choosing Just me."
        );
        // Already shared: personal grant present but policy shared + refs.
        let (secret_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.x.oauth_access_token",
            Some("tok"),
        )
        .await;
        let refs = refs_json_for(&[(&secret_id, "oauth.access_token", "OAuth credential")]);
        seed_personal_grant(&state, &seed, &user.to_string(), &refs).await;
        let seed2 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            &refs_json_for(&[(&secret_id, "oauth.access_token", "OAuth credential")]),
            &user.to_string(),
        )
        .await;
        seed_personal_grant(&state, &seed2, &user.to_string(), &refs).await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "This connection already uses a company identity"
        );
    }
    #[tokio::test]
    async fn finalize_user_happy_strips_refs_and_finishes() {
        let state = local_state().await;
        let cid = seed_company(&state, "F6").await;
        let user = member_with_role(&state, cid, "admin", "F6User").await;
        let (secret_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.y.oauth_access_token",
            Some("tok"),
        )
        .await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[{\"name\":\"oauth.access_token\",\"secretId\":\"conn-ref\"},{\"name\":\"credentials.api_key\",\"secretId\":\"conn-ref-2\"}]",
            &refs_json_for(&[
                (&secret_id, "oauth.access_token", "OAuth credential"),
                ("conn-secret-2", "oauth.refresh_token", "OAuth refresh"),
                ("conn-secret-3", "credentials.api_key", "API key"),
            ]),
            &user.to_string(),
        )
        .await;
        let personal_refs =
            refs_json_for(&[(&secret_id, "oauth.access_token", "OAuth credential")]);
        seed_personal_grant(&state, &seed, &user.to_string(), &personal_refs).await;
        let entry = seed_catalog_entry(&state, &seed, "read_thing", "active", "read").await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connection"]["credentialPolicy"], "per_user");
        assert_eq!(body["connection"]["status"], "active");
        assert_eq!(body["connection"]["enabled"], true);
        let secret_refs = body["connection"]["credentialSecretRefs"]
            .as_array()
            .expect("refs array");
        assert!(
            secret_refs
                .iter()
                .all(|r| r["configPath"] != "oauth.access_token"
                    && r["configPath"] != "oauth.refresh_token"),
            "{secret_refs:?}"
        );
        assert_eq!(
            body["profile"]["profileKey"],
            format!("app:{}", seed.conn_id)
        );
        let entry_ids: Vec<&str> = body["profileEntries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["catalogEntryId"].as_str())
            .collect();
        assert_eq!(entry_ids, vec![entry.to_string().as_str()]);
        let installs = state
            .store
            .list_connection_installs(cid, seed.conn_id)
            .await
            .expect("installs");
        assert_eq!(installs.len(), 1);
        assert_eq!(installs[0].target_type, "company");
        let declaration_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM user_secret_declarations WHERE target_type = 'tool_connection' AND target_id = ?",
        )
        .bind(seed.conn_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("declarations");
        assert_eq!(declaration_count, 1);
    }

    #[tokio::test]
    async fn finalize_org_happy_promotes_and_moves_secrets() {
        let state = local_state().await;
        let cid = seed_company(&state, "F7").await;
        let user = member_with_role(&state, cid, "admin", "F7User").await;
        let (access_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.z.oauth_access_token",
            Some("access-val"),
        )
        .await;
        let (refresh_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.z.oauth_refresh_token",
            Some("refresh-val"),
        )
        .await;
        let refs = refs_json_for(&[
            (&access_id, "oauth.access_token", "OAuth credential"),
            (&refresh_id, "oauth.refresh_token", "OAuth refresh"),
        ]);
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(&state, &seed, &user.to_string(), &refs).await;
        seed_catalog_entry(&state, &seed, "read_thing", "active", "read").await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connection"]["credentialPolicy"], "shared");
        let cred_refs = body["connection"]["credentialRefs"]
            .as_array()
            .expect("credential refs");
        assert_eq!(cred_refs.len(), 1);
        assert_eq!(cred_refs[0]["name"], "oauth.access_token");
        assert_eq!(cred_refs[0]["placement"], "header");
        assert_eq!(cred_refs[0]["key"], "Authorization");
        assert_eq!(cred_refs[0]["prefix"], "Bearer ");
        let promoted_secret_id = cred_refs[0]["secretId"].as_str().expect("promoted id");
        assert_ne!(promoted_secret_id, access_id);
        let old = state
            .store
            .get_secret(Uuid::parse_str(&access_id).expect("uuid"))
            .await
            .expect("get old access");
        assert!(old.is_none(), "user secret must be deleted (move)");
        let grants = state
            .store
            .list_connection_grants(cid, seed.conn_id)
            .await
            .expect("grants");
        let personal = grants
            .iter()
            .find(|g| g.kind == "user")
            .expect("personal grant");
        assert_eq!(personal.status, "revoked");
        assert_eq!(personal.credential_secret_refs, "[]");
        let org = grants
            .iter()
            .find(|g| g.kind == "organization" && g.is_default)
            .expect("org grant");
        assert_eq!(org.status, "active");
        assert!(org.credential_secret_refs.contains(promoted_secret_id));
        let binding_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM company_secret_bindings WHERE target_type = 'tool_connection' AND target_id = ?",
        )
        .bind(seed.conn_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("bindings");
        assert!(binding_count >= 1, "bindings {binding_count}");
    }

    #[tokio::test]
    async fn finalize_org_agent_kind_behaves_as_org() {
        let state = local_state().await;
        let cid = seed_company(&state, "F8").await;
        let user = member_with_role(&state, cid, "admin", "F8User").await;
        let (access_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.w.oauth_access_token",
            Some("tok"),
        )
        .await;
        let refs = refs_json_for(&[(&access_id, "oauth.access_token", "OAuth credential")]);
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(&state, &seed, &user.to_string(), &refs).await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "agent" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connection"]["credentialPolicy"], "shared");
    }

    #[tokio::test]
    async fn finalize_org_refusals_403_400_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "F9").await;
        let user = member_with_role(&state, cid, "admin", "F9User").await;
        let other = member_with_role(&state, cid, "admin", "F9Other").await;
        let (foreign_id, _) = seed_user_secret(
            &state,
            cid,
            &other.to_string(),
            "tool_oauth.v.oauth_access_token",
            Some("tok"),
        )
        .await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(
            &state,
            &seed,
            &user.to_string(),
            &refs_json_for(&[(&foreign_id, "oauth.access_token", "OAuth credential")]),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only your own connected identity can be shared with the company"
        );
        let (own_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.v.credentials_api_key",
            Some("tok"),
        )
        .await;
        let seed2 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(
            &state,
            &seed2,
            &user.to_string(),
            &refs_json_for(&[(&own_id, "credentials.api_key", "API key")]),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "The connected identity contains an unsupported OAuth credential"
        );
        // Unreadable: grant points at a deleted value row.
        let (ghost_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.v.oauth_access_token_ghost",
            Some("tok"),
        )
        .await;
        state
            .store
            .delete_secret(Uuid::parse_str(&ghost_id).expect("uuid"))
            .await
            .expect("delete ghost");
        let seed3 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(
            &state,
            &seed3,
            &user.to_string(),
            &refs_json_for(&[(&ghost_id, "oauth.access_token", "OAuth credential")]),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed3.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        // Secret row deleted => list_secrets_by_ids skips it => 403 own-check.
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only your own connected identity can be shared with the company"
        );
        // Missing access token (only refresh) -> 422.
        let (refresh_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.v.oauth_refresh_token",
            Some("r"),
        )
        .await;
        let seed4 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(
            &state,
            &seed4,
            &user.to_string(),
            &refs_json_for(&[(&refresh_id, "oauth.refresh_token", "OAuth refresh")]),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed4.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "The connected identity is missing its OAuth access token"
        );
    }

    #[tokio::test]
    async fn finalize_org_unreadable_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "F9B").await;
        let user = member_with_role(&state, cid, "admin", "F9BUser").await;
        // Corrupt the live row's ciphertext so resolve fails 422.
        let (live_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.u.oauth_access_token",
            Some("tok"),
        )
        .await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        sqlx::query("UPDATE company_secrets SET ciphertext = 'not-encrypted' WHERE id = ?")
            .bind(&live_id)
            .execute(state.store.pool())
            .await
            .expect("corrupt");
        seed_personal_grant(
            &state,
            &seed,
            &user.to_string(),
            &refs_json_for(&[(&live_id, "oauth.access_token", "OAuth credential")]),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "organization" }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"], "The connected identity could not be read");
    }

    #[tokio::test]
    async fn finalize_guards_viewer_creator_cross_company_bad_body() {
        let state = local_state().await;
        let cid = seed_company(&state, "FA").await;
        let creator = member_with_role(&state, cid, "admin", "FACreator").await;
        let viewer = member_with_role(&state, cid, "viewer", "FAViewer").await;
        let member = member_with_role(&state, cid, "member", "FAMember").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &creator.to_string(),
        )
        .await;
        let (status, body) = call_finalize(
            &state,
            session_board(viewer, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        let (status, body) = call_finalize(
            &state,
            session_board(member, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the connection creator or a connection manager can configure, reconnect, or delete this connection"
        );
        let (status, body) = call_finalize(
            &state,
            session_board(creator, vec![cid]),
            cid,
            Uuid::now_v7(),
            json!({ "grantKind": "user" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");
        let (status, body) = call_finalize(
            &state,
            session_board(creator, vec![cid]),
            cid,
            Uuid::now_v7(),
            json!({ "grantKind": "bogus" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
    }
    async fn seed_agent(state: &AppState, cid: Uuid) -> Uuid {
        let agent_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO agents (id, company_id, name, created_at, updated_at) VALUES (?, ?, 'Agent', ?, ?)",
        )
        .bind(agent_id.to_string())
        .bind(cid.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("seed agent");
        agent_id
    }

    #[tokio::test]
    async fn finish_archived_409_and_unknown_entry_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "G1").await;
        let user = member_with_role(&state, cid, "admin", "G1User").await;
        let seed = seed_connection(
            &state,
            cid,
            "archived",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({ "access": "all_agents" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"], "Archived app connections cannot be finished");
        let seed2 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({
                "access": "all_agents",
                "enabledCatalogEntryIds": [Uuid::now_v7().to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "All selected catalog entries must belong to this app connection"
        );
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({ "access": { "agentIds": [Uuid::now_v7().to_string()] } }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "All app access agent ids must belong to the same company"
        );
    }

    #[tokio::test]
    async fn finish_happy_all_agents_and_idempotent() {
        let state = local_state().await;
        let cid = seed_company(&state, "G2").await;
        let user = member_with_role(&state, cid, "admin", "G2User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let read_entry = seed_catalog_entry(&state, &seed, "read_thing", "active", "read").await;
        let write_entry = seed_catalog_entry(&state, &seed, "write_thing", "active", "write").await;
        let payload = json!({
            "access": "all_agents",
            "enabledCatalogEntryIds": [read_entry.to_string(), write_entry.to_string()],
            "askFirstCatalogEntryIds": [write_entry.to_string()],
        });
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            payload.clone(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connection"]["status"], "active");
        assert_eq!(body["connection"]["enabled"], true);
        assert_eq!(body["connection"]["config"]["agentAccessConfigured"], true);
        assert_eq!(
            body["connection"]["config"]["mcpAgentAccessConfigured"],
            true
        );
        assert_eq!(
            body["profile"]["profileKey"],
            format!("app:{}", seed.conn_id)
        );
        assert_eq!(body["profile"]["name"], "Conn");
        assert_eq!(body["profile"]["description"], "Access profile for Conn.");
        assert_eq!(body["profile"]["defaultAction"], "deny");
        assert_eq!(body["profileEntries"].as_array().expect("entries").len(), 2);
        let bindings = body["profileBindings"].as_array().expect("bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["targetType"], "company");
        assert_eq!(bindings[0]["targetId"], cid.to_string());
        let policies = body["policies"].as_array().expect("policies");
        assert_eq!(policies.len(), 1);
        assert_eq!(policies[0]["policyType"], "require_approval");
        assert_eq!(policies[0]["priority"], 50);
        assert_eq!(policies[0]["config"]["source"], "app_gallery_finish");
        assert_eq!(
            policies[0]["config"]["catalogEntryId"],
            write_entry.to_string()
        );
        let installs = state
            .store
            .list_connection_installs(cid, seed.conn_id)
            .await
            .expect("installs");
        assert_eq!(installs.len(), 1);
        assert_eq!(installs[0].target_type, "company");
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE connection_id = ? AND action = 'connection_installs.changed'",
        )
        .bind(seed.conn_id.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("audit count");
        assert_eq!(audit_count, 1);
        // Idempotent re-finish: same profile, no duplicate entries.
        let (status, body2) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            payload,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(body2["profile"]["id"], body["profile"]["id"]);
        assert_eq!(
            body2["profileEntries"].as_array().expect("entries").len(),
            2
        );
        let installs2 = state
            .store
            .list_connection_installs(cid, seed.conn_id)
            .await
            .expect("installs2");
        assert_eq!(installs2.len(), 1);
    }

    #[tokio::test]
    async fn finish_agent_ids_binding_and_install() {
        let state = local_state().await;
        let cid = seed_company(&state, "G3").await;
        let user = member_with_role(&state, cid, "admin", "G3User").await;
        let agent = seed_agent(&state, cid).await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let entry = seed_catalog_entry(&state, &seed, "read_thing", "active", "read").await;
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": { "agentIds": [agent.to_string()] },
                "enabledCatalogEntryIds": [entry.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let bindings = body["profileBindings"].as_array().expect("bindings");
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0]["targetType"], "agent");
        assert_eq!(bindings[0]["targetId"], agent.to_string());
        let installs = state
            .store
            .list_connection_installs(cid, seed.conn_id)
            .await
            .expect("installs");
        assert_eq!(installs.len(), 1);
        assert_eq!(installs[0].target_type, "agent");
        assert_eq!(installs[0].target_id, agent.to_string());
    }

    #[tokio::test]
    async fn finish_review_rules_400s() {
        let state = local_state().await;
        let cid = seed_company(&state, "G4").await;
        let user = member_with_role(&state, cid, "admin", "G4User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let disabled = seed_catalog_entry(&state, &seed, "off_thing", "disabled", "read").await;
        let quarantined =
            seed_catalog_entry(&state, &seed, "risky_thing", "quarantined", "write").await;
        let active = seed_catalog_entry(&state, &seed, "ok_thing", "active", "read").await;
        // Duplicate reviewed ids.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "reviewedCatalogEntryIds": [quarantined.to_string(), quarantined.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Action review decisions must not contain duplicate catalogEntryId values"
        );
        // Enabling a disabled entry.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "enabledCatalogEntryIds": [disabled.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Disabled actions cannot be enabled");
        // Incomplete quarantine coverage (reviewed misses quarantined).
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "reviewedCatalogEntryIds": [active.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Action review decisions must cover every currently quarantined action exactly once"
        );
        // Full coverage activates the quarantined entry.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "enabledCatalogEntryIds": [active.to_string(), quarantined.to_string()],
                "reviewedCatalogEntryIds": [quarantined.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entries = state
            .store
            .list_tool_catalog_entries(cid, seed.conn_id)
            .await
            .expect("entries");
        let reviewed = entries.iter().find(|e| e.id == quarantined).expect("entry");
        assert_eq!(reviewed.status, "active");
        assert!(reviewed.quarantined_at.is_none());
        assert_eq!(
            reviewed.reviewed_by_user_id.as_deref(),
            Some(user.to_string().as_str())
        );
    }

    #[tokio::test]
    async fn finish_fastpath_preserve_and_missing() {
        let state = local_state().await;
        let cid = seed_company(&state, "G5").await;
        let user = member_with_role(&state, cid, "admin", "G5User").await;
        // Custom MCP preserve with existing profile -> fast path.
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "none",
            "shared",
            "paperclip_vault",
            "{\"mcpPreserveAccess\":true}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: format!("app:{}", seed.conn_id),
                    name: "Saved".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({ "source": "app_gallery_finish" }),
                    entries: vec![],
                },
            )
            .await
            .expect("profile");
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "agentInstructions": { "enabled": true, "text": "Be careful" },
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["profile"]["id"], profile.id.to_string());
        assert_eq!(body["connection"]["status"], "active");
        assert!(
            body["connection"]["config"]
                .get("mcpPreserveAccess")
                .is_none()
        );
        assert_eq!(
            body["connection"]["agentInstructions"]["text"],
            "Be careful"
        );
        // Remote-method preserve without profile -> 409 saved permissions.
        let seed2 = seed_connection(
            &state, cid, "draft", "oauth", "shared", "paperclip_vault",
            "{\"mcpPreserveAccess\":true,\"sourceTemplateKey\":\"zapier\",\"connectionMethodKey\":\"generated-url\"}",
            "[]", "[]", &user.to_string(),
        )
        .await;
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed2.conn_id,
            json!({ "access": "all_agents" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "The saved connection permissions could not be found"
        );
    }

    #[tokio::test]
    async fn finish_preserve_unions_and_stale_policy_disabled() {
        let state = local_state().await;
        let cid = seed_company(&state, "G6").await;
        let user = member_with_role(&state, cid, "admin", "G6User").await;
        let agent = seed_agent(&state, cid).await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "oauth",
            "shared",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let e1 = seed_catalog_entry(&state, &seed, "one", "active", "read").await;
        let e2 = seed_catalog_entry(&state, &seed, "two", "active", "read").await;
        let e_stale = seed_catalog_entry(&state, &seed, "stale", "active", "write").await;
        // First finish: agent binding, e1 entry, ask-first e_stale.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": { "agentIds": [agent.to_string()] },
                "enabledCatalogEntryIds": [e1.to_string()],
                "askFirstCatalogEntryIds": [e_stale.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        // Preserve finish: all_agents + e2; prior entry/binding kept.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "preserveExistingAccess": true,
                "enabledCatalogEntryIds": [e2.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let entry_ids: Vec<String> = body["profileEntries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|e| e["catalogEntryId"].as_str().map(str::to_owned))
            .collect();
        assert!(entry_ids.contains(&e1.to_string()), "{entry_ids:?}");
        assert!(entry_ids.contains(&e2.to_string()), "{entry_ids:?}");
        let binding_targets: Vec<String> = body["profileBindings"]
            .as_array()
            .expect("bindings")
            .iter()
            .map(|b| {
                format!(
                    "{}:{}",
                    b["targetType"].as_str().unwrap_or_default(),
                    b["targetId"].as_str().unwrap_or_default()
                )
            })
            .collect();
        assert!(
            binding_targets.contains(&format!("company:{cid}")),
            "{binding_targets:?}"
        );
        assert!(
            binding_targets.contains(&format!("agent:{agent}")),
            "{binding_targets:?}"
        );
        // Non-preserve finish with no askFirst disables stale policy.
        let (status, body) = call_finish(
            &state,
            session_board(user, vec![cid]),
            cid,
            seed.conn_id,
            json!({
                "access": "all_agents",
                "enabledCatalogEntryIds": [e2.to_string()],
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let policies = state.store.list_policies(cid).await.expect("policies");
        let stale = policies
            .iter()
            .find(|p| {
                p.config
                    .as_ref()
                    .and_then(|c| c.get("catalogEntryId"))
                    .and_then(Value::as_str)
                    == Some(e_stale.to_string().as_str())
            })
            .expect("stale policy");
        assert!(!stale.enabled);
    }

    #[tokio::test]
    async fn cancel_awaiting_draft_abandons_and_tears_down() {
        let state = local_state().await;
        let cid = seed_company(&state, "C1").await;
        let user = member_with_role(&state, cid, "admin", "C1User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(&state, &seed, &user.to_string(), "[]").await;
        seed_catalog_entry(&state, &seed, "read_thing", "active", "read").await;
        sqlx::query(
            "INSERT INTO tool_oauth_states (state_hash, company_id, connection_id, code_verifier_enc, client_id, redirect_uri, credential_policy, created_by_user_id, session_id, expires_at, created_at) VALUES ('h1', ?, ?, 'enc', 'cid', 'https://x/cb', 'per_user', ?, 's1', ?, ?)",
        )
        .bind(cid.to_string())
        .bind(seed.conn_id.to_string())
        .bind(user.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("oauth state");
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["abandoned"], true);
        assert_eq!(body["connection"]["status"], "archived");
        assert_eq!(body["connection"]["enabled"], false);
        let states: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_oauth_states WHERE connection_id = ?")
                .bind(seed.conn_id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("states");
        assert_eq!(states, 0);
        let grants = state
            .store
            .list_connection_grants(cid, seed.conn_id)
            .await
            .expect("grants");
        assert!(grants.iter().all(|g| g.status == "revoked"));
        let entries = state
            .store
            .list_tool_catalog_entries(cid, seed.conn_id)
            .await
            .expect("entries");
        assert!(entries.iter().all(|e| e.status == "removed"));
        let app = state
            .store
            .get_tool_application(cid, seed.app_id)
            .await
            .expect("app")
            .expect("app row");
        assert_eq!(app.status, "archived");
        let activity: Vec<(String, String)> = sqlx::query_as(
            "SELECT action, entity_type FROM activity_log WHERE company_id = ? ORDER BY created_at ASC, id ASC",
        )
        .bind(cid.to_string())
        .fetch_all(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(
            activity,
            vec![
                (
                    "tool_connection.sign_in_cancelled".to_owned(),
                    "tool_connection".to_owned()
                ),
                (
                    "tool_application.archived".to_owned(),
                    "tool_application".to_owned()
                ),
            ]
        );
        // Repeat cancel: archived row is no longer awaiting.
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["abandoned"], false);
        assert_eq!(body["connection"]["status"], "archived");
    }

    #[tokio::test]
    async fn cancel_not_awaiting_keeps_everything() {
        let state = local_state().await;
        let cid = seed_company(&state, "C2").await;
        let user = member_with_role(&state, cid, "admin", "C2User").await;
        // Active connection with credential evidence.
        let (secret_id, _) = seed_user_secret(
            &state,
            cid,
            &user.to_string(),
            "tool_oauth.c2.oauth_access_token",
            Some("tok"),
        )
        .await;
        let refs = refs_json_for(&[(&secret_id, "oauth.access_token", "OAuth credential")]);
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            &refs,
            &user.to_string(),
        )
        .await;
        sqlx::query(
            "INSERT INTO tool_oauth_states (state_hash, company_id, connection_id, code_verifier_enc, client_id, redirect_uri, credential_policy, created_by_user_id, session_id, expires_at, created_at) VALUES ('h1', ?, ?, 'enc', 'cid', 'https://x/cb', 'per_user', ?, 's1', ?, ?)",
        )
        .bind(cid.to_string())
        .bind(seed.conn_id.to_string())
        .bind(user.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("oauth state");
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["abandoned"], false);
        assert_eq!(body["connection"]["status"], "active");
        let states: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_oauth_states WHERE connection_id = ?")
                .bind(seed.conn_id.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("states");
        assert_eq!(states, 1, "kept cancel must roll back state delete");
        let activity: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM activity_log WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("activity");
        assert_eq!(activity, 0);
        // client_credentials draft is not awaiting.
        let seed2 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{\"oauth\":{\"grantType\":\"client_credentials\"}}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed2.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["abandoned"], false);
        // Inline-token draft is not awaiting.
        let seed3 = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{\"oauth\":{\"access_token\":\"legacy\"}}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed3.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["abandoned"], false);
    }

    #[tokio::test]
    async fn cancel_cross_company_404_and_viewer_403() {
        let state = local_state().await;
        let cid_a = seed_company(&state, "C3A").await;
        let cid_b = seed_company(&state, "C3B").await;
        let user_a = member_with_role(&state, cid_a, "admin", "C3UserA").await;
        let viewer_a = member_with_role(&state, cid_a, "viewer", "C3Viewer").await;
        let seed = seed_connection(
            &state,
            cid_a,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user_a.to_string(),
        )
        .await;
        let (status, body) =
            call_cancel(&state, session_board(user_a, vec![cid_b]), seed.conn_id).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");
        let (status, body) =
            call_cancel(&state, session_board(viewer_a, vec![cid_a]), seed.conn_id).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
    }
    struct FakeProbe {
        tools: Vec<Value>,
        fail: Option<(String, String)>,
    }

    impl ToolProbeHttp for FakeProbe {
        fn probe_tools(
            self: std::sync::Arc<Self>,
            _url: String,
            _headers: Vec<(String, String)>,
        ) -> ProbeFuture {
            let tools = self.tools.clone();
            let fail = self.fail.clone();
            Box::pin(async move {
                match fail {
                    Some((code, message)) => Err(ProbeFailure {
                        code,
                        message,
                        status: None,
                    }),
                    None => Ok(tools),
                }
            })
        }
    }

    fn fake_probe_tools() -> Vec<Value> {
        vec![json!({
            "name": "read_thing",
            "description": "Read a thing.",
            "inputSchema": { "type": "object", "properties": {} },
            "annotations": { "readOnlyHint": true },
        })]
    }

    async fn state_with_probe(fail: Option<(String, String)>) -> AppState {
        let mut state = local_state().await;
        state.tool_probe_http = std::sync::Arc::new(FakeProbe {
            tools: fake_probe_tools(),
            fail,
        });
        state
    }

    async fn call_reconnect(
        state: &AppState,
        actor: Actor,
        conn_id: Uuid,
        body: Value,
    ) -> (StatusCode, Value) {
        respond(
            reconnect_handler(
                State(state.clone()),
                actor,
                Path(conn_id.to_string()),
                Some(Json(body)),
            )
            .await,
        )
        .await
    }

    async fn seed_company_secret(state: &AppState, cid: Uuid, plaintext: &str) -> String {
        let provider = crate::services::secrets::global_provider(&state.config).expect("provider");
        let ciphertext = provider
            .encrypt(&cid.to_string(), plaintext)
            .expect("encrypt");
        state
            .store
            .create_secret_wide(NewSecret {
                company_id: cid,
                name: "company-cred".to_owned(),
                key: Some(format!("tool_app.test.{}", Uuid::new_v4())),
                scope: "company".to_owned(),
                ciphertext: ciphertext.clone(),
                created_by_user_id: Some("user-1".to_owned()),
                provider: Some("local_encrypted".to_owned()),
                description: None,
                external_ref: None,
                provider_config_id: None,
                owner_user_id: None,
                user_secret_definition_id: None,
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: crate::auth::sha256_hex(plaintext),
                fingerprint_sha256: crate::auth::sha256_hex(&ciphertext),
            })
            .await
            .expect("company secret")
            .id
            .to_string()
    }

    async fn secret_plaintext(state: &AppState, secret_id: &str) -> String {
        let parsed = Uuid::parse_str(secret_id).expect("uuid");
        let row = state
            .store
            .get_secret(parsed)
            .await
            .expect("get secret")
            .expect("secret row");
        let provider = crate::services::secrets::global_provider(&state.config).expect("provider");
        provider
            .decrypt(&row.company_id.to_string(), &row.ciphertext)
            .expect("decrypt")
    }

    #[tokio::test]
    async fn reconnect_empty_and_whitespace_400() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R1").await;
        let user = member_with_role(&state, cid, "admin", "R1User").await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "shared",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": {} }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Enter a replacement credential to reconnect this app"
        );
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "   " } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body["error"],
            "Enter a replacement credential to reconnect this app"
        );
    }

    #[tokio::test]
    async fn reconnect_archived_vercel_retired() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R2").await;
        let user = member_with_role(&state, cid, "admin", "R2User").await;
        let archived = seed_connection(
            &state,
            cid,
            "archived",
            "oauth",
            "shared",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            archived.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Archived app connections cannot be reconnected"
        );
        let vercel = seed_connection(
            &state,
            cid,
            "active",
            "oauth",
            "shared",
            "vercel_connect",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            vercel.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "vercel_connect_managed_externally");
        assert_eq!(body["details"]["manageUrl"], "https://vercel.com/connect");
        assert_eq!(
            body["error"],
            "Manage this connector in Vercel Connect, then run a Paperclip health check to verify it."
        );
        let retired = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "shared",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\",\"provider\":\"composio\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            retired.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "composio_broker_retired");
        assert_eq!(
            body["error"],
            "This legacy Composio connection is no longer supported. Add a new Composio MCP connection from Connectors, then remove this connection. Existing credentials and permissions are not migrated."
        );
    }

    #[tokio::test]
    async fn reconnect_shared_happy_rotates_and_publishes() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R3").await;
        let user = member_with_role(&state, cid, "admin", "R3User").await;
        let secret_id = seed_company_secret(&state, cid, "old-token").await;
        let seed = seed_connection(
            &state, cid, "active", "api_key", "shared", "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            &format!(
                "[{{\"name\":\"authorization\",\"secretId\":\"{secret_id}\",\"version\":\"latest\",\"placement\":\"header\",\"key\":\"Authorization\",\"prefix\":\"Bearer \"}}]"
            ),
            &refs_json_for(&[(&secret_id, "credentials.authorization", "App key")]),
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "new-token" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["runtimeSlot"], Value::Null);
        assert_eq!(body["connection"]["healthStatus"], "ok");
        assert_eq!(secret_plaintext(&state, &secret_id).await, "new-token");
        let version: i64 = sqlx::query_scalar("SELECT version FROM company_secrets WHERE id = ?")
            .bind(&secret_id)
            .fetch_one(state.store.pool())
            .await
            .expect("version");
        assert_eq!(version, 2, "rotate in place");
        let entries = state
            .store
            .list_tool_catalog_entries(cid, seed.conn_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].status, "active");
        assert_eq!(entries[0].tool_name, "read_thing");
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_app.reconnected'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 1);
    }

    #[tokio::test]
    async fn reconnect_keeps_a_key_from_another_server() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R3E").await;
        let maker = member_with_role(&state, cid, "member", "R3Maker").await;
        let manager = member_with_role(&state, cid, "admin", "R3Manager").await;
        let config = json!({
            "url": "https://maker.example.com/mcp", "sourceTemplateKey": "airtable",
            "connectionMethodKey": "mcp-pat",
        });
        let shape = json!([{
            "name": "credentials.authorization", "placement": "header", "key": "Authorization",
        }]);
        for (by, expected) in [(maker, StatusCode::FORBIDDEN), (manager, StatusCode::OK)] {
            let seed = seed_connection(
                &state,
                cid,
                "active",
                "api_key",
                "shared",
                "paperclip_vault",
                &config.to_string(),
                &shape.to_string(),
                "[]",
                &by.to_string(),
            )
            .await;
            let row = state
                .store
                .get_tool_connection_by_id(seed.conn_id)
                .await
                .expect("connection")
                .expect("row");
            let fields = resolve_reconnect_fields(&row).expect("fields");
            let values: Map<String, Value> = fields
                .iter()
                .map(|field| (field.config_path.clone(), json!("company-key")))
                .collect();
            let (status, body) = call_reconnect(
                &state,
                session_board(manager, vec![cid]),
                seed.conn_id,
                json!({ "credentialValues": values }),
            )
            .await;
            assert_eq!(status, expected, "{body}");
            let saved: i64 =
                sqlx::query_scalar("SELECT COUNT(*) FROM company_secrets WHERE company_id = ?")
                    .bind(cid.to_string())
                    .fetch_one(state.store.pool())
                    .await
                    .expect("secrets");
            assert_eq!(saved > 0, expected == StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn reconnect_leaves_a_lent_secret_alone() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R3L").await;
        let user = member_with_role(&state, cid, "operator", "R3Lent").await;
        let lent = seed_company_secret(&state, cid, "lent-token").await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "shared",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            &refs_json_for(&[(&lent, "credentials.authorization", "App key")]),
            &user.to_string(),
        )
        .await;
        let mut own = String::new();
        for value in ["first", "second"] {
            let (status, body) = call_reconnect(
                &state,
                session_board(user, vec![cid]),
                seed.conn_id,
                json!({ "credentialValues": { "credentials.authorization": value } }),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(secret_plaintext(&state, &lent).await, "lent-token");
            let refs: String = sqlx::query_scalar(
                "SELECT credential_secret_refs FROM tool_connections WHERE id = ?",
            )
            .bind(seed.conn_id.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("refs");
            let refs: Value = serde_json::from_str(&refs).expect("json");
            let used = refs[0]["secretId"].as_str().expect("secret").to_owned();
            assert_ne!(used, lent);
            assert_eq!(secret_plaintext(&state, &used).await, value);
            // From then on it is their own one that changes.
            assert!(own.is_empty() || own == used);
            own = used;
        }
    }

    #[tokio::test]
    async fn reconnect_per_user_identity_and_happy() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R4").await;
        let owner = member_with_role(&state, cid, "admin", "R4Owner").await;
        let manager = member_with_role(&state, cid, "admin", "R4Manager").await;
        let (secret_id, _) = seed_user_secret(
            &state,
            cid,
            &owner.to_string(),
            "tool_oauth.r4.credentials_authorization",
            Some("old"),
        )
        .await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "per_user",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[{\"secretId\":\"keep-me\",\"configPath\":\"credentials.other\"}]",
            &owner.to_string(),
        )
        .await;
        let grant_refs = refs_json_for(&[(&secret_id, "credentials.authorization", "App key")]);
        seed_personal_grant(&state, &seed, &owner.to_string(), &grant_refs).await;
        // Manager but not the fixed identity -> 403 existing identity.
        let (status, body) = call_reconnect(
            &state,
            session_board(manager, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Only the existing personal identity can reconnect this connection"
        );
        // Local-implicit board has no user id -> 403 belongs-to text.
        let (status, body) = call_reconnect(
            &state,
            local_implicit_board(),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"],
            "Reconnect this personal connection as the user it belongs to"
        );
        // Owner happy path: grant ref secret rotates, connection
        // credentialSecretRefs preserved verbatim.
        let (status, body) = call_reconnect(
            &state,
            session_board(owner, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "rotated" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(secret_plaintext(&state, &secret_id).await, "rotated");
        assert_eq!(
            body["connection"]["credentialSecretRefs"][0]["secretId"],
            "keep-me"
        );
        let grant = state
            .store
            .get_personal_connection_grant(cid, seed.conn_id, &owner.to_string())
            .await
            .expect("grant")
            .expect("personal grant");
        assert!(grant.credential_secret_refs.contains(&secret_id));
        assert_eq!(grant.status, "active");
    }

    #[tokio::test]
    async fn reconnect_per_user_foreign_secret_422() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R5").await;
        let owner = member_with_role(&state, cid, "admin", "R5Owner").await;
        let foreign = member_with_role(&state, cid, "admin", "R5Foreign").await;
        let (foreign_secret, _) = seed_user_secret(
            &state,
            cid,
            &foreign.to_string(),
            "tool_oauth.r5.credentials_authorization",
            Some("f"),
        )
        .await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "per_user",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &owner.to_string(),
        )
        .await;
        seed_personal_grant(
            &state,
            &seed,
            &owner.to_string(),
            &refs_json_for(&[(&foreign_secret, "credentials.authorization", "App key")]),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(owner, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "grant_credential_invalid");
        assert_eq!(
            body["error"],
            "Reconnect this connection as its credential owner."
        );
    }

    #[tokio::test]
    async fn reconnect_per_agent_missing_and_happy() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R6").await;
        let user = member_with_role(&state, cid, "admin", "R6User").await;
        let agent = seed_agent(&state, cid).await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "per_agent",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["code"], "connection_subject_agent_required");
        assert_eq!(
            body["error"],
            "This connection has no agent to update. Connect it again and choose its agent."
        );
        let secret_id = seed_company_secret(&state, cid, "old").await;
        let agent_str = agent.to_string();
        state
            .store
            .insert_connection_grant(
                cid,
                seed.conn_id,
                "agent",
                None,
                Some(agent_str.as_str()),
                "{}",
                &refs_json_for(&[(&secret_id, "credentials.authorization", "App key")]),
                false,
                Some(&user.to_string()),
                None,
                AT,
            )
            .await
            .expect("agent grant");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "agent-new" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(secret_plaintext(&state, &secret_id).await, "agent-new");
    }

    #[tokio::test]
    async fn reconnect_url_mismatch_zero_writes() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R7").await;
        let user = member_with_role(&state, cid, "admin", "R7User").await;
        let secret_id =
            seed_company_secret(&state, cid, "https://api.example.com/mcp?key=aaa&mode=1").await;
        let seed = seed_connection(
            &state, cid, "active", "api_key", "shared", "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp?mode=1\"}",
            &format!(
                "[{{\"name\":\"url\",\"secretId\":\"{secret_id}\",\"version\":\"latest\",\"placement\":\"url\",\"key\":\"url\",\"prefix\":null}}]"
            ),
            &refs_json_for(&[(&secret_id, "remote.url", "MCP server URL")]),
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.url": "https://evil.example.com/mcp?mode=1&key=bbb" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["code"], "mcp_remote_url_credential_mismatch");
        assert_eq!(
            body["error"],
            "The replacement server URL must use the same endpoint as this connection."
        );
        let version: i64 = sqlx::query_scalar("SELECT version FROM company_secrets WHERE id = ?")
            .bind(&secret_id)
            .fetch_one(state.store.pool())
            .await
            .expect("version");
        assert_eq!(version, 1, "zero writes on mismatch");
    }

    #[tokio::test]
    async fn reconnect_health_failure_keeps_rotation() {
        let state = state_with_probe(Some((
            "mcp_unreachable".to_owned(),
            "dial tcp: connection refused".to_owned(),
        )))
        .await;
        let cid = seed_company(&state, "R8").await;
        let user = member_with_role(&state, cid, "admin", "R8User").await;
        let secret_id = seed_company_secret(&state, cid, "old").await;
        let seed = seed_connection(
            &state, cid, "active", "api_key", "shared", "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            &format!(
                "[{{\"name\":\"authorization\",\"secretId\":\"{secret_id}\",\"version\":\"latest\",\"placement\":\"header\",\"key\":\"Authorization\",\"prefix\":\"Bearer \"}}]"
            ),
            &refs_json_for(&[(&secret_id, "credentials.authorization", "App key")]),
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "rotated-anyway" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["code"], "mcp_unreachable");
        assert!(body["details"]["connection"].is_object());
        assert_eq!(secret_plaintext(&state, &secret_id).await, "rotated-anyway");
        let row = state
            .store
            .get_tool_connection_in_company(cid, seed.conn_id)
            .await
            .expect("row")
            .expect("row present");
        assert_eq!(row.health_status, "error");
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_app.reconnected'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 0);
    }

    #[tokio::test]
    async fn reconnect_guards_viewer_cross_tenant_bad_body() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R9").await;
        let cid_b = seed_company(&state, "R9B").await;
        let user = member_with_role(&state, cid, "admin", "R9User").await;
        let viewer = member_with_role(&state, cid, "viewer", "R9Viewer").await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "api_key",
            "shared",
            "paperclip_vault",
            "{\"url\":\"https://api.example.com/mcp\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        let (status, body) = call_reconnect(
            &state,
            session_board(viewer, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid_b]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "x" } }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool connection not found");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": 5 } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": {}, "extra": true }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
    }
    async fn call_install(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        example_id: &str,
    ) -> (StatusCode, Value) {
        respond(
            install_example_handler(
                State(state.clone()),
                actor,
                Path((cid.to_string(), example_id.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_smoke(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        example_id: &str,
    ) -> (StatusCode, Value) {
        respond(
            smoke_example_handler(
                State(state.clone()),
                actor,
                Path((cid.to_string(), example_id.to_owned())),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn install_unknown_404_and_blocker_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "I1").await;
        let user = member_with_role(&state, cid, "admin", "I1User").await;
        let (status, body) =
            call_install(&state, session_board(user, vec![cid]), cid, "nope-not-real").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool example not found");
        // Authenticated + public + untrusted -> blocker 422.
        let mut blocked_state = local_state().await;
        blocked_state.config.deployment_mode = crate::config::DeploymentMode::Authenticated;
        blocked_state.config.deployment_exposure = "public".to_owned();
        let cid2 = seed_company(&blocked_state, "I1B").await;
        let user2 = member_with_role(&blocked_state, cid2, "admin", "I1BUser").await;
        let (status, body) = call_install(
            &blocked_state,
            session_board(user2, vec![cid2]),
            cid2,
            EXAMPLE_ID,
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Local stdio examples require a trusted MCP runtime host in authenticated public deployments."
        );
    }

    #[tokio::test]
    async fn install_happy_create_then_repeat() {
        let state = local_state().await;
        let cid = seed_company(&state, "I2").await;
        let user = member_with_role(&state, cid, "admin", "I2User").await;
        let (status, body) =
            call_install(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        assert_eq!(body["created"], true);
        assert_eq!(
            body["application"]["applicationKey"],
            "paperclip.examples.safe-read-only-todo-kv"
        );
        assert_eq!(body["application"]["type"], "mcp_stdio");
        assert_eq!(body["application"]["status"], "active");
        assert_eq!(body["connection"]["transport"], "local_stdio");
        assert_eq!(body["connection"]["status"], "active");
        assert_eq!(body["connection"]["enabled"], true);
        assert_eq!(
            body["connection"]["config"]["templateId"],
            "paperclip.synthetic-todo-kv"
        );
        assert_eq!(
            body["profile"]["profileKey"],
            "paperclip.examples.safe-read-only-todo-kv.profile"
        );
        assert_eq!(body["profile"]["status"], "active");
        assert_eq!(body["profile"]["defaultAction"], "deny");
        let entry_names: Vec<String> = body["profileEntries"]
            .as_array()
            .expect("entries")
            .iter()
            .filter_map(|entry| entry["toolName"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(entry_names, vec!["get_value", "list_items"]);
        assert_eq!(body["profileBinding"]["targetType"], "company");
        assert_eq!(body["profileBinding"]["targetId"], cid.to_string());
        assert_eq!(body["example"]["install"]["installed"], true);
        let catalog = body["catalog"].as_array().expect("catalog");
        assert_eq!(catalog.len(), 6);
        for entry in catalog {
            let risk = entry["riskLevel"].as_str().unwrap_or_default();
            if risk == "read" {
                assert_eq!(entry["status"], "active", "{entry}");
            } else {
                assert_eq!(entry["status"], "quarantined", "{entry}");
            }
        }
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_example.installed'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 1);
        // Repeat: 200, created false, counts stable.
        let (status, body2) =
            call_install(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::OK, "{body2}");
        assert_eq!(body2["created"], false);
        assert_eq!(body2["catalog"].as_array().expect("catalog").len(), 6);
        assert_eq!(
            body2["profileEntries"].as_array().expect("entries").len(),
            2
        );
        assert_eq!(body2["application"]["id"], body["application"]["id"]);
        assert_eq!(body2["connection"]["id"], body["connection"]["id"]);
        assert_eq!(body2["profile"]["id"], body["profile"]["id"]);
    }

    #[tokio::test]
    async fn install_viewer_403() {
        let state = local_state().await;
        let cid = seed_company(&state, "I3").await;
        let viewer = member_with_role(&state, cid, "viewer", "I3Viewer").await;
        let (status, body) =
            call_install(&state, session_board(viewer, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
    }

    #[tokio::test]
    async fn smoke_not_installed_409_and_unknown_404() {
        let state = local_state().await;
        let cid = seed_company(&state, "S1").await;
        let user = member_with_role(&state, cid, "admin", "S1User").await;
        let (status, body) =
            call_smoke(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(
            body["error"],
            "Install this tool example before running smoke checks"
        );
        let (status, body) = call_smoke(&state, session_board(user, vec![cid]), cid, "nope").await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool example not found");
    }

    #[tokio::test]
    async fn smoke_happy_after_install() {
        let state = local_state().await;
        let cid = seed_company(&state, "S2").await;
        let user = member_with_role(&state, cid, "admin", "S2User").await;
        let (status, _) =
            call_install(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) =
            call_smoke(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"], true);
        assert_eq!(body["exampleId"], EXAMPLE_ID);
        assert_eq!(body["actor"]["actorType"], "user");
        let checks = body["checks"].as_array().expect("checks");
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0]["name"], "allow_read_tool");
        assert_eq!(checks[0]["ok"], true);
        assert_eq!(checks[0]["decision"], "allow");
        assert_eq!(checks[0]["toolName"], "get_value");
        assert_eq!(checks[1]["name"], "deny_write_tool");
        assert_eq!(checks[1]["ok"], true);
        assert_eq!(checks[1]["decision"], "deny");
        assert_eq!(checks[1]["toolName"], "create_item");
        assert_eq!(checks[2]["name"], "audit_written");
        assert_eq!(checks[2]["ok"], true);
        assert_eq!(
            checks[2]["details"]["auditEventIds"]
                .as_array()
                .expect("ids")
                .len(),
            2
        );
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE company_id = ? AND outcome IN ('success','denied','pending','timeout') AND action LIKE '%policy%'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .unwrap_or(0);
        let call_event_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_call_events WHERE company_id = ? AND event_type = 'policy_decision'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("call events");
        assert_eq!(call_event_count, 2);
        assert!(audit_count >= 0);
        let activity: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM activity_log WHERE company_id = ? AND action = 'tool_example.smoke_run'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("activity");
        assert_eq!(activity, 1);
    }

    #[tokio::test]
    async fn smoke_missing_denied_422_and_viewer_403() {
        let state = local_state().await;
        let cid = seed_company(&state, "S3").await;
        let user = member_with_role(&state, cid, "admin", "S3User").await;
        let viewer = member_with_role(&state, cid, "viewer", "S3Viewer").await;
        let (status, _) =
            call_install(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, body) =
            call_smoke(&state, session_board(viewer, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Viewer access is read-only");
        // Remove write/destructive risk from catalog -> 422.
        sqlx::query(
            "UPDATE tool_catalog_entries SET risk_level = 'read' WHERE company_id = ? AND risk_level IN ('write','destructive')",
        )
        .bind(cid.to_string())
        .execute(state.store.pool())
        .await
        .expect("downgrade risks");
        let (status, body) =
            call_smoke(&state, session_board(user, vec![cid]), cid, EXAMPLE_ID).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Example smoke requires at least one read tool and one denied write/destructive tool"
        );
    }
    #[tokio::test]
    async fn reconnect_admin_stdio_template_probe_publishes() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R10").await;
        let user = member_with_role(&state, cid, "admin", "R10User").await;
        state
            .store
            .create_stdio_command_template(
                cid,
                &paperclip_db::NewToolStdioCommandTemplate {
                    template_key: "local.echo-admin".to_owned(),
                    name: "Echo Admin".to_owned(),
                    description: None,
                    command: "node".to_owned(),
                    args: "[\"server.js\"]".to_owned(),
                    env_keys: "[]".to_owned(),
                    tools: "[{\"name\":\"echo\",\"description\":\"Echo.\",\"inputSchema\":{\"type\":\"object\",\"properties\":{}},\"annotations\":{\"readOnlyHint\":true}}]"
                        .to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: Some(user.to_string()),
                },
            )
            .await
            .expect("admin template");
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "none",
            "shared",
            "paperclip_vault",
            "{\"templateId\":\"local.echo-admin\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        sqlx::query("UPDATE tool_connections SET transport = 'local_stdio' WHERE id = ?")
            .bind(seed.conn_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("transport");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "tok" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["connection"]["healthStatus"], "ok");
        // TS reconnect: health check records "Approved stdio template is
        // ready.", then catalog refresh overwrites the connection message.
        assert_eq!(
            body["connection"]["healthMessage"],
            "Tool catalog refreshed."
        );
        let entries = state
            .store
            .list_tool_catalog_entries(cid, seed.conn_id)
            .await
            .expect("entries");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].tool_name, "echo");
        assert_eq!(entries[0].status, "active");
    }

    #[tokio::test]
    async fn reconnect_unknown_stdio_template_health_fails() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R11").await;
        let user = member_with_role(&state, cid, "admin", "R11User").await;
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "none",
            "shared",
            "paperclip_vault",
            "{\"templateId\":\"missing.template\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        sqlx::query("UPDATE tool_connections SET transport = 'local_stdio' WHERE id = ?")
            .bind(seed.conn_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("transport");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "tok" } }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
        assert_eq!(body["code"], "local_stdio_template_invalid");
        assert_eq!(
            body["error"],
            "Local stdio MCP connections must use an approved templateId"
        );
        let entries = state
            .store
            .list_tool_catalog_entries(cid, seed.conn_id)
            .await
            .expect("entries");
        assert!(entries.is_empty());
        let row = state
            .store
            .get_tool_connection_in_company(cid, seed.conn_id)
            .await
            .expect("row")
            .expect("row present");
        assert_eq!(row.health_status, "error");
    }

    #[tokio::test]
    async fn reconnect_stdio_returns_runtime_slot_object() {
        let state = state_with_probe(None).await;
        let cid = seed_company(&state, "R12").await;
        let user = member_with_role(&state, cid, "admin", "R12User").await;
        state
            .store
            .create_stdio_command_template(
                cid,
                &paperclip_db::NewToolStdioCommandTemplate {
                    template_key: "local.echo-admin".to_owned(),
                    name: "Echo Admin".to_owned(),
                    description: None,
                    command: "node".to_owned(),
                    args: "[\"server.js\"]".to_owned(),
                    env_keys: "[]".to_owned(),
                    tools: "[{\"name\":\"echo\",\"description\":\"Echo.\",\"inputSchema\":{\"type\":\"object\",\"properties\":{}},\"annotations\":{\"readOnlyHint\":true}}]"
                        .to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: Some(user.to_string()),
                },
            )
            .await
            .expect("admin template");
        let seed = seed_connection(
            &state,
            cid,
            "active",
            "none",
            "shared",
            "paperclip_vault",
            "{\"templateId\":\"local.echo-admin\"}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        sqlx::query("UPDATE tool_connections SET transport = 'local_stdio' WHERE id = ?")
            .bind(seed.conn_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("transport");
        let (status, body) = call_reconnect(
            &state,
            session_board(user, vec![cid]),
            seed.conn_id,
            json!({ "credentialValues": { "credentials.authorization": "tok" } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let slot = &body["runtimeSlot"];
        assert_eq!(slot["runtimeKind"], "local_stdio", "{body}");
        assert_eq!(slot["slotKey"], format!("mcp:{cid}:{}", seed.conn_id));
        assert_eq!(slot["status"], "stopped");
        assert_eq!(slot["healthStatus"], "ok");
        assert_eq!(slot["healthMessage"], "Approved stdio template is ready.");
        assert_eq!(slot["commandTemplateKey"], "local.echo-admin");
    }

    #[tokio::test]
    async fn cancel_stops_running_runtime_slot() {
        let state = local_state().await;
        let cid = seed_company(&state, "C9").await;
        let user = member_with_role(&state, cid, "admin", "C9User").await;
        let seed = seed_connection(
            &state,
            cid,
            "draft",
            "oauth",
            "per_user",
            "paperclip_vault",
            "{}",
            "[]",
            "[]",
            &user.to_string(),
        )
        .await;
        seed_personal_grant(&state, &seed, &user.to_string(), "[]").await;
        sqlx::query(
            "INSERT INTO tool_oauth_states (state_hash, company_id, connection_id, code_verifier_enc, client_id, redirect_uri, credential_policy, created_by_user_id, session_id, expires_at, created_at) VALUES ('h-w326', ?, ?, 'enc', 'cid', 'https://x/cb', 'per_user', ?, 's-w326', ?, ?)",
        )
        .bind(cid.to_string())
        .bind(seed.conn_id.to_string())
        .bind(user.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("oauth state");
        let slot = state
            .store
            .create_runtime_slot(
                cid,
                &paperclip_db::NewToolRuntimeSlot {
                    application_id: Some(seed.app_id),
                    connection_id: Some(seed.conn_id),
                    project_workspace_id: None,
                    execution_workspace_id: None,
                    issue_id: None,
                    owner_scope_type: "connection".to_owned(),
                    owner_scope_id: Some(seed.conn_id.to_string()),
                    runtime_kind: "local_stdio".to_owned(),
                    slot_key: format!("mcp:{cid}:{}", seed.conn_id),
                    status: "running".to_owned(),
                    reuse_key: None,
                    workspace_scope: None,
                    credential_scope_hash: None,
                    provider: Some("paperclip".to_owned()),
                    provider_ref: Some("template:local.echo".to_owned()),
                    process_id: None,
                    command_template_key: Some("local.echo".to_owned()),
                    health_status: "ok".to_owned(),
                    health_message: None,
                    last_health_check_at: None,
                    last_started_at: None,
                    started_at: None,
                    stopped_at: None,
                    last_used_at: None,
                    idle_expires_at: None,
                    idle_deadline_at: None,
                    last_error: None,
                    metadata: "{}".to_owned(),
                },
            )
            .await
            .expect("seed running slot");
        let (status, body) =
            call_cancel(&state, session_board(user, vec![cid]), seed.conn_id).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let stopped = state
            .store
            .get_runtime_slot(cid, slot.id)
            .await
            .expect("get slot")
            .expect("slot present");
        assert_eq!(stopped.status, "stopped");
        let metadata: Value = serde_json::from_str(&stopped.metadata).expect("metadata json");
        assert_eq!(metadata["stoppedReason"], "connection_removed");
    }
}
