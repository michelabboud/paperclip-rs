//! Plugin tool discovery + execution (W3-38; plan
//! `docs/plans/parity/w3-38-plugin-tool-discovery-execution.md`).
//!
//! Legacy manifest-tool family only: descriptors are parsed
//! request-time from ready plugins' manifest JSON (never a live
//! worker listing); execution dispatches the worker RPC method
//! `executeTool` with a bare tool name. Governance splits by
//! actor exactly as TS: agents run the governed path (binding,
//! per-execute run-context resolve, legacy-connector gate,
//! decide with rate-limit consumption, recorded invocation +
//! audit + call events, approval parking); board actors dispatch
//! directly with no decide/record/audit. Recorded divergences
//! (D-PARSE, D-WKEY, D-SUPP, D-SCOPE, D-RPL, D-DUAL, D-SENT,
//! D-INJ, D-501, D-ERRBODY, D-SESS, D-APPRUN) live in the plan.

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{PluginRow, ToolInvocationRow};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::plugin_worker::PluginError;
use crate::routes_tool_gateway_execution::{
    GatewayHttpError, GatewayResult, decision_kind_of, resolve_run_context,
};
use crate::routes_tool_profiles::{DecideInput, DecideRunContext, decide_tool_access};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/plugins/tools", get(list_plugin_tools_handler))
        .route(
            "/api/plugins/tools/execute",
            post(execute_plugin_tool_handler),
        )
}

/// One manifest-declared plugin tool (TS `AgentToolDescriptor`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PluginToolDescriptor {
    pub plugin_key: String,
    pub plugin_id: Uuid,
    pub bare_name: String,
    pub display_name: String,
    pub description: String,
    pub parameters_schema: Value,
}

impl PluginToolDescriptor {
    pub fn namespaced_name(&self) -> String {
        format!("{}:{}", self.plugin_key, self.bare_name)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "name": self.namespaced_name(),
            "displayName": self.display_name,
            "description": self.description,
            "parametersSchema": self.parameters_schema,
            "pluginId": self.plugin_id.to_string(),
        })
    }
}

/// Parse `manifest.tools[]` declarations (request-time; D-PARSE
/// fallbacks for displayName/description/parametersSchema,
/// entries without a usable name are skipped).
pub(crate) fn manifest_tool_descriptors(row: &PluginRow) -> Vec<PluginToolDescriptor> {
    let Ok(manifest) = serde_json::from_str::<Value>(&row.manifest_json) else {
        return Vec::new();
    };
    let Some(tools) = manifest.get("tools").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for decl in tools {
        let Some(bare) = decl.get("name").and_then(Value::as_str) else {
            continue;
        };
        if bare.is_empty() {
            continue;
        }
        let display_name = decl
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(bare)
            .to_owned();
        let description = decl
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let parameters_schema = match decl.get("parametersSchema") {
            Some(schema @ Value::Object(_)) => schema.clone(),
            _ => json!({ "type": "object" }),
        };
        out.push(PluginToolDescriptor {
            plugin_key: row.plugin_key.clone(),
            plugin_id: row.id,
            bare_name: bare.to_owned(),
            display_name,
            description,
            parameters_schema,
        });
    }
    out
}

/// All descriptors from ready plugins in install order.
pub(crate) async fn all_plugin_tool_descriptors(
    state: &AppState,
) -> GatewayResult<Vec<PluginToolDescriptor>> {
    let rows = state
        .store
        .list_plugins(Some("ready"))
        .await
        .map_err(GatewayHttpError::from)?;
    let mut out = Vec::new();
    for row in &rows {
        out.extend(manifest_tool_descriptors(row));
    }
    Ok(out)
}

/// TS `inferToolRisk` (tool-risk-inference.ts): destructive and
/// write verb sets, word-boundary or `[:._-]`-delimited.
pub(crate) fn infer_tool_risk(tool_name: &str) -> &'static str {
    const DESTRUCTIVE: [&str; 7] = [
        "delete", "destroy", "remove", "drop", "truncate", "wipe", "purge",
    ];
    const WRITE: [&str; 11] = [
        "create", "update", "write", "edit", "patch", "post", "send", "publish", "merge", "commit",
        "apply",
    ];
    let lower = tool_name.to_lowercase();
    let hits = |words: &[&str]| -> bool {
        words.iter().any(|word| {
            lower
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|segment| segment.split('_').any(|part| part == *word))
                || lower
                    .split([':', '.', '-', '_'])
                    .any(|segment| segment == *word)
        })
    };
    if hits(&DESTRUCTIVE) {
        "destructive"
    } else if hits(&WRITE) {
        "write"
    } else {
        "read"
    }
}

