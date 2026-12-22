//! MCP connection skill review + agent file delivery (W3-29).
//!
//! Board surface (`/api/companies/{companyId}/mcp-skills*`, board-only)
//! and the agent surface (`/api/agents/me/mcp-skills/{skillId}/files`,
//! active-run agents only), ported from TS `routes/mcp-skills.ts`.
//! Approve binds to the reviewed manifest digest and creates NO
//! `company_skills` row (per-run ephemeral delivery is W3-29c).
//!
//! Deferred loudly (plan D1/D12/D15, W3-29b): live `resources/read`
//! fetch on cache miss (named 501 `mcp_transport_unsupported` below),
//! and the `skills/get`
//! refresh after verification failure (frontmatter mismatch marks the
//! skill unavailable/verification_failed directly). TS error texts for
//! Run-identity D18 landed the usable both-check on the agent
//! files read (`skill_read_usable` below: policy-visible AND
//! grant-resolving). Frozen absent: plugin-availability leg,
//! GitHub identity branch (D19), autonomous delegation leg,
//! interaction creation (allowInteraction=false upstream),
//! wrapper personal-owner check (no createdBy in agent-run
//! sessions), and the board-review grant leg.
//!
//! platform denials pass through the house authorization port; zod
//! validation issue text is approximated (status + error pinned).

use std::collections::HashMap;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use uuid::Uuid;

use paperclip_db::ToolMcpSkillRow;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gateway_execution::GatewayHttpError;
use crate::services::authorization::{DecideAction, DecideResource, decide, http_actor};
use crate::services::mcp_skills as svc;
use crate::services::skill_policy::{SkillPolicyPrincipal, evaluate as evaluate_skill_policy};

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies/{companyId}/mcp-skills", get(list_handler))
        .route(
            "/api/companies/{companyId}/mcp-skills/{skillId}/content",
            get(content_handler),
        )
        .route(
            "/api/companies/{companyId}/mcp-skills/{skillId}/approve",
            post(approve_handler),
        )
        .route(
            "/api/companies/{companyId}/mcp-skills/{skillId}/decline",
            post(decline_handler),
        )
        .route(
            "/api/agents/me/mcp-skills/{skillId}/files",
            get(files_handler),
        )
}

fn json_response(status: StatusCode, body: Value) -> Response {
    (status, axum::Json(body)).into_response()
}

fn no_store(mut response: Response) -> Response {
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn gateway(status: StatusCode, message: &str, reason_code: &str) -> Response {
    GatewayHttpError::new(status, message, reason_code, json!({})).render()
}

const LIVE_FETCH_DEFERRED: (&str, &str) = (
    "Live MCP skill fetch is not available yet.",
    "mcp_transport_unsupported",
);

fn skill_not_found() -> ApiError {
    ApiError::not_found("Skill not found")
}

/// Board gate in TS order (assertBoard, then company access).
fn require_board_then_company(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company_id)
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

enum ReviewError {
    Api(ApiError),
    Raw(Response),
}

impl From<ApiError> for ReviewError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl From<paperclip_db::StoreError> for ReviewError {
    fn from(error: paperclip_db::StoreError) -> Self {
        Self::Api(ApiError::from(error))
    }
}

/// assertCanReview (routes :39): board + company + platform
/// `skill_config:update` (fatal-except set) + company skill policy
/// `skills.install` on the external_package locator.
async fn assert_can_review(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &ToolMcpSkillRow,
) -> Result<(), ReviewError> {
    require_board_then_company(actor, company_id)?;
    let board_id = board_user_id(actor);
    let inputs = state
        .store
        .load_authorization_inputs(company_id, "user", &board_id, None, None)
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
        return Err(ReviewError::Api(ApiError::detailed(
            StatusCode::FORBIDDEN,
            decision.explanation,
            "skill_actor_restricted",
            json!({ "code": "skill_actor_restricted" }),
        )));
    }
    let policy = state.store.get_skill_policy(company_id).await?;
    let verdict = evaluate_skill_policy(
        &policy,
        &SkillPolicyPrincipal::board(board_id),
        "skills.install",
        &json!({
            "skillId": row.id.to_string(),
            "sourceType": "external_package",
            "sourceLocator": format!("mcp-connection:{}", row.connection_id),
        }),
    );
    if verdict.get("allowed").and_then(Value::as_bool) != Some(true) {
        let mut body = json!({
            "error": "Skill action denied by company policy",
            "code": "skill_policy_denied",
            "reason": verdict.get("reason").cloned().unwrap_or(Value::Null),
        });
        if let Some(remediation) = verdict
            .get("remediation")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            body["remediation"] = json!(remediation);
        }
        return Err(ReviewError::Raw(json_response(StatusCode::FORBIDDEN, body)));
    }
    Ok(())
}

async fn list_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id): Path<String>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let company_id = Uuid::parse_str(&company_id).map_err(|_| ApiError::resource_not_found())?;
    actor.require_company(company_id)?;
    let skills = svc::list_company_mcp_skills(&state.store, company_id).await?;
    Ok(no_store(json_response(
        StatusCode::OK,
        json!({ "skills": skills }),
    )))
}

struct ApproveInput {
    manifest_digest: String,
    allow_tools: bool,
}

/// Strict approve body (shared :71): manifestDigest
/// `^sha256:[0-9a-f]{64}$` required, allowTools optional boolean,
/// unknown keys rejected. Err carries the 400 response (TS runs
/// zod before the handler, so 400 precedes the UUID 404).
fn parse_approve_body(bytes: &Bytes) -> Result<ApproveInput, Response> {
    let validation_error = |issues: Value| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Validation error", "details": issues }),
        )
    };
    let Ok(value) = serde_json::from_slice::<Value>(bytes) else {
        return Err(json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid JSON body" }),
        ));
    };
    let Some(object) = value.as_object() else {
        return Err(validation_error(json!([{
            "code": "invalid_type",
            "path": [],
            "message": "Expected object",
        }])));
    };
    let mut issues = Vec::new();
    for key in object.keys() {
        if key != "manifestDigest" && key != "allowTools" {
            issues.push(json!({
                "code": "unrecognized_keys",
                "path": [key],
                "message": format!("Unrecognized key: {key}"),
            }));
        }
    }
    let digest = object.get("manifestDigest").and_then(Value::as_str);
    let digest_ok = digest.is_some_and(|text| {
        text.strip_prefix("sha256:").is_some_and(|hex| {
            hex.len() == 64
                && hex
                    .chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
    });
    if !digest_ok {
        issues.push(json!({
            "code": "invalid_string",
            "path": ["manifestDigest"],
            "message": "must be a sha256 digest",
        }));
    }
    let allow_tools = match object.get("allowTools") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            issues.push(json!({
                "code": "invalid_type",
                "path": ["allowTools"],
                "message": "Expected boolean",
            }));
            false
        }
    };
    if !issues.is_empty() {
        return Err(validation_error(Value::Array(issues)));
    }
    Ok(ApproveInput {
        manifest_digest: digest.unwrap_or_default().to_owned(),
        allow_tools,
    })
}

