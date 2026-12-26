//! Named MCP gateways, gateway tokens, and client snippets (W3-21).
//!
//! Ports the TS `tool-gateway` named-gateway CRUD/token routes
//! (`server/src/routes/tool-gateway.ts`, service
//! `server/src/services/tool-gateway.ts`). The MCP protocol outlet
//! lives in step 5 of the same module.
//!
//! Recorded house divergences (plan `w3-21-tool-gateway.md` Q2/Q3):
//! - Bounded board guard replaces the TS `connections:gateway`
//!   management evaluator + agents-with-delegated-context paths:
//!   writes need a board actor (local-implicit/instance-admin or a
//!   `tools:admin` grant), agents are 403. The TS agent branches
//!   (create-with-`nextStep`, pending-reveal token mint) are
//!   therefore unreachable over HTTP; pending-reveal tokens can
//!   still exist in the store and reveal via a board person.
//! - `managementContext.reauthorize()` (live delegated
//!   re-authorization, TS W3-22 territory) is not performed.
//! - List rows are not filtered through connection-management
//!   visibility (TS `filterConnectionManagementRows`).
//! - Body-validation 422s carry the TS top-level message only;
//!   zod `issues` arrays are not reproduced (house pattern).
//!   Fence errors keep the TS `{error, reasonCode}` bodies.

use axum::Json;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use paperclip_db::{
    NewToolAccessAuditEvent, NewToolMcpGateway, NewToolMcpGatewayToken, ToolMcpGatewayPatch,
    ToolMcpGatewayRow, ToolMcpGatewayTokenRow,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_access::permission_held;
use crate::routes_tool_profiles::{DecideInput, DecideRunContext, decide_tool_access};
use crate::services::authorization::require_read_scope;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/tools/gateways",
            get(list_gateways).post(create_gateway),
        )
        .route(
            "/api/tool-gateway/gateways/{gatewayId}",
            axum::routing::patch(patch_gateway),
        )
        .route(
            "/api/tool-gateway/gateways/{gatewayId}/tokens",
            post(create_token),
        )
        .route(
            "/api/tool-gateway/gateway-tokens/{tokenId}/reveal",
            post(reveal_token),
        )
        .route(
            "/api/tool-gateway/gateway-tokens/{tokenId}/revoke",
            post(revoke_token),
        )
        .route(
            "/mcp/gateways/{gatewayPublicId}",
            get(gateway_mcp_get).post(gateway_mcp_post_public),
        )
        .route(
            "/api/tool-gateway/gateways/{gatewayId}/mcp",
            get(gateway_mcp_get).post(gateway_mcp_post_id),
        )
}

const GATEWAY_STATUSES: [&str; 4] = ["draft", "active", "disabled", "archived"];
const GATEWAY_PROFILE_MODES: [&str; 3] = [
    "gateway_only",
    "inherit_context_then_gateway",
    "gateway_then_context",
];
const GATEWAY_CONTEXT_SCOPES: [&str; 6] =
    ["none", "company", "project", "routine", "issue", "agent"];
const GATEWAY_TOKEN_ACTIONS: [&str; 6] = [
    "tools/list",
    "tools/call",
    "resources/list",
    "resources/read",
    "prompts/list",
    "prompts/get",
];

const DEFAULT_AUTH_CONFIG: &str = "{\"version\":1,\"bearer\":{\"enabled\":true,\"tokenPrefix\":\"pcgw\",\"defaultTtlSeconds\":7776000,\"requireFiniteExpiry\":true,\"longLivedTokenRequiresOverride\":true},\"oauth\":{\"enabled\":false,\"reservedFor\":\"v1_5\",\"dynamicClientRegistration\":false,\"authorizationCodePkce\":false}}";
const DEFAULT_HEADER_POLICY: &str = "{\"version\":1,\"callerPassthrough\":{\"enabled\":false,\"allowedHeaders\":[]},\"staticHeaders\":[],\"generatedMetadata\":{\"enabled\":false,\"allowedHeaders\":[]},\"responseHeaders\":{\"forwardMcpRequiredHeaders\":true,\"forwardSafeCacheHeaders\":true}}";
const DEFAULT_METADATA_POLICY: &str = "{\"version\":1,\"forwardCompanyId\":false,\"forwardGatewayId\":false,\"forwardProjectId\":false,\"forwardIssueId\":false,\"forwardAgentId\":false,\"forwardCorrelationId\":true}";
const DEFAULT_ON_DEMAND_TOOLS_CONFIG: &str =
    "{\"enabled\":false,\"searchToolName\":\"search_tools\",\"runToolName\":\"run_tool\"}";

fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn masked(err: ApiError, message: &str) -> ApiError {
    match err {
        ApiError::NotFound(_) => ApiError::not_found(message.to_owned()),
        other => other,
    }
}

fn board_actor_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// A board person for reveal purposes: a board actor with a real
/// user id, or the house local-implicit board.
fn is_board_person(actor: &Actor) -> bool {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => true,
        Actor::Board { user_id, .. } => !user_id.is_nil(),
        Actor::Agent { .. } | Actor::None => false,
    }
}

/// TS requires `tools:admin`; the house bounded guard accepts the
/// local-implicit board / instance admin or a `tools:admin` grant.
async fn gateway_mutation_gate(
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
    if permission_held(state, actor, company_id, "tools:admin").await? {
        return Ok(());
    }
    Err(ApiError::forbidden("Permission denied"))
}

async fn log_gateway_activity(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action: &str,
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
            "tool_mcp_gateway",
            &entity_id.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

/// TS `ToolGatewayHttpError` wire shape: `{error, reasonCode}`.
fn gateway_error(status: StatusCode, message: &str, reason_code: &str) -> Response {
    (
        status,
        Json(json!({ "error": message, "reasonCode": reason_code })),
    )
        .into_response()
}

fn slug_segment(value: &str, fallback: &str) -> String {
    let lowered = value.trim().to_lowercase();
    let mut slug = String::with_capacity(lowered.len());
    let mut separated = false;
    for ch in lowered.chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            if separated && !slug.is_empty() {
                slug.push('-');
            }
            separated = false;
            slug.push(ch);
        } else {
            separated = true;
        }
    }
    let truncated: String = slug.chars().take(64).collect();
    let trimmed = truncated.trim_end_matches('-');
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// TS `safeKeyPattern` (`/^[a-z0-9][a-z0-9._:-]*$/i`) + trim/length.
fn valid_safe_key(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.chars().count() > 120 {
        return false;
    }
    let mut chars = trimmed.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | ':' | '-'))
}

fn mint_token_value(token_id: Uuid) -> String {
    let mut secret = [0u8; 32];
    if getrandom::fill(&mut secret).is_err() {
        secret[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        secret[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    format!(
        "pcgw_{token_id}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret)
    )
}

fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn token_prefix(token_id: Uuid) -> String {
    format!("pcgw_{}", &token_id.to_string()[..8])
}

const GATEWAY_NOT_FOUND: (&str, &str) = ("MCP gateway not found", "gateway_not_found");
const GATEWAY_TOKEN_NOT_FOUND: (&str, &str) =
    ("MCP gateway token not found", "gateway_token_not_found");
const GATEWAY_TOKEN_ALREADY_REVEALED: (&str, &str) = (
    "This token's value was already shown once. Issue a new token to get a new value.",
    "gateway_token_already_revealed",
);

fn gateway_not_found_response() -> Response {
    gateway_error(
        StatusCode::NOT_FOUND,
        GATEWAY_NOT_FOUND.0,
        GATEWAY_NOT_FOUND.1,
    )
}

fn gateway_token_not_found_response() -> Response {
    gateway_error(
        StatusCode::NOT_FOUND,
        GATEWAY_TOKEN_NOT_FOUND.0,
        GATEWAY_TOKEN_NOT_FOUND.1,
    )
}

/// TS `toGatewayToken`: public fields only, never hash/value.
fn token_json(row: &ToolMcpGatewayTokenRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "gatewayId": row.gateway_id.to_string(),
        "name": row.name,
        "tokenPrefix": row.token_prefix,
        "subjectType": row.subject_type,
        "subjectId": row.subject_id,
        "clientLabel": row.client_label,
        "ownerNote": row.owner_note,
        "allowedActions": row.allowed_actions,
        "expiresAt": row.expires_at,
        "expiryOverrideReason": row.expiry_override_reason,
        "expiryOverrideByUserId": row.expiry_override_by_user_id,
        "expiryOverrideByAgentId": row.expiry_override_by_agent_id,
        "expiryOverrideAt": row.expiry_override_at,
        "lastUsedAt": row.last_used_at,
        "revokedAt": row.revoked_at,
        "createdByAgentId": row.created_by_agent_id,
        "createdByUserId": row.created_by_user_id,
        "responsibleUserId": row.responsible_user_id,
        "pendingReveal": row.pending_reveal,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

/// TS `gatewayClientSnippets` (services :9418-9501), verbatim shapes.
fn client_snippets(gateway_name: &str, endpoint: &str) -> Value {
    let bearer = "Bearer pcgw_...";
    let named_server = |extra: &str| -> Value {
        let mut server = serde_json::Map::new();
        if !extra.is_empty() {
            server.insert("type".to_owned(), Value::String(extra.to_owned()));
        }
        server.insert("url".to_owned(), Value::String(endpoint.to_owned()));
        server.insert("headers".to_owned(), json!({ "Authorization": bearer }));
        let mut by_name = serde_json::Map::new();
        by_name.insert(gateway_name.to_owned(), Value::Object(server));
        Value::Object(by_name)
    };
    let snippet = |client: &str, label: &str, config: Value, notes: &[&str]| -> Value {
        json!({
            "client": client,
            "label": label,
            "config": config,
            "notes": notes,
        })
    };
    Value::Array(vec![
        snippet(
            "cursor",
            "Cursor",
            json!({ "mcpServers": named_server("") }),
            &["Use the full Paperclip origin before the endpoint path."],
        ),
        snippet(
            "claude_desktop",
            "Claude Desktop",
            json!({ "mcpServers": named_server("") }),
            &["Recent Claude Desktop builds support remote HTTP MCP servers."],
        ),
        snippet(
            "vscode",
            "VS Code",
            json!({ "servers": named_server("http") }),
            &["Place this under your MCP extension or editor MCP settings."],
        ),
        snippet(
            "claude_code",
            "Claude Code",
            json!({
                "command": "claude",
                "args": [
                    "mcp", "add", gateway_name, endpoint,
                    "--header", format!("Authorization: {bearer}"),
                ],
            }),
            &["Use the equivalent remote HTTP MCP add command for your installed version."],
        ),
        snippet(
            "opencode",
            "OpenCode",
            json!({ "mcp": named_server("") }),
            &["Use the full Paperclip origin before the endpoint path."],
        ),
    ])
}

/// TS `toGateway` + `getGatewayWithTokens` expansion.
fn gateway_json(row: &ToolMcpGatewayRow, tokens: &[ToolMcpGatewayTokenRow]) -> Value {
    let endpoint = format!("/mcp/gateways/{}", row.gateway_public_id);
    let display_slug = if row.display_slug.is_empty() {
        row.slug.clone()
    } else {
        row.display_slug.clone()
    };
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "gatewayPublicId": row.gateway_public_id,
        "name": row.name,
        "displaySlug": display_slug,
        "slug": row.slug,
        "description": row.description,
        "status": row.status,
        "profileId": row.profile_id.to_string(),
        "defaultProfileMode": row.default_profile_mode,
        "contextScopeType": row.context_scope_type,
        "contextScopeId": row.context_scope_id,
        "agentId": row.agent_id,
        "projectId": row.project_id,
        "issueId": row.issue_id,
        "approvalIssueId": row.approval_issue_id,
        "endpointPath": endpoint,
        "authConfig": row.auth_config,
        "headerPolicy": row.header_policy,
        "metadataPolicy": row.metadata_policy,
        "onDemandToolsConfig": row.on_demand_tools_config,
        "metadata": row.metadata,
        "createdByAgentId": row.created_by_agent_id,
        "createdByUserId": row.created_by_user_id,
        "archivedAt": row.archived_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "tokens": tokens.iter().map(token_json).collect::<Vec<_>>(),
        "clientSnippets": client_snippets(&row.name, &endpoint),
    })
}

async fn gateway_with_tokens(state: &AppState, row: &ToolMcpGatewayRow) -> Result<Value, ApiError> {
    let tokens = state.store.list_gateway_tokens(row.id).await?;
    Ok(gateway_json(row, &tokens))
}

/// A caller may bind a gateway only to a task or project they can read;
/// a hidden one answers like a foreign one.
async fn assert_named_context_readable(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    project_id: Option<Uuid>,
    issue_ids: [Option<Uuid>; 2],
) -> Result<Option<Response>, ApiError> {
    let scope = require_read_scope(actor)?;
    if let Some(id) = project_id
        && !state.store.project_readable(company_id, &scope, id).await?
    {
        return Ok(Some(gateway_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Gateway project must belong to the company",
            "gateway_project_invalid",
        )));
    }
    let issues: BTreeSet<Uuid> = issue_ids.into_iter().flatten().collect();
    if state
        .store
        .readable_issue_ids(company_id, &scope, &issues)
        .await?
        .len()
        < issues.len()
    {
        return Ok(Some(gateway_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Gateway issue must belong to the company",
            "gateway_issue_invalid",
        )));
    }
    Ok(None)
}

/// Calls through a gateway work on the task and project it is bound to,
/// so handing out its tokens or changing it takes access to those. Its
/// managers see the binding anyway, and this may say what is wrong.
async fn assert_bound_work_readable(
    state: &AppState,
    actor: &Actor,
    gateway: &paperclip_db::ToolMcpGatewayRow,
) -> Result<Option<Response>, ApiError> {
    let named = assert_named_context_readable(
        state,
        actor,
        gateway.company_id,
        gateway.project_id,
        [gateway.issue_id, gateway.approval_issue_id],
    )
    .await?;
    Ok(named.map(|_| {
        gateway_error(
            StatusCode::FORBIDDEN,
            "This gateway works on a task or project you cannot open",
            "gateway_context_not_readable",
        )
    }))
}

/// Whoever manages gateways can always turn one off.
fn only_turns_off(body: &Value) -> bool {
    body.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|key| key == "companyId" || key == "status")
            && matches!(
                fields.get("status").and_then(Value::as_str),
                Some("disabled" | "archived")
            )
    })
}