/// TS `legacyPluginToolKeys`: plugin keys of active, enabled,
/// `legacyPluginTools=true` connections installed for the
/// company or the agent, whose identity marks legacy tools.
pub(crate) async fn legacy_plugin_keys(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
) -> GatewayResult<HashSet<String>> {
    let connections = state
        .store
        .list_tool_connections(company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let mut keys = HashSet::new();
    for connection in &connections {
        if connection.transport != "plugin" || connection.status != "active" || !connection.enabled
        {
            continue;
        }
        let Ok(config) = serde_json::from_str::<Value>(&connection.config) else {
            continue;
        };
        if config.get("legacyPluginTools").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(identity) = config.get("identity") else {
            continue;
        };
        if identity.get("legacyTools").and_then(Value::as_bool) != Some(true) {
            continue;
        }
        let Some(plugin_key) = identity.get("pluginKey").and_then(Value::as_str) else {
            continue;
        };
        let installs = state
            .store
            .list_connection_installs(company_id, connection.id)
            .await
            .map_err(GatewayHttpError::from)?;
        let installed = installs.iter().any(|install| {
            (install.target_type == "company" && install.target_id == company_id.to_string())
                || (install.target_type == "agent" && install.target_id == agent_id.to_string())
        });
        if installed {
            keys.insert(plugin_key.to_owned());
        }
    }
    Ok(keys)
}

/// TS `assertBoardOrAgent` (house anon convention kept: no
/// actor answers the house 401). Agents pass bare; board needs
/// org access (local implicit, instance admin, or any
/// membership).
fn board_or_agent_gate(actor: &Actor) -> GatewayResult<()> {
    match actor {
        Actor::None => Err(GatewayHttpError::new(
            StatusCode::UNAUTHORIZED,
            "authentication required",
            "",
            json!({}),
        )),
        Actor::Agent { .. } => Ok(()),
        Actor::Board {
            source,
            instance_admin,
            memberships,
            ..
        } => {
            if *source == crate::auth::BoardSource::LocalImplicit
                || *instance_admin
                || !memberships.is_empty()
            {
                Ok(())
            } else {
                Err(GatewayHttpError::new(
                    StatusCode::FORBIDDEN,
                    "Company membership or instance admin access required",
                    "",
                    json!({}),
                ))
            }
        }
    }
}

fn err_response(error: GatewayHttpError) -> Response {
    error.render()
}

/// Collapse identical same-name descriptors first-seen; a
/// conflicting same-name definition is the TS 409 collision.
fn dedupe_descriptors(
    descriptors: Vec<PluginToolDescriptor>,
) -> GatewayResult<Vec<PluginToolDescriptor>> {
    let mut by_name: HashMap<String, PluginToolDescriptor> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for descriptor in descriptors {
        let name = descriptor.namespaced_name();
        match by_name.get(&name) {
            None => {
                order.push(name.clone());
                by_name.insert(name, descriptor);
            }
            Some(existing) => {
                if existing.plugin_id != descriptor.plugin_id
                    || existing.display_name != descriptor.display_name
                    || existing.description != descriptor.description
                    || existing.parameters_schema != descriptor.parameters_schema
                {
                    return Err(GatewayHttpError::new(
                        StatusCode::CONFLICT,
                        &format!(
                            "Tool name collision: multiple plugins define \"{name}\" differently"
                        ),
                        "tool_name_collision",
                        json!({ "tool": name }),
                    ));
                }
            }
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|name| by_name.remove(&name))
        .collect())
}

#[derive(serde::Deserialize, Default)]
struct PluginToolsQuery {
    #[serde(rename = "pluginId")]
    plugin_id: Option<String>,
}

async fn list_plugin_tools_handler(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<PluginToolsQuery>,
) -> Response {
    match list_plugin_tools_inner(&state, &actor, query.plugin_id.as_deref()).await {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(error) => err_response(error),
    }
}

async fn list_plugin_tools_inner(
    state: &AppState,
    actor: &Actor,
    plugin_id_filter: Option<&str>,
) -> GatewayResult<Value> {
    board_or_agent_gate(actor)?;
    match actor {
        Actor::Agent {
            agent_id,
            company_id,
            ..
        } => list_agent_tools(state, *company_id, *agent_id, plugin_id_filter).await,
        _ => {
            // Board branch: raw manifest descriptors, pluginId
            // matches the plugin KEY only (DB UUID yields []).
            let descriptors = all_plugin_tool_descriptors(state).await?;
            let visible: Vec<Value> = descriptors
                .iter()
                .filter(|descriptor| {
                    plugin_id_filter.is_none_or(|filter| descriptor.plugin_key == filter)
                })
                .map(PluginToolDescriptor::to_json)
                .collect();
            Ok(Value::Array(visible))
        }
    }
}

async fn list_agent_tools(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    plugin_id_filter: Option<&str>,
) -> GatewayResult<Value> {
    // TS 401s when the agent actor lacks identity; house actors
    // always carry both ids, so the check is structural here.
    let agent = state
        .store
        .get_agent(agent_id)
        .await
        .map_err(GatewayHttpError::from)?;
    if agent.company_id != company_id {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Agent not found for company",
            "agent_not_found",
            json!({}),
        ));
    }
    let legacy_keys = legacy_plugin_keys(state, company_id, agent_id).await?;
    let descriptors = all_plugin_tool_descriptors(state).await?;
    let mut visible = Vec::new();
    for descriptor in descriptors
        .into_iter()
        .filter(|descriptor| legacy_keys.contains(&descriptor.plugin_key))
    {
        let input = plugin_decide_input(company_id, agent_id, &descriptor, json!({}), false, None);
        let outcome = decide_tool_access(&state.store, &input)
            .await
            .map_err(GatewayHttpError::from)?;
        let allowed = outcome
            .decision
            .get("allowed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = decision_kind_of(&outcome.decision);
        if allowed || kind == "require_approval" {
            visible.push(descriptor);
        }
    }
    let deduped = dedupe_descriptors(visible)?;
    let filtered: Vec<Value> = deduped
        .iter()
        .filter(|descriptor| match plugin_id_filter {
            None => true,
            Some(filter) => {
                descriptor.plugin_id.to_string() == filter
                    || descriptor
                        .namespaced_name()
                        .starts_with(&format!("{filter}:"))
            }
        })
        .map(PluginToolDescriptor::to_json)
        .collect();
    Ok(Value::Array(filtered))
}

fn plugin_decide_input(
    company_id: Uuid,
    agent_id: Uuid,
    descriptor: &PluginToolDescriptor,
    arguments: Value,
    consume_rate_limit: bool,
    run: Option<DecideRunContext>,
) -> DecideInput {
    let risk = infer_tool_risk(&descriptor.namespaced_name());
    DecideInput {
        company_id,
        actor_type: "agent".to_owned(),
        actor_id: agent_id.to_string(),
        agent_id: Some(agent_id.to_string()),
        run,
        application_id: None,
        connection_id: None,
        catalog_entry_id: None,
        provider_type: Some("paperclip_plugin".to_owned()),
        application_key: None,
        upstream_tool_name: Some(descriptor.bare_name.clone()),
        risk_level: Some(risk.to_owned()),
        tool_name: descriptor.namespaced_name(),
        arguments,
        side_effecting: risk != "read",
        consume_rate_limit,
    }
}

fn rfc3339_now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn plain_error(status: StatusCode, message: &str) -> GatewayHttpError {
    GatewayHttpError::new(status, message, "", json!({}))
}

/// TS route catch mapping: worker-ish messages → 502, else 500.
/// RPC timeouts map to 500 (message holds neither substring).
fn map_worker_error(error: PluginError) -> GatewayHttpError {
    match error {
        PluginError::NotRunning(_) | PluginError::WorkerUnavailable(_) => {
            plain_error(StatusCode::BAD_GATEWAY, &error.to_string())
        }
        PluginError::Timeout(_) => plain_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "RPC call \"executeTool\" timed out after 30000ms",
        ),
        PluginError::Rpc { message, .. } => {
            if message.contains("not running") || message.contains("worker") {
                plain_error(StatusCode::BAD_GATEWAY, &message)
            } else {
                plain_error(StatusCode::INTERNAL_SERVER_ERROR, &message)
            }
        }
        other => {
            let message = other.to_string();
            if message.contains("not running") || message.contains("worker") {
                plain_error(StatusCode::BAD_GATEWAY, &message)
            } else {
                plain_error(StatusCode::INTERNAL_SERVER_ERROR, &message)
            }
        }
    }
}

async fn dispatch_plugin_tool(
    state: &AppState,
    descriptor: &PluginToolDescriptor,
    parameters: Value,
    run_context: Value,
) -> Result<Value, PluginError> {
    let params = json!({
        "toolName": descriptor.bare_name,
        "parameters": parameters,
        "runContext": run_context,
    });
    state
        .plugins
        .call(
            &descriptor.plugin_key,
            None,
            "executeTool",
            params,
            Some(std::time::Duration::from_secs(30)),
        )
        .await
}

fn tool_result_wrapper(descriptor: &PluginToolDescriptor, result: Value) -> Value {
    json!({
        "pluginId": descriptor.plugin_id.to_string(),
        "toolName": descriptor.bare_name,
        "result": result,
    })
}

struct ExecuteRequest {
    tool: String,
    parameters: Value,
    agent_id: String,
    run_id: String,
    company_id: String,
    project_id: String,
}

fn parse_execute_body(body: Option<&Value>) -> GatewayResult<ExecuteRequest> {
    let Some(body) = body.filter(|value| !value.is_null()) else {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "Request body is required",
        ));
    };
    let tool = body
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if body.get("tool").and_then(Value::as_str).is_none() {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "\"tool\" is required and must be a string",
        ));
    }
    let run_context = body.get("runContext");
    if !matches!(run_context, Some(Value::Object(_))) {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "\"runContext\" is required and must be an object",
        ));
    }
    let run_context = run_context.expect("object checked");
    let field = |name: &str| -> GatewayResult<String> {
        run_context
            .get(name)
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                plain_error(
                    StatusCode::BAD_REQUEST,
                    "\"runContext\" must include agentId, runId, and companyId",
                )
            })
    };
    let agent_id = field("agentId")?;
    let run_id = field("runId")?;
    let company_id = field("companyId")?;
    let project_id = match run_context.get("projectId") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => {
            return Err(plain_error(
                StatusCode::BAD_REQUEST,
                "\"runContext.projectId\" must be a string when present",
            ));
        }
    };
    let parameters = match body.get("parameters") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    Ok(ExecuteRequest {
        tool,
        parameters,
        agent_id,
        run_id,
        company_id,
        project_id,
    })
}