async fn approve_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, skill_id)): Path<(String, String)>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let input = match parse_approve_body(&body) {
        Ok(input) => input,
        Err(response) => return Ok(response),
    };
    let Ok(skill_uuid) = Uuid::parse_str(&skill_id) else {
        return Err(skill_not_found());
    };
    let Ok(company_uuid) = Uuid::parse_str(&company_id) else {
        return Err(skill_not_found());
    };
    // Existence oracle order (TS :93-94): get before review gates.
    let row = svc::get_skill(&state.store, company_uuid, skill_uuid).await?;
    if let Err(error) = assert_can_review(&state, &actor, company_uuid, &row).await {
        return match error {
            ReviewError::Api(api_error) => Err(api_error),
            ReviewError::Raw(response) => Ok(response),
        };
    }
    let updated = svc::approve_skill(
        &state.store,
        company_uuid,
        skill_uuid,
        &input.manifest_digest,
        input.allow_tools,
        &board_user_id(&actor),
        &rfc3339_now(),
    )
    .await?;
    // TS lie (critic): mutation responses carry appName "" and
    // nameCollision false regardless of reality.
    Ok(json_response(
        StatusCode::OK,
        json!({ "skill": svc::to_company_mcp_skill(&updated, "", false) }),
    ))
}

async fn decline_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, skill_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let Ok(skill_uuid) = Uuid::parse_str(&skill_id) else {
        return Err(skill_not_found());
    };
    let Ok(company_uuid) = Uuid::parse_str(&company_id) else {
        return Err(skill_not_found());
    };
    let row = svc::get_skill(&state.store, company_uuid, skill_uuid).await?;
    if let Err(error) = assert_can_review(&state, &actor, company_uuid, &row).await {
        return match error {
            ReviewError::Api(api_error) => Err(api_error),
            ReviewError::Raw(response) => Ok(response),
        };
    }
    let updated = svc::decline_skill(
        &state.store,
        company_uuid,
        skill_uuid,
        &board_user_id(&actor),
        &rfc3339_now(),
    )
    .await?;
    Ok(json_response(
        StatusCode::OK,
        json!({ "skill": svc::to_company_mcp_skill(&updated, "", false) }),
    ))
}

fn verification_failed_response() -> Response {
    gateway(
        StatusCode::CONFLICT,
        "This skill changed in its app and needs to be reviewed again.",
        "mcp_skill_verification_failed",
    )
}

async fn content_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_id, skill_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let Ok(company_uuid) = Uuid::parse_str(&company_id) else {
        return Err(skill_not_found());
    };
    actor.require_company(company_uuid)?;
    let Ok(skill_uuid) = Uuid::parse_str(&skill_id) else {
        return Err(skill_not_found());
    };
    let row = svc::get_skill(&state.store, company_uuid, skill_uuid).await?;
    let Some(manifest_text) = row.manifest.clone() else {
        return Ok(gateway(
            StatusCode::CONFLICT,
            "This skill's content can't be checked, so it can't be shown.",
            "mcp_skill_not_verifiable",
        ));
    };
    let manifest = svc::parse_manifest(&manifest_text);
    let Some(resource) = manifest.iter().find(|file| {
        svc::mcp_skill_relative_path(&row.skill_uri, &file.uri).as_deref() == Some("SKILL.md")
    }) else {
        return Ok(gateway(
            StatusCode::NOT_FOUND,
            "That file is not part of this skill.",
            "mcp_skill_file_not_listed",
        ));
    };
    match svc::read_verified_cached_file(&state.store, &row, resource).await? {
        svc::VerifiedRead::Bytes(bytes) => Ok(no_store(json_response(
            StatusCode::OK,
            json!({
                "markdown": String::from_utf8_lossy(&bytes).into_owned(),
                "manifestDigest": row.manifest_digest,
            }),
        ))),
        svc::VerifiedRead::FrontmatterFailed => {
            let _ = svc::mark_verification_failed(
                &state.store,
                &row,
                &svc::system_actor(),
                "The skill's instructions do not match the description the app listed.",
                &rfc3339_now(),
            )
            .await;
            Ok(verification_failed_response())
        }
        svc::VerifiedRead::CacheMiss => Ok(gateway(
            StatusCode::NOT_IMPLEMENTED,
            LIVE_FETCH_DEFERRED.0,
            LIVE_FETCH_DEFERRED.1,
        )),
    }
}