/// TS `assertGatewayContext` fences (profile/agent/project/issue).
/// Returns `Some(response)` on the first fence failure. Missing
/// agent answers the TS 404 `agent_not_found`; the rest are 422s.
async fn assert_gateway_context(
    state: &AppState,
    company_id: Uuid,
    profile_id: Option<Uuid>,
    agent_id: Option<Uuid>,
    project_id: Option<Uuid>,
    issue_id: Option<Uuid>,
) -> Result<Option<Response>, ApiError> {
    if let Some(profile_id) = profile_id {
        let profile = state.store.find_tool_profile(profile_id).await?;
        match profile {
            Some(profile) if profile.company_id == company_id => {}
            _ => {
                return Ok(Some(gateway_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Gateway profile must belong to the company",
                    "gateway_profile_invalid",
                )));
            }
        }
    }
    if let Some(agent_id) = agent_id {
        match state.store.get_agent(agent_id).await {
            Ok(agent) if agent.company_id == company_id => {}
            Ok(_) => {
                return Ok(Some(gateway_error(
                    StatusCode::NOT_FOUND,
                    "Agent not found for company",
                    "agent_not_found",
                )));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Ok(Some(gateway_error(
                    StatusCode::NOT_FOUND,
                    "Agent not found for company",
                    "agent_not_found",
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(project_id) = project_id {
        match state.store.get_project(project_id).await {
            Ok(project) if project.company_id == company_id => {}
            Ok(_) => {
                return Ok(Some(gateway_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Gateway project must belong to the company",
                    "gateway_project_invalid",
                )));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Ok(Some(gateway_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Gateway project must belong to the company",
                    "gateway_project_invalid",
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
    if let Some(issue_id_required) = issue_id {
        match state.store.get_issue(issue_id_required).await {
            Ok(issue) if issue.company_id == company_id => {
                if let (Some(want), Some(have)) = (project_id, issue.project_id)
                    && want != have
                {
                    return Ok(Some(gateway_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "Gateway issue must belong to the selected project",
                        "gateway_issue_project_mismatch",
                    )));
                }
            }
            Ok(_) => {
                return Ok(Some(gateway_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Gateway issue must belong to the company",
                    "gateway_issue_invalid",
                )));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Ok(Some(gateway_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "Gateway issue must belong to the company",
                    "gateway_issue_invalid",
                )));
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(None)
}

/// Body `companyId` (TS Q3 asymmetry): required string. Returns
/// the string, or a ready 400 response.
fn body_company_id(body: &Value) -> Result<String, Response> {
    match body.get("companyId").and_then(Value::as_str) {
        Some(value) if !value.is_empty() => Ok(value.to_owned()),
        _ => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "companyId is required" })),
        )
            .into_response()),
    }
}

fn trimmed_required(
    object: &serde_json::Map<String, Value>,
    field: &str,
    max_len: usize,
    top_message: &str,
) -> Result<String, ApiError> {
    let raw = object
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::validation(top_message.to_owned()))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > max_len {
        return Err(ApiError::validation(top_message.to_owned()));
    }
    Ok(trimmed.to_owned())
}

fn optional_trimmed(
    object: &serde_json::Map<String, Value>,
    field: &str,
    max_len: usize,
    top_message: &str,
) -> Result<Option<String>, ApiError> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.chars().count() > max_len {
                return Err(ApiError::validation(top_message.to_owned()));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ApiError::validation(top_message.to_owned())),
    }
}

fn optional_uuid(
    object: &serde_json::Map<String, Value>,
    field: &str,
    top_message: &str,
) -> Result<Option<Option<Uuid>>, ApiError> {
    match object.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(raw)) => Uuid::parse_str(raw)
            .map(Some)
            .map(Some)
            .map_err(|_| ApiError::validation(top_message.to_owned())),
        Some(_) => Err(ApiError::validation(top_message.to_owned())),
    }
}

fn required_uuid(
    object: &serde_json::Map<String, Value>,
    field: &str,
    top_message: &str,
) -> Result<Uuid, ApiError> {
    let raw = object
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::validation(top_message.to_owned()))?;
    Uuid::parse_str(raw).map_err(|_| ApiError::validation(top_message.to_owned()))
}

fn optional_enum(
    object: &serde_json::Map<String, Value>,
    field: &str,
    allowed: &[&str],
    top_message: &str,
) -> Result<Option<String>, ApiError> {
    match object.get(field) {
        None => Ok(None),
        Some(Value::String(raw)) if allowed.contains(&raw.as_str()) => Ok(Some(raw.clone())),
        _ => Err(ApiError::validation(top_message.to_owned())),
    }
}

fn default_json(raw: &str) -> Value {
    serde_json::from_str(raw).expect("static default json")
}

fn optional_object_or_default(
    object: &serde_json::Map<String, Value>,
    field: &str,
    default_raw: &str,
    top_message: &str,
) -> Result<Value, ApiError> {
    match object.get(field) {
        None => Ok(default_json(default_raw)),
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        Some(_) => Err(ApiError::validation(top_message.to_owned())),
    }
}

const INVALID_GATEWAY_PAYLOAD: &str = "Invalid gateway payload";
const INVALID_GATEWAY_TOKEN_PAYLOAD: &str = "Invalid gateway token payload";
const TOKEN_SUBJECT_SUPERREFINE: &str = "Public V1 token minting only supports gateway_client subjects; heartbeat_run is runtime-managed, while board_user and agent are reserved for later OAuth/user-bound flows.";

fn gateway_slug_fields(
    object: &serde_json::Map<String, Value>,
) -> Result<Option<String>, ApiError> {
    let slug = match object.get("slug") {
        None => None,
        Some(Value::String(raw)) if valid_safe_key(raw) => Some(raw.trim().to_owned()),
        Some(_) => return Err(ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned())),
    };
    let display_slug = match object.get("displaySlug") {
        None => None,
        Some(Value::String(raw)) if valid_safe_key(raw) => Some(raw.trim().to_owned()),
        Some(_) => return Err(ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned())),
    };
    Ok(display_slug.or(slug))
}

fn metadata_field(
    object: &serde_json::Map<String, Value>,
    top_message: &str,
) -> Result<Value, ApiError> {
    match object.get("metadata") {
        None | Some(Value::Null) => Ok(json!({})),
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        Some(_) => Err(ApiError::validation(top_message.to_owned())),
    }
}

fn description_field(
    object: &serde_json::Map<String, Value>,
    top_message: &str,
) -> Result<Option<String>, ApiError> {
    match object.get("description") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(raw)) if raw.chars().count() <= 4000 => Ok(Some(raw.clone())),
        Some(_) => Err(ApiError::validation(top_message.to_owned())),
    }
}

fn parse_create_gateway(
    body: &Value,
    created_by_user_id: String,
) -> Result<NewToolMcpGateway, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?;
    let name = trimmed_required(object, "name", 160, INVALID_GATEWAY_PAYLOAD)?;
    let slug = gateway_slug_fields(object)?.unwrap_or_else(|| slug_segment(&name, "gateway"));
    Ok(NewToolMcpGateway {
        name,
        slug: slug.clone(),
        display_slug: slug,
        description: description_field(object, INVALID_GATEWAY_PAYLOAD)?,
        status: "active".to_owned(),
        profile_id: required_uuid(object, "profileId", INVALID_GATEWAY_PAYLOAD)?,
        default_profile_mode: optional_enum(
            object,
            "defaultProfileMode",
            &GATEWAY_PROFILE_MODES,
            INVALID_GATEWAY_PAYLOAD,
        )?
        .unwrap_or_else(|| "gateway_only".to_owned()),
        context_scope_type: optional_enum(
            object,
            "contextScopeType",
            &GATEWAY_CONTEXT_SCOPES,
            INVALID_GATEWAY_PAYLOAD,
        )?
        .unwrap_or_else(|| "none".to_owned()),
        context_scope_id: optional_trimmed(object, "contextScopeId", 200, INVALID_GATEWAY_PAYLOAD)?,
        agent_id: optional_uuid(object, "agentId", INVALID_GATEWAY_PAYLOAD)?.flatten(),
        project_id: optional_uuid(object, "projectId", INVALID_GATEWAY_PAYLOAD)?.flatten(),
        issue_id: optional_uuid(object, "issueId", INVALID_GATEWAY_PAYLOAD)?.flatten(),
        approval_issue_id: optional_uuid(object, "approvalIssueId", INVALID_GATEWAY_PAYLOAD)?
            .flatten(),
        auth_config: optional_object_or_default(
            object,
            "authConfig",
            DEFAULT_AUTH_CONFIG,
            INVALID_GATEWAY_PAYLOAD,
        )?,
        header_policy: optional_object_or_default(
            object,
            "headerPolicy",
            DEFAULT_HEADER_POLICY,
            INVALID_GATEWAY_PAYLOAD,
        )?,
        metadata_policy: optional_object_or_default(
            object,
            "metadataPolicy",
            DEFAULT_METADATA_POLICY,
            INVALID_GATEWAY_PAYLOAD,
        )?,
        on_demand_tools_config: optional_object_or_default(
            object,
            "onDemandToolsConfig",
            DEFAULT_ON_DEMAND_TOOLS_CONFIG,
            INVALID_GATEWAY_PAYLOAD,
        )?,
        metadata: metadata_field(object, INVALID_GATEWAY_PAYLOAD)?,
        created_by_agent_id: None,
        created_by_user_id: Some(created_by_user_id),
    })
}

fn parse_update_gateway(body: &Value) -> Result<ToolMcpGatewayPatch, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?;
    let mut patch = ToolMcpGatewayPatch::default();
    let mut any = false;
    if object.contains_key("name") {
        patch.name = Some(trimmed_required(
            object,
            "name",
            160,
            INVALID_GATEWAY_PAYLOAD,
        )?);
        any = true;
    }
    if object.contains_key("slug") || object.contains_key("displaySlug") {
        let slug = gateway_slug_fields(object)?
            .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?;
        patch.slug = Some(slug.clone());
        patch.display_slug = Some(slug);
        any = true;
    }
    if object.contains_key("description") {
        patch.description = Some(description_field(object, INVALID_GATEWAY_PAYLOAD)?);
        any = true;
    }
    if object.contains_key("status") {
        patch.status = Some(
            optional_enum(object, "status", &GATEWAY_STATUSES, INVALID_GATEWAY_PAYLOAD)?
                .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?,
        );
        any = true;
    }
    if object.contains_key("profileId") {
        patch.profile_id = Some(required_uuid(object, "profileId", INVALID_GATEWAY_PAYLOAD)?);
        any = true;
    }
    if object.contains_key("defaultProfileMode") {
        patch.default_profile_mode = Some(
            optional_enum(
                object,
                "defaultProfileMode",
                &GATEWAY_PROFILE_MODES,
                INVALID_GATEWAY_PAYLOAD,
            )?
            .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?,
        );
        any = true;
    }
    if object.contains_key("contextScopeType") {
        patch.context_scope_type = Some(
            optional_enum(
                object,
                "contextScopeType",
                &GATEWAY_CONTEXT_SCOPES,
                INVALID_GATEWAY_PAYLOAD,
            )?
            .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()))?,
        );
        any = true;
    }
    if object.contains_key("contextScopeId") {
        patch.context_scope_id = Some(optional_trimmed(
            object,
            "contextScopeId",
            200,
            INVALID_GATEWAY_PAYLOAD,
        )?);
        any = true;
    }
    if object.contains_key("agentId") {
        patch.agent_id = optional_uuid(object, "agentId", INVALID_GATEWAY_PAYLOAD)?;
        any = true;
    }
    if object.contains_key("projectId") {
        patch.project_id = optional_uuid(object, "projectId", INVALID_GATEWAY_PAYLOAD)?;
        any = true;
    }
    if object.contains_key("issueId") {
        patch.issue_id = optional_uuid(object, "issueId", INVALID_GATEWAY_PAYLOAD)?;
        any = true;
    }
    if object.contains_key("approvalIssueId") {
        patch.approval_issue_id =
            optional_uuid(object, "approvalIssueId", INVALID_GATEWAY_PAYLOAD)?;
        any = true;
    }
    for (field, target) in [
        ("authConfig", &mut patch.auth_config),
        ("headerPolicy", &mut patch.header_policy),
        ("metadataPolicy", &mut patch.metadata_policy),
        ("onDemandToolsConfig", &mut patch.on_demand_tools_config),
    ] {
        if object.contains_key(field) {
            match object.get(field) {
                Some(value @ Value::Object(_)) => {
                    *target = Some(value.clone());
                    any = true;
                }
                _ => return Err(ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned())),
            }
        }
    }
    if object.contains_key("metadata") {
        patch.metadata = Some(metadata_field(object, INVALID_GATEWAY_PAYLOAD)?);
        any = true;
    }
    if !any {
        return Err(ApiError::validation(INVALID_GATEWAY_PAYLOAD.to_owned()));
    }
    Ok(patch)
}

struct ParsedGatewayToken {
    name: String,
    subject_id: Option<String>,
    client_label: String,
    owner_note: String,
    allowed_actions: Value,
    expires_at: Option<String>,
    expiry_override_reason: Option<String>,
}

fn parse_expiry(raw: &str) -> Result<String, ApiError> {
    let invalid = || ApiError::validation(INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned());
    let moment = OffsetDateTime::parse(raw, &Rfc3339).ok().or_else(|| {
        time::Date::parse(raw, &time::format_description::well_known::Iso8601::DATE)
            .ok()
            .and_then(|date| date.with_hms(0, 0, 0).ok())
            .map(|naive| naive.assume_utc())
    });
    let moment = moment.ok_or_else(invalid)?;
    moment.format(&Rfc3339).map_err(|_| invalid())
}

fn parse_create_token(body: &Value) -> Result<ParsedGatewayToken, ApiError> {
    let object = body
        .as_object()
        .ok_or_else(|| ApiError::validation(INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned()))?;
    let name = trimmed_required(object, "name", 160, INVALID_GATEWAY_TOKEN_PAYLOAD)?;
    if let Some(subject) = object.get("subjectType") {
        match subject {
            Value::String(raw) if raw == "gateway_client" => {}
            Value::String(raw)
                if ["heartbeat_run", "board_user", "agent"].contains(&raw.as_str()) =>
            {
                return Err(ApiError::validation(TOKEN_SUBJECT_SUPERREFINE.to_owned()));
            }
            _ => {
                return Err(ApiError::validation(
                    INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned(),
                ));
            }
        }
    }
    let subject_id = optional_trimmed(object, "subjectId", 240, INVALID_GATEWAY_TOKEN_PAYLOAD)?;
    let client_label = trimmed_required(object, "clientLabel", 160, INVALID_GATEWAY_TOKEN_PAYLOAD)?;
    let owner_note = match object.get("ownerNote") {
        None => String::new(),
        Some(Value::String(raw)) if raw.trim().chars().count() <= 1000 => raw.trim().to_owned(),
        Some(_) => {
            return Err(ApiError::validation(
                INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned(),
            ));
        }
    };
    let allowed_actions = match object.get("allowedActions") {
        None => json!(GATEWAY_TOKEN_ACTIONS),
        Some(Value::Array(items))
            if !items.is_empty()
                && items.len() <= GATEWAY_TOKEN_ACTIONS.len()
                && items.iter().all(|item| {
                    item.as_str()
                        .is_some_and(|action| GATEWAY_TOKEN_ACTIONS.contains(&action))
                }) =>
        {
            Value::Array(items.clone())
        }
        Some(_) => {
            return Err(ApiError::validation(
                INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned(),
            ));
        }
    };
    let expiry_override_reason = optional_trimmed(
        object,
        "expiryOverrideReason",
        1000,
        INVALID_GATEWAY_TOKEN_PAYLOAD,
    )?;
    let expires_at = match object.get("expiresAt") {
        None => None,
        Some(Value::Null) => {
            if expiry_override_reason.is_none() {
                return Err(ApiError::validation(
                    "Non-expiring gateway tokens require an override reason.".to_owned(),
                ));
            }
            None
        }
        Some(Value::String(raw)) => Some(parse_expiry(raw.trim())?),
        Some(_) => {
            return Err(ApiError::validation(
                INVALID_GATEWAY_TOKEN_PAYLOAD.to_owned(),
            ));
        }
    };
    Ok(ParsedGatewayToken {
        name,
        subject_id,
        client_label,
        owner_note,
        allowed_actions,
        expires_at,
        expiry_override_reason,
    })
}

fn created_json(value: Value) -> Response {
    (StatusCode::CREATED, Json(value)).into_response()
}

fn ok_json(value: Value) -> Response {
    Json(value).into_response()
}

async fn list_gateways(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    // As in TS, only for whoever manages them: a gateway names the task
    // and project it is bound to (D81).
    gateway_mutation_gate(&state, &actor, cid, "resource not found").await?;
    let rows = state.store.list_named_gateways(cid).await?;
    let mut gateways = Vec::with_capacity(rows.len());
    for row in &rows {
        gateways.push(gateway_with_tokens(&state, row).await?);
    }
    Ok(ok_json(json!({ "gateways": gateways })))
}