async fn execute_plugin_tool_handler(
    State(state): State<AppState>,
    actor: Actor,
    body: Option<Json<Value>>,
) -> Response {
    let body_value = body.as_ref().map(|Json(value)| value.clone());
    match execute_plugin_tool_inner(&state, &actor, body_value.as_ref()).await {
        Ok(response_body) => (StatusCode::OK, Json(response_body)).into_response(),
        Err(error) => err_response(error),
    }
}

async fn execute_plugin_tool_inner(
    state: &AppState,
    actor: &Actor,
    body: Option<&Value>,
) -> GatewayResult<Value> {
    board_or_agent_gate(actor)?;
    let request = parse_execute_body(body)?;
    let company_uuid = Uuid::parse_str(&request.company_id).ok();
    // assertCompanyAccess (route level, plain {error} bodies).
    match actor {
        Actor::Agent { company_id, .. } => {
            if company_uuid != Some(*company_id) {
                return Err(plain_error(
                    StatusCode::FORBIDDEN,
                    "Agent key cannot access another company",
                ));
            }
        }
        Actor::Board {
            source,
            instance_admin,
            memberships,
            company_scope,
            ..
        } => {
            let accessible = company_uuid.is_some_and(|company| {
                *source == crate::auth::BoardSource::LocalImplicit
                    || *instance_admin
                    || memberships.contains(&company)
                    || *company_scope == Some(company)
            });
            if !accessible {
                return Err(plain_error(
                    StatusCode::FORBIDDEN,
                    "Company membership or instance admin access required",
                ));
            }
        }
        Actor::None => unreachable!("gate rejects anon"),
    }
    let company_id = company_uuid.expect("company access checked");
    validate_run_context_scope(state, actor, &request, company_id).await?;
    match actor {
        Actor::Agent {
            agent_id,
            run_id: actor_run_id,
            ..
        } => execute_governed(state, actor, *agent_id, *actor_run_id, company_id, &request).await,
        _ => execute_board(state, company_id, &request).await,
    }
}

/// TS `validateToolRunContextScope` (route-level DB binding;
/// 403 `{error}` with no reasonCode).
async fn validate_run_context_scope(
    state: &AppState,
    actor: &Actor,
    request: &ExecuteRequest,
    company_id: Uuid,
) -> GatewayResult<()> {
    let scope_error = |message: &str| plain_error(StatusCode::FORBIDDEN, message);
    let agent_uuid = Uuid::parse_str(&request.agent_id).map_err(|_| {
        scope_error("\"runContext.agentId\" does not belong to \"runContext.companyId\"")
    })?;
    let agent = state.store.get_agent(agent_uuid).await.map_err(|_| {
        scope_error("\"runContext.agentId\" does not belong to \"runContext.companyId\"")
    })?;
    if agent.company_id != company_id {
        return Err(scope_error(
            "\"runContext.agentId\" does not belong to \"runContext.companyId\"",
        ));
    }
    let run_uuid = Uuid::parse_str(&request.run_id).map_err(|_| {
        scope_error("\"runContext.runId\" does not belong to \"runContext.companyId\"")
    })?;
    let run_context = state
        .store
        .get_run_gateway_context(run_uuid)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(run_context) = run_context else {
        return Err(scope_error(
            "\"runContext.runId\" does not belong to \"runContext.companyId\"",
        ));
    };
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let run_hidden = state
        .store
        .readable_run_ids(
            company_id,
            &scope,
            &std::collections::BTreeSet::from([run_uuid]),
        )
        .await
        .map_err(GatewayHttpError::from)?
        .is_empty();
    if run_hidden || run_context.company_id != company_id {
        return Err(scope_error(
            "\"runContext.runId\" does not belong to \"runContext.companyId\"",
        ));
    }
    if run_context.agent_id != agent_uuid {
        return Err(scope_error(
            "\"runContext.runId\" does not belong to \"runContext.agentId\"",
        ));
    }
    if !request.project_id.is_empty() {
        let project_uuid = Uuid::parse_str(&request.project_id).map_err(|_| {
            scope_error("\"runContext.projectId\" does not belong to \"runContext.companyId\"")
        })?;
        let project = state.store.get_project(project_uuid).await.map_err(|_| {
            scope_error("\"runContext.projectId\" does not belong to \"runContext.companyId\"")
        })?;
        let readable = state
            .store
            .project_readable(company_id, &scope, project_uuid)
            .await
            .map_err(GatewayHttpError::from)?;
        if !readable || project.company_id != company_id {
            return Err(scope_error(
                "\"runContext.projectId\" does not belong to \"runContext.companyId\"",
            ));
        }
    }
    Ok(())
}

fn run_context_json(request: &ExecuteRequest) -> Value {
    json!({
        "agentId": request.agent_id,
        "runId": request.run_id,
        "companyId": request.company_id,
        "projectId": request.project_id,
    })
}

async fn execute_board(
    state: &AppState,
    _company_id: Uuid,
    request: &ExecuteRequest,
) -> GatewayResult<Value> {
    let descriptors = all_plugin_tool_descriptors(state).await?;
    let Some(descriptor) = descriptors
        .iter()
        .find(|descriptor| descriptor.namespaced_name() == request.tool)
    else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{}\" not found", request.tool),
        ));
    };
    let result = dispatch_plugin_tool(
        state,
        descriptor,
        request.parameters.clone(),
        run_context_json(request),
    )
    .await
    .map_err(map_worker_error)?;
    Ok(tool_result_wrapper(descriptor, result))
}

fn decision_reason_of(decision: &Value) -> String {
    decision
        .get("reasonCode")
        .and_then(Value::as_str)
        .unwrap_or("deny")
        .to_owned()
}

fn decision_explanation_of(decision: &Value) -> String {
    decision
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| decision_reason_of(decision))
}