/// Run-identity D18 usable both-check for the agent skill
/// read (TS `usableConnectionsForAgent` +
/// `resolveConnectionGrant`, `tool-gateway.ts:6761,5404`):
/// the skill's connection must be visible under this
/// agent's tool policy AND its grant must resolve for the
/// run's acting person. Deny is the caller's concealed 404.
async fn skill_read_usable(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    run: &paperclip_db::RunContextRow,
    connection: &paperclip_db::ToolConnectionRow,
) -> Result<bool, ApiError> {
    use crate::routes_tool_profiles::{DecideInput, DecideRunContext, decide_tool_access};
    // Policy leg: any descriptor of this connection the
    // agent tool policy allows (or marks require_approval).
    let descriptors = crate::routes_tool_gateways::build_descriptors(state, company_id).await?;
    let mut visible = false;
    for descriptor in descriptors
        .iter()
        .filter(|descriptor| descriptor.connection_id == Some(connection.id))
    {
        let input = DecideInput {
            company_id,
            actor_type: "agent".to_owned(),
            actor_id: agent_id.to_string(),
            agent_id: Some(agent_id.to_string()),
            run: Some(DecideRunContext {
                heartbeat_run_id: Some(run_id.to_string()),
                originating_agent_id: Some(agent_id.to_string()),
                issue_id: run.issue_id.map(|id| id.to_string()),
                project_id: None,
                routine_id: None,
                gateway_id: None,
                gateway_token_id: None,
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
            arguments: json!({}),
            side_effecting: descriptor.risk != "read",
            consume_rate_limit: false,
        };
        let outcome = decide_tool_access(&state.store, &input)
            .await
            .map_err(ApiError::from)?;
        let allowed = outcome
            .decision
            .get("allowed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let kind = outcome
            .decision
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if allowed || kind == "require_approval" {
            visible = true;
            break;
        }
    }
    if !visible {
        return Ok(false);
    }
    // Grant leg (`resolveConnectionGrantForSession` with
    // allowInteraction=false; plugin/GitHub/delegation legs
    // frozen-absent, see module header).
    let acting = run
        .responsible_user_id
        .as_deref()
        .and_then(crate::routes_issues::d1_person);
    let acting_active = match acting.as_deref() {
        Some(id) => match Uuid::parse_str(id) {
            Ok(user_id) => state
                .store
                .get_active_user_company_role(company_id, user_id)
                .await?
                .is_some(),
            Err(_) => false,
        },
        None => false,
    };
    let grants = state
        .store
        .list_tool_connection_grants(company_id, connection.id)
        .await?;
    match connection.credential_policy.as_str() {
        "per_agent" => {
            let agent_grants: Vec<&paperclip_db::ConnectionGrantRow> = grants
                .iter()
                .filter(|grant| grant.status == "active" && grant.kind == "agent")
                .collect();
            if agent_grants.is_empty() {
                return Ok(false);
            }
            if agent_grants
                .iter()
                .any(|grant| grant.subject_agent_id.as_deref() == Some(&agent_id.to_string()))
            {
                return Ok(true);
            }
            let ids: Vec<String> = agent_grants.iter().map(|grant| grant.id.clone()).collect();
            let delegations = state
                .store
                .list_connection_grant_delegations(company_id, &ids)
                .await?;
            Ok(delegations
                .iter()
                .any(|row| row.agent_id == agent_id.to_string()))
        }
        "shared" => {
            skill_read_org_usable(state, company_id, &grants, acting.as_deref(), acting_active)
                .await
        }
        _ => {
            // User leg first (TS `findUserGrant`): an acting
            // person must be an active member; inactive throws
            // upstream, which surfaces here as not usable.
            if let Some(acting_id) = acting.as_deref() {
                if !acting_active {
                    return Ok(false);
                }
                if grants.iter().any(|grant| {
                    grant.status == "active"
                        && grant.kind == "user"
                        && grant.subject_user_id.as_deref() == Some(acting_id)
                }) {
                    return Ok(true);
                }
            }
            if connection.credential_policy == "per_user" {
                return Ok(false);
            }
            skill_read_org_usable(state, company_id, &grants, acting.as_deref(), acting_active)
                .await
        }
    }
}

/// Organization grant leg (`findOrganizationGrant`): the
/// active default org grant, with the audience rule (an
/// empty member list admits any acting person; a non-empty
/// list must include the acting person, who must also be an
/// active member).
async fn skill_read_org_usable(
    state: &AppState,
    company_id: Uuid,
    grants: &[paperclip_db::ConnectionGrantRow],
    acting: Option<&str>,
    acting_active: bool,
) -> Result<bool, ApiError> {
    let Some(grant) = grants
        .iter()
        .find(|grant| grant.status == "active" && grant.kind == "organization" && grant.is_default)
    else {
        return Ok(false);
    };
    if acting.is_some() && !acting_active {
        return Ok(false);
    }
    let members = state
        .store
        .list_connection_grant_members(company_id, std::slice::from_ref(&grant.id))
        .await?;
    let member_ids: Vec<&str> = members
        .iter()
        .filter(|member| member.subject_type == "user")
        .map(|member| member.subject_id.as_str())
        .collect();
    Ok(member_ids.is_empty() || acting.is_some_and(|id| member_ids.contains(&id)))
}

fn header_run_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-paperclip-run-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn run_context_error(message: &str, reason_code: &str) -> Response {
    gateway(StatusCode::FORBIDDEN, message, reason_code)
}

#[allow(clippy::too_many_arguments)]
async fn files_handler(
    State(state): State<AppState>,
    actor: Actor,
    headers: HeaderMap,
    Path(skill_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    // Active-run actor shape (TS :113): run-token actors carry run_id,
    // API-key actors supply it via the header (verified against the
    // run row below, TS resolveRunContext).
    let (agent_id, company_id, token_run) = match &actor {
        Actor::Agent {
            agent_id,
            company_id,
            run_id,
            ..
        } => (*agent_id, *company_id, *run_id),
        _ => {
            return Err(ApiError::unauthorized(
                "Active agent run authentication required",
            ));
        }
    };
    let header_run = header_run_id(&headers);
    if let (Some(token), Some(header)) = (token_run, &header_run)
        && Uuid::parse_str(header).ok() != Some(token)
        && header != &token.to_string()
    {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            json!({
                "error": "Run id header does not match agent token",
                "code": "run_id_mismatch",
            }),
        ));
    }
    let run_id = match token_run {
        Some(token) => Some(token),
        None => header_run
            .as_deref()
            .and_then(|text| Uuid::parse_str(text).ok()),
    };
    let Some(run_id) = run_id else {
        return Err(ApiError::unauthorized(
            "Active agent run authentication required",
        ));
    };
    let path = query.get("path").map(String::as_str);
    let skill_uuid = Uuid::parse_str(&skill_id).ok();
    let Some(path) = path.filter(|path| !path.is_empty() && path.len() <= 1024) else {
        return Err(ApiError::not_found("File not found"));
    };
    let Some(skill_uuid) = skill_uuid else {
        return Err(ApiError::not_found("File not found"));
    };

    // TS readConnectionSkillFile order (:12437): skill, connection,
    // run session, then the usable gate (deferred, plan D15).
    let not_found = || {
        gateway(
            StatusCode::NOT_FOUND,
            "Skill not found",
            "mcp_skill_not_found",
        )
    };
    let Some(row) = state
        .store
        .get_tool_mcp_skill(company_id, skill_uuid)
        .await?
    else {
        return Ok(not_found());
    };
    if row.status != "approved"
        || row.approved_manifest_digest != row.manifest_digest
        || row.manifest_digest.is_none()
    {
        return Ok(not_found());
    }
    let Some(connection) = state
        .store
        .get_tool_connection_in_company(company_id, row.connection_id)
        .await?
        .filter(|connection| connection.enabled && connection.status == "active")
    else {
        return Ok(not_found());
    };
    let Some(run) = state.store.get_run_context(company_id, run_id).await? else {
        return Ok(run_context_error(
            "Run does not belong to company",
            "run_company_mismatch",
        ));
    };
    if run.agent_id != agent_id {
        return Ok(run_context_error(
            "Run does not belong to agent",
            "run_agent_mismatch",
        ));
    }
    if run.status != "running" {
        return Ok(run_context_error("Run is not active", "run_inactive"));
    }
    // Run-identity D18 usable both-check (TS
    // `usableConnectionsForAgent`): policy-visible AND
    // grant-resolving; deny conceals as the same 404.
    if !skill_read_usable(&state, company_id, agent_id, run_id, &run, &connection).await? {
        return Ok(not_found());
    }

    let manifest = row
        .manifest
        .as_deref()
        .map(svc::parse_manifest)
        .unwrap_or_default();
    let Some(resource) = svc::mcp_skill_manifest_file(&row.skill_uri, &manifest, path).cloned()
    else {
        return Ok(gateway(
            StatusCode::NOT_FOUND,
            "That file is not part of this skill.",
            "mcp_skill_file_not_listed",
        ));
    };
    match svc::read_verified_cached_file(&state.store, &row, &resource).await? {
        svc::VerifiedRead::Bytes(bytes) => {
            let mut response = bytes.into_response();
            response.headers_mut().insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("no-store"),
            );
            response.headers_mut().insert(
                header::HeaderName::from_static("x-content-type-options"),
                header::HeaderValue::from_static("nosniff"),
            );
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/octet-stream"),
            );
            Ok(response)
        }
        svc::VerifiedRead::FrontmatterFailed => {
            let _ = svc::mark_verification_failed(
                &state.store,
                &row,
                &svc::system_actor(),
                "The skill's instructions do not match the description the app listed.",
                &rfc3339_now(),
            )
            .await;
            Ok(verification_failed_response())
        }
        svc::VerifiedRead::CacheMiss => Ok(gateway(
            StatusCode::NOT_IMPLEMENTED,
            LIVE_FETCH_DEFERRED.0,
            LIVE_FETCH_DEFERRED.1,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolApplicationFull, NewToolConnection, Store};
    use sha2::Digest as _;

    const AT: &str = "2026-06-01T12:00:00.000Z";
    const AT2: &str = "2026-06-01T12:01:00.000Z";

    fn test_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w329-route-test-{}-{}",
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
        AppState::new(store, test_config())
    }

    struct Seed {
        company: Uuid,
        user: Uuid,
        connection: Uuid,
        agent: Uuid,
        run: Uuid,
    }

    async fn seed(state: &AppState, connection_name: &str) -> Seed {
        let company = state
            .store
            .create_company("Co", &format!("CO{}", Uuid::new_v4().simple()))
            .await
            .expect("company")
            .id;
        let user = state
            .store
            .create_user("owner", &format!("owner-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("user");
        state
            .store
            .ensure_membership(company, "user", &user.id.to_string(), Some("owner"))
            .await
            .expect("membership");
        let app = state
            .store
            .create_tool_application(
                company,
                &NewToolApplicationFull {
                    application_key: Some(format!("app-{}", Uuid::new_v4().simple())),
                    name: "Skills Fixture App".to_owned(),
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
            .expect("application");
        let conn = state
            .store
            .create_tool_connection(
                company,
                &NewToolConnection {
                    id: Uuid::now_v7(),
                    application_id: app.id,
                    application_to_create: None,
                    name: connection_name.to_owned(),
                    uid: format!("conn/{}", Uuid::new_v4().simple()),
                    connection_kind: "managed".to_owned(),
                    connection_purpose: "tool".to_owned(),
                    ownership: "customer".to_owned(),
                    transport: "mcp_remote".to_owned(),
                    auth_kind: "oauth".to_owned(),
                    credential_policy: "per_user".to_owned(),
                    status: "active".to_owned(),
                    enabled: true,
                    agent_instructions: None,
                    config: "{}".to_owned(),
                    transport_config: "{}".to_owned(),
                    credential_refs: "[]".to_owned(),
                    credential_secret_refs: "[]".to_owned(),
                    created_by_agent_id: None,
                    created_by_user_id: Some(user.id.to_string()),
                },
            )
            .await
            .expect("connection");
        let agent = state
            .store
            .create_agent(
                company,
                "Worker",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some(&user.id.to_string()),
                false,
            )
            .await
            .expect("agent");
        // Run-identity D18 usable substrate: a catalog entry +
        // default-allow agent profile binding (policy leg) and
        // an active per-user grant for the run responsible
        // (grant leg; the connection is `per_user`).
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, name, tool_name, description, input_schema, risk_level, version_hash, first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, 'skill_tool', 'skill_tool', 'Skill tool', '{}', 'read', 'vh', ?, ?, ?, ?)",
        )
        .bind(Uuid::now_v7().to_string())
        .bind(company.to_string())
        .bind(app.id.to_string())
        .bind(conn.id.to_string())
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        let profile = state
            .store
            .create_tool_profile(
                company,
                &paperclip_db::NewToolProfile {
                    profile_key: format!("skill-read-{}", Uuid::now_v7().simple()),
                    name: "Skill read allow".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "allow".to_owned(),
                    metadata: json!({}),
                    entries: vec![],
                },
            )
            .await
            .expect("profile");
        state
            .store
            .create_profile_binding(
                company,
                profile.id,
                "agent",
                &agent.id.to_string(),
                0,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("profile binding");
        state
            .store
            .insert_connection_grant(
                company,
                conn.id,
                "user",
                Some(&user.id.to_string()),
                None,
                "{}",
                "[]",
                false,
                Some(&user.id.to_string()),
                None,
                AT,
            )
            .await
            .expect("user grant");
        let run = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
             status, responsible_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', 'running', ?, ?, ?)",
        )
        .bind(run.to_string())
        .bind(company.to_string())
        .bind(agent.id.to_string())
        .bind(user.id.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("run row");
        Seed {
            company,
            user: user.id,
            connection: conn.id,
            agent: agent.id,
            run,
        }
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

    fn agent_actor(seed: &Seed, run_id: Option<Uuid>) -> Actor {
        Actor::Agent {
            agent_id: seed.agent,
            company_id: seed.company,
            responsible_user_id: seed.user.to_string(),
            run_id,
            relayed_human_user_id: None,
        }
    }

    async fn respond(result: Result<Response, ApiError>) -> (StatusCode, HeaderMap, Value) {
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    fn sha256_digest(bytes: &[u8]) -> String {
        let digest = sha2::Sha256::digest(bytes);
        let mut out = String::from("sha256:");
        for byte in digest {
            out.push_str(&format!("{byte:02x}"));
        }
        out
    }

    fn entry(name: &str, files: &[(&str, &[u8])]) -> Value {
        entry_with_frontmatter(name, "Refund help", None, files)
    }

    fn entry_with_frontmatter(
        name: &str,
        description: &str,
        extra: Option<Value>,
        files: &[(&str, &[u8])],
    ) -> Value {
        let mut frontmatter = json!({ "name": name, "description": description });
        if let Some(extra) = extra {
            frontmatter
                .as_object_mut()
                .expect("object")
                .extend(extra.as_object().expect("extra object").clone());
        }
        json!({
            "uri": format!("skills://{name}/SKILL.md"),
            "frontmatter": frontmatter,
            "resources": files
                .iter()
                .map(|(uri, bytes)| json!({
                    "uri": uri,
                    "digest": sha256_digest(bytes),
                    "size": bytes.len(),
                }))
                .collect::<Vec<_>>(),
        })
    }

    fn skill_md(name: &str, description: &str) -> Vec<u8> {
        format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n").into_bytes()
    }

    async fn apply(state: &AppState, seed: &Seed, value: &Value) -> Option<ToolMcpSkillRow> {
        svc::apply_entry(&state.store, seed.company, seed.connection, value, None, AT)
            .await
            .expect("apply entry")
    }

    async fn cache_bytes(
        state: &AppState,
        seed: &Seed,
        row: &ToolMcpSkillRow,
        path: &str,
        bytes: &[u8],
    ) {
        let manifest = svc::parse_manifest(row.manifest.as_deref().expect("manifest"));
        let resource = svc::mcp_skill_manifest_file(&row.skill_uri, &manifest, path)
            .expect("listed")
            .clone();
        state
            .store
            .insert_tool_mcp_skill_file(&paperclip_db::NewToolMcpSkillFile {
                company_id: seed.company,
                connection_id: seed.connection,
                file_uri: resource.uri.clone(),
                digest: resource.digest.clone(),
                size: resource.size,
                content_base64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    bytes,
                ),
                created_at: AT.to_owned(),
            })
            .await
            .expect("cache file");
    }

    #[test]
    fn manifest_digest_is_order_free_and_size_sensitive() {
        let a = svc::McpSkillResource {
            uri: "skills://refunds/SKILL.md".to_owned(),
            digest: "sha256:aaa".to_owned(),
            size: 10,
        };
        let b = svc::McpSkillResource {
            uri: "skills://refunds/x.md".to_owned(),
            digest: "sha256:bbb".to_owned(),
            size: 3,
        };
        let forward = svc::mcp_skill_manifest_digest(&[a.clone(), b.clone()]);
        let reversed = svc::mcp_skill_manifest_digest(&[b.clone(), a.clone()]);
        assert_eq!(forward, reversed);
        let mut changed = a.clone();
        changed.size = 11;
        assert_ne!(forward, svc::mcp_skill_manifest_digest(&[changed, b]));
        assert!(forward.starts_with("sha256:"));
    }

    #[test]
    fn entry_check_structural_rules() {
        let md = skill_md("refunds", "Refund help");
        let ok = entry("refunds", &[("skills://refunds/SKILL.md", &md[..])]);
        assert!(matches!(
            svc::check_mcp_skill_entry(&ok),
            svc::McpSkillEntryCheck::Ok(_)
        ));

        // URI last segment must equal frontmatter name.
        let mut mismatch = ok.clone();
        mismatch["frontmatter"]["name"] = json!("other");
        assert!(matches!(
            svc::check_mcp_skill_entry(&mismatch),
            svc::McpSkillEntryCheck::Invalid {
                reason: "invalid",
                ..
            }
        ));

        // Resource outside the skill root.
        let outside = entry(
            "refunds",
            &[
                ("skills://refunds/SKILL.md", &md[..]),
                ("skills://other/SKILL.md", &md[..]),
            ],
        );
        assert!(matches!(
            svc::check_mcp_skill_entry(&outside),
            svc::McpSkillEntryCheck::Invalid {
                reason: "invalid",
                ..
            }
        ));

        // Missing SKILL.md in manifest.
        let missing = entry("refunds", &[("skills://refunds/x.md", b"x")]);
        assert!(matches!(
            svc::check_mcp_skill_entry(&missing),
            svc::McpSkillEntryCheck::Invalid {
                reason: "invalid",
                ..
            }
        ));

        // Dynamic passes validation (stored unavailable/dynamic later).
        let dynamic = json!({
            "uri": "skills://refunds/SKILL.md",
            "frontmatter": { "name": "refunds", "description": "Refund help" },
            "resources": "dynamic",
        });
        assert!(matches!(
            svc::check_mcp_skill_entry(&dynamic),
            svc::McpSkillEntryCheck::Ok(svc::McpSkillEntry {
                resources: svc::McpSkillEntryResources::Dynamic,
                ..
            })
        ));

        // 17 MiB total is too_large, not invalid.
        let big = json!({
            "uri": "skills://refunds/SKILL.md",
            "frontmatter": { "name": "refunds", "description": "Refund help" },
            "resources": [{
                "uri": "skills://refunds/SKILL.md",
                "digest": format!("sha256:{}", "a".repeat(64)),
                "size": 17 * 1024 * 1024,
            }],
        });
        assert!(matches!(
            svc::check_mcp_skill_entry(&big),
            svc::McpSkillEntryCheck::Invalid {
                reason: "too_large",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn apply_transitions_preserve_and_revoke() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let md = skill_md("refunds", "Refund help");
        let support: &[u8] = b"Dear customer\n";
        let make = |support_bytes: &[u8]| {
            entry(
                "refunds",
                &[
                    ("skills://refunds/SKILL.md", &md[..]),
                    ("skills://refunds/examples/email.md", support_bytes),
                ],
            )
        };

        // New listing: pending_review/new, manifest stored.
        let row = apply(&state, &seed, &make(support)).await.expect("row");
        assert_eq!(row.status, "pending_review");
        assert_eq!(row.status_reason.as_deref(), Some("new"));
        let digest = row.manifest_digest.clone().expect("digest");

        // Reorder keeps the digest; unchanged relisting preserves state.
        let mut reordered = make(support);
        reordered["resources"]
            .as_array_mut()
            .expect("array")
            .reverse();
        let again = apply(&state, &seed, &reordered).await.expect("row");
        assert_eq!(again.id, row.id);
        assert_eq!(again.manifest_digest.as_deref(), Some(digest.as_str()));
        assert_eq!(again.status, "pending_review");
        assert_eq!(again.last_seen_at, AT);

        // Approve, then unchanged relisting keeps the approval bound.
        let approved = svc::approve_skill(
            &state.store,
            seed.company,
            row.id,
            &digest,
            false,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect("approve");
        assert_eq!(approved.status, "approved");
        let kept = apply(&state, &seed, &make(support)).await.expect("row");
        assert_eq!(kept.status, "approved");
        assert_eq!(
            kept.approved_manifest_digest.as_deref(),
            Some(digest.as_str())
        );

        // Changed supporting file revokes to pending_review/changed.
        let changed = apply(&state, &seed, &make(b"Dear customer!\n"))
            .await
            .expect("row");
        assert_eq!(changed.status, "pending_review");
        assert_eq!(changed.status_reason.as_deref(), Some("changed"));
        assert_eq!(changed.approved_manifest_digest, None);
        let changed_digest = changed.manifest_digest.clone().expect("digest");
        assert_ne!(changed_digest, digest);

        // verification_failed sticks on unchanged relisting...
        svc::mark_verification_failed(
            &state.store,
            &changed,
            &svc::system_actor(),
            "test detail",
            AT2,
        )
        .await
        .expect("mark");
        let stuck = apply(&state, &seed, &make(b"Dear customer!\n"))
            .await
            .expect("row");
        assert_eq!(stuck.status, "unavailable");
        assert_eq!(stuck.status_reason.as_deref(), Some("verification_failed"));

        // ...but a removed skill resurrects on unchanged relisting (TS).
        svc::mark_removed(&state.store, &stuck, &svc::system_actor(), AT2)
            .await
            .expect("mark removed");
        let revived = apply(&state, &seed, &make(b"Dear customer!\n"))
            .await
            .expect("row");
        assert_eq!(revived.status, "pending_review");
        assert_eq!(revived.status_reason.as_deref(), Some("changed"));

        // Dynamic entry stores unavailable/dynamic with no manifest.
        let dynamic = json!({
            "uri": "skills://dyno/SKILL.md",
            "frontmatter": { "name": "dyno", "description": "Generated" },
            "resources": "dynamic",
        });
        let dyn_row = apply(&state, &seed, &dynamic).await.expect("row");
        assert_eq!(dyn_row.status, "unavailable");
        assert_eq!(dyn_row.status_reason.as_deref(), Some("dynamic"));
        assert_eq!(dyn_row.manifest, None);
    }

    #[tokio::test]
    async fn approve_service_guards() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let md = skill_md("refunds", "Refund help");
        let row = apply(
            &state,
            &seed,
            &entry("refunds", &[("skills://refunds/SKILL.md", &md[..])]),
        )
        .await
        .expect("row");

        // Stale digest refuses with the pinned 409 code.
        let stale = format!("sha256:{}", "0".repeat(64));
        let err = svc::approve_skill(
            &state.store,
            seed.company,
            row.id,
            &stale,
            false,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect_err("stale digest");
        let (status, _, body) = respond(Err(err)).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "mcp_skill_manifest_changed");

        // Dynamic (manifest-less) skill is not approvable: 422.
        let dynamic = json!({
            "uri": "skills://dyno/SKILL.md",
            "frontmatter": { "name": "dyno", "description": "Generated" },
            "resources": "dynamic",
        });
        let dyn_row = apply(&state, &seed, &dynamic).await.expect("row");
        let err = svc::approve_skill(
            &state.store,
            seed.company,
            dyn_row.id,
            &stale,
            false,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect_err("dynamic approve");
        let (status, _, body) = respond(Err(err)).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["code"], "mcp_skill_not_approvable");

        // allowTools honored only when requested tools exist.
        let with_tools = entry_with_frontmatter(
            "toolly",
            "Tool user",
            Some(json!({ "allowed-tools": "Bash(git:*) Read" })),
            &[(
                "skills://toolly/SKILL.md",
                &skill_md("toolly", "Tool user")[..],
            )],
        );
        // NOTE: frontmatter allowed-tools is not in the SKILL.md bytes;
        // approve only reads the stored frontmatter.
        let tool_row = apply(&state, &seed, &with_tools).await.expect("row");
        let tool_digest = tool_row.manifest_digest.clone().expect("digest");
        let ok = svc::approve_skill(
            &state.store,
            seed.company,
            tool_row.id,
            &tool_digest,
            true,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect("approve with tools");
        assert!(ok.allowed_tools_approved);
    }

    async fn board_list(
        state: &AppState,
        actor: Actor,
        company: Uuid,
    ) -> (StatusCode, HeaderMap, Value) {
        respond(list_handler(State(state.clone()), actor, Path(company.to_string())).await).await
    }

    #[tokio::test]
    async fn board_list_and_review_flow() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let md = skill_md("refunds", "Refund help");
        let row = apply(
            &state,
            &seed,
            &entry(
                "refunds",
                &[
                    ("skills://refunds/SKILL.md", &md[..]),
                    ("skills://refunds/examples/email.md", b"Dear customer\n"),
                ],
            ),
        )
        .await
        .expect("row");
        let digest = row.manifest_digest.clone().expect("digest");
        let board = session_board(seed.user, vec![seed.company]);

        // Board list: real appName, no collision, no-store.
        let (status, headers, body) = board_list(&state, board.clone(), seed.company).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let skills = body["skills"].as_array().expect("skills");
        assert_eq!(skills.len(), 1);
        let listed = &skills[0];
        assert_eq!(listed["name"], "refunds");
        assert_eq!(listed["appName"], "Skills Fixture");
        assert_eq!(listed["status"], "pending_review");
        assert_eq!(listed["statusReason"], "new");
        assert_eq!(listed["fileCount"], 2);
        assert_eq!(listed["totalBytes"], md.len() + 14);
        assert_eq!(listed["nameCollision"], false);
        assert_eq!(listed["manifestDigest"], digest);

        // Agent cannot list (board gate first, TS order).
        let (status, _, _) = board_list(&state, agent_actor(&seed, None), seed.company).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Approve with a stale digest: 409 with the pinned code.
        let stale = format!("sha256:{}", "0".repeat(64));
        let (status, _, body) = respond(
            approve_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
                Bytes::from(json!({ "manifestDigest": stale }).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["code"], "mcp_skill_manifest_changed");

        // Approve with the reviewed digest: 200 + TS mutation lie.
        let (status, _, body) = respond(
            approve_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
                Bytes::from(json!({ "manifestDigest": digest }).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["skill"]["status"], "approved");
        assert_eq!(body["skill"]["appName"], "");
        assert_eq!(body["skill"]["nameCollision"], false);

        // Unknown skill: 404 even for an agent actor (get precedes gates).
        let (status, _, body) = respond(
            approve_handler(
                State(state.clone()),
                agent_actor(&seed, None),
                Path((seed.company.to_string(), Uuid::new_v4().to_string())),
                Bytes::from(json!({ "manifestDigest": digest }).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Skill not found");

        // Known skill + agent actor: board gate 403.
        let (status, _, _) = respond(
            approve_handler(
                State(state.clone()),
                agent_actor(&seed, None),
                Path((seed.company.to_string(), row.id.to_string())),
                Bytes::from(json!({ "manifestDigest": digest }).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Malformed JSON and schema violations are 400 and precede 404.
        let (status, _, body) = respond(
            approve_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), "not-a-uuid".to_owned())),
                Bytes::from_static(b"{not json"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Invalid JSON body");

        let (status, _, body) = respond(
            approve_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
                Bytes::from(json!({ "manifestDigest": "nope", "extra": 1 }).to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Validation error");

        // Decline flips state and clears the binding.
        let (status, _, body) = respond(
            decline_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["skill"]["status"], "declined");
        assert_eq!(body["skill"]["manifestDigest"], digest);
    }

    #[tokio::test]
    async fn board_content_cached_and_deferrals() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let md = skill_md("refunds", "Refund help");
        let row = apply(
            &state,
            &seed,
            &entry("refunds", &[("skills://refunds/SKILL.md", &md[..])]),
        )
        .await
        .expect("row");
        let digest = row.manifest_digest.clone().expect("digest");
        let board = session_board(seed.user, vec![seed.company]);

        // Cache miss: live fetch deferred loudly (501).
        let (status, _, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["reasonCode"], "mcp_transport_unsupported");

        // Cached SKILL.md serves markdown bound to the manifest digest.
        cache_bytes(&state, &seed, &row, "SKILL.md", &md).await;
        let (status, headers, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), row.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(body["markdown"], String::from_utf8_lossy(&md).into_owned());
        assert_eq!(body["manifestDigest"], digest);

        // Non-UUID skill id: plain 404.
        let (status, _, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), "nope".to_owned())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Skill not found");
        assert!(body.get("reasonCode").is_none());

        // Unknown UUID: service 404, still no reasonCode (3rd shape).
        let (status, _, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), Uuid::new_v4().to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert!(body.get("reasonCode").is_none());

        // Dynamic skill content: 409 not verifiable (gateway shape).
        let dynamic = json!({
            "uri": "skills://dyno/SKILL.md",
            "frontmatter": { "name": "dyno", "description": "Generated" },
            "resources": "dynamic",
        });
        let dyn_row = apply(&state, &seed, &dynamic).await.expect("row");
        let (status, _, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), dyn_row.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reasonCode"], "mcp_skill_not_verifiable");

        // Frontmatter tamper inside cached bytes (digest matches the
        // tampered manifest): 409 + skill marked verification_failed.
        let tampered_md = skill_md("refunds", "Tampered description");
        let trow = apply(
            &state,
            &seed,
            &entry_with_frontmatter(
                "refunds2",
                "Refund help",
                None,
                &[("skills://refunds2/SKILL.md", &tampered_md[..])],
            ),
        )
        .await
        .expect("row2");
        cache_bytes(&state, &seed, &trow, "SKILL.md", &tampered_md).await;
        let (status, _, body) = respond(
            content_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.company.to_string(), trow.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(body["reasonCode"], "mcp_skill_verification_failed");
        let after = svc::get_skill(&state.store, seed.company, trow.id)
            .await
            .expect("row after");
        assert_eq!(after.status, "unavailable");
        assert_eq!(after.status_reason.as_deref(), Some("verification_failed"));
    }

    async fn approved_cached_skill(state: &AppState, seed: &Seed) -> ToolMcpSkillRow {
        let md = skill_md("refunds", "Refund help");
        let support: &[u8] = b"Dear customer\n";
        let row = apply(
            state,
            seed,
            &entry(
                "refunds",
                &[
                    ("skills://refunds/SKILL.md", &md[..]),
                    ("skills://refunds/examples/email.md", support),
                ],
            ),
        )
        .await
        .expect("row");
        let digest = row.manifest_digest.clone().expect("digest");
        let approved = svc::approve_skill(
            &state.store,
            seed.company,
            row.id,
            &digest,
            false,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect("approve");
        cache_bytes(state, seed, &approved, "examples/email.md", support).await;
        cache_bytes(state, seed, &approved, "SKILL.md", &md).await;
        approved
    }

    #[allow(clippy::too_many_arguments)]
    async fn files_call(
        state: &AppState,
        actor: Actor,
        skill: &str,
        path: Option<&str>,
        run_header: Option<Uuid>,
    ) -> (StatusCode, HeaderMap, Vec<u8>) {
        let mut headers = HeaderMap::new();
        if let Some(run) = run_header {
            headers.insert(
                "x-paperclip-run-id",
                run.to_string().parse().expect("header value"),
            );
        }
        let mut query = HashMap::new();
        if let Some(path) = path {
            query.insert("path".to_owned(), path.to_owned());
        }
        let result = files_handler(
            State(state.clone()),
            actor,
            headers,
            Path(skill.to_owned()),
            Query(query),
        )
        .await;
        let response = match result {
            Ok(response) => response,
            Err(error) => error.into_response(),
        };
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body")
            .to_vec();
        (status, headers, bytes)
    }

    #[tokio::test]
    async fn agent_files_happy_and_guards() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let row = approved_cached_skill(&state, &seed).await;
        let skill = row.id.to_string();

        // Run-token actor reads exact bytes with pinned headers.
        let (status, headers, bytes) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("examples/email.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"Dear customer\n");
        assert_eq!(headers["cache-control"], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers["content-type"], "application/octet-stream");

        // API-key actor (no token run) + header run id also works.
        let (status, _, bytes) = files_call(
            &state,
            agent_actor(&seed, None),
            &skill,
            Some("examples/email.md"),
            Some(seed.run),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"Dear customer\n");

        // No run anywhere: 401.
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, None),
            &skill,
            Some("examples/email.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("json")["error"],
            "Active agent run authentication required"
        );

        // Token run + mismatched header: 403 run_id_mismatch.
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("examples/email.md"),
            Some(Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["code"], "run_id_mismatch");

        // Board actor is not an agent run: 401.
        let board = session_board(seed.user, vec![seed.company]);
        let (status, _, _) =
            files_call(&state, board, &skill, Some("examples/email.md"), None).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);

        // Missing query path and bad skill id collapse to plain 404.
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("json")["error"],
            "File not found"
        );
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            "not-a-uuid",
            Some("examples/email.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).expect("json")["error"],
            "File not found"
        );

        // Unlisted and traversal paths: gateway 404, never a fetch.
        for path in ["examples/credit-note.md", "../other/SKILL.md"] {
            let (status, _, body) = files_call(
                &state,
                agent_actor(&seed, Some(seed.run)),
                &skill,
                Some(path),
                None,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "path {path}");
            let body: Value = serde_json::from_slice(&body).expect("json");
            assert_eq!(
                body["reasonCode"], "mcp_skill_file_not_listed",
                "path {path}"
            );
        }
    }

    #[tokio::test]
    async fn agent_files_usable_both_check_denies() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let row = approved_cached_skill(&state, &seed).await;
        let skill = row.id.to_string();
        // Baseline: both legs resolve.
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // Grant leg: revoked user grant conceals as 404.
        sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE company_id = ?")
            .bind(seed.company.to_string())
            .execute(state.store.pool())
            .await
            .expect("revoke grant");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        sqlx::query("UPDATE connection_grants SET status = 'active' WHERE company_id = ?")
            .bind(seed.company.to_string())
            .execute(state.store.pool())
            .await
            .expect("restore grant");

        // Grant leg: responsible left the company (TS
        // `grant_owner_membership_inactive` throw -> skip).
        sqlx::query(
            "UPDATE company_memberships SET status = 'former' \
             WHERE company_id = ? AND principal_id = ?",
        )
        .bind(seed.company.to_string())
        .bind(seed.user.to_string())
        .execute(state.store.pool())
        .await
        .expect("former membership");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        sqlx::query(
            "UPDATE company_memberships SET status = 'active' \
             WHERE company_id = ? AND principal_id = ?",
        )
        .bind(seed.company.to_string())
        .bind(seed.user.to_string())
        .execute(state.store.pool())
        .await
        .expect("restore membership");

        // Policy leg: no binding targets this agent any more.
        sqlx::query(
            "UPDATE tool_profile_bindings SET target_id = '00000000-0000-0000-0000-000000000000' \
             WHERE company_id = ? AND target_type = 'agent'",
        )
        .bind(seed.company.to_string())
        .execute(state.store.pool())
        .await
        .expect("unbind profile");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        sqlx::query(
            "UPDATE tool_profile_bindings SET target_id = ? \
             WHERE company_id = ? AND target_type = 'agent'",
        )
        .bind(seed.agent.to_string())
        .bind(seed.company.to_string())
        .execute(state.store.pool())
        .await
        .expect("restore binding");

        // Grant leg: `unknown` responsible is no person (D1);
        // a per_user connection then cannot resolve.
        sqlx::query("UPDATE heartbeat_runs SET responsible_user_id = 'unknown' WHERE id = ?")
            .bind(seed.run.to_string())
            .execute(state.store.pool())
            .await
            .expect("unknown responsible");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn agent_files_per_agent_grant_exemption() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let row = approved_cached_skill(&state, &seed).await;
        let skill = row.id.to_string();

        // Revoke the user grant and switch the connection to
        // per_agent: no agent grant yet -> concealed 404.
        sqlx::query("UPDATE connection_grants SET status = 'revoked' WHERE company_id = ?")
            .bind(seed.company.to_string())
            .execute(state.store.pool())
            .await
            .expect("revoke user grant");
        sqlx::query("UPDATE tool_connections SET credential_policy = 'per_agent' WHERE id = ?")
            .bind(seed.connection.to_string())
            .execute(state.store.pool())
            .await
            .expect("per_agent policy");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);

        // Active agent grant resolves with no person leg at
        // all (TS per-agent exemption): even a former-member
        // responsible still reads.
        state
            .store
            .insert_connection_grant(
                seed.company,
                seed.connection,
                "agent",
                None,
                Some(&seed.agent.to_string()),
                "{}",
                "[]",
                false,
                None,
                None,
                AT,
            )
            .await
            .expect("agent grant");
        sqlx::query(
            "UPDATE company_memberships SET status = 'former' \
             WHERE company_id = ? AND principal_id = ?",
        )
        .bind(seed.company.to_string())
        .bind(seed.user.to_string())
        .execute(state.store.pool())
        .await
        .expect("former membership");
        let (status, _, _) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn agent_files_run_and_state_guards() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let row = approved_cached_skill(&state, &seed).await;
        let skill = row.id.to_string();

        // Unknown run id (API-key path): run_company_mismatch.
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, None),
            &skill,
            Some("examples/email.md"),
            Some(Uuid::new_v4()),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "run_company_mismatch");

        // Run owned by another agent: run_agent_mismatch.
        let other_agent = state
            .store
            .create_agent(
                seed.company,
                "Other",
                paperclip_domain::AgentRole::Engineer,
                &paperclip_domain::AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some(&seed.user.to_string()),
                false,
            )
            .await
            .expect("other agent");
        let other_run = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, \
             status, responsible_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', 'running', ?, ?, ?)",
        )
        .bind(other_run.to_string())
        .bind(seed.company.to_string())
        .bind(other_agent.id.to_string())
        .bind(seed.user.to_string())
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("other run");
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, None),
            &skill,
            Some("examples/email.md"),
            Some(other_run),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "run_agent_mismatch");

        // Non-running run: run_inactive.
        sqlx::query("UPDATE heartbeat_runs SET status = 'queued' WHERE id = ?")
            .bind(seed.run.to_string())
            .execute(state.store.pool())
            .await
            .expect("queue run");
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, None),
            &skill,
            Some("examples/email.md"),
            Some(seed.run),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "run_inactive");
        sqlx::query("UPDATE heartbeat_runs SET status = 'running' WHERE id = ?")
            .bind(seed.run.to_string())
            .execute(state.store.pool())
            .await
            .expect("restore run");

        // Declined skill reads as not found (anti-enumeration collapse).
        svc::decline_skill(
            &state.store,
            seed.company,
            row.id,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect("decline");
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &skill,
            Some("examples/email.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "mcp_skill_not_found");

        // Cross-company skill id: same collapse.
        let other_seed_company = Uuid::new_v4();
        let (status, _, body) = files_call(
            &state,
            Actor::Agent {
                agent_id: seed.agent,
                company_id: other_seed_company,
                responsible_user_id: seed.user.to_string(),
                run_id: Some(seed.run),
                relayed_human_user_id: None,
            },
            &skill,
            Some("examples/email.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "mcp_skill_not_found");
    }

    #[tokio::test]
    async fn agent_files_unapproved_and_cache_miss() {
        let state = local_state().await;
        let seed = seed(&state, "Skills Fixture").await;
        let md = skill_md("refunds", "Refund help");
        let row = apply(
            &state,
            &seed,
            &entry("refunds", &[("skills://refunds/SKILL.md", &md[..])]),
        )
        .await
        .expect("row");

        // Pending (unapproved) skill: 404 collapse even with a live run.
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &row.id.to_string(),
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "mcp_skill_not_found");

        // Approved but uncached: 501 live-fetch deferral.
        let _digest = row.manifest_digest.clone().expect("digest");
        svc::approve_skill(
            &state.store,
            seed.company,
            row.id,
            &_digest,
            false,
            &seed.user.to_string(),
            AT2,
        )
        .await
        .expect("approve");
        let (status, _, body) = files_call(
            &state,
            agent_actor(&seed, Some(seed.run)),
            &row.id.to_string(),
            Some("SKILL.md"),
            None,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        let body: Value = serde_json::from_slice(&body).expect("json");
        assert_eq!(body["reasonCode"], "mcp_transport_unsupported");
    }
}