async fn create_gateway(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let cid = path_uuid(&cid)?;
    gateway_mutation_gate(&state, &actor, cid, "resource not found").await?;
    let parsed = parse_create_gateway(&body, board_actor_id(&actor))?;
    if let Some(response) = assert_named_context_readable(
        &state,
        &actor,
        cid,
        parsed.project_id,
        [parsed.issue_id, parsed.approval_issue_id],
    )
    .await?
    {
        return Ok(response);
    }
    if let Some(response) = assert_gateway_context(
        &state,
        cid,
        Some(parsed.profile_id),
        parsed.agent_id,
        parsed.project_id,
        parsed.issue_id,
    )
    .await?
    {
        return Ok(response);
    }
    let created = state.store.create_named_gateway(cid, &parsed).await?;
    // Legacy audit row (TS `writeAudit` on create; plan Q9). The
    // synthetic session of TS is W3-22 territory; the gateway FK
    // columns carry the identity here.
    state
        .store
        .insert_audit_event(
            cid,
            &NewToolAccessAuditEvent {
                gateway_id: Some(created.id),
                gateway_token_id: None,
                gateway_public_id: Some(created.gateway_public_id.clone()),
                client_name: None,
                correlation_id: None,
                connection_id: None,
                catalog_entry_id: None,
                actor_type: "user".to_owned(),
                actor_id: Some(board_actor_id(&actor)),
                action: "tool_gateway.session_created".to_owned(),
                outcome: "success".to_owned(),
                reason_code: Some("named_gateway_created".to_owned()),
                details: json!({
                    "decision": "allow",
                    "reasonCode": "named_gateway_created",
                    "gatewayId": created.id.to_string(),
                    "gatewayName": created.name,
                    "profileId": created.profile_id.to_string(),
                }),
            },
        )
        .await?;
    log_gateway_activity(
        &state,
        &actor,
        cid,
        "tool_gateway.created",
        created.id,
        json!({ "profileId": created.profile_id.to_string() }),
    )
    .await?;
    Ok(created_json(gateway_with_tokens(&state, &created).await?))
}

async fn patch_gateway(
    State(state): State<AppState>,
    actor: Actor,
    Path(gateway_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_raw = match body_company_id(&body) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let Ok(cid) = Uuid::parse_str(&company_raw) else {
        return Ok(gateway_not_found_response());
    };
    gateway_mutation_gate(&state, &actor, cid, GATEWAY_NOT_FOUND.0).await?;
    let parsed = parse_update_gateway(&body)?;
    let Ok(gid) = Uuid::parse_str(&gateway_id) else {
        return Ok(gateway_not_found_response());
    };
    let Some(existing) = state.store.get_gateway_in_company(cid, gid).await? else {
        return Ok(gateway_not_found_response());
    };
    if !only_turns_off(&body)
        && let Some(response) = assert_bound_work_readable(&state, &actor, &existing).await?
    {
        return Ok(response);
    }
    if let Some(response) = assert_named_context_readable(
        &state,
        &actor,
        cid,
        parsed
            .project_id
            .flatten()
            .filter(|id| existing.project_id != Some(*id)),
        [
            parsed
                .issue_id
                .flatten()
                .filter(|id| existing.issue_id != Some(*id)),
            parsed
                .approval_issue_id
                .flatten()
                .filter(|id| existing.approval_issue_id != Some(*id)),
        ],
    )
    .await?
    {
        return Ok(response);
    }
    let merged_profile = parsed.profile_id.unwrap_or(existing.profile_id);
    let merged_agent = match parsed.agent_id {
        None => existing.agent_id,
        Some(value) => value,
    };
    let merged_project = match parsed.project_id {
        None => existing.project_id,
        Some(value) => value,
    };
    let merged_issue = match parsed.issue_id {
        None => existing.issue_id,
        Some(value) => value,
    };
    if let Some(response) = assert_gateway_context(
        &state,
        cid,
        Some(merged_profile),
        merged_agent,
        merged_project,
        merged_issue,
    )
    .await?
    {
        return Ok(response);
    }
    let Some(updated) = state.store.update_named_gateway(cid, gid, &parsed).await? else {
        return Ok(gateway_not_found_response());
    };
    log_gateway_activity(
        &state,
        &actor,
        cid,
        "tool_gateway.updated",
        updated.id,
        json!({
            "profileId": updated.profile_id.to_string(),
            "status": updated.status,
        }),
    )
    .await?;
    Ok(ok_json(gateway_with_tokens(&state, &updated).await?))
}

async fn create_token(
    State(state): State<AppState>,
    actor: Actor,
    Path(gateway_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_raw = match body_company_id(&body) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let Ok(cid) = Uuid::parse_str(&company_raw) else {
        return Ok(gateway_not_found_response());
    };
    gateway_mutation_gate(&state, &actor, cid, GATEWAY_NOT_FOUND.0).await?;
    let Ok(gid) = Uuid::parse_str(&gateway_id) else {
        return Ok(gateway_not_found_response());
    };
    let parsed = parse_create_token(&body)?;
    let Some(gateway) = state.store.get_gateway_in_company(cid, gid).await? else {
        return Ok(gateway_not_found_response());
    };
    if let Some(response) = assert_bound_work_readable(&state, &actor, &gateway).await? {
        return Ok(response);
    }
    let token_id = Uuid::new_v4();
    let value = mint_token_value(token_id);
    let has_override_reason = parsed.expiry_override_reason.is_some();
    let row = state
        .store
        .insert_gateway_token(
            cid,
            token_id,
            &NewToolMcpGatewayToken {
                gateway_id: gid,
                name: parsed.name,
                token_hash: hash_token(&value),
                token_prefix: token_prefix(token_id),
                subject_type: "gateway_client".to_owned(),
                subject_id: parsed.subject_id,
                client_label: parsed.client_label,
                responsible_user_id: None,
                owner_note: parsed.owner_note,
                pending_reveal: false,
                allowed_actions: parsed.allowed_actions,
                expires_at: parsed.expires_at,
                expiry_override_reason: parsed.expiry_override_reason,
                expiry_override_by_user_id: has_override_reason.then(|| board_actor_id(&actor)),
                expiry_override_by_agent_id: None,
                created_by_agent_id: None,
                created_by_user_id: Some(board_actor_id(&actor)),
            },
        )
        .await?;
    log_gateway_activity(
        &state,
        &actor,
        cid,
        "tool_gateway.token_created",
        gid,
        json!({
            "tokenId": row.id.to_string(),
            "subjectType": row.subject_type,
            "allowedActions": row.allowed_actions,
        }),
    )
    .await?;
    let mut created = token_json(&row);
    if let Some(object) = created.as_object_mut() {
        object.insert("token".to_owned(), Value::String(value));
    }
    Ok(created_json(created))
}

fn token_expired(row: &ToolMcpGatewayTokenRow) -> bool {
    let Some(expires_at) = &row.expires_at else {
        return false;
    };
    match OffsetDateTime::parse(expires_at, &Rfc3339) {
        Ok(moment) => moment <= OffsetDateTime::now_utc(),
        Err(_) => {
            let now = OffsetDateTime::now_utc()
                .format(&Rfc3339)
                .unwrap_or_default();
            expires_at.as_str() <= now.as_str()
        }
    }
}

async fn reveal_token(
    State(state): State<AppState>,
    actor: Actor,
    Path(token_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_raw = match body_company_id(&body) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    if !is_board_person(&actor) {
        return Ok(gateway_error(
            StatusCode::FORBIDDEN,
            "Final: only a person can reveal a gateway client token value, on the gateway's Tokens page. Do not ask for or repeat token values in chat.",
            "gateway_token_requires_person",
        ));
    }
    let Ok(cid) = Uuid::parse_str(&company_raw) else {
        return Ok(gateway_token_not_found_response());
    };
    gateway_mutation_gate(&state, &actor, cid, GATEWAY_TOKEN_NOT_FOUND.0).await?;
    let Ok(tid) = Uuid::parse_str(&token_id) else {
        return Ok(gateway_token_not_found_response());
    };
    let Some(existing) = state.store.get_gateway_token_in_company(cid, tid).await? else {
        return Ok(gateway_token_not_found_response());
    };
    if !existing.pending_reveal {
        return Ok(gateway_error(
            StatusCode::CONFLICT,
            GATEWAY_TOKEN_ALREADY_REVEALED.0,
            GATEWAY_TOKEN_ALREADY_REVEALED.1,
        ));
    }
    if existing.revoked_at.is_some() {
        return Ok(gateway_error(
            StatusCode::CONFLICT,
            "This token was revoked before its value was revealed.",
            "gateway_token_revoked",
        ));
    }
    if token_expired(&existing) {
        return Ok(gateway_error(
            StatusCode::CONFLICT,
            "This token expired before its value was revealed. Create a new token instead.",
            "gateway_token_expired",
        ));
    }
    if let Some(responsible) = &existing.responsible_user_id
        && responsible != &board_actor_id(&actor)
    {
        return Ok(gateway_error(
            StatusCode::FORBIDDEN,
            "Only the person this agent-created token acts for can reveal its value.",
            "gateway_token_reveal_requires_responsible_person",
        ));
    }
    if let Some(gateway) = state
        .store
        .get_gateway_in_company(cid, existing.gateway_id)
        .await?
        && let Some(response) = assert_bound_work_readable(&state, &actor, &gateway).await?
    {
        return Ok(response);
    }
    let value = mint_token_value(existing.id);
    let Some(row) = state
        .store
        .claim_gateway_token_reveal(cid, tid, &hash_token(&value))
        .await?
    else {
        return Ok(gateway_error(
            StatusCode::CONFLICT,
            GATEWAY_TOKEN_ALREADY_REVEALED.0,
            GATEWAY_TOKEN_ALREADY_REVEALED.1,
        ));
    };
    log_gateway_activity(
        &state,
        &actor,
        cid,
        "tool_gateway.token_revealed",
        row.gateway_id,
        json!({ "tokenId": row.id.to_string() }),
    )
    .await?;
    let mut revealed = token_json(&row);
    if let Some(object) = revealed.as_object_mut() {
        object.insert("token".to_owned(), Value::String(value));
    }
    Ok(ok_json(revealed))
}

async fn revoke_token(
    State(state): State<AppState>,
    actor: Actor,
    Path(token_id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Response, ApiError> {
    let company_raw = match body_company_id(&body) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let Ok(cid) = Uuid::parse_str(&company_raw) else {
        return Ok(gateway_token_not_found_response());
    };
    gateway_mutation_gate(&state, &actor, cid, GATEWAY_TOKEN_NOT_FOUND.0).await?;
    let Ok(tid) = Uuid::parse_str(&token_id) else {
        return Ok(gateway_token_not_found_response());
    };
    let Some(row) = state.store.revoke_gateway_token(cid, tid).await? else {
        return Ok(gateway_token_not_found_response());
    };
    log_gateway_activity(
        &state,
        &actor,
        cid,
        "tool_gateway.token_revoked",
        row.gateway_id,
        json!({ "tokenId": row.id.to_string() }),
    )
    .await?;
    Ok(ok_json(token_json(&row)))
}

// -- MCP protocol outlet (W3-21 step 5; plan Q6/Q7) -----
//
// Live upstream dispatch, sessions/invocations/approvals, delegated
// live re-authorization (U12), on-demand virtual tools, bounded-name
// alias resolution, and run-context traversal for heartbeat_run
// tokens are W3-22 territory. Recorded step-5 divergences:
// - tools/call allow runs the consuming decide, then returns the
//   200 tool_error envelope (no dispatch, no invocation rows).
// - require_approval surfaces as the TS 403 policy error
//   (plan Q7 had picked a 409 stub; the TS body at
//   `policyErrorStatus` is 403 for every non-rate decision).
// - Synthetic context tools/direct context methods return empty
//   resource/prompt lists; reads/gets 404 `mcp_*_not_found`
//   (no assigned-connection substrate yet).
// - Descriptors come from stored catalog entries + connections
//   (no builtin/plugin tools, no google/github/slack virtual
//   tools, no sign-in-required filtering).
// - Protocol counters cap at the limit (store op semantics);
//   TS counts past the limit. Audit `requestCount` differs there.
// - tool_error allow text is house-chosen (below).

const TOOL_APPROVAL_DESCRIPTION_SUFFIX: &str = "Requires human approval: calling it posts an approval card on your task and you will be woken with the result once decided.";
const MAX_GATEWAY_TOOL_NAME_LENGTH: usize = 128 - 25;

#[derive(Debug)]
struct ProtocolError {
    status: StatusCode,
    message: String,
    reason_code: String,
    details: Value,
}

impl ProtocolError {
    fn new(status: StatusCode, message: &str, reason_code: &str, details: Value) -> Self {
        Self {
            status,
            message: message.to_owned(),
            reason_code: reason_code.to_owned(),
            details,
        }
    }

    fn render(&self, id: &Value) -> Response {
        let code = if self.status.as_u16() >= 500 {
            -32603
        } else {
            -32000
        };
        let mut data = serde_json::Map::new();
        data.insert(
            "reasonCode".to_owned(),
            Value::String(self.reason_code.clone()),
        );
        if let Some(rest) = self.details.as_object() {
            for (key, value) in rest {
                data.insert(key.clone(), value.clone());
            }
        }
        (
            self.status,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": code,
                    "message": self.message,
                    "data": Value::Object(data),
                },
            })),
        )
            .into_response()
    }
}

enum ProtoErr {
    Api(ApiError),
    Protocol(ProtocolError),
}

impl From<ApiError> for ProtoErr {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<paperclip_db::StoreError> for ProtoErr {
    fn from(error: paperclip_db::StoreError) -> Self {
        Self::Api(error.into())
    }
}

type ProtoResult<T> = Result<T, ProtoErr>;

fn jsonrpc_result(id: &Value, result: Value) -> Response {
    Json(json!({ "jsonrpc": "2.0", "id": id, "result": result })).into_response()
}

fn jsonrpc_error(id: &Value, status: StatusCode, code: i64, message: &str) -> Response {
    (
        status,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })),
    )
        .into_response()
}

#[derive(Clone, Copy)]
enum GatewayLocator {
    Id,
    PublicId,
}

#[derive(Debug, Default)]
struct ClientMeta {
    client_name: Option<String>,
    correlation_id: Option<String>,
    user_agent: Option<String>,
}

fn safe_header_value(headers: &HeaderMap, name: &str, max_len: usize) -> Option<String> {
    let joined: Vec<String> = headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    if joined.is_empty() {
        return None;
    }
    let raw = joined.join(", ");
    let sanitized: String = raw
        .chars()
        .map(|ch| {
            if matches!(ch, '\r' | '\n' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let trimmed = sanitized.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.chars().take(max_len).collect())
    }
}

impl ClientMeta {
    fn from_headers(headers: &HeaderMap) -> Self {
        Self {
            client_name: safe_header_value(headers, "x-paperclip-client-name", 120)
                .or_else(|| safe_header_value(headers, "mcp-client-name", 120)),
            correlation_id: safe_header_value(headers, "x-request-id", 120)
                .or_else(|| safe_header_value(headers, "x-correlation-id", 120)),
            user_agent: safe_header_value(headers, "user-agent", 200),
        }
    }

    fn audit_fields(&self) -> Value {
        json!({
            "clientName": self.client_name,
            "correlationId": self.correlation_id,
            "userAgent": self.user_agent,
        })
    }
}

fn bearer_from_headers(headers: &HeaderMap) -> Option<String> {
    let value = headers.get("authorization")?.to_str().ok()?.trim();
    let (scheme, rest) = value.split_once(char::is_whitespace)?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_owned())
    }
}