/// Agent governed path (TS `executePluginTool`): actor binding,
/// per-execute run-context resolve, legacy gate, decide, record,
/// approval parking, dispatch, redacted result.
#[allow(clippy::too_many_arguments)]
async fn execute_governed(
    state: &AppState,
    actor: &Actor,
    actor_agent_id: Uuid,
    actor_run_id: Option<Uuid>,
    company_id: Uuid,
    request: &ExecuteRequest,
) -> GatewayResult<Value> {
    use crate::routes_tool_gateway_execution::{
        ExecutionSession, SessionSource, audit_outcome_for_decision, write_gateway_audit,
        write_session_call_event_for,
    };
    let agent_uuid = Uuid::parse_str(&request.agent_id).map_err(|_| {
        plain_error(
            StatusCode::FORBIDDEN,
            "Agent cannot execute tools as another agent",
        )
    })?;
    let run_uuid = Uuid::parse_str(&request.run_id)
        .map_err(|_| plain_error(StatusCode::FORBIDDEN, "Tool action requires approval"))?;
    // Actor binding (company already route-checked; agent/run
    // bindings carry gateway reasonCodes).
    if agent_uuid != actor_agent_id {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Agent cannot execute tools as another agent",
            "actor_agent_mismatch",
            json!({}),
        ));
    }
    if let Some(actor_run) = actor_run_id
        && actor_run != run_uuid
    {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Agent cannot execute tools for another run",
            "actor_run_mismatch",
            json!({}),
        ));
    }
    let supplied_project = if request.project_id.is_empty() {
        None
    } else {
        Uuid::parse_str(&request.project_id).ok()
    };
    let (resolved_issue, resolved_project) = resolve_run_context(
        state,
        actor,
        company_id,
        agent_uuid,
        run_uuid,
        None,
        supplied_project,
    )
    .await?;

    // Legacy gate: descriptor must exist and its plugin key must
    // be a legacy-installed key for this company/agent.
    let descriptors = all_plugin_tool_descriptors(state).await?;
    let found = descriptors
        .iter()
        .find(|descriptor| descriptor.namespaced_name() == request.tool)
        .cloned();
    let legacy_keys = legacy_plugin_keys(state, company_id, agent_uuid).await?;
    let Some(descriptor) = found else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{}\" not found", request.tool),
            "tool_not_found",
            json!({ "tool": request.tool }),
        ));
    };
    if !legacy_keys.contains(&descriptor.plugin_key) {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{}\" is not a plugin tool", request.tool),
            "tool_not_found",
            json!({ "tool": request.tool }),
        ));
    }

    let run_ctx = DecideRunContext {
        heartbeat_run_id: Some(run_uuid.to_string()),
        originating_agent_id: Some(agent_uuid.to_string()),
        issue_id: resolved_issue.map(|id| id.to_string()),
        project_id: resolved_project.map(|id| id.to_string()),
        ..Default::default()
    };
    let input = plugin_decide_input(
        company_id,
        agent_uuid,
        &descriptor,
        request.parameters.clone(),
        true,
        Some(run_ctx),
    );
    let outcome = decide_tool_access(&state.store, &input)
        .await
        .map_err(GatewayHttpError::from)?;
    let kind = decision_kind_of(&outcome.decision);
    let reason = decision_reason_of(&outcome.decision);
    let redaction = crate::routes_tool_profiles::summarize_and_redact(&request.parameters);
    let risk = infer_tool_risk(&descriptor.namespaced_name());

    let session = ExecutionSession {
        company_id,
        agent_id: Some(agent_uuid),
        run_id: Some(run_uuid),
        issue_id: resolved_issue,
        project_id: resolved_project,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        correlation_id: None,
        mcp_session_id: None,
        originating_agent_id: None,
        responsible_user_id: None,
        created_by_user_id: None,
        actor_type: "agent".to_owned(),
        actor_id: agent_uuid.to_string(),
        source: SessionSource::Named,
    };

    let allowed = outcome
        .decision
        .get("allowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let terminal = !(allowed || kind == "require_approval");
    let status = match kind.as_str() {
        "allow" => "authorized",
        "require_approval" => "awaiting_approval",
        "rate_limited" => "rate_limited",
        _ => "denied",
    };
    let invocation = state
        .store
        .insert_invocation(&paperclip_db::NewToolInvocation {
            company_id,
            idempotency_key: None,
            actor_type: "agent".to_owned(),
            actor_id: Some(agent_uuid.to_string()),
            agent_id: Some(agent_uuid),
            issue_id: resolved_issue,
            run_id: Some(run_uuid),
            execution_run_id: None,
            gateway_id: None,
            gateway_token_id: None,
            gateway_public_id: None,
            client_subject_type: None,
            client_subject_id: None,
            client_name: None,
            mcp_session_id: None,
            correlation_id: None,
            application_id: None,
            connection_id: None,
            catalog_entry_id: None,
            catalog_version_hash: outcome.ctx_catalog_version_hash(),
            catalog_schema_hash: outcome.ctx_catalog_schema_hash(),
            provider_type: Some("paperclip_plugin".to_owned()),
            application_key: None,
            upstream_tool_name: Some(descriptor.bare_name.clone()),
            risk_level: Some(risk.to_owned()),
            tool_name: descriptor.namespaced_name(),
            arguments_hash: outcome.ctx_arguments_hash(),
            arguments_summary: Some(redaction.summary.clone()),
            policy_decision: Some(kind.clone()),
            matched_policy_ids: outcome
                .decision
                .get("matchedPolicyIds")
                .cloned()
                .unwrap_or_else(|| json!([])),
            policy_explanation: outcome
                .decision
                .get("explanation")
                .map(|e| json!({ "explanation": e }))
                .or_else(|| outcome.decision.get("policyExplanation").cloned()),
            credential_scope_summary: None,
            header_policy_summary: None,
            approval_state: if kind == "require_approval" {
                "pending".to_owned()
            } else {
                "not_required".to_owned()
            },
            status: status.to_owned(),
            error_code: terminal.then(|| reason.clone()),
            error_message: terminal.then(|| decision_explanation_of(&outcome.decision)),
            started_at: None,
            completed_at: terminal.then(rfc3339_now),
        })
        .await
        .map_err(GatewayHttpError::from)?;

    write_session_call_event_for(
        state,
        &session,
        &invocation,
        None,
        "policy_decision",
        audit_outcome_for_decision(&kind),
        Some(kind.as_str()),
        Some(reason.as_str()),
        None,
        None,
        None,
    )
    .await?;
    write_session_call_event_for(
        state,
        &session,
        &invocation,
        None,
        "invocation_created",
        "pending",
        Some(kind.as_str()),
        None,
        None,
        None,
        None,
    )
    .await?;

    match kind.as_str() {
        "allow" => {
            write_gateway_audit(
                state,
                &session,
                Some(&invocation),
                "tool_gateway.call_allowed",
                "success",
                Some(reason.as_str()),
                json!({
                    "invocationId": invocation.id.to_string(),
                    "tool": invocation.tool_name,
                    "decision": outcome.decision,
                }),
            )
            .await?;
            dispatch_governed(state, &session, &descriptor, &invocation, request).await
        }
        "require_approval" => {
            approval_outcome(
                state,
                &session,
                &descriptor,
                &invocation,
                request,
                &outcome.decision,
                &redaction.summary,
            )
            .await
        }
        _ => {
            write_gateway_audit(
                state,
                &session,
                Some(&invocation),
                "tool_gateway.call_denied",
                "denied",
                Some(reason.as_str()),
                json!({
                    "invocationId": invocation.id.to_string(),
                    "tool": invocation.tool_name,
                    "decision": outcome.decision,
                }),
            )
            .await?;
            write_session_call_event_for(
                state,
                &session,
                &invocation,
                None,
                "call_denied",
                "denied",
                Some(kind.as_str()),
                Some(reason.as_str()),
                Some(reason.as_str()),
                Some(decision_explanation_of(&outcome.decision).as_str()),
                Some(json!({
                    "decision": kind,
                    "reasonCode": reason,
                    "matchedPolicyIds": outcome.decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
                    "rateLimitState": outcome.decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
                })),
            )
            .await?;
            let mut details = json!({
                "tool": invocation.tool_name,
                "decision": kind,
                "matchedPolicyIds": outcome.decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
                "rateLimitState": outcome.decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
            });
            if let Some(map) = details.as_object_mut() {
                map.insert(
                    "invocationId".to_owned(),
                    Value::String(invocation.id.to_string()),
                );
            }
            Err(GatewayHttpError::new(
                if kind == "rate_limited" {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::FORBIDDEN
                },
                &decision_explanation_of(&outcome.decision),
                &reason,
                details,
            ))
        }
    }
}