/// TS `namedGatewayTokenId`: `pcgw_<uuid>.<base64url>` locator.
fn named_token_id(token: &str) -> Option<String> {
    let rest = token.strip_prefix("pcgw_")?;
    let (id, secret) = rest.split_once('.')?;
    if secret.is_empty()
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    let parsed = uuid::Uuid::parse_str(id).ok()?;
    // TS pattern allows 36 chars of hex/dashes; the uuid parse is
    // the stricter house equivalent (ids we mint always parse).
    if id.len() != 36 {
        return None;
    }
    Some(parsed.to_string())
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

fn iso_ms(millis: i64) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(millis as i128 * 1_000_000)
        .ok()
        .and_then(|moment| moment.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn window_bounds(now: i64, window_ms: i64) -> (String, String, i64) {
    let start = now.div_euclid(window_ms) * window_ms;
    let reset = start + window_ms;
    (iso_ms(start), iso_ms(reset), (reset - now).max(0))
}

#[derive(Clone, Copy)]
struct LimitCfg {
    window_ms: i64,
    max: i64,
}

fn env_limit(window_name: &str, limit_name: &str, window_ms: i64, max: i64) -> LimitCfg {
    let positive = |name: &str, fallback: i64| -> i64 {
        std::env::var(name)
            .ok()
            .and_then(|raw| raw.trim().parse::<i64>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(fallback)
    };
    LimitCfg {
        window_ms: positive(window_name, window_ms),
        max: positive(limit_name, max),
    }
}

fn auth_failure_limit() -> LimitCfg {
    env_limit(
        "PAPERCLIP_MCP_GATEWAY_AUTH_FAILURE_WINDOW_MS",
        "PAPERCLIP_MCP_GATEWAY_AUTH_FAILURE_LIMIT",
        5 * 60 * 1000,
        20,
    )
}

fn token_request_limit() -> LimitCfg {
    env_limit(
        "PAPERCLIP_MCP_GATEWAY_TOKEN_REQUEST_WINDOW_MS",
        "PAPERCLIP_MCP_GATEWAY_TOKEN_REQUEST_LIMIT",
        60 * 1000,
        120,
    )
}

fn gateway_request_limit() -> LimitCfg {
    env_limit(
        "PAPERCLIP_MCP_GATEWAY_REQUEST_WINDOW_MS",
        "PAPERCLIP_MCP_GATEWAY_REQUEST_LIMIT",
        60 * 1000,
        300,
    )
}

fn session_setup_limit() -> LimitCfg {
    env_limit(
        "PAPERCLIP_MCP_GATEWAY_SESSION_SETUP_WINDOW_MS",
        "PAPERCLIP_MCP_GATEWAY_SESSION_SETUP_LIMIT",
        60 * 1000,
        30,
    )
}

/// Consume one protocol counter. Returns (limited, count,
/// retry_after_ms). The store caps counting at the limit, so a
/// limited verdict reports `count == limit` (TS counts past it).
async fn consume_protocol_limit(
    state: &AppState,
    company_id: Uuid,
    key: &str,
    cfg: LimitCfg,
) -> ProtoResult<(bool, i64, i64)> {
    let (window_start, reset_at, retry_after_ms) = window_bounds(now_ms(), cfg.window_ms);
    let consumed = state
        .store
        .consume_gateway_rate_counter(
            company_id,
            key,
            &window_start,
            cfg.window_ms,
            cfg.max,
            &reset_at,
        )
        .await?;
    Ok(match consumed {
        Some(count) => (false, count, retry_after_ms),
        None => (true, cfg.max, retry_after_ms),
    })
}

struct GatewaySession {
    company_id: Uuid,
    gateway_id: Uuid,
    gateway_public_id: String,
    gateway_token_id: Uuid,
    agent_id: Option<Uuid>,
    run_id: Option<Uuid>,
    issue_id: Option<Uuid>,
    project_id: Option<Uuid>,
    originating_agent_id: Option<Uuid>,
    responsible_user_id: Option<String>,
    client_subject_type: Option<String>,
    client_subject_id: Option<String>,
    client_name: Option<String>,
    correlation_id: Option<String>,
    allowed_actions: Vec<String>,
    actor_type: String,
    actor_id: String,
}

#[allow(clippy::too_many_arguments)]
async fn protocol_audit(
    state: &AppState,
    company_id: Uuid,
    gateway_id: Option<Uuid>,
    gateway_token_id: Option<Uuid>,
    gateway_public_id: Option<String>,
    meta: &ClientMeta,
    actor_type: &str,
    actor_id: &str,
    action: &str,
    outcome: &str,
    reason_code: Option<&str>,
    details: Value,
) -> ProtoResult<()> {
    state
        .store
        .insert_audit_event(
            company_id,
            &NewToolAccessAuditEvent {
                gateway_id,
                gateway_token_id,
                gateway_public_id,
                client_name: meta.client_name.clone(),
                correlation_id: meta.correlation_id.clone(),
                connection_id: None,
                catalog_entry_id: None,
                actor_type: actor_type.to_owned(),
                actor_id: Some(actor_id.to_owned()),
                action: action.to_owned(),
                outcome: outcome.to_owned(),
                reason_code: reason_code.map(str::to_owned),
                details,
            },
        )
        .await?;
    Ok(())
}

const AUTH_FAILURE_MESSAGE: &str = "Gateway bearer token is expired or invalid";

async fn record_auth_failure(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    reason_code: &str,
    meta: &ClientMeta,
) -> Result<ProtocolError, ApiError> {
    let gateway = match locator_kind {
        GatewayLocator::Id => match Uuid::parse_str(locator_value) {
            Ok(id) => state.store.get_gateway_by_id(id).await?,
            Err(_) => None,
        },
        GatewayLocator::PublicId => state.store.get_gateway_by_public_id(locator_value).await?,
    };
    let Some(gateway) = gateway else {
        return Ok(ProtocolError::new(
            StatusCode::UNAUTHORIZED,
            AUTH_FAILURE_MESSAGE,
            reason_code,
            json!({}),
        ));
    };
    let gateway_key = match locator_kind {
        GatewayLocator::Id => format!("id:{locator_value}"),
        GatewayLocator::PublicId => format!("public:{locator_value}"),
    };
    let token_key = match named_token_id(bearer) {
        Some(id) => format!("id:{id}"),
        None => format!("hash:{}", &hash_token(bearer)[..24]),
    };
    let cfg = auth_failure_limit();
    let (gateway_limited, gateway_count, gateway_retry) = consume_protocol_limit(
        state,
        gateway.company_id,
        &format!("mcp_gateway_auth_failure:gateway:{gateway_key}"),
        cfg,
    )
    .await
    .map_err(|err| match err {
        ProtoErr::Api(api) => api,
        ProtoErr::Protocol(err) => ApiError::internal(err.message),
    })?;
    let (token_limited, token_count, token_retry) = consume_protocol_limit(
        state,
        gateway.company_id,
        &format!("mcp_gateway_auth_failure:token:{gateway_key}:{token_key}"),
        cfg,
    )
    .await
    .map_err(|err| match err {
        ProtoErr::Api(api) => api,
        ProtoErr::Protocol(err) => ApiError::internal(err.message),
    })?;
    if gateway_limited || token_limited {
        let (limiter_key_class, count) = if gateway_limited {
            ("gateway_auth", gateway_count)
        } else {
            ("token_auth", token_count)
        };
        let retry_after_ms = gateway_retry.max(token_retry);
        let mut details = json!({
            "decision": "deny",
            "reasonCode": "gateway_auth_throttled",
            "reasonText": "The MCP gateway authentication attempt was throttled after repeated failures.",
            "limiterKeyClass": limiter_key_class,
            "failedReasonCode": reason_code,
            "requestCount": count,
            "limit": cfg.max,
            "windowMs": cfg.window_ms,
            "retryAfterMs": retry_after_ms,
            "gatewayId": gateway.id.to_string(),
            "gatewayPublicId": gateway.gateway_public_id,
            "tokenPrefix": token_prefix_from_bearer(bearer),
        });
        if let (Some(map), Some(fields)) =
            (details.as_object_mut(), meta.audit_fields().as_object())
        {
            for (key, value) in fields {
                map.insert(key.clone(), value.clone());
            }
        }
        protocol_audit(
            state,
            gateway.company_id,
            Some(gateway.id),
            None,
            Some(gateway.gateway_public_id.clone()),
            meta,
            "system",
            &gateway.id.to_string(),
            "tool_gateway.session_rejected",
            "denied",
            Some("gateway_auth_throttled"),
            details,
        )
        .await
        .map_err(|err| match err {
            ProtoErr::Api(api) => api,
            ProtoErr::Protocol(err) => ApiError::internal(err.message),
        })?;
        return Ok(ProtocolError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "MCP gateway authentication was throttled",
            "gateway_auth_throttled",
            json!({
                "reasonText": "The MCP gateway authentication attempt was throttled after repeated failures.",
                "retryAfterMs": retry_after_ms,
            }),
        ));
    }
    Ok(ProtocolError::new(
        StatusCode::UNAUTHORIZED,
        AUTH_FAILURE_MESSAGE,
        reason_code,
        json!({}),
    ))
}

fn token_prefix_from_bearer(token: &str) -> String {
    match named_token_id(token) {
        Some(id) => format!("pcgw_{}", &id[..8]),
        None if token.starts_with("pcgw_") => "pcgw_malformed".to_owned(),
        None => "unknown".to_owned(),
    }
}

fn normalize_token_actions(value: &Value) -> Vec<String> {
    let known: Vec<String> = GATEWAY_TOKEN_ACTIONS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    let filtered: Vec<String> = match value {
        Value::Array(items) => items
            .iter()
            .filter_map(Value::as_str)
            .filter(|action| GATEWAY_TOKEN_ACTIONS.contains(action))
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    };
    if filtered.is_empty() { known } else { filtered }
}

fn is_hex_digest_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn metadata_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

/// TS `assertNamedGatewayProtocolLimit` at session build: token
/// counter first, then gateway counter; both consume even when
/// the first already limits (TS order and short-circuit point:
/// token limited throws before the gateway consume... matching
/// TS, the gateway counter is consumed only when token passes).
async fn assert_protocol_limits(
    state: &AppState,
    session: &GatewaySession,
    method: &str,
    meta: &ClientMeta,
) -> ProtoResult<()> {
    let action = if method == "initialize" {
        "session_setup"
    } else {
        method
    };
    let (token_cfg, gateway_cfg) = if method == "initialize" {
        (session_setup_limit(), session_setup_limit())
    } else {
        (token_request_limit(), gateway_request_limit())
    };
    let token_key = format!(
        "mcp_gateway_protocol:token:{}:{action}",
        session.gateway_token_id
    );
    let (limited, count, retry_after_ms) =
        consume_protocol_limit(state, session.company_id, &token_key, token_cfg).await?;
    if limited {
        return rate_limited_error(
            state,
            session,
            method,
            action,
            "token",
            count,
            token_cfg,
            retry_after_ms,
            meta,
        )
        .await;
    }
    let gateway_key = format!(
        "mcp_gateway_protocol:gateway:{}:{action}",
        session.gateway_id
    );
    let (limited, count, retry_after_ms) =
        consume_protocol_limit(state, session.company_id, &gateway_key, gateway_cfg).await?;
    if limited {
        return rate_limited_error(
            state,
            session,
            method,
            action,
            "gateway",
            count,
            gateway_cfg,
            retry_after_ms,
            meta,
        )
        .await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn rate_limited_error(
    state: &AppState,
    session: &GatewaySession,
    method: &str,
    action: &str,
    limiter_key_class: &str,
    count: i64,
    cfg: LimitCfg,
    retry_after_ms: i64,
    meta: &ClientMeta,
) -> ProtoResult<()> {
    let mut details = json!({
        "decision": "rate_limited",
        "reasonCode": "gateway_rate_limited",
        "reasonText": "The MCP gateway request was rate limited before the protocol action ran.",
        "limiterKeyClass": limiter_key_class,
        "protocolMethod": method,
        "protocolAction": action,
        "requestCount": count,
        "limit": cfg.max,
        "windowMs": cfg.window_ms,
        "retryAfterMs": retry_after_ms,
        "gatewayId": session.gateway_id.to_string(),
        "gatewayPublicId": session.gateway_public_id,
        "gatewayTokenId": session.gateway_token_id.to_string(),
        "tokenPrefix": token_prefix(session.gateway_token_id),
    });
    if let (Some(map), Some(fields)) = (details.as_object_mut(), meta.audit_fields().as_object()) {
        for (key, value) in fields {
            map.insert(key.clone(), value.clone());
        }
    }
    protocol_audit(
        state,
        session.company_id,
        Some(session.gateway_id),
        Some(session.gateway_token_id),
        Some(session.gateway_public_id.clone()),
        meta,
        &session.actor_type,
        &session.actor_id,
        "tool_gateway.call_denied",
        "denied",
        Some("gateway_rate_limited"),
        details,
    )
    .await?;
    Err(ProtoErr::Protocol(ProtocolError::new(
        StatusCode::TOO_MANY_REQUESTS,
        "MCP gateway request was rate limited",
        "gateway_rate_limited",
        json!({
            "reasonText": "The MCP gateway request was rate limited before the protocol action ran.",
            "limiterKeyClass": limiter_key_class,
            "protocolMethod": method,
            "retryAfterMs": retry_after_ms,
        }),
    )))
}

async fn session_fail(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    reason_code: &str,
    meta: &ClientMeta,
) -> ProtoErr {
    match record_auth_failure(
        state,
        locator_kind,
        locator_value,
        bearer,
        reason_code,
        meta,
    )
    .await
    {
        Ok(error) => ProtoErr::Protocol(error),
        Err(api) => ProtoErr::Api(api),
    }
}

/// TS `namedGatewaySessionFromBearer` port.
async fn session_from_bearer(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    method: &str,
    meta: &ClientMeta,
) -> ProtoResult<GatewaySession> {
    let token = bearer.trim();
    let hash = hash_token(token);
    let token_row = state.store.find_gateway_token_by_hash(&hash).await?;
    let resolved = match token_row {
        Some(token_row) => {
            let gateway = state
                .store
                .get_gateway_in_company(token_row.company_id, token_row.gateway_id)
                .await?;
            let locator_ok = match gateway.as_ref() {
                None => false,
                Some(gateway) => match locator_kind {
                    GatewayLocator::Id => {
                        Uuid::parse_str(locator_value).is_ok_and(|id| id == token_row.gateway_id)
                    }
                    GatewayLocator::PublicId => gateway.gateway_public_id == locator_value,
                },
            };
            if locator_ok {
                gateway.map(|gateway| (gateway, token_row))
            } else {
                None
            }
        }
        None => None,
    };
    let Some((gateway, token_row)) = resolved else {
        return Err(session_fail(
            state,
            locator_kind,
            locator_value,
            token,
            "gateway_token_invalid",
            meta,
        )
        .await);
    };
    if gateway.status != "active" {
        return Err(session_fail(
            state,
            locator_kind,
            locator_value,
            token,
            "gateway_disabled",
            meta,
        )
        .await);
    }
    if token_row.revoked_at.is_some() {
        return Err(session_fail(
            state,
            locator_kind,
            locator_value,
            token,
            "gateway_token_revoked",
            meta,
        )
        .await);
    }
    if token_row.pending_reveal {
        return Err(session_fail(
            state,
            locator_kind,
            locator_value,
            token,
            "gateway_token_invalid",
            meta,
        )
        .await);
    }
    if token_expired(&token_row) {
        return Err(session_fail(
            state,
            locator_kind,
            locator_value,
            token,
            "gateway_token_expired",
            meta,
        )
        .await);
    }

    // Native-assignment fence (TS): fail closed on malformed
    // native metadata or a non-heartbeat token.
    let profile = state
        .store
        .find_tool_profile(gateway.profile_id)
        .await?
        .filter(|profile| profile.company_id == gateway.company_id);
    let native_digest = metadata_str(&gateway.metadata, "nativeRuntimeAssignmentDigest");
    let native_assignment = gateway
        .metadata
        .as_object()
        .is_some_and(|map| map.contains_key("nativeRuntimeAssignmentDigest"))
        || profile
            .as_ref()
            .is_some_and(|profile| profile.profile_key.starts_with("native:"))
        || profile.as_ref().is_some_and(|profile| {
            metadata_str(&profile.metadata, "source") == Some("paperclip_runner")
        });
    let native_owner = metadata_str(&gateway.metadata, "agentId");
    if native_assignment {
        let owner_ok = native_owner.is_some_and(|owner| Uuid::parse_str(owner).is_ok());
        let digest_ok = native_digest.is_some_and(is_hex_digest_64);
        let agent_ok = match gateway.agent_id {
            None => true,
            Some(agent_id) => native_owner == Some(&agent_id.to_string()),
        };
        if !(owner_ok && digest_ok && agent_ok && token_row.subject_type == "heartbeat_run") {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_context_invalid",
                meta,
            )
            .await);
        }
        let profile_ok = profile.as_ref().is_some_and(|profile| {
            profile.status == "active"
                && metadata_str(&profile.metadata, "source") == Some("paperclip_runner")
                && metadata_str(&profile.metadata, "agentId") == native_owner
                && metadata_str(&profile.metadata, "assignmentDigest") == native_digest
        });
        if !profile_ok {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_context_invalid",
                meta,
            )
            .await);
        }
    }

    let mut agent_id = gateway.agent_id.or_else(|| {
        native_owner.and_then(|owner| {
            if native_assignment {
                Uuid::parse_str(owner).ok()
            } else {
                None
            }
        })
    });
    let mut run_id: Option<Uuid> = None;
    let mut responsible_user_id: Option<String> = None;
    let mut originating_agent_id: Option<Uuid> = None;

    if token_row.subject_type == "heartbeat_run" {
        let run_uuid = token_row
            .subject_id
            .as_deref()
            .and_then(|raw| Uuid::parse_str(raw).ok());
        let Some(run_uuid) = run_uuid else {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_invalid",
                meta,
            )
            .await);
        };
        let run = match state.store.get_run(run_uuid).await {
            Ok(run) => run,
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(session_fail(
                    state,
                    locator_kind,
                    locator_value,
                    token,
                    "gateway_token_run_invalid",
                    meta,
                )
                .await);
            }
            Err(error) => return Err(error.into()),
        };
        if run.company_id != gateway.company_id {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_invalid",
                meta,
            )
            .await);
        }
        if run.status != paperclip_domain::HeartbeatRunStatus::Running {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_inactive",
                meta,
            )
            .await);
        }
        if agent_id.is_some_and(|agent| agent != run.agent_id) {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_context_invalid",
                meta,
            )
            .await);
        }
        // The run works only on tasks it may still read (D82).
        for issue in [gateway.issue_id, run.issue_id].into_iter().flatten() {
            if !state.store.run_may_use_work(run_uuid, issue).await? {
                return Err(session_fail(
                    state,
                    locator_kind,
                    locator_value,
                    token,
                    "gateway_token_run_context_invalid",
                    meta,
                )
                .await);
            }
        }
        // TS resolveRunContext traversal (issue/project from the
        // run's task context) is deferred; gateway scope stands.
        agent_id = Some(run.agent_id);
        run_id = Some(run_uuid);
    }

    if token_row.subject_type == "gateway_client"
        && (token_row.created_by_agent_id.is_some() || token_row.responsible_user_id.is_some())
    {
        if token_row.created_by_agent_id.is_none() || token_row.responsible_user_id.is_none() {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_run_context_invalid",
                meta,
            )
            .await);
        }
        // TS live re-authorize (connections:gateway +
        // connections:test) skipped under the bounded guard (U12).
        if agent_id.is_none() {
            agent_id = token_row.created_by_agent_id;
        }
        responsible_user_id = token_row.responsible_user_id.clone();
        originating_agent_id = token_row.created_by_agent_id;
    }

    // A client's token works only while whoever made it may open the work
    // the gateway is bound to (D81). A run's is checked above.
    if token_row.subject_type != "heartbeat_run" {
        let maker = token_row.created_by_user_id.as_deref();
        let maker = maker.or(token_row.responsible_user_id.as_deref());
        let (issue, project) = (gateway.issue_id, gateway.project_id);
        let allowed = state
            .store
            .person_may_use_work(gateway.company_id, maker, issue, project)
            .await?;
        if !allowed {
            return Err(session_fail(
                state,
                locator_kind,
                locator_value,
                token,
                "gateway_token_invalid",
                meta,
            )
            .await);
        }
    }

    state
        .store
        .touch_gateway_token(gateway.company_id, token_row.id)
        .await?;

    let actor_type = if run_id.is_some() || responsible_user_id.is_some() {
        "agent"
    } else {
        "system"
    };
    let actor_id = if let Some(agent) = agent_id.filter(|_| run_id.is_some()) {
        agent.to_string()
    } else if responsible_user_id.is_some() {
        token_row
            .created_by_agent_id
            .map(|agent| agent.to_string())
            .unwrap_or_else(|| token_row.id.to_string())
    } else {
        token_row.id.to_string()
    };

    let session = GatewaySession {
        company_id: gateway.company_id,
        gateway_id: gateway.id,
        gateway_public_id: gateway.gateway_public_id.clone(),
        gateway_token_id: token_row.id,

        agent_id,
        run_id,
        issue_id: gateway.issue_id,
        project_id: gateway.project_id,
        originating_agent_id,
        responsible_user_id: responsible_user_id.clone(),
        client_subject_type: Some(token_row.subject_type.clone()),
        client_subject_id: token_row.subject_id.clone(),
        client_name: meta.client_name.clone(),
        correlation_id: meta.correlation_id.clone(),
        allowed_actions: normalize_token_actions(&token_row.allowed_actions),
        actor_type: actor_type.to_owned(),
        actor_id,
    };
    assert_protocol_limits(state, &session, method, meta).await?;
    Ok(session)
}

async fn assert_gateway_token_action(
    state: &AppState,
    session: &GatewaySession,
    action: &str,
    meta: &ClientMeta,
) -> ProtoResult<()> {
    if session
        .allowed_actions
        .iter()
        .any(|allowed| allowed == action)
    {
        return Ok(());
    }
    let audit_action = if action.ends_with("/list") {
        "tool_gateway.discovery"
    } else {
        "tool_gateway.call_denied"
    };
    protocol_audit(
        state,
        session.company_id,
        Some(session.gateway_id),
        Some(session.gateway_token_id),
        Some(session.gateway_public_id.clone()),
        meta,
        &session.actor_type,
        &session.actor_id,
        audit_action,
        "denied",
        Some("gateway_token_action_denied"),
        json!({
            "decision": "deny",
            "reasonCode": "gateway_token_action_denied",
            "requestedAction": action,
            "allowedActions": session.allowed_actions,
        }),
    )
    .await?;
    Err(ProtoErr::Protocol(ProtocolError::new(
        StatusCode::FORBIDDEN,
        "Gateway bearer token is not allowed to perform this MCP action",
        "gateway_token_action_denied",
        json!({ "requestedAction": action }),
    )))
}

fn short_stable_id(id: Uuid) -> String {
    id.simple().to_string()[..8].to_owned()
}

fn bounded_mcp_tool_name(name: &str, identity: &[String]) -> String {
    if name.len() <= MAX_GATEWAY_TOOL_NAME_LENGTH {
        return name.to_owned();
    }
    let identity_json = serde_json::to_string(&identity).unwrap_or_default();
    let hash = hash_token(&identity_json)[..16].to_owned();
    let (namespace, tool) = match name.split_once(':') {
        Some((namespace, tool)) => (namespace, tool),
        None => (name, "tool"),
    };
    let namespace: String = namespace.chars().take(32).collect();
    let budget = MAX_GATEWAY_TOOL_NAME_LENGTH.saturating_sub(namespace.len() + hash.len() + 2);
    let tool_prefix: String = tool.chars().take(budget).collect();
    format!("{namespace}:{tool_prefix}-{hash}")
}

fn risk_from_catalog(entry: &paperclip_db::ToolCatalogEntryRow) -> String {
    if entry.is_destructive
        || matches!(
            entry.risk_level.as_str(),
            "destructive" | "critical" | "high"
        )
    {
        "destructive".to_owned()
    } else if entry.is_write || matches!(entry.risk_level.as_str(), "write" | "medium") {
        "write".to_owned()
    } else {
        "read".to_owned()
    }
}

#[derive(Clone)]
pub(crate) struct GatewayDescriptor {
    pub(crate) name: String,
    pub(crate) display_name: String,
    pub(crate) description: Option<String>,
    pub(crate) parameters_schema: Option<Value>,
    pub(crate) provider_type: String,
    pub(crate) risk: String,
    pub(crate) application_id: Option<Uuid>,
    pub(crate) application_key: Option<String>,
    pub(crate) application_name: Option<String>,
    pub(crate) connection_id: Option<Uuid>,
    pub(crate) catalog_entry_id: Uuid,
    pub(crate) upstream_tool_name: String,
    pub(crate) catalog_name: String,
    pub(crate) transport: String,
    pub(crate) output_schema: Option<Value>,
    pub(crate) annotations: Option<Value>,
}

/// Stored-catalog descriptors (TS `buildConnectedCatalogDescriptors`
/// subset; see step-5 divergences in the section header).
pub(crate) async fn build_descriptors(
    state: &AppState,
    company_id: Uuid,
) -> Result<Vec<GatewayDescriptor>, ApiError> {
    let entries = state.store.list_company_catalog_entries(company_id).await?;
    struct Pending {
        base_name: String,
        identity: Vec<String>,
        descriptor: GatewayDescriptor,
    }
    let mut pending: Vec<Pending> = Vec::new();
    for entry in &entries {
        if entry.quarantined_at.is_some() {
            continue;
        }
        let Some(connection) = state
            .store
            .get_tool_connection_in_company(company_id, entry.connection_id)
            .await?
        else {
            continue;
        };
        if connection.status != "active" || !connection.enabled {
            continue;
        }
        let provider_type = match connection.transport.as_str() {
            "plugin" => "paperclip_plugin_connection",
            "rest_api" => "provider_rest",
            "local_stdio" => "mcp_local_stdio",
            "mcp_remote" => "mcp_remote_http",
            _ => continue,
        };
        let application = match entry.application_id {
            Some(app_id) => state.store.find_tool_application(app_id).await?,
            None => None,
        };
        let namespace_source = serde_json::from_str::<Value>(&connection.config)
            .ok()
            .and_then(|config| {
                config
                    .get("paperclipPeerToolNamespace")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
            .or_else(|| {
                application
                    .as_ref()
                    .and_then(|app| app.application_key.clone())
            })
            .unwrap_or_else(|| connection.name.clone());
        let prefix = if matches!(connection.transport.as_str(), "rest_api" | "plugin") {
            "app"
        } else {
            "mcp"
        };
        let namespace = format!(
            "{prefix}.{}-{}",
            slug_segment(&namespace_source, "mcp"),
            short_stable_id(connection.id)
        );
        let tool_slug = slug_segment(&entry.tool_name, "tool");
        let base_name = format!("{namespace}:{tool_slug}");
        let mut identity = vec![
            connection.id.to_string(),
            entry
                .application_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
            entry.tool_name.clone(),
        ];
        let description = entry.description.clone().unwrap_or_else(|| {
            format!(
                "Connected MCP tool {} from {}.",
                entry.tool_name, connection.name
            )
        });
        pending.push(Pending {
            base_name,
            identity: std::mem::take(&mut identity),
            descriptor: GatewayDescriptor {
                name: String::new(),
                display_name: entry.tool_name.clone(),
                description: Some(description),
                parameters_schema: serde_json::from_str(&entry.input_schema).ok(),
                provider_type: provider_type.to_owned(),
                risk: risk_from_catalog(entry),
                application_id: entry.application_id,
                application_key: application
                    .as_ref()
                    .and_then(|app| app.application_key.clone()),
                application_name: application.as_ref().map(|app| app.name.clone()),
                connection_id: Some(entry.connection_id),
                catalog_entry_id: entry.id,
                upstream_tool_name: entry.tool_name.clone(),
                catalog_name: entry.name.clone(),
                transport: connection.transport.clone(),
                output_schema: serde_json::from_str::<Value>(
                    &entry.output_schema.clone().unwrap_or_default(),
                )
                .ok()
                .filter(|v| !v.is_null()),
                annotations: serde_json::from_str::<Value>(&entry.annotations)
                    .ok()
                    .filter(|v| !v.is_null()),
            },
        });
    }
    let mut counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for item in &pending {
        *counts.entry(item.base_name.clone()).or_default() += 1;
    }
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<GatewayDescriptor> = Vec::with_capacity(pending.len());
    for mut item in pending {
        let collision = counts.get(item.base_name.as_str()).copied().unwrap_or(0) > 1;
        let unbounded = if collision {
            format!(
                "{}-{}",
                item.base_name,
                short_stable_id(item.descriptor.catalog_entry_id)
            )
        } else {
            item.base_name.clone()
        };
        if collision {
            item.identity
                .push(item.descriptor.catalog_entry_id.to_string());
        }
        let name = bounded_mcp_tool_name(&unbounded, &item.identity);
        if !seen.insert(name.clone()) {
            continue;
        }
        item.descriptor.name = name;
        out.push(item.descriptor);
    }
    Ok(out)
}

fn decide_input_for(
    session: &GatewaySession,
    descriptor: &GatewayDescriptor,
    arguments: Value,
    consume_rate_limit: bool,
) -> DecideInput {
    DecideInput {
        company_id: session.company_id,
        actor_type: session.actor_type.clone(),
        actor_id: session.actor_id.clone(),
        agent_id: session.agent_id.map(|id| id.to_string()),
        run: Some(DecideRunContext {
            heartbeat_run_id: session.run_id.map(|id| id.to_string()),
            originating_agent_id: session.originating_agent_id.map(|id| id.to_string()),
            issue_id: session.issue_id.map(|id| id.to_string()),
            project_id: session.project_id.map(|id| id.to_string()),
            routine_id: None,
            gateway_id: Some(session.gateway_id.to_string()),
            gateway_token_id: Some(session.gateway_token_id.to_string()),
            // TS policyInputForTool omits gatewayPublicId and the
            // client identity from the decide input (plan Q8).
            gateway_public_id: None,
            client_name: None,
        }),
        application_id: descriptor.application_id.map(|id| id.to_string()),
        connection_id: descriptor.connection_id.map(|id| id.to_string()),
        catalog_entry_id: Some(descriptor.catalog_entry_id.to_string()),
        provider_type: Some(descriptor.provider_type.clone()),
        application_key: descriptor.application_key.clone(),
        upstream_tool_name: Some(descriptor.upstream_tool_name.clone()),
        risk_level: Some(descriptor.risk.clone()),
        tool_name: descriptor.name.clone(),
        arguments,
        side_effecting: descriptor.risk != "read",
        consume_rate_limit,
    }
}

fn decision_str<'a>(decision: &'a Value, field: &str) -> Option<&'a str> {
    decision.get(field).and_then(Value::as_str)
}

async fn gateway_mcp_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
    )
        .into_response()
}

async fn gateway_mcp_post_public(
    State(state): State<AppState>,
    Path(public_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    protocol_dispatch(
        &state,
        GatewayLocator::PublicId,
        &public_id,
        &headers,
        &body,
    )
    .await
}

async fn gateway_mcp_post_id(
    State(state): State<AppState>,
    Path(gateway_id): Path<String>,
    headers: HeaderMap,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map(|Json(value)| value).unwrap_or_else(|| json!({}));
    protocol_dispatch(&state, GatewayLocator::Id, &gateway_id, &headers, &body).await
}

async fn protocol_dispatch(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    headers: &HeaderMap,
    body: &Value,
) -> Response {
    let Some(bearer) = bearer_from_headers(headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Bearer token is required" })),
        )
            .into_response();
    };
    let meta = ClientMeta::from_headers(headers);
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    let method = body
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match method {
        "initialize" => match session_from_bearer(
            state,
            locator_kind,
            locator_value,
            &bearer,
            "initialize",
            &meta,
        )
        .await
        {
            Ok(session) => {
                let may_list = |action: &str| session.allowed_actions.iter().any(|a| a == action);
                let mut capabilities = serde_json::Map::new();
                if may_list("tools/list") {
                    capabilities.insert("tools".to_owned(), json!({}));
                }
                if may_list("resources/list") {
                    capabilities.insert("resources".to_owned(), json!({}));
                }
                if may_list("prompts/list") {
                    capabilities.insert("prompts".to_owned(), json!({}));
                }
                jsonrpc_result(
                    &id,
                    json!({
                        "protocolVersion": "2025-03-26",
                        "capabilities": Value::Object(capabilities),
                        "serverInfo": { "name": "Paperclip MCP Gateway", "version": "1.0.0" },
                        "_meta": {
                            "paperclip/mcp-app-ui": "host_rendered",
                            "paperclip/mcp-app-ui-detail": "Paperclip renders MCP Apps ui:// views in the task chat. The gateway does not forward them to clients.",
                        },
                    }),
                )
            }
            Err(ProtoErr::Protocol(error)) => error.render(&id),
            Err(ProtoErr::Api(error)) => error.into_response(),
        },
        "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
        "tools/list" => tools_list(state, locator_kind, locator_value, &bearer, &meta, &id).await,
        "tools/call" => {
            tools_call(
                state,
                locator_kind,
                locator_value,
                &bearer,
                &meta,
                &id,
                body,
            )
            .await
        }
        "resources/list" | "resources/read" | "prompts/list" | "prompts/get" => {
            match context_result(state, locator_kind, locator_value, &bearer, method, &meta).await {
                Ok(result) => jsonrpc_result(&id, result),
                Err(ProtoErr::Protocol(error)) => error.render(&id),
                Err(ProtoErr::Api(error)) => error.into_response(),
            }
        }
        _ => jsonrpc_error(&id, StatusCode::NOT_FOUND, -32601, "Method not found"),
    }
}