async fn dispatch_governed(
    state: &AppState,
    session: &crate::routes_tool_gateway_execution::ExecutionSession,
    descriptor: &PluginToolDescriptor,
    invocation: &ToolInvocationRow,
    request: &ExecuteRequest,
) -> GatewayResult<Value> {
    use crate::routes_tool_gateway_execution::{write_gateway_audit, write_session_call_event_for};
    let company_id = session.company_id;
    let result = match dispatch_plugin_tool(
        state,
        descriptor,
        request.parameters.clone(),
        run_context_json(request),
    )
    .await
    {
        Ok(result) => result,
        Err(worker_error) => {
            let mapped = map_worker_error(worker_error);
            let now = rfc3339_now();
            state
                .store
                .update_invocation(
                    company_id,
                    invocation.id,
                    &paperclip_db::InvocationPatch {
                        status: Some("failed".to_owned()),
                        error_code: Some(Some("tool_execution_failed".to_owned())),
                        error_message: Some(Some(mapped.message.clone())),
                        started_at: Some(Some(now.clone())),
                        completed_at: Some(Some(now)),
                        ..Default::default()
                    },
                )
                .await
                .map_err(GatewayHttpError::from)?;
            let failed = state
                .store
                .get_invocation_in_company(company_id, invocation.id)
                .await
                .map_err(GatewayHttpError::from)?
                .unwrap_or_else(|| invocation.clone());
            write_session_call_event_for(
                state,
                session,
                &failed,
                None,
                "call_failed",
                "failure",
                failed.policy_decision.as_deref(),
                Some("tool_execution_failed"),
                Some("tool_execution_failed"),
                Some(mapped.message.as_str()),
                None,
            )
            .await?;
            write_gateway_audit(
                state,
                session,
                Some(&failed),
                "tool_gateway.call_failed",
                "failure",
                Some("tool_execution_failed"),
                json!({ "invocationId": failed.id.to_string(), "tool": failed.tool_name }),
            )
            .await?;
            return Err(mapped);
        }
    };
    let redaction = crate::routes_tool_profiles::summarize_and_redact(&result);
    let result_error = result
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let now = rfc3339_now();
    let processed_result = redaction.redacted.clone();
    let result_hash = crate::routes_tool_profiles::sha256_hex(
        &crate::routes_tool_profiles::stable_stringify(&processed_result),
    );
    let (status, error_code, error_message) = match &result_error {
        Some(message) => (
            "failed",
            Some(Some("tool_error".to_owned())),
            Some(Some(message.clone())),
        ),
        None => ("succeeded", None, None),
    };
    state
        .store
        .update_invocation(
            company_id,
            invocation.id,
            &paperclip_db::InvocationPatch {
                status: Some(status.to_owned()),
                error_code,
                error_message,
                result_summary: Some(Some(redaction.summary.clone())),
                result_hash: Some(Some(result_hash)),
                started_at: Some(Some(now.clone())),
                completed_at: Some(Some(now)),
                ..Default::default()
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    let updated = state
        .store
        .get_invocation_in_company(company_id, invocation.id)
        .await
        .map_err(GatewayHttpError::from)?
        .unwrap_or_else(|| invocation.clone());
    let (event_type, outcome) = if result_error.is_some() {
        ("call_failed", "failure")
    } else {
        ("call_completed", "success")
    };
    write_session_call_event_for(
        state,
        session,
        &updated,
        None,
        event_type,
        outcome,
        Some("allow"),
        None,
        result_error.as_deref(),
        result_error.as_deref(),
        None,
    )
    .await?;
    write_gateway_audit(
        state,
        session,
        Some(&updated),
        if result_error.is_some() {
            "tool_gateway.call_failed"
        } else {
            "tool_gateway.call_completed"
        },
        outcome,
        result_error.as_deref().or(Some("profile_allows_tool")),
        json!({ "invocationId": updated.id.to_string(), "tool": updated.tool_name }),
    )
    .await?;
    Ok(tool_result_wrapper(descriptor, processed_result))
}

/// Approval parking mirroring the W3-22 outcome (signed AR +
/// interaction card + 409), minus formal board approval for
/// destructive tools (recorded divergence D-FORMAL).
#[allow(clippy::too_many_arguments)]
async fn approval_outcome(
    state: &AppState,
    session: &crate::routes_tool_gateway_execution::ExecutionSession,
    descriptor: &PluginToolDescriptor,
    invocation: &ToolInvocationRow,
    request: &ExecuteRequest,
    decision: &Value,
    arguments_summary: &Value,
) -> GatewayResult<Value> {
    use crate::routes_tool_gateway_execution::{
        ensure_tool_action_interaction, sign_tool_arguments, write_gateway_audit,
        write_session_call_event_for,
    };
    let company_id = session.company_id;
    let canonical_hash = crate::routes_tool_profiles::tool_request_identity_hash(
        &request.parameters,
        arguments_summary,
    );
    let action_request = state
        .store
        .insert_action_request(&paperclip_db::NewToolActionRequest {
            company_id,
            invocation_id: invocation.id,
            issue_id: session.issue_id,
            status: "pending".to_owned(),
            canonical_arguments_hash: canonical_hash.clone(),
            canonical_arguments_summary: arguments_summary.clone(),
            requested_by_agent_id: session.agent_id,
            requested_by_user_id: None,
            expires_at: None,
        })
        .await
        .map_err(GatewayHttpError::from)?;

    if session.issue_id.is_none() {
        let now = rfc3339_now();
        state
            .store
            .update_invocation(
                company_id,
                invocation.id,
                &paperclip_db::InvocationPatch {
                    status: Some("denied".to_owned()),
                    approval_state: Some("required".to_owned()),
                    error_code: Some(Some("approval_path_missing".to_owned())),
                    error_message: Some(Some(
                        "Approval-required tool calls need an issue-scoped gateway session"
                            .to_owned(),
                    )),
                    completed_at: Some(Some(now)),
                    ..Default::default()
                },
            )
            .await
            .map_err(GatewayHttpError::from)?;
        let updated = state
            .store
            .get_invocation_in_company(company_id, invocation.id)
            .await
            .map_err(GatewayHttpError::from)?
            .unwrap_or_else(|| invocation.clone());
        write_session_call_event_for(
            state,
            session,
            &updated,
            Some(action_request.id),
            "call_denied",
            "denied",
            Some("deny"),
            Some("approval_path_missing"),
            Some("approval_path_missing"),
            Some("Approval-required tool calls need an issue-scoped gateway session"),
            None,
        )
        .await?;
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool action requires approval, but this gateway session is not attached to an issue",
            "approval_path_missing",
            json!({
                "invocationId": invocation.id.to_string(),
                "tool": invocation.tool_name,
                "instructions": "This session is not attached to a task, so an approval card cannot be posted. Re-run this action from a run that has the task checked out.",
            }),
        ));
    }
    let issue_id = session.issue_id.expect("issue checked above");
    let canonical_arguments = crate::routes_tool_profiles::stable_stringify(&request.parameters);
    let signed_arguments =
        sign_tool_arguments(invocation.id, &invocation.tool_name, &canonical_arguments);
    let summary_text = arguments_summary
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let risk = infer_tool_risk(&descriptor.namespaced_name());
    let details_markdown = format!(
        "Tool: `{}`\nRisk: `{}`\n\nArguments reviewed for execution:\n\n```json\n{}\n```",
        invocation.tool_name, risk, summary_text
    );
    let preview_markdown = details_markdown.clone();
    let display_name = if descriptor.display_name.trim().is_empty() {
        invocation.tool_name.clone()
    } else {
        descriptor.display_name.clone()
    };
    let tool_action = json!({
        "version": 1,
        "actionRequestId": action_request.id.to_string(),
        "invocationId": invocation.id.to_string(),
        "toolName": invocation.tool_name,
        "toolDisplayName": display_name,
        "connectionId": Value::Null,
        "applicationId": Value::Null,
        "appDisplayName": Value::Null,
        "risk": risk,
        "previewMarkdown": preview_markdown,
        "argumentsSummaryJson": summary_text,
        "argumentsHash": canonical_hash,
        "expiresAt": action_request.expires_at,
    });
    let interaction_payload = json!({
        "version": 1,
        "prompt": format!("Approve {}?", descriptor.display_name),
        "acceptLabel": "Approve action",
        "rejectLabel": "Reject action",
        "rejectRequiresReason": false,
        "allowDeclineReason": true,
        "supersedeOnUserComment": false,
        "detailsMarkdown": details_markdown,
        "target": {
            "type": "custom",
            "key": format!("tool-action:{}", action_request.id),
            "revisionId": canonical_hash,
            "label": invocation.tool_name,
        },
        "toolAction": tool_action,
    });
    let interaction_id = ensure_tool_action_interaction(
        state,
        session,
        issue_id,
        action_request.id,
        &interaction_payload.to_string(),
    )
    .await?;
    let signed = state
        .store
        .sign_action_request(
            company_id,
            action_request.id,
            &signed_arguments,
            Some(&preview_markdown),
            Some(interaction_id),
            None,
        )
        .await
        .map_err(GatewayHttpError::from)?;
    if !signed {
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "The approval request was resolved before it could be signed",
            "approval_request_superseded",
            json!({
                "invocationId": invocation.id.to_string(),
                "actionRequestId": action_request.id.to_string(),
                "tool": invocation.tool_name,
                "instructions": "A parallel call already handled this approval. Retry the same call now to reach the live approval request.",
            }),
        ));
    }
    state
        .store
        .insert_action_delivery(company_id, action_request.id, issue_id, interaction_id)
        .await
        .map_err(GatewayHttpError::from)?;
    write_session_call_event_for(
        state,
        session,
        invocation,
        Some(action_request.id),
        "approval_requested",
        "pending",
        Some("require_approval"),
        Some("requires_approval_policy"),
        None,
        None,
        Some(json!({
            "actionRequestId": action_request.id.to_string(),
            "interactionId": interaction_id.to_string(),
            "approvalId": Value::Null,
        })),
    )
    .await?;
    write_gateway_audit(
        state,
        session,
        Some(invocation),
        "tool_gateway.approval_requested",
        "pending",
        Some("requires_approval_policy"),
        json!({
            "invocationId": invocation.id.to_string(),
            "actionRequestId": action_request.id.to_string(),
            "interactionId": interaction_id.to_string(),
            "approvalId": Value::Null,
            "decision": "require_approval",
            "reasonCode": decision_reason_of(decision),
            "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
            "tool": invocation.tool_name,
            "argumentsSummary": arguments_summary,
        }),
    )
    .await?;
    Err(GatewayHttpError::new(
        StatusCode::CONFLICT,
        "Tool action requires approval",
        "approval_required",
        json!({
            "invocationId": invocation.id.to_string(),
            "actionRequestId": action_request.id.to_string(),
            "interactionId": interaction_id.to_string(),
            "issueId": issue_id.to_string(),
            "tool": invocation.tool_name,
        }),
    ))
}