async fn tools_list(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    meta: &ClientMeta,
    id: &Value,
) -> Response {
    let session = match session_from_bearer(
        state,
        locator_kind,
        locator_value,
        bearer,
        "tools/list",
        meta,
    )
    .await
    {
        Ok(session) => session,
        Err(ProtoErr::Protocol(error)) => return error.render(id),
        Err(ProtoErr::Api(error)) => return error.into_response(),
    };
    if let Err(error) = assert_gateway_token_action(state, &session, "tools/list", meta).await {
        return render_proto(error, id);
    }
    let descriptors = match build_descriptors(state, session.company_id).await {
        Ok(descriptors) => descriptors,
        Err(error) => return error.into_response(),
    };
    let mut tools: Vec<Value> = Vec::new();
    let mut visible_names: Vec<String> = Vec::new();
    for descriptor in &descriptors {
        let input = decide_input_for(&session, descriptor, json!({}), false);
        let outcome = match decide_tool_access(&state.store, &input).await {
            Ok(outcome) => outcome,
            Err(error) => return ApiError::from(error).into_response(),
        };
        let allowed = outcome
            .decision
            .get("allowed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let decision_kind = decision_str(&outcome.decision, "decision").unwrap_or_default();
        if !allowed && decision_kind != "require_approval" {
            continue;
        }
        visible_names.push(descriptor.name.clone());
        let description = if decision_kind == "require_approval" {
            let base = descriptor.description.as_deref().unwrap_or("").trim();
            if base.is_empty() {
                TOOL_APPROVAL_DESCRIPTION_SUFFIX.to_owned()
            } else {
                format!("{base} {TOOL_APPROVAL_DESCRIPTION_SUFFIX}")
            }
        } else {
            descriptor.description.clone().unwrap_or_default()
        };
        tools.push(json!({
            "name": descriptor.name,
            "title": descriptor.display_name,
            "description": description,
            "inputSchema": descriptor.parameters_schema.clone()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
        }));
    }
    // Audit visibility hash over sorted visible names (TS
    // `named_gateway_discovery_filtered`); errors here must not
    // fail the listing.
    let mut sorted_names = visible_names.clone();
    sorted_names.sort();
    let names_json = serde_json::to_string(&sorted_names).unwrap_or_default();
    let _ = protocol_audit(
        state,
        session.company_id,
        Some(session.gateway_id),
        Some(session.gateway_token_id),
        Some(session.gateway_public_id.clone()),
        meta,
        &session.actor_type,
        &session.actor_id,
        "tool_gateway.discovery",
        "success",
        Some("named_gateway_discovery_filtered"),
        json!({
            "decision": "allow",
            "reasonCode": "named_gateway_discovery_filtered",
            "visibleToolCount": visible_names.len(),
            "visibleToolsHash": hash_token(&names_json),
        }),
    )
    .await;
    tools.extend(synthetic_context_tools());
    jsonrpc_result(id, json!({ "tools": tools }))
}

fn synthetic_context_tools() -> Vec<Value> {
    vec![
        json!({
            "name": "paperclip_list_resources",
            "description": "List resources from fully assigned MCP connections.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        }),
        json!({
            "name": "paperclip_read_resource",
            "description": "Read a resource URI returned by paperclip_list_resources.",
            "inputSchema": { "type": "object", "required": ["uri"], "properties": { "uri": { "type": "string" } }, "additionalProperties": false },
        }),
        json!({
            "name": "paperclip_list_prompts",
            "description": "List prompts from fully assigned MCP connections.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false },
        }),
        json!({
            "name": "paperclip_get_prompt",
            "description": "Get a prompt returned by paperclip_list_prompts.",
            "inputSchema": { "type": "object", "required": ["name"], "properties": { "name": { "type": "string" }, "arguments": { "type": "object" } }, "additionalProperties": false },
        }),
    ]
}

fn render_proto(error: ProtoErr, id: &Value) -> Response {
    match error {
        ProtoErr::Protocol(protocol) => protocol.render(id),
        ProtoErr::Api(api) => api.into_response(),
    }
}

async fn context_result(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    method: &str,
    meta: &ClientMeta,
) -> ProtoResult<Value> {
    let session =
        session_from_bearer(state, locator_kind, locator_value, bearer, method, meta).await?;
    assert_gateway_token_action(state, &session, method, meta).await?;
    // No assigned-connection substrate until W3-22: lists are
    // empty and reads/gets cannot resolve a handle.
    match method {
        "resources/list" => Ok(json!({ "resources": [] })),
        "prompts/list" => Ok(json!({ "prompts": [] })),
        "resources/read" => Err(ProtoErr::Protocol(ProtocolError::new(
            StatusCode::NOT_FOUND,
            "Assigned MCP resource was not found",
            "mcp_resource_not_found",
            json!({}),
        ))),
        _ => Err(ProtoErr::Protocol(ProtocolError::new(
            StatusCode::NOT_FOUND,
            "Assigned MCP prompt was not found",
            "mcp_prompt_not_found",
            json!({}),
        ))),
    }
}

async fn tools_call(
    state: &AppState,
    locator_kind: GatewayLocator,
    locator_value: &str,
    bearer: &str,
    meta: &ClientMeta,
    id: &Value,
    body: &Value,
) -> Response {
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if name.is_empty() {
        return jsonrpc_error(
            id,
            StatusCode::BAD_REQUEST,
            -32602,
            "params.name is required",
        );
    }
    let context_method = match name.as_str() {
        "paperclip_list_resources" => Some("resources/list"),
        "paperclip_read_resource" => Some("resources/read"),
        "paperclip_list_prompts" => Some("prompts/list"),
        "paperclip_get_prompt" => Some("prompts/get"),
        _ => None,
    };
    if let Some(context_method) = context_method {
        return match context_result(
            state,
            locator_kind,
            locator_value,
            bearer,
            context_method,
            meta,
        )
        .await
        {
            Ok(result) => {
                let text = serde_json::to_string(&result).unwrap_or_default();
                jsonrpc_result(
                    id,
                    json!({
                        "content": [{ "type": "text", "text": text }],
                        "structuredContent": result,
                        "isError": false,
                    }),
                )
            }
            Err(error) => render_proto(error, id),
        };
    }

    let session = match session_from_bearer(
        state,
        locator_kind,
        locator_value,
        bearer,
        "tools/call",
        meta,
    )
    .await
    {
        Ok(session) => session,
        Err(error) => return render_proto(error, id),
    };
    if let Err(error) = assert_gateway_token_action(state, &session, "tools/call", meta).await {
        return render_proto(error, id);
    }
    let descriptors = match build_descriptors(state, session.company_id).await {
        Ok(descriptors) => descriptors,
        Err(error) => return error.into_response(),
    };
    let Some(descriptor) = descriptors.iter().find(|item| item.name == name) else {
        return ProtocolError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{name}\" not found"),
            "tool_not_found",
            json!({ "tool": name }),
        )
        .render(id);
    };
    let arguments = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let exec_session = crate::routes_tool_gateway_execution::ExecutionSession {
        company_id: session.company_id,
        agent_id: session.agent_id,
        run_id: session.run_id,
        issue_id: session.issue_id,
        project_id: session.project_id,
        gateway_id: Some(session.gateway_id),
        gateway_token_id: Some(session.gateway_token_id),
        gateway_public_id: Some(session.gateway_public_id.clone()),
        client_subject_type: session.client_subject_type.clone(),
        client_subject_id: session.client_subject_id.clone(),
        client_name: session.client_name.clone(),
        correlation_id: session.correlation_id.clone(),
        mcp_session_id: None,
        originating_agent_id: session.originating_agent_id,
        responsible_user_id: session.responsible_user_id.clone(),
        // Whoever made the token does not act. A client with it is somebody else.
        created_by_user_id: None,
        actor_type: session.actor_type.clone(),
        actor_id: session.actor_id.clone(),
        source: crate::routes_tool_gateway_execution::SessionSource::Named,
    };
    let tool_name = name.clone();
    match crate::routes_tool_gateway_execution::execute_recorded(
        state,
        &exec_session,
        descriptor,
        arguments,
        None,
        None,
    )
    .await
    {
        Ok(crate::routes_tool_gateway_execution::ExecOutcome::Completed {
            result_content,
            result_data,
            ..
        }) => jsonrpc_result(
            id,
            json!({
                "content": [{ "type": "text", "text": result_content }],
                "structuredContent": result_data,
                "isError": false,
            }),
        ),
        Ok(crate::routes_tool_gateway_execution::ExecOutcome::Failed { error, .. }) => {
            jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": error.message }],
                    "isError": true,
                }),
            )
        }
        Ok(crate::routes_tool_gateway_execution::ExecOutcome::Replay { invocation }) => {
            let text = invocation
                .result_summary
                .as_ref()
                .map(|summary| summary.to_string())
                .unwrap_or_default();
            jsonrpc_result(
                id,
                json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false,
                }),
            )
        }
        Err(error) => {
            let mut details = error.details.clone();
            if let Some(object) = details.as_object_mut()
                && !object.contains_key("tool")
            {
                object.insert("tool".to_owned(), Value::String(tool_name.clone()));
            }
            ProtocolError::new(error.status, &error.message, &error.reason_code, details).render(id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewIssue, NewToolProfile, Store};
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-tool-gateways-test-{}-{}",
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

    async fn seed_profile(state: &AppState, cid: Uuid, key: &str) -> Uuid {
        state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: key.to_owned(),
                    name: key.to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("profile")
            .id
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

    async fn seed_project(state: &AppState, cid: Uuid, name: &str) -> Uuid {
        state
            .store
            .create_project(cid, None, name, None)
            .await
            .expect("project")
            .id
    }

    async fn seed_issue(state: &AppState, cid: Uuid, project_id: Uuid, title: &str) -> Uuid {
        state
            .store
            .create_issue(
                cid,
                NewIssue {
                    project_id: Some(project_id),
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: None,
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    fn gateway_body(profile_id: Uuid, name: &str) -> Value {
        json!({ "name": name, "profileId": profile_id.to_string() })
    }

    async fn create_gateway_ok(router: Router, cid: Uuid, body: Value) -> Value {
        let (status, created) = send(
            router,
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/gateways"),
                Some(body),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "create gateway: {created}");
        created
    }

    async fn seed_pending_token(
        state: &AppState,
        cid: Uuid,
        gateway_id: Uuid,
        responsible_user_id: Option<String>,
        expires_at: Option<String>,
    ) -> Uuid {
        let token_id = Uuid::new_v4();
        state
            .store
            .insert_gateway_token(
                cid,
                token_id,
                &NewToolMcpGatewayToken {
                    gateway_id,
                    name: "Pending".to_owned(),
                    token_hash: hash_token(&format!("never-issued-{token_id}")),
                    token_prefix: token_prefix(token_id),
                    subject_type: "gateway_client".to_owned(),
                    subject_id: None,
                    client_label: "Cursor".to_owned(),
                    responsible_user_id,
                    owner_note: String::new(),
                    pending_reveal: true,
                    allowed_actions: json!(["tools/list", "tools/call"]),
                    expires_at,
                    expiry_override_reason: None,
                    expiry_override_by_user_id: None,
                    expiry_override_by_agent_id: None,
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("pending token")
            .id
    }

    #[tokio::test]
    async fn create_gateway_shape_and_side_effects() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwshape").await;
        let profile_id = seed_profile(&state, cid, "gw-shape-profile").await;
        let created =
            create_gateway_ok(router.clone(), cid, gateway_body(profile_id, "My Gateway!")).await;
        assert_eq!(created["name"], "My Gateway!");
        assert_eq!(created["slug"], "my-gateway");
        assert_eq!(created["displaySlug"], "my-gateway");
        assert_eq!(created["status"], "active");
        assert_eq!(created["defaultProfileMode"], "gateway_only");
        assert_eq!(created["contextScopeType"], "none");
        assert_eq!(created["metadata"], json!({}));
        assert_eq!(created["tokens"], json!([]));
        let endpoint = format!(
            "/mcp/gateways/{}",
            created["gatewayPublicId"].as_str().expect("public id")
        );
        assert_eq!(created["endpointPath"], endpoint);
        let snippets = created["clientSnippets"].as_array().expect("snippets");
        assert_eq!(snippets.len(), 5);
        assert_eq!(
            snippets[0]["config"]["mcpServers"]["My Gateway!"]["url"],
            endpoint
        );
        assert_eq!(
            snippets[0]["config"]["mcpServers"]["My Gateway!"]["headers"]["Authorization"],
            "Bearer pcgw_..."
        );
        assert_eq!(
            snippets[2]["config"]["servers"]["My Gateway!"]["type"],
            "http"
        );
        assert_eq!(snippets[3]["client"], "claude_code");
        let gateway_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");
        let bindings = state
            .store
            .list_profile_bindings(profile_id)
            .await
            .expect("bindings");
        assert!(bindings.iter().any(|row| {
            row.target_type == "gateway"
                && row.priority == 10
                && row.target_id == gateway_id.to_string()
        }));
        let events = state.store.list_audit_events(cid, 10).await.expect("audit");
        assert!(events.iter().any(|row| {
            row.action == "tool_gateway.session_created"
                && row.gateway_id.as_deref() == Some(gateway_id.to_string().as_str())
                && row.reason_code.as_deref() == Some("named_gateway_created")
        }));
    }

    #[tokio::test]
    async fn create_gateway_slug_precedence_and_duplicate() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwslug").await;
        let profile_id = seed_profile(&state, cid, "gw-slug-profile").await;
        let mut body = gateway_body(profile_id, "First Gateway");
        body["slug"] = json!("custom-slug");
        let created = create_gateway_ok(router.clone(), cid, body).await;
        assert_eq!(created["slug"], "custom-slug");
        assert_eq!(created["displaySlug"], "custom-slug");
        let mut body = gateway_body(profile_id, "Second Gateway");
        body["slug"] = json!("other-slug");
        body["displaySlug"] = json!("shown-slug");
        let created = create_gateway_ok(router.clone(), cid, body).await;
        assert_eq!(created["slug"], "shown-slug");
        assert_eq!(created["displaySlug"], "shown-slug");
        let (status, error) = send(
            router,
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/gateways"),
                Some(gateway_body(profile_id, "First Gateway")),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(
            error["error"]
                .as_str()
                .expect("error message")
                .contains("already exists"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn create_gateway_fences_and_validation() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWMINE").await;
        let other = seed_company(&state, "GWOTHER").await;
        let profile_id = seed_profile(&state, cid, "gw-fence-profile").await;
        let foreign_profile = seed_profile(&state, other, "gw-foreign-profile").await;

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/gateways"),
                Some(gateway_body(foreign_profile, "Foreign Profile")),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["reasonCode"], "gateway_profile_invalid");

        let foreign_agent = seed_agent(&state, other).await;
        let mut body = gateway_body(profile_id, "Foreign Agent");
        body["agentId"] = json!(foreign_agent.to_string());
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/gateways"),
                Some(body),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["reasonCode"], "agent_not_found");
        assert_eq!(body["error"], "Agent not found for company");

        let project_a = seed_project(&state, cid, "Project A").await;
        let project_b = seed_project(&state, cid, "Project B").await;
        let issue_b = seed_issue(&state, cid, project_b, "Issue B").await;
        let mut body = gateway_body(profile_id, "Mismatch");
        body["projectId"] = json!(project_a.to_string());
        body["issueId"] = json!(issue_b.to_string());
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/companies/{cid}/tools/gateways"),
                Some(body),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["reasonCode"], "gateway_issue_project_mismatch");

        let agent = seed_agent(&state, cid).await;
        let mut body = gateway_body(profile_id, "Scoped Gateway");
        body["agentId"] = json!(agent.to_string());
        body["projectId"] = json!(project_b.to_string());
        body["issueId"] = json!(issue_b.to_string());
        let created = create_gateway_ok(router.clone(), cid, body).await;
        assert_eq!(created["agentId"], agent.to_string());
        assert_eq!(created["projectId"], project_b.to_string());
        assert_eq!(created["issueId"], issue_b.to_string());

        for bad in [
            json!({ "profileId": profile_id.to_string() }),
            json!({ "name": "Bad Slug", "profileId": profile_id.to_string(), "slug": "Bad Slug!" }),
            json!({ "name": "Bad Profile", "profileId": "not-a-uuid" }),
        ] {
            let (status, body) = send(
                router.clone(),
                request(
                    Method::POST,
                    &format!("/api/companies/{cid}/tools/gateways"),
                    Some(bad),
                    true,
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(body["error"], "Invalid gateway payload");
        }
    }

    #[tokio::test]
    async fn list_gateways_excludes_archived() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwlist").await;
        let profile_id = seed_profile(&state, cid, "gw-list-profile").await;
        let created = create_gateway_ok(
            router.clone(),
            cid,
            gateway_body(profile_id, "Listable Gateway"),
        )
        .await;
        let gateway_id = created["id"].as_str().expect("id").to_owned();
        let (status, listed) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/gateways"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["gateways"].as_array().expect("gateways").len(), 1);
        let (status, archived) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("/api/tool-gateway/gateways/{gateway_id}"),
                Some(json!({ "companyId": cid.to_string(), "status": "archived" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{archived}");
        assert_eq!(archived["status"], "archived");
        let (status, listed) = send(
            router,
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/gateways"),
                None,
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(listed["gateways"].as_array().expect("gateways").len(), 0);
    }

    #[tokio::test]
    async fn patch_gateway_companyid_validation_and_binding() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwpatch").await;
        let profile_a = seed_profile(&state, cid, "gw-patch-a").await;
        let profile_b = seed_profile(&state, cid, "gw-patch-b").await;
        let created = create_gateway_ok(
            router.clone(),
            cid,
            gateway_body(profile_a, "Patchable Gateway"),
        )
        .await;
        let gateway_id = created["id"].as_str().expect("id").to_owned();
        let uri = format!("/api/tool-gateway/gateways/{gateway_id}");

        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri,
                Some(json!({ "name": "Renamed" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "companyId is required");

        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri,
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "Invalid gateway payload");

        let (status, body) = send(
            router.clone(),
            request(
                Method::PATCH,
                &format!("/api/tool-gateway/gateways/{}", Uuid::new_v4()),
                Some(json!({ "companyId": cid.to_string(), "name": "Ghost" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["reasonCode"], "gateway_not_found");

        let (status, updated) = send(
            router.clone(),
            request(
                Method::PATCH,
                &uri,
                Some(json!({
                    "companyId": cid.to_string(),
                    "name": "Renamed Gateway",
                    "profileId": profile_b.to_string(),
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{updated}");
        assert_eq!(updated["name"], "Renamed Gateway");
        assert_eq!(updated["slug"], created["slug"]);
        assert_eq!(updated["profileId"], profile_b.to_string());
        let bindings = state
            .store
            .list_profile_bindings(profile_b)
            .await
            .expect("bindings");
        assert!(
            bindings
                .iter()
                .any(|row| { row.target_type == "gateway" && row.target_id == gateway_id })
        );
    }

    #[tokio::test]
    async fn create_token_person_value_once() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwtoken").await;
        let profile_id = seed_profile(&state, cid, "gw-token-profile").await;
        let created = create_gateway_ok(
            router.clone(),
            cid,
            gateway_body(profile_id, "Token Gateway"),
        )
        .await;
        let gateway_id = created["id"].as_str().expect("id").to_owned();
        let uri = format!("/api/tool-gateway/gateways/{gateway_id}/tokens");
        let token_body = json!({
            "companyId": cid.to_string(),
            "name": "Laptop",
            "clientLabel": "Cursor",
        });
        let (status, token) = send(
            router.clone(),
            request(Method::POST, &uri, Some(token_body.clone()), true),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{token}");
        assert_eq!(token["pendingReveal"], false);
        assert_eq!(token["subjectType"], "gateway_client");
        assert_eq!(token["allowedActions"], json!(GATEWAY_TOKEN_ACTIONS));
        assert!(token.get("tokenHash").is_none(), "{token}");
        let value = token["token"].as_str().expect("token value");
        let token_id = token["id"].as_str().expect("token id").to_owned();
        assert!(
            value.starts_with(&format!("pcgw_{token_id}.")),
            "value {value} vs id {token_id}"
        );
        assert_eq!(token["tokenPrefix"], format!("pcgw_{}", &token_id[..8]));
        let found = state
            .store
            .find_gateway_token_by_hash(&hash_token(value))
            .await
            .expect("lookup");
        assert_eq!(found.expect("row").id.to_string(), token_id);

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({ "name": "No Company", "clientLabel": "Cursor" })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "companyId is required");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateways/{}/tokens", Uuid::new_v4()),
                Some(json!({
                    "companyId": cid.to_string(),
                    "name": "Ghost",
                    "clientLabel": "Cursor",
                })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["reasonCode"], "gateway_not_found");

        let (status, _) = send(router, request(Method::POST, &uri, Some(token_body), false)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn create_token_validation() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwtokval").await;
        let profile_id = seed_profile(&state, cid, "gw-tokval-profile").await;
        let created = create_gateway_ok(
            router.clone(),
            cid,
            gateway_body(profile_id, "Validation Gateway"),
        )
        .await;
        let gateway_id = created["id"].as_str().expect("id").to_owned();
        let uri = format!("/api/tool-gateway/gateways/{gateway_id}/tokens");
        let base = || {
            json!({
                "companyId": cid.to_string(),
                "name": "Tok",
                "clientLabel": "Cursor",
            })
        };

        let mut body = base();
        body["subjectType"] = json!("heartbeat_run");
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some(body), true),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("Public V1 token minting only supports gateway_client"),
            "{body}"
        );

        let mut body = base();
        body["expiresAt"] = Value::Null;
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some(body), true),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(
            body["error"],
            "Non-expiring gateway tokens require an override reason."
        );

        let mut body = base();
        body["expiresAt"] = Value::Null;
        body["expiryOverrideReason"] = json!("hardware bound");
        let (status, token) = send(
            router.clone(),
            request(Method::POST, &uri, Some(body), true),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{token}");
        assert_eq!(token["expiresAt"], Value::Null);
        assert_eq!(token["expiryOverrideReason"], "hardware bound");
        assert!(token["expiryOverrideAt"].is_string(), "{token}");

        let mut body = base();
        body["allowedActions"] = json!([]);
        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some(body), true),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "Invalid gateway token payload");

        let mut body = base();
        body["expiresAt"] = json!("2030-01-01T00:00:00Z");
        body["allowedActions"] = json!(["tools/list"]);
        let (status, token) = send(router, request(Method::POST, &uri, Some(body), true)).await;
        assert_eq!(status, StatusCode::CREATED, "{token}");
        assert_eq!(token["expiresAt"], "2030-01-01T00:00:00Z");
        assert_eq!(token["allowedActions"], json!(["tools/list"]));
    }

    #[tokio::test]
    async fn reveal_and_revoke_token_flow() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "gwreveal").await;
        let profile_id = seed_profile(&state, cid, "gw-reveal-profile").await;
        let created = create_gateway_ok(
            router.clone(),
            cid,
            gateway_body(profile_id, "Reveal Gateway"),
        )
        .await;
        let gateway_id: Uuid = created["id"].as_str().expect("id").parse().expect("uuid");

        // Responsible-person mismatch (local board user is "local-board").
        let mismatched = seed_pending_token(
            &state,
            cid,
            gateway_id,
            Some("another-person".to_owned()),
            None,
        )
        .await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateway-tokens/{mismatched}/reveal"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["reasonCode"],
            "gateway_token_reveal_requires_responsible_person"
        );

        // Expired pending token.
        let expired = seed_pending_token(
            &state,
            cid,
            gateway_id,
            None,
            Some("2020-01-01T00:00:00Z".to_owned()),
        )
        .await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateway-tokens/{expired}/reveal"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reasonCode"], "gateway_token_expired");

        // Happy reveal, then double reveal conflicts.
        let pending = seed_pending_token(&state, cid, gateway_id, None, None).await;
        let reveal_uri = format!("/api/tool-gateway/gateway-tokens/{pending}/reveal");
        let (status, revealed) = send(
            router.clone(),
            request(
                Method::POST,
                &reveal_uri,
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{revealed}");
        assert_eq!(revealed["pendingReveal"], false);
        let value = revealed["token"].as_str().expect("value").to_owned();
        assert!(value.starts_with(&format!("pcgw_{pending}.")));
        let found = state
            .store
            .find_gateway_token_by_hash(&hash_token(&value))
            .await
            .expect("lookup");
        assert_eq!(found.expect("row").id, pending);
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &reveal_uri,
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reasonCode"], "gateway_token_already_revealed");

        // Revoked pending token cannot be revealed.
        let revoked = seed_pending_token(&state, cid, gateway_id, None, None).await;
        state
            .store
            .revoke_gateway_token(cid, revoked)
            .await
            .expect("revoke seed");
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateway-tokens/{revoked}/reveal"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reasonCode"], "gateway_token_revoked");

        // Revoke endpoint stamps and re-stamps.
        let (status, revoked_body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateway-tokens/{pending}/revoke"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{revoked_body}");
        assert!(revoked_body["revokedAt"].is_string());
        let (status, body) = send(
            router,
            request(
                Method::POST,
                &format!("/api/tool-gateway/gateway-tokens/{}/revoke", Uuid::new_v4()),
                Some(json!({ "companyId": cid.to_string() })),
                true,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["reasonCode"], "gateway_token_not_found");
    }

    // -- W3-21 step 5 protocol tests ----------------------

    const SEED_AT: &str = "2026-06-01T12:00:00.000Z";

    fn bearer_request(
        method: Method,
        uri: &str,
        body: Option<Value>,
        token: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        if let Some(token) = token {
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        let payload = match &body {
            Some(value) => {
                builder = builder.header("content-type", "application/json");
                value.to_string()
            }
            None => String::new(),
        };
        builder.body(Body::from(payload)).expect("request")
    }

    async fn seed_gateway_row(
        state: &AppState,
        cid: Uuid,
        profile_id: Uuid,
        name: &str,
        agent_id: Option<Uuid>,
    ) -> paperclip_db::ToolMcpGatewayRow {
        let slug = slug_segment(name, "gateway");
        state
            .store
            .create_named_gateway(
                cid,
                &NewToolMcpGateway {
                    name: name.to_owned(),
                    slug: slug.clone(),
                    display_slug: slug,
                    description: None,
                    status: "active".to_owned(),
                    profile_id,
                    default_profile_mode: "gateway_only".to_owned(),
                    context_scope_type: "none".to_owned(),
                    context_scope_id: None,
                    agent_id,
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
            .expect("gateway row")
    }

    async fn seed_bearer_token(
        state: &AppState,
        cid: Uuid,
        gateway_id: Uuid,
        allowed_actions: Value,
        pending_reveal: bool,
        expires_at: Option<String>,
    ) -> (Uuid, String) {
        let token_id = Uuid::new_v4();
        let value = mint_token_value(token_id);
        let row = state
            .store
            .insert_gateway_token(
                cid,
                token_id,
                &NewToolMcpGatewayToken {
                    gateway_id,
                    name: "Client".to_owned(),
                    token_hash: hash_token(&value),
                    token_prefix: token_prefix(token_id),
                    subject_type: "gateway_client".to_owned(),
                    subject_id: None,
                    client_label: "Test".to_owned(),
                    responsible_user_id: None,
                    owner_note: String::new(),
                    pending_reveal,
                    allowed_actions,
                    expires_at,
                    expiry_override_reason: None,
                    expiry_override_by_user_id: None,
                    expiry_override_by_agent_id: None,
                    created_by_agent_id: None,
                    created_by_user_id: None,
                },
            )
            .await
            .expect("bearer token");
        (row.id, value)
    }

    async fn seed_mcp_catalog(
        state: &AppState,
        cid: Uuid,
        app_key: &str,
        tool_name: &str,
    ) -> (Uuid, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(app_key.to_owned()),
                    name: "Mail App".to_owned(),
                    type_: "mcp_http".to_owned(),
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
             VALUES (?, ?, ?, 'Mail Conn', ?, 'mcp_remote', 'active', 1, ?, ?)",
        )
        .bind(conn_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{conn_id}"))
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("connection");
        let entry_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries \
             (id, company_id, application_id, connection_id, name, tool_name, \
              description, input_schema, risk_level, version_hash, \
              first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'Send mail', \
              '{\"type\":\"object\",\"properties\":{}}', 'write', 'vh', ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(conn_id.to_string())
        .bind(tool_name)
        .bind(tool_name)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        (conn_id, entry_id)
    }

    fn expected_tool_name(conn_id: Uuid, app_key: &str, tool_name: &str) -> String {
        format!(
            "mcp.{}-{}:{}",
            slug_segment(app_key, "mcp"),
            short_stable_id(conn_id),
            slug_segment(tool_name, "tool")
        )
    }

    async fn seed_profile_with_entry(
        state: &AppState,
        cid: Uuid,
        key: &str,
        tool_name: Option<&str>,
    ) -> Uuid {
        let entries = match tool_name {
            Some(tool_name) => vec![paperclip_db::NewToolProfileEntry {
                selector_type: "tool_name".to_owned(),
                effect: "include".to_owned(),
                application_id: None,
                connection_id: None,
                catalog_entry_id: None,
                tool_name: Some(tool_name.to_owned()),
                risk_level: None,
                conditions: None,
            }],
            None => vec![],
        };
        state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: key.to_owned(),
                    name: key.to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries,
                },
            )
            .await
            .expect("profile")
            .id
    }

    fn rpc(method: &str, params: Option<Value>) -> Value {
        let mut body = json!({ "jsonrpc": "2.0", "id": 7, "method": method });
        if let Some(params) = params {
            body["params"] = params;
        }
        body
    }

    #[tokio::test]
    async fn protocol_initialize_caps_and_auth_errors() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO1").await;
        let profile_id = seed_profile(&state, cid, "gw-proto-profile").await;
        let gateway = seed_gateway_row(&state, cid, profile_id, "Proto Gateway", None).await;
        let (_, token) =
            seed_bearer_token(&state, cid, gateway.id, json!(["tools/list"]), false, None).await;
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);

        let (status, body) = send(
            router.clone(),
            bearer_request(Method::POST, &uri, Some(rpc("initialize", None)), None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Bearer token is required");

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("initialize", None)),
                Some("garbage"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"]["code"], -32000);
        assert_eq!(
            body["error"]["message"],
            "Gateway bearer token is expired or invalid"
        );
        assert_eq!(body["error"]["data"]["reasonCode"], "gateway_token_invalid");

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("initialize", None)),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(
            body["result"]["serverInfo"]["name"],
            "Paperclip MCP Gateway"
        );
        let caps = &body["result"]["capabilities"];
        assert!(caps.get("tools").is_some(), "{caps}");
        assert!(caps.get("resources").is_none(), "{caps}");
        assert!(caps.get("prompts").is_none(), "{caps}");

        let (status, _) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("notifications/initialized", None)),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::ACCEPTED);

        let (status, body) = send(
            router,
            bearer_request(Method::POST, &uri, Some(rpc("ping", None)), Some(&token)),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn protocol_tools_list_decide_filter() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO2").await;
        let agent = seed_agent(&state, cid).await;
        let (conn_id, _) = seed_mcp_catalog(&state, cid, "mailapp", "send_email").await;
        let expected_name = expected_tool_name(conn_id, "mailapp", "send_email");
        let profile_id =
            seed_profile_with_entry(&state, cid, "gw-allow", Some(&expected_name)).await;
        let gateway = seed_gateway_row(&state, cid, profile_id, "List Gateway", Some(agent)).await;
        let (_, token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);
        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("tools/list", None)),
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools = body["result"]["tools"].as_array().expect("tools");
        let names: Vec<&str> = tools
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert!(names.contains(&expected_name.as_str()), "{names:?}");
        assert!(names.contains(&"paperclip_list_resources"));
        assert!(names.contains(&"paperclip_get_prompt"));
        let descriptor = tools
            .iter()
            .find(|tool| tool["name"] == expected_name)
            .expect("descriptor");
        assert_eq!(descriptor["title"], "send_email");
        assert_eq!(descriptor["inputSchema"]["type"], "object");

        // Deny-default profile: only the four synthetic tools.
        let deny_profile = seed_profile_with_entry(&state, cid, "gw-deny", None).await;
        let deny_gateway =
            seed_gateway_row(&state, cid, deny_profile, "Deny Gateway", Some(agent)).await;
        let (_, deny_token) = seed_bearer_token(
            &state,
            cid,
            deny_gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let deny_uri = format!("/mcp/gateways/{}", deny_gateway.gateway_public_id);
        let (status, body) = send(
            router,
            bearer_request(
                Method::POST,
                &deny_uri,
                Some(rpc("tools/list", None)),
                Some(&deny_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools = body["result"]["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), 4, "{body}");
    }

    #[tokio::test]
    async fn a_client_does_not_act_for_whoever_made_its_token() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO9").await;
        let agent = seed_agent(&state, cid).await;
        let (connection, _) = seed_mcp_catalog(&state, cid, "mailapp", "send_email").await;
        let tool = expected_tool_name(connection, "mailapp", "send_email");
        let profile = seed_profile_with_entry(&state, cid, "gw-maker", Some(&tool)).await;
        let gateway = seed_gateway_row(&state, cid, profile, "Maker", Some(agent)).await;
        let actions = json!(GATEWAY_TOKEN_ACTIONS);
        let (id, token) = seed_bearer_token(&state, cid, gateway.id, actions, false, None).await;
        for sql in [
            "UPDATE tool_connections SET credential_policy = 'per_user' WHERE id = ?1",
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
               subject_user_id, created_at, updated_at) \
             SELECT 'maker', company_id, id, 'user', 'local-board', 'x', 'x' \
             FROM tool_connections WHERE id = ?1",
        ] {
            sqlx::query(sql)
                .bind(connection.to_string())
                .execute(state.store.pool())
                .await
                .expect("a sign-in");
        }
        sqlx::query("UPDATE tool_mcp_gateway_tokens SET created_by_user_id = ? WHERE id = ?")
            .bind("local-board")
            .bind(id.to_string())
            .execute(state.store.pool())
            .await
            .expect("a maker");
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);
        let call = rpc("tools/call", Some(json!({ "name": tool, "arguments": {} })));
        let call = bearer_request(Method::POST, &uri, Some(call), Some(&token));
        let (status, body) = send(router, call).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let told = body["result"]["content"][0]["text"].as_str().expect("text");
        assert!(told.contains("User authorization is required"), "{body}");
    }

    #[tokio::test]
    async fn protocol_tools_call_outcomes() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO3").await;
        let agent = seed_agent(&state, cid).await;
        let (conn_id, _) = seed_mcp_catalog(&state, cid, "mailapp", "send_email").await;
        let expected_name = expected_tool_name(conn_id, "mailapp", "send_email");
        let headers = |name: &str| {
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": { "name": name, "arguments": { "to": "a@b.c" } },
            })
        };

        // Allow: consuming decide lands, and it fails without an address.
        let allow_profile =
            seed_profile_with_entry(&state, cid, "gw-call-allow", Some(&expected_name)).await;
        let allow_gateway =
            seed_gateway_row(&state, cid, allow_profile, "Call Gateway", Some(agent)).await;
        let (_, allow_token) = seed_bearer_token(
            &state,
            cid,
            allow_gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let uri = format!("/mcp/gateways/{}", allow_gateway.gateway_public_id);
        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(headers(&expected_name)),
                Some(&allow_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["isError"], true);
        assert!(
            body["result"]["content"][0]["text"]
                .as_str()
                .expect("text")
                .contains("no address of a server"),
            "{body}"
        );

        // Deny: 403 jsonrpc envelope with reasonCode data.
        let deny_profile = seed_profile_with_entry(&state, cid, "gw-call-deny", None).await;
        let deny_gateway =
            seed_gateway_row(&state, cid, deny_profile, "Deny Call Gateway", Some(agent)).await;
        let (_, deny_token) = seed_bearer_token(
            &state,
            cid,
            deny_gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let deny_uri = format!("/mcp/gateways/{}", deny_gateway.gateway_public_id);
        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &deny_uri,
                Some(headers(&expected_name)),
                Some(&deny_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"]["code"], -32000);
        assert_eq!(body["error"]["data"]["tool"], expected_name);
        assert_eq!(body["error"]["data"]["decision"], "deny");

        // Unknown tool and missing name.
        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(headers("nope")),
                Some(&allow_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["data"]["reasonCode"], "tool_not_found");

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {} })),
                Some(&allow_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], -32602);
        assert_eq!(body["error"]["message"], "params.name is required");

        // Id locator form reaches the same session.
        let (status, body) = send(
            router,
            bearer_request(
                Method::POST,
                &format!("/api/tool-gateway/gateways/{}/mcp", allow_gateway.id),
                Some(rpc("initialize", None)),
                Some(&allow_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert!(body["result"]["capabilities"].get("tools").is_some());
    }

    #[tokio::test]
    async fn protocol_bearer_failure_reasons() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO4").await;
        let profile_id = seed_profile(&state, cid, "gw-fail-profile").await;

        async fn expect_reason(router: Router, uri: &str, token: &str, reason: &str) {
            let (status, body) = send(
                router,
                bearer_request(
                    Method::POST,
                    uri,
                    Some(rpc("initialize", None)),
                    Some(token),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
            assert_eq!(body["error"]["data"]["reasonCode"], reason, "{body}");
        }

        let gateway = seed_gateway_row(&state, cid, profile_id, "Fail Gateway", None).await;
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);

        let (revoked_id, revoked_token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        state
            .store
            .revoke_gateway_token(cid, revoked_id)
            .await
            .expect("revoke");
        expect_reason(
            router.clone(),
            &uri,
            &revoked_token,
            "gateway_token_revoked",
        )
        .await;

        let (_, pending_token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            true,
            None,
        )
        .await;
        expect_reason(
            router.clone(),
            &uri,
            &pending_token,
            "gateway_token_invalid",
        )
        .await;

        let (_, expired_token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            Some("2020-01-01T00:00:00Z".to_owned()),
        )
        .await;
        expect_reason(
            router.clone(),
            &uri,
            &expired_token,
            "gateway_token_expired",
        )
        .await;

        let disabled = seed_gateway_row(&state, cid, profile_id, "Disabled Gateway", None).await;
        state
            .store
            .update_named_gateway(
                cid,
                disabled.id,
                &ToolMcpGatewayPatch {
                    status: Some("disabled".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("disable");
        let (_, disabled_token) = seed_bearer_token(
            &state,
            cid,
            disabled.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let disabled_uri = format!("/mcp/gateways/{}", disabled.gateway_public_id);
        expect_reason(
            router.clone(),
            &disabled_uri,
            &disabled_token,
            "gateway_disabled",
        )
        .await;

        // A valid token presented at the wrong gateway locator.
        let (_, other_token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        expect_reason(
            router.clone(),
            &disabled_uri,
            &other_token,
            "gateway_token_invalid",
        )
        .await;

        // Bound to a task, it works while its maker or its run may read
        // that task.
        let bound = seed_gateway_row(&state, cid, profile_id, "Bound Gateway", None).await;
        let bound_uri = format!("/mcp/gateways/{}", bound.gateway_public_id);
        let actions = json!(GATEWAY_TOKEN_ACTIONS);
        let (_, token) = seed_bearer_token(&state, cid, bound.id, actions, false, None).await;
        let agent = seed_agent(&state, cid).await;
        let new = paperclip_db::NewIssue {
            project_id: None,
            goal_id: None,
            parent_id: None,
            title: "Bound".to_owned(),
            description: None,
            priority: paperclip_domain::IssuePriority::Medium,
            assignee_agent_id: None,
            assignee_user_id: None,
            blocked_by_issue_ids: vec![],
        };
        let issue = state.store.create_issue(cid, new).await.expect("issue").id;
        let exec = async |sql: &'static str, binds: &[&Uuid]| {
            let mut query = sqlx::query(sql);
            for id in binds {
                query = query.bind(id.to_string());
            }
            query.execute(state.store.pool()).await.expect(sql);
        };
        exec(
            "UPDATE tool_mcp_gateways SET issue_id = ? WHERE id = ?",
            &[&issue, &bound.id],
        )
        .await;
        let works = async || {
            let body = Some(rpc("resources/list", None));
            let asked = bearer_request(Method::POST, &bound_uri, body, Some(&token));
            let (status, body) = send(router.clone(), asked).await;
            assert_eq!(status, StatusCode::OK, "{body}");
        };
        works().await;
        exec(
            "UPDATE issues SET visibility = 'private', privacy_root_issue_id = id WHERE id = ?",
            &[&issue],
        )
        .await;
        expect_reason(router.clone(), &bound_uri, &token, "gateway_token_invalid").await;
        let run = Uuid::now_v7();
        exec(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, \
             created_at, updated_at) \
             VALUES (?, ?, ?, 'company', 'running', '2026-01-01T00:00:00Z', \
             '2026-01-01T00:00:00Z')",
            &[&run, &cid, &agent],
        )
        .await;
        exec(
            "UPDATE tool_mcp_gateway_tokens SET subject_type = 'heartbeat_run', subject_id = ? \
             WHERE gateway_id = ?",
            &[&run, &bound.id],
        )
        .await;
        let reason = "gateway_token_run_context_invalid";
        expect_reason(router.clone(), &bound_uri, &token, reason).await;
        exec(
            "UPDATE issues SET assignee_agent_id = ? WHERE id = ?",
            &[&agent, &issue],
        )
        .await;
        works().await;

        // Empty allowedActions fails open to all six (TS quirk).
        let (_, open_token) =
            seed_bearer_token(&state, cid, gateway.id, json!([]), false, None).await;
        let (status, body) = send(
            router,
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("resources/list", None)),
                Some(&open_token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"], json!({ "resources": [] }));
    }

    #[tokio::test]
    async fn protocol_token_action_gate_and_context() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO5").await;
        let profile_id = seed_profile(&state, cid, "gw-action-profile").await;
        let gateway = seed_gateway_row(&state, cid, profile_id, "Action Gateway", None).await;
        let (_, list_only) =
            seed_bearer_token(&state, cid, gateway.id, json!(["tools/list"]), false, None).await;
        let (_, full) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "whatever" },
                })),
                Some(&list_only),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(
            body["error"]["data"]["reasonCode"],
            "gateway_token_action_denied"
        );
        assert_eq!(body["error"]["data"]["requestedAction"], "tools/call");

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("resources/list", None)),
                Some(&list_only),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("resources/list", None)),
                Some(&full),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"], json!({ "resources": [] }));

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("resources/read", Some(json!({ "uri": "thing://x" })))),
                Some(&full),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(
            body["error"]["data"]["reasonCode"],
            "mcp_resource_not_found"
        );

        let (status, body) = send(
            router.clone(),
            bearer_request(
                Method::POST,
                &uri,
                Some(json!({
                    "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": { "name": "paperclip_list_resources", "arguments": {} },
                })),
                Some(&full),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["isError"], false);
        assert_eq!(
            body["result"]["structuredContent"],
            json!({ "resources": [] })
        );

        let (status, body) = send(
            router,
            bearer_request(
                Method::POST,
                &uri,
                Some(json!({
                    "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                    "params": { "name": "paperclip_get_prompt", "arguments": { "name": "x" } },
                })),
                Some(&full),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"]["data"]["reasonCode"], "mcp_prompt_not_found");
    }

    #[tokio::test]
    async fn protocol_get_405_allow_post() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO6").await;
        let profile_id = seed_profile(&state, cid, "gw-get-profile").await;
        let gateway = seed_gateway_row(&state, cid, profile_id, "Get Gateway", None).await;
        for uri in [
            format!("/mcp/gateways/{}", gateway.gateway_public_id),
            format!("/api/tool-gateway/gateways/{}/mcp", gateway.id),
        ] {
            let req = bearer_request(Method::GET, &uri, None, None);
            let response = router.clone().oneshot(req).await.expect("oneshot");
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED, "{uri}");
            assert_eq!(
                response
                    .headers()
                    .get(axum::http::header::ALLOW)
                    .and_then(|value| value.to_str().ok()),
                Some("POST"),
                "{uri}"
            );
        }
    }

    #[tokio::test]
    async fn protocol_rate_limits() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWPROTO7").await;
        let profile_id = seed_profile(&state, cid, "gw-rate-profile").await;
        let gateway = seed_gateway_row(&state, cid, profile_id, "Rate Gateway", None).await;
        let (_, token) = seed_bearer_token(
            &state,
            cid,
            gateway.id,
            json!(GATEWAY_TOKEN_ACTIONS),
            false,
            None,
        )
        .await;
        let uri = format!("/mcp/gateways/{}", gateway.gateway_public_id);

        // sessionSetup: 30/min per token over initialize. The count begins anew
        // with each minute, which can happen once on the way.
        let mut allowed = 0;
        let body = loop {
            let (status, body) = send(
                router.clone(),
                bearer_request(
                    Method::POST,
                    &uri,
                    Some(rpc("initialize", None)),
                    Some(&token),
                ),
            )
            .await;
            if status == StatusCode::TOO_MANY_REQUESTS {
                break body;
            }
            assert_eq!(status, StatusCode::OK, "attempt {allowed}: {body}");
            allowed += 1;
            assert!(allowed <= 60, "{body}");
        };
        assert!(allowed >= 30, "{allowed}");
        assert_eq!(body["error"]["data"]["reasonCode"], "gateway_rate_limited");
        assert_eq!(body["error"]["data"]["limiterKeyClass"], "token");

        // Auth failures: 20 per 5 min per gateway, then throttled.
        for attempt in 1..=20 {
            let (status, _) = send(
                router.clone(),
                bearer_request(
                    Method::POST,
                    &uri,
                    Some(rpc("initialize", None)),
                    Some("wrong-token-value"),
                ),
            )
            .await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "attempt {attempt}");
        }
        let (status, body) = send(
            router,
            bearer_request(
                Method::POST,
                &uri,
                Some(rpc("initialize", None)),
                Some("wrong-token-value"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(
            body["error"]["data"]["reasonCode"],
            "gateway_auth_throttled"
        );
    }
}