#[cfg(test)]
#[allow(clippy::too_many_lines)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};
    use serde_json::json;

    const SEED_AT: &str = "2026-01-01T00:00:00.000Z";

    fn plugin_row(key: &str, tools: Value) -> PluginRow {
        PluginRow {
            id: Uuid::new_v4(),
            plugin_key: key.to_owned(),
            package_name: format!("pkg-{key}"),
            version: "1.0.0".to_owned(),
            api_version: 1,
            categories: "[]".to_owned(),
            manifest_json: json!({ "tools": tools }).to_string(),
            status: "ready".to_owned(),
            install_order: Some(1),
            package_path: None,
            last_error: None,
            installed_at: SEED_AT.to_owned(),
            updated_at: SEED_AT.to_owned(),
        }
    }

    #[test]
    fn manifest_parse_namespaces_and_fallbacks() {
        let row = plugin_row(
            "acme.linear",
            json!([
                {"name": "lookup", "displayName": "Lookup", "description": "d", "parametersSchema": {"type": "object", "properties": {"q": {"type": "string"}}}},
                {"name": "ping"},
                {"displayName": "no-name"},
                {"name": ""},
                "junk",
                {"name": "send_note", "parametersSchema": "not-an-object"}
            ]),
        );
        let descriptors = manifest_tool_descriptors(&row);
        assert_eq!(descriptors.len(), 3);
        assert_eq!(descriptors[0].namespaced_name(), "acme.linear:lookup");
        assert_eq!(descriptors[0].to_json()["pluginId"], row.id.to_string());
        assert_eq!(descriptors[1].display_name, "ping");
        assert_eq!(descriptors[1].description, "");
        assert_eq!(
            descriptors[1].parameters_schema,
            json!({ "type": "object" })
        );
        assert_eq!(
            descriptors[2].parameters_schema,
            json!({ "type": "object" })
        );
        // Order preserved.
        assert_eq!(descriptors[2].bare_name, "send_note");
    }

    #[test]
    fn infer_tool_risk_table() {
        assert_eq!(infer_tool_risk("acme:delete_record"), "destructive");
        assert_eq!(infer_tool_risk("acme.linear:purge-cache"), "destructive");
        assert_eq!(infer_tool_risk("create_issue"), "write");
        assert_eq!(infer_tool_risk("acme:send_note"), "write");
        assert_eq!(infer_tool_risk("lookup"), "read");
        assert_eq!(infer_tool_risk("acme:address_book"), "read");
    }

    fn board_actor_raw(source: BoardSource, instance_admin: bool, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id: Uuid::new_v4(),
            source,
            company_scope: None,
            instance_admin,
            memberships,
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(company_id: Uuid, agent_id: Uuid) -> Actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        }
    }

    #[test]
    fn board_or_agent_gate_matrix() {
        assert_eq!(
            board_or_agent_gate(&Actor::None).unwrap_err().status,
            StatusCode::UNAUTHORIZED
        );
        assert!(board_or_agent_gate(&agent_actor(Uuid::new_v4(), Uuid::new_v4())).is_ok());
        let empty_board =
            board_or_agent_gate(&board_actor_raw(BoardSource::Session, false, Vec::new()))
                .unwrap_err();
        assert_eq!(empty_board.status, StatusCode::FORBIDDEN);
        assert!(
            board_or_agent_gate(&board_actor_raw(
                BoardSource::Session,
                false,
                vec![Uuid::new_v4()],
            ))
            .is_ok()
        );
        assert!(
            board_or_agent_gate(&board_actor_raw(
                BoardSource::LocalImplicit,
                false,
                Vec::new(),
            ))
            .is_ok()
        );
        assert!(
            board_or_agent_gate(&board_actor_raw(BoardSource::Session, true, Vec::new(),)).is_ok()
        );
    }

    #[test]
    fn dedupe_collapses_identical_and_conflicts() {
        let row = plugin_row("acme", json!([{"name": "lookup"}]));
        let descriptor = manifest_tool_descriptors(&row)[0].clone();
        let out = dedupe_descriptors(vec![descriptor.clone(), descriptor.clone()]).expect("dedupe");
        assert_eq!(out.len(), 1);
        let mut conflicting = descriptor.clone();
        conflicting.plugin_id = Uuid::new_v4();
        let err = dedupe_descriptors(vec![descriptor, conflicting]).unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.reason_code, "tool_name_collision");
    }

    #[test]
    fn worker_error_mapping_pins_timeout_to_500() {
        let not_running = map_worker_error(PluginError::NotRunning("x".into()));
        assert_eq!(not_running.status, StatusCode::BAD_GATEWAY);
        let unavailable = map_worker_error(PluginError::WorkerUnavailable("x".into()));
        assert_eq!(unavailable.status, StatusCode::BAD_GATEWAY);
        let timeout = map_worker_error(PluginError::Timeout("executeTool".into()));
        assert_eq!(timeout.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(timeout.message.contains("timed out after 30000ms"));
        let rpc_worker = map_worker_error(PluginError::Rpc {
            code: -32000,
            message: "worker for plugin is not running".into(),
        });
        assert_eq!(rpc_worker.status, StatusCode::BAD_GATEWAY);
        let rpc_other = map_worker_error(PluginError::Rpc {
            code: -32099,
            message: "boom".into(),
        });
        assert_eq!(rpc_other.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-plugin-tools-test-{}-{}",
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

    async fn seed_agent(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_agent(
                cid,
                name,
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

    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        status: &str,
        issue_id: Option<Uuid>,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, issue_id, context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, ?, '{}', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .bind(status)
        .bind(issue_id.map(|id| id.to_string()))
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, agent: Uuid) -> Uuid {
        state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Task".to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: Some(agent),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("seed issue")
            .id
    }

    async fn seed_ready_plugin(state: &AppState, key: &str, tools: Value) -> Uuid {
        let row = state
            .store
            .install_plugin(&paperclip_db::NewPlugin {
                plugin_key: key.to_owned(),
                package_name: format!("pkg-{key}"),
                version: "1.0.0".to_owned(),
                api_version: 1,
                categories_json: "[]".to_owned(),
                manifest_json: json!({ "tools": tools }).to_string(),
                package_path: None,
            })
            .await
            .expect("install plugin");
        state
            .store
            .update_plugin_status(row.id, "ready", None)
            .await
            .expect("ready");
        row.id
    }

    /// Legacy plugin connection installed for the company
    /// (config marks legacyPluginTools + identity).
    async fn seed_legacy_connection(
        state: &AppState,
        cid: Uuid,
        plugin_key: &str,
        install_agent: Option<Uuid>,
    ) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(format!("app-{plugin_key}")),
                    name: format!("App {plugin_key}"),
                    type_: "paperclip_plugin".to_owned(),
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
        let config = json!({
            "legacyPluginTools": true,
            "identity": { "pluginKey": plugin_key, "legacyTools": true }
        })
        .to_string();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, enabled, config, created_at, updated_at) VALUES (?, ?, ?, 'Legacy', ?, 'plugin', 'active', 1, ?, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(&config)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("legacy connection");
        let (target_type, target_id) = match install_agent {
            Some(agent) => ("agent", agent.to_string()),
            None => ("company", cid.to_string()),
        };
        sqlx::query(
            "INSERT INTO tool_connection_installs (id, company_id, connection_id, target_type, target_id, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(cid.to_string())
        .bind(conn_id.to_string())
        .bind(target_type)
        .bind(target_id)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("install");
        conn_id
    }

    async fn seed_include_profile(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        key: &str,
        tool_name: &str,
    ) {
        let profile_id = state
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
            .expect("profile")
            .id;
        state
            .store
            .create_profile_binding(
                cid,
                profile_id,
                "agent",
                &agent.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("binding");
    }

    async fn seed_policy(
        state: &AppState,
        cid: Uuid,
        name: &str,
        policy_type: &str,
        tool_name: &str,
    ) {
        state
            .store
            .create_policy(
                cid,
                &paperclip_db::NewToolPolicy {
                    name: name.to_owned(),
                    description: None,
                    policy_type: policy_type.to_owned(),
                    priority: 1,
                    enabled: true,
                    selectors: json!({ "toolName": tool_name }),
                    conditions: None,
                    config: None,
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("policy");
    }

    fn board_in(cid: Uuid) -> Actor {
        board_actor_raw(BoardSource::Session, false, vec![cid])
    }

    #[tokio::test]
    async fn get_board_shape_and_filters() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38A").await;
        let plugin_id = seed_ready_plugin(
            &state,
            "acme.linear",
            json!([
                {"name": "lookup", "displayName": "Lookup", "description": "d", "parametersSchema": {"type": "object"}},
                {"name": "ping"}
            ]),
        )
        .await;
        let actor = board_in(cid);
        let all = list_plugin_tools_inner(&state, &actor, None)
            .await
            .expect("board list");
        let items = all.as_array().expect("array");
        assert_eq!(items.len(), 2);
        assert_eq!(items[0]["name"], "acme.linear:lookup");
        assert_eq!(items[0]["pluginId"], plugin_id.to_string());
        assert_eq!(items[0]["parametersSchema"]["type"], "object");
        let by_key = list_plugin_tools_inner(&state, &actor, Some("acme.linear"))
            .await
            .expect("key filter");
        assert_eq!(by_key.as_array().expect("array").len(), 2);
        let by_uuid = list_plugin_tools_inner(&state, &actor, Some(&plugin_id.to_string()))
            .await
            .expect("uuid filter");
        assert_eq!(by_uuid.as_array().expect("array").len(), 0);
        // Board without memberships/org access -> 403.
        let denied = list_plugin_tools_inner(
            &state,
            &board_actor_raw(BoardSource::Session, false, Vec::new()),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn get_agent_gated_by_legacy_and_profile() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38B").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let plugin_id = seed_ready_plugin(
            &state,
            "acme.linear",
            json!([{"name": "lookup", "displayName": "Lookup"}]),
        )
        .await;
        seed_ready_plugin(&state, "acme.other", json!([{"name": "secret_tool"}])).await;
        seed_legacy_connection(&state, cid, "acme.linear", None).await;
        let actor = agent_actor(cid, agent);
        // No profile yet -> default deny hides everything.
        let none_visible = list_plugin_tools_inner(&state, &actor, None)
            .await
            .expect("agent list");
        assert_eq!(none_visible.as_array().expect("array").len(), 0);
        seed_include_profile(&state, cid, agent, "w38-allow", "acme.linear:lookup").await;
        let visible = list_plugin_tools_inner(&state, &actor, None)
            .await
            .expect("agent list");
        let items = visible.as_array().expect("array");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["name"], "acme.linear:lookup");
        // Agent filter: plugin UUID and plugin key both match.
        let by_uuid = list_plugin_tools_inner(&state, &actor, Some(&plugin_id.to_string()))
            .await
            .expect("uuid filter");
        assert_eq!(by_uuid.as_array().expect("array").len(), 1);
        let by_key = list_plugin_tools_inner(&state, &actor, Some("acme.linear"))
            .await
            .expect("key filter");
        assert_eq!(by_key.as_array().expect("array").len(), 1);
        // Agent actor for another company -> 404 agent_not_found.
        let wrong = list_plugin_tools_inner(&state, &agent_actor(Uuid::new_v4(), agent), None)
            .await
            .unwrap_err();
        assert_eq!(wrong.status, StatusCode::NOT_FOUND);
        assert_eq!(wrong.reason_code, "agent_not_found");
    }

    fn execute_body(tool: &str, agent: Uuid, run: Uuid, cid: Uuid) -> Value {
        json!({
            "tool": tool,
            "parameters": {"q": "x"},
            "runContext": {"agentId": agent.to_string(), "runId": run.to_string(), "companyId": cid.to_string(), "projectId": ""}
        })
    }

    #[tokio::test]
    async fn post_board_validations_verbatim() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38C").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let run = seed_run(&state, cid, agent, "running", None).await;
        let actor = board_in(cid);
        let cases: Vec<(Option<Value>, &str)> = vec![
            (None, "Request body is required"),
            (Some(json!({})), "\"tool\" is required and must be a string"),
            (
                Some(json!({"tool": 42})),
                "\"tool\" is required and must be a string",
            ),
            (
                Some(json!({"tool": "acme:ping"})),
                "\"runContext\" is required and must be an object",
            ),
            (
                Some(json!({"tool": "acme:ping", "runContext": {"agentId": agent.to_string()}})),
                "\"runContext\" must include agentId, runId, and companyId",
            ),
            (
                Some(json!({
                    "tool": "acme:ping",
                    "runContext": {"agentId": agent.to_string(), "runId": run.to_string(), "companyId": cid.to_string(), "projectId": 42}
                })),
                "\"runContext.projectId\" must be a string when present",
            ),
        ];
        for (body, message) in cases {
            let err = execute_plugin_tool_inner(&state, &actor, body.as_ref())
                .await
                .unwrap_err();
            assert_eq!(err.status, StatusCode::BAD_REQUEST, "case {message}");
            assert_eq!(err.message, message);
        }
    }

    #[tokio::test]
    async fn post_board_scope_404_and_worker_down() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38D").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let other_agent = seed_agent(&state, cid, "Other").await;
        let run = seed_run(&state, cid, agent, "running", None).await;
        seed_ready_plugin(&state, "acme.linear", json!([{"name": "lookup"}])).await;
        let actor = board_in(cid);
        // run belongs to another agent -> 403 run-agent message.
        let mut body = execute_body("acme.linear:lookup", other_agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(
            err.message,
            "\"runContext.runId\" does not belong to \"runContext.agentId\""
        );
        assert!(err.reason_code.is_empty());
        // Unknown project -> 403 project message.
        body = execute_body("acme.linear:lookup", agent, run, cid);
        body["runContext"]["projectId"] = json!(Uuid::new_v4().to_string());
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(
            err.message,
            "\"runContext.projectId\" does not belong to \"runContext.companyId\""
        );
        // Unknown tool -> plain 404.
        body = execute_body("acme.linear:nope", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.message, "Tool \"acme.linear:nope\" not found");
        assert!(err.reason_code.is_empty());
        // Known tool, worker not running -> 502.
        body = execute_body("acme.linear:lookup", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
    }

    async fn count_rows(state: &AppState, sql: &'static str, bind: Uuid) -> i64 {
        sqlx::query_scalar(sql)
            .bind(bind.to_string())
            .fetch_one(state.store.pool())
            .await
            .expect("count")
    }

    #[tokio::test]
    async fn post_agent_binding_inactive_and_deny() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38E").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let other_agent = seed_agent(&state, cid, "Other").await;
        let run = seed_run(&state, cid, agent, "running", None).await;
        seed_ready_plugin(&state, "acme.linear", json!([{"name": "lookup"}])).await;
        seed_legacy_connection(&state, cid, "acme.linear", None).await;
        // Actor binding: actor is other_agent, context says agent.
        let body = execute_body("acme.linear:lookup", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &agent_actor(cid, other_agent), Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.reason_code, "actor_agent_mismatch");
        // Inactive run -> resolveRunContext run_inactive.
        let actor = agent_actor(cid, agent);
        sqlx::query("UPDATE heartbeat_runs SET status = 'succeeded' WHERE id = ?")
            .bind(run.to_string())
            .execute(state.store.pool())
            .await
            .expect("deactivate");
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.reason_code, "run_inactive");
        sqlx::query("UPDATE heartbeat_runs SET status = 'running' WHERE id = ?")
            .bind(run.to_string())
            .execute(state.store.pool())
            .await
            .expect("reactivate");
        // No profile -> deny_default 403 with recorded rows.
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::FORBIDDEN);
        assert_eq!(err.reason_code, "deny_default");
        let denied = count_rows(
            &state,
            "SELECT COUNT(*) FROM tool_invocations WHERE company_id = ? AND provider_type = 'paperclip_plugin' AND status = 'denied'",
            cid,
        )
        .await;
        assert_eq!(denied, 1);
        let audits = count_rows(
            &state,
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE company_id = ? AND action = 'tool_gateway.call_denied'",
            cid,
        )
        .await;
        assert_eq!(audits, 1);
        // Legacy gate: uninstalled plugin tool -> 404 tool_not_found.
        seed_ready_plugin(&state, "acme.other", json!([{"name": "hidden"}])).await;
        seed_include_profile(&state, cid, agent, "w38-allow2", "acme.other:hidden").await;
        let body = execute_body("acme.other:hidden", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::NOT_FOUND);
        assert_eq!(err.reason_code, "tool_not_found");
    }

    #[tokio::test]
    async fn post_agent_allow_worker_down_records_failure() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38F").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let run = seed_run(&state, cid, agent, "running", None).await;
        seed_ready_plugin(&state, "acme.linear", json!([{"name": "lookup"}])).await;
        seed_legacy_connection(&state, cid, "acme.linear", None).await;
        seed_include_profile(&state, cid, agent, "w38-allow", "acme.linear:lookup").await;
        let body = execute_body("acme.linear:lookup", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &agent_actor(cid, agent), Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::BAD_GATEWAY);
        let failed = count_rows(
            &state,
            "SELECT COUNT(*) FROM tool_invocations WHERE company_id = ? AND provider_type = 'paperclip_plugin' AND status = 'failed' AND error_code = 'tool_execution_failed'",
            cid,
        )
        .await;
        assert_eq!(failed, 1);
    }

    #[tokio::test]
    async fn post_agent_approval_missing_issue_then_with_issue() {
        let state = local_state().await;
        let cid = seed_company(&state, "W38G").await;
        let agent = seed_agent(&state, cid, "Worker").await;
        let run = seed_run(&state, cid, agent, "running", None).await;
        seed_ready_plugin(&state, "acme.linear", json!([{"name": "lookup"}])).await;
        seed_legacy_connection(&state, cid, "acme.linear", None).await;
        seed_include_profile(&state, cid, agent, "w38-allow", "acme.linear:lookup").await;
        seed_policy(
            &state,
            cid,
            "ask-first",
            "require_approval",
            "acme.linear:lookup",
        )
        .await;
        let actor = agent_actor(cid, agent);
        let body = execute_body("acme.linear:lookup", agent, run, cid);
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.reason_code, "approval_path_missing");
        let ars = count_rows(
            &state,
            "SELECT COUNT(*) FROM tool_action_requests WHERE company_id = ?",
            cid,
        )
        .await;
        assert_eq!(ars, 1);
        // Bind an issue to the run -> approval card path.
        let issue = seed_issue(&state, cid, agent).await;
        sqlx::query("UPDATE heartbeat_runs SET issue_id = ?, scope_kind = 'issue' WHERE id = ?")
            .bind(issue.to_string())
            .bind(run.to_string())
            .execute(state.store.pool())
            .await
            .expect("bind issue");
        let err = execute_plugin_tool_inner(&state, &actor, Some(&body))
            .await
            .unwrap_err();
        assert_eq!(err.status, StatusCode::CONFLICT);
        assert_eq!(err.reason_code, "approval_required");
        let interactions = count_rows(
            &state,
            "SELECT COUNT(*) FROM issue_thread_interactions WHERE company_id = ?",
            cid,
        )
        .await;
        assert!(interactions >= 1, "approval interaction card posted");
    }
}
