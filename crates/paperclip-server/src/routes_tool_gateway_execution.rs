//! Tool gateway sessions, recorded execution, approvals, and
//! the audit feed (W3-22; plan
//! `docs/plans/parity/w3-22-tool-gateway-sessions-execution.md`).
//!
//! Tools of servers outside are used through
//! `services/tool_servers.rs` (P126) after the full governance
//! shell (decide, record, events) runs. Other recorded
//! divergences live in the plan (bounded board guard,
//! signing-secret fallback, legacy idempotency variants).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use paperclip_db::approved_actions::{Decided, EndedCall};
use paperclip_db::{
    InvocationPatch, NewToolGatewaySession, NewToolInvocation, ToolGatewaySessionRow,
    ToolInvocationRow,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::routes_tool_gateways::{GatewayDescriptor, build_descriptors};
use crate::routes_tool_profiles::{DecideInput, DecideRunContext, decide_tool_access};
use crate::services::approved_actions::{carry_out, tell_agents};
use crate::services::slack_api::Slack;
use crate::services::tool_servers;

const TOOL_APPROVAL_DESCRIPTION_SUFFIX: &str = "Requires human approval: calling it posts an approval card on your task and you will be woken with the result once decided.";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/tool-gateway/sessions", post(create_session_handler))
        .route(
            "/api/tool-gateway/sessions/{sessionId}/revoke",
            post(revoke_session_handler),
        )
        .route("/api/tool-gateway/tools", get(list_tools_handler))
        .route("/api/tool-gateway/tools/call", post(call_tool_handler))
        .route(
            "/api/tool-gateway/action-requests/{id}/approve",
            post(approve_handler),
        )
        .route(
            "/api/tool-gateway/action-requests/{id}/decline",
            post(decline_handler),
        )
        .route(
            "/api/companies/{companyId}/tools/action-requests",
            get(list_action_requests_handler),
        )
        .route("/api/tool-gateway/audit", get(audit_feed_handler))
}

// -- shared helpers ------------------------------------------

pub(crate) fn masked(err: ApiError, message: &str) -> ApiError {
    match err {
        ApiError::NotFound(_) => ApiError::not_found(message.to_owned()),
        other => other,
    }
}

#[allow(dead_code)]
pub(crate) fn board_actor_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

fn board_user_id(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => Some(user_id.to_string()),
        _ => None,
    }
}

fn hash_token(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn mint_session_token(session_id: Uuid) -> String {
    let mut secret = [0u8; 32];
    if getrandom::fill(&mut secret).is_err() {
        secret[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        secret[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    }
    format!(
        "pcgt_{session_id}.{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret)
    )
}

fn session_id_from_token(token: &str) -> Option<Uuid> {
    let rest = token.strip_prefix("pcgt_")?;
    let (id, secret) = rest.split_once('.')?;
    if secret.is_empty()
        || !secret
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    if id.len() != 36 {
        return None;
    }
    Uuid::parse_str(id).ok()
}

pub(crate) fn rfc3339(moment: OffsetDateTime) -> String {
    moment.format(&Rfc3339).unwrap_or_default()
}

pub(crate) fn parse_rfc3339(raw: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(raw, &Rfc3339).ok()
}

/// TS `ToolGatewayHttpError` wire shape (`sendGatewayError`):
/// `{error, reasonCode, ...details}` (execution detail stripped
/// by the caller layer; house details never carry it).
#[derive(Debug)]
pub(crate) struct GatewayHttpError {
    pub status: StatusCode,
    pub message: String,
    pub reason_code: String,
    pub details: Value,
}

impl GatewayHttpError {
    pub fn new(status: StatusCode, message: &str, reason_code: &str, details: Value) -> Self {
        Self {
            status,
            message: message.to_owned(),
            reason_code: reason_code.to_owned(),
            details,
        }
    }

    pub fn render(&self) -> Response {
        let mut body = serde_json::Map::new();
        body.insert("error".to_owned(), Value::String(self.message.clone()));
        if !self.reason_code.is_empty() {
            body.insert(
                "reasonCode".to_owned(),
                Value::String(self.reason_code.clone()),
            );
        }
        if let Some(rest) = self.details.as_object() {
            for (key, value) in rest {
                body.insert(key.clone(), value.clone());
            }
        }
        (self.status, Json(Value::Object(body))).into_response()
    }
}

pub(crate) type GatewayResult<T> = Result<T, GatewayHttpError>;

/// The same for those who ask on a task.
impl From<GatewayHttpError> for ApiError {
    fn from(error: GatewayHttpError) -> Self {
        if error.status.is_server_error() {
            return Self::internal(error.message);
        }
        let code = match error.reason_code.as_str() {
            "" => "tool_review_refused",
            code => code,
        };
        Self::detailed(error.status, error.message, code, error.details)
    }
}

impl From<paperclip_db::StoreError> for GatewayHttpError {
    fn from(error: paperclip_db::StoreError) -> Self {
        Self::from(ApiError::from(error))
    }
}

impl From<ApiError> for GatewayHttpError {
    fn from(error: ApiError) -> Self {
        let status = error.status();
        let message = match &error {
            ApiError::BadRequest(msg)
            | ApiError::Unauthorized(msg)
            | ApiError::Forbidden(msg)
            | ApiError::NotFound(msg)
            | ApiError::Conflict(msg)
            | ApiError::Validation(msg)
            | ApiError::Internal(msg)
            | ApiError::TooManyRequests(msg)
            | ApiError::PayloadTooLarge(msg)
            | ApiError::UnsupportedMediaType(msg) => msg.clone(),
            ApiError::IssuePaused { .. } => error.to_string(),
            ApiError::Detailed { message, .. } => message.clone(),
        };
        Self {
            status,
            message,
            reason_code: String::new(),
            details: json!({}),
        }
    }
}

pub(crate) fn render_gateway_result<T>(
    result: GatewayResult<T>,
    ok: impl FnOnce(T) -> Response,
) -> Response {
    match result {
        Ok(value) => ok(value),
        Err(error) => error.render(),
    }
}

// -- execution session (unified pcgt + named) ----------------

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) enum SessionSource {
    Pcgt { session_id: Uuid },
    Named,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct ExecutionSession {
    pub company_id: Uuid,
    pub agent_id: Option<Uuid>,
    pub run_id: Option<Uuid>,
    pub issue_id: Option<Uuid>,
    pub project_id: Option<Uuid>,
    pub gateway_id: Option<Uuid>,
    pub gateway_token_id: Option<Uuid>,
    pub gateway_public_id: Option<String>,
    pub client_subject_type: Option<String>,
    pub client_subject_id: Option<String>,
    pub client_name: Option<String>,
    pub correlation_id: Option<String>,
    pub mcp_session_id: Option<String>,
    pub originating_agent_id: Option<Uuid>,
    pub responsible_user_id: Option<String>,
    pub created_by_user_id: Option<String>,
    pub actor_type: String,
    pub actor_id: String,
    pub source: SessionSource,
}

impl ExecutionSession {
    pub fn is_named(&self) -> bool {
        matches!(self.source, SessionSource::Named)
    }
}

async fn session_audit(
    state: &AppState,
    row: &ToolGatewaySessionRow,
    action: &str,
    outcome: &str,
    reason_code: Option<&str>,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .insert_audit_event(
            row.company_id,
            &paperclip_db::NewToolAccessAuditEvent {
                gateway_id: row.gateway_id,
                gateway_token_id: row.gateway_token_id,
                gateway_public_id: row.gateway_public_id.clone(),
                client_name: row.client_name.clone(),
                correlation_id: row.correlation_id.clone(),
                connection_id: None,
                catalog_entry_id: None,
                actor_type: "agent".to_owned(),
                actor_id: Some(row.agent_id.to_string()),
                action: action.to_owned(),
                outcome: outcome.to_owned(),
                reason_code: reason_code.map(str::to_owned),
                details,
            },
        )
        .await?;
    Ok(())
}

const SESSION_INVALID_MESSAGE: &str = "Tool gateway session is expired or invalid";

fn session_auth_error(reason_code: &str, details: Value) -> GatewayHttpError {
    GatewayHttpError::new(
        StatusCode::UNAUTHORIZED,
        SESSION_INVALID_MESSAGE,
        reason_code,
        details,
    )
}

/// A session works on its task only while the person who opened it, if
/// any, and its run may both read the task (D81, D82).
async fn session_may_use_work(
    state: &AppState,
    row: &ToolGatewaySessionRow,
) -> GatewayResult<bool> {
    let Some(issue_id) = row.issue_id else {
        return Ok(true);
    };
    if let Some(opener) = row.created_by_user_id.as_deref() {
        let opener = Some(opener);
        let allowed = state
            .store
            .person_may_use_work(row.company_id, opener, Some(issue_id), None)
            .await
            .map_err(GatewayHttpError::from)?;
        if !allowed {
            return Ok(false);
        }
    }
    state
        .store
        .run_may_use_work(row.run_id, issue_id)
        .await
        .map_err(GatewayHttpError::from)
}

/// TS `getActiveSession` (pcgt path).
pub(crate) async fn get_active_session(
    state: &AppState,
    token_raw: &str,
) -> GatewayResult<ExecutionSession> {
    let token = token_raw.trim();
    let hash = hash_token(token);
    let row = state
        .store
        .find_gateway_session_by_hash(&hash)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(row) = row else {
        if let Some(candidate_id) = session_id_from_token(token)
            && let Some(candidate) = state
                .store
                .find_gateway_session_by_id(candidate_id)
                .await
                .map_err(GatewayHttpError::from)?
        {
            let _ = session_audit(
                state,
                &candidate,
                "tool_gateway.session_rejected",
                "denied",
                Some("session_invalid"),
                json!({ "decision": "deny", "reasonCode": "session_invalid" }),
            )
            .await;
        }
        return Err(session_auth_error("session_invalid", json!({})));
    };
    if row.revoked_at.is_some() {
        let _ = session_audit(
            state,
            &row,
            "tool_gateway.session_rejected",
            "denied",
            Some("session_revoked"),
            json!({ "decision": "deny", "reasonCode": "session_revoked" }),
        )
        .await;
        return Err(session_auth_error("session_revoked", json!({})));
    }
    let expired =
        parse_rfc3339(&row.expires_at).is_some_and(|expires| expires <= OffsetDateTime::now_utc());
    if expired {
        let _ = session_audit(
            state,
            &row,
            "tool_gateway.session_rejected",
            "denied",
            Some("session_expired"),
            json!({ "decision": "deny", "reasonCode": "session_expired" }),
        )
        .await;
        return Err(session_auth_error("session_expired", json!({})));
    }
    let run_context = state
        .store
        .get_run_gateway_context(row.run_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let run_status = run_context.as_ref().map(|ctx| ctx.status.as_str());
    if run_status != Some("running") {
        let _ = session_audit(
            state,
            &row,
            "tool_gateway.session_rejected",
            "denied",
            Some("session_run_inactive"),
            json!({
                "decision": "deny",
                "reasonCode": "session_run_inactive",
                "runStatus": run_status,
            }),
        )
        .await;
        return Err(session_auth_error(
            "session_run_inactive",
            json!({ "runStatus": run_status }),
        ));
    }
    if !session_may_use_work(state, &row).await? {
        let _ = session_audit(
            state,
            &row,
            "tool_gateway.session_rejected",
            "denied",
            Some("session_access_lost"),
            json!({ "decision": "deny", "reasonCode": "session_access_lost" }),
        )
        .await;
        return Err(session_auth_error("session_access_lost", json!({})));
    }
    state
        .store
        .touch_gateway_session(row.company_id, row.id)
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(ExecutionSession {
        company_id: row.company_id,
        agent_id: Some(row.agent_id),
        run_id: Some(row.run_id),
        issue_id: row.issue_id,
        project_id: row.project_id,
        gateway_id: row.gateway_id,
        gateway_token_id: row.gateway_token_id,
        gateway_public_id: row.gateway_public_id.clone(),
        client_subject_type: row.client_subject_type.clone(),
        client_subject_id: row.client_subject_id.clone(),
        client_name: row.client_name.clone(),
        correlation_id: row.correlation_id.clone(),
        mcp_session_id: row.mcp_session_id.clone(),
        originating_agent_id: None,
        responsible_user_id: run_context.and_then(|ctx| ctx.responsible_user_id),
        created_by_user_id: row.created_by_user_id.clone(),
        actor_type: "agent".to_owned(),
        actor_id: row.agent_id.to_string(),
        source: SessionSource::Pcgt { session_id: row.id },
    })
}

fn gateway_token_from_headers(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get("x-paperclip-tool-gateway-token")?
        .to_str()
        .ok()?
        .trim()
        .to_owned();
    if raw.is_empty() { None } else { Some(raw) }
}

// -- session create/revoke -----------------------------------

fn body_string(body: &Value, field: &str) -> Option<String> {
    body.get(field).and_then(Value::as_str).map(str::to_owned)
}

/// The task and project of a running agent run, for a caller who may
/// read them. What is hidden answers like what is foreign.
pub(crate) async fn resolve_run_context(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    supplied_issue: Option<Uuid>,
    supplied_project: Option<Uuid>,
) -> GatewayResult<(Option<Uuid>, Option<Uuid>)> {
    let mismatch = |message: &str| {
        GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            message,
            "run_context_mismatch",
            json!({}),
        )
    };
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let run_readable = !state
        .store
        .readable_run_ids(company_id, &scope, &BTreeSet::from([run_id]))
        .await
        .map_err(GatewayHttpError::from)?
        .is_empty();
    let ctx = state
        .store
        .get_run_gateway_context(run_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(ctx) = ctx.filter(|ctx| run_readable && ctx.company_id == company_id) else {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Run does not belong to company",
            "run_company_mismatch",
            json!({}),
        ));
    };
    if ctx.agent_id != agent_id {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Run does not belong to agent",
            "run_agent_mismatch",
            json!({}),
        ));
    }
    if ctx.status != "running" {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Run is not active",
            "run_inactive",
            json!({}),
        ));
    }
    let snapshot_issue = ctx.bound_issue_id;
    let snapshot_project = ctx.snapshot_project_id;
    // Before it is compared with the run's and the task's: a hidden
    // project answers the same wherever they are.
    if let Some(project_id) = supplied_project
        && !state
            .store
            .project_readable(company_id, &scope, project_id)
            .await
            .map_err(GatewayHttpError::from)?
    {
        return Err(mismatch("Project context is outside the run company"));
    }
    if (supplied_issue.is_some() && snapshot_issue.is_some() && supplied_issue != snapshot_issue)
        || (supplied_project.is_some()
            && snapshot_project.is_some()
            && supplied_project != snapshot_project)
    {
        return Err(mismatch(
            "Supplied run context does not match stored heartbeat context",
        ));
    }
    let issue_id = snapshot_issue.or(supplied_issue);
    let mut project_id = snapshot_project.or(supplied_project);
    if let Some(issue_id) = issue_id {
        let issue = state
            .store
            .get_issue(issue_id)
            .await
            .map_err(GatewayHttpError::from)
            .ok()
            .filter(|issue| issue.company_id == company_id);
        let readable = !state
            .store
            .readable_issue_ids(company_id, &scope, &BTreeSet::from([issue_id]))
            .await
            .map_err(GatewayHttpError::from)?
            .is_empty();
        let Some(issue) = issue.filter(|_| readable) else {
            return Err(mismatch("Issue context is outside the run company"));
        };
        if project_id.is_some() && project_id != issue.project_id {
            return Err(mismatch("Project context does not match issue context"));
        }
        if project_id.is_none() {
            project_id = issue.project_id;
        }
    }
    if let Some(project_id) = project_id {
        let project_ok = state
            .store
            .get_project(project_id)
            .await
            .map_err(GatewayHttpError::from)
            .ok()
            .is_some_and(|project| project.company_id == company_id);
        // A readable task may sit in a project the caller cannot open;
        // only a project the caller names must be theirs to read.
        if !project_ok {
            return Err(mismatch("Project context is outside the run company"));
        }
    }
    Ok((issue_id, project_id))
}

fn session_ttl_ms(body: &Value) -> i64 {
    const DEFAULT_MS: i64 = 15 * 60 * 1000;
    const MAX_MS: i64 = 60 * 60 * 1000;
    match body.get("ttlMs").and_then(Value::as_f64) {
        Some(value) if value.is_finite() => (value as i64).clamp(1000, MAX_MS).max(1000),
        _ => DEFAULT_MS,
    }
}

async fn create_session_handler(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Response {
    render_gateway_result(
        create_session_inner(&state, &actor, &body).await,
        |created| (StatusCode::CREATED, Json(created)).into_response(),
    )
}

async fn create_session_inner(
    state: &AppState,
    actor: &Actor,
    body: &Value,
) -> GatewayResult<Value> {
    let (company_id, agent_id, run_id) = match actor {
        Actor::Agent {
            agent_id,
            company_id,
            run_id,
            ..
        } => {
            let run_raw = run_id
                .map(|id| id.to_string())
                .or_else(|| body_string(body, "runId"));
            let Some(run_id) = run_raw.and_then(|raw| Uuid::parse_str(&raw).ok()) else {
                return Err(GatewayHttpError::new(
                    StatusCode::BAD_REQUEST,
                    "companyId, agentId, and runId are required",
                    "",
                    json!({}),
                ));
            };
            (*company_id, *agent_id, run_id)
        }
        Actor::Board { .. } | Actor::None => {
            let raw_company = body_string(body, "companyId");
            let raw_agent = body_string(body, "agentId");
            let raw_run = body_string(body, "runId");
            let (Some(raw_company), Some(raw_agent), Some(raw_run)) =
                (raw_company, raw_agent, raw_run)
            else {
                return Err(GatewayHttpError::new(
                    StatusCode::BAD_REQUEST,
                    "companyId, agentId, and runId are required",
                    "",
                    json!({}),
                ));
            };
            if matches!(actor, Actor::None) {
                return Err(ApiError::unauthorized("authentication required").into());
            }
            let Some(company_id) = Uuid::parse_str(&raw_company).ok() else {
                return Err(ApiError::not_found("resource not found").into());
            };
            actor
                .require_company(company_id)
                .map_err(|e| masked(e, "resource not found"))
                .map_err(GatewayHttpError::from)?;
            let agent_id = Uuid::parse_str(&raw_agent).ok().ok_or_else(|| {
                GatewayHttpError::new(
                    StatusCode::NOT_FOUND,
                    "Agent not found for company",
                    "agent_not_found",
                    json!({}),
                )
            })?;
            let run_id = Uuid::parse_str(&raw_run).ok().ok_or_else(|| {
                GatewayHttpError::new(
                    StatusCode::FORBIDDEN,
                    "Run does not belong to company",
                    "run_company_mismatch",
                    json!({}),
                )
            })?;
            (company_id, agent_id, run_id)
        }
    };
    // assertAgentInCompany (TS) before run-context resolution.
    let agent_ok = state
        .store
        .get_agent(agent_id)
        .await
        .map_err(GatewayHttpError::from)
        .ok()
        .is_some_and(|agent| agent.company_id == company_id);
    if !agent_ok {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Agent not found for company",
            "agent_not_found",
            json!({}),
        ));
    }
    let supplied_issue = body_string(body, "issueId").and_then(|raw| Uuid::parse_str(&raw).ok());
    let supplied_project =
        body_string(body, "projectId").and_then(|raw| Uuid::parse_str(&raw).ok());
    let (issue_id, project_id) = resolve_run_context(
        state,
        actor,
        company_id,
        agent_id,
        run_id,
        supplied_issue,
        supplied_project,
    )
    .await?;
    let ttl_ms = session_ttl_ms(body);
    let expires_at = OffsetDateTime::now_utc() + time::Duration::milliseconds(ttl_ms);
    let session_id = Uuid::new_v4();
    let token = mint_session_token(session_id);
    let created_by_user_id = match actor {
        Actor::Board { .. } => board_user_id(actor),
        _ => None,
    };
    let row = state
        .store
        .insert_gateway_session(
            session_id,
            &NewToolGatewaySession {
                company_id,
                agent_id,
                run_id,
                issue_id,
                project_id,
                gateway_id: None,
                gateway_token_id: None,
                gateway_public_id: None,
                client_subject_type: None,
                client_subject_id: None,
                client_name: None,
                mcp_session_id: None,
                correlation_id: None,
                created_by_user_id,
                token_hash: hash_token(&token),
                expires_at: rfc3339(expires_at),
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    debug_assert_eq!(row.id, session_id);
    session_audit(
        state,
        &row,
        "tool_gateway.session_created",
        "success",
        Some("session_created"),
        json!({
            "decision": "allow",
            "reasonCode": "session_created",
            "sessionId": row.id.to_string(),
            "agentId": agent_id.to_string(),
            "runId": run_id.to_string(),
            "expiresAt": row.expires_at,
        }),
    )
    .await
    .map_err(GatewayHttpError::from)?;
    Ok(json!({
        "sessionId": row.id.to_string(),
        "token": token,
        "expiresAt": row.expires_at,
        "toolsUrl": "/api/tool-gateway/tools",
        "callUrl": "/api/tool-gateway/tools/call",
    }))
}

async fn revoke_session_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(session_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    render_gateway_result(
        revoke_session_inner(&state, &actor, &session_id, &body).await,
        |value| Json(value).into_response(),
    )
}

fn session_not_found_error() -> GatewayHttpError {
    GatewayHttpError::new(
        StatusCode::NOT_FOUND,
        "Tool gateway session not found",
        "session_not_found",
        json!({}),
    )
}

async fn revoke_session_inner(
    state: &AppState,
    actor: &Actor,
    session_id_raw: &str,
    body: &Value,
) -> GatewayResult<Value> {
    let company_id = match actor {
        Actor::Agent { company_id, .. } => *company_id,
        Actor::Board { .. } | Actor::None => {
            if matches!(actor, Actor::None) {
                return Err(ApiError::unauthorized("authentication required").into());
            }
            let Some(raw) = body_string(body, "companyId") else {
                return Err(GatewayHttpError::new(
                    StatusCode::BAD_REQUEST,
                    "companyId is required",
                    "",
                    json!({}),
                ));
            };
            let Some(company_id) = Uuid::parse_str(&raw).ok() else {
                return Err(session_not_found_error());
            };
            if !actor.can_access_company(company_id) {
                return Err(session_not_found_error());
            }
            actor.require_company(company_id)?;
            company_id
        }
    };
    let Some(session_id) = Uuid::parse_str(session_id_raw).ok() else {
        return Err(session_not_found_error());
    };
    let existing = state
        .store
        .get_gateway_session_in_company(company_id, session_id)
        .await
        .map_err(GatewayHttpError::from)?
        .ok_or_else(session_not_found_error)?;
    if let Actor::Agent {
        agent_id, run_id, ..
    } = actor
    {
        let run_matches = run_id.is_none() || *run_id == Some(existing.run_id);
        if existing.agent_id != *agent_id || !run_matches {
            return Err(GatewayHttpError::new(
                StatusCode::FORBIDDEN,
                "Tool gateway session is outside the authenticated agent scope",
                "session_scope_mismatch",
                json!({}),
            ));
        }
    }
    let previous_revoked_at = existing.revoked_at.clone();
    let revoked = state
        .store
        .revoke_gateway_session(company_id, session_id)
        .await
        .map_err(GatewayHttpError::from)?
        .ok_or_else(session_not_found_error)?;
    let mut details = json!({
        "decision": "allow",
        "reasonCode": "session_revoked",
        "sessionId": revoked.id.to_string(),
    });
    if let Some(previous) = &previous_revoked_at
        && let Some(map) = details.as_object_mut()
    {
        map.insert(
            "previousRevokedAt".to_owned(),
            Value::String(previous.clone()),
        );
    }
    session_audit(
        state,
        &revoked,
        "tool_gateway.session_revoked",
        "success",
        Some("session_revoked"),
        details,
    )
    .await
    .map_err(GatewayHttpError::from)?;
    Ok(json!({
        "sessionId": revoked.id.to_string(),
        "revokedAt": revoked.revoked_at,
    }))
}

async fn list_tools_handler(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let Some(token) = gateway_token_from_headers(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Tool gateway session token is required" })),
        )
            .into_response();
    };
    render_gateway_result(list_tools(&state, &token).await, |tools| {
        Json(Value::Array(tools)).into_response()
    })
}

async fn list_tools(state: &AppState, token: &str) -> GatewayResult<Vec<Value>> {
    let session = get_active_session(state, token).await?;
    let tools = visible_tools(state, &session, |_| true).await?;
    let told = |(tool, what): &(GatewayDescriptor, String)| descriptor_json(tool, what);
    Ok(tools.iter().map(told).collect())
}

/// The tools that a session may use, or may ask a person for, each with what it says
/// about itself. Only those that `is_meant` are looked at.
pub(crate) async fn visible_tools(
    state: &AppState,
    session: &ExecutionSession,
    is_meant: impl Fn(&GatewayDescriptor) -> bool,
) -> GatewayResult<Vec<(GatewayDescriptor, String)>> {
    let descriptors = build_descriptors(state, session.company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let mut out = Vec::new();
    for descriptor in descriptors.into_iter().filter(is_meant) {
        let input = decide_input_for_session(session, &descriptor, json!({}), false);
        let outcome = decide_tool_access(&state.store, &input)
            .await
            .map_err(GatewayHttpError::from)?;
        let allowed = outcome
            .decision
            .get("allowed")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let decision_kind = outcome
            .decision
            .get("decision")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if !allowed && decision_kind != "require_approval" {
            continue;
        }
        let description = if decision_kind == "require_approval" {
            let base = descriptor.description.as_deref().unwrap_or("").trim();
            if base.is_empty() {
                TOOL_APPROVAL_DESCRIPTION_SUFFIX.trim().to_owned()
            } else {
                format!("{base} {}", TOOL_APPROVAL_DESCRIPTION_SUFFIX)
            }
        } else {
            descriptor.description.clone().unwrap_or_default()
        };
        out.push((descriptor, description));
    }
    Ok(out)
}

fn descriptor_json(
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    description: &str,
) -> Value {
    let mut map = json!({
        "name": descriptor.name,
        "displayName": descriptor.display_name,
        "description": description,
        "parametersSchema": descriptor.parameters_schema.clone()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} })),
        "pluginId": format!(
            "mcp:{}",
            descriptor
                .application_key
                .clone()
                .unwrap_or_else(|| descriptor
                    .application_id
                    .map(|id| id.to_string())
                    .unwrap_or_default())
        ),
        "providerType": descriptor.provider_type,
        "risk": descriptor.risk,
        "applicationId": descriptor.application_id,
        "applicationKey": descriptor.application_key,
        "applicationDisplayName": descriptor.application_name,
        "connectionId": descriptor.connection_id,
        "catalogEntryId": descriptor.catalog_entry_id.to_string(),
        "upstreamToolName": descriptor.upstream_tool_name,
    });
    map["providerMetadata"] = json!({
        "applicationId": descriptor.application_id,
        "applicationKey": descriptor.application_key,
        "applicationDisplayName": descriptor.application_name,
        "connectionId": descriptor.connection_id,
        "catalogEntryId": descriptor.catalog_entry_id.to_string(),
        "transport": descriptor.transport,
        "gatewayToolName": descriptor.name,
        "upstreamToolName": descriptor.upstream_tool_name,
        "catalogName": descriptor.catalog_name,
        "inputSchema": descriptor.parameters_schema.clone().unwrap_or_else(|| json!({})),
        "outputSchema": descriptor.output_schema,
        "annotations": descriptor.annotations,
        "risk": {
            "level": descriptor.risk,
            "isReadOnly": descriptor.risk == "read",
            "isWrite": descriptor.risk == "write",
            "isDestructive": descriptor.risk == "destructive",
        },
    });
    map
}

pub(crate) fn decide_input_for_session(
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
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
            gateway_id: session.gateway_id.map(|id| id.to_string()),
            gateway_token_id: session.gateway_token_id.map(|id| id.to_string()),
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

// -- W3-22 step 4: recorded execution core -------------------

/// For servers that are not reached over HTTP.
pub(crate) const TOOL_EXECUTION_UNAVAILABLE: &str =
    "Tools of this kind of connection cannot be used on this gateway yet.";

pub(crate) fn audit_outcome_for_decision(decision_kind: &str) -> &'static str {
    match decision_kind {
        "allow" => "success",
        "require_approval" => "pending",
        "defer_runtime" => "timeout",
        _ => "denied",
    }
}

pub(crate) fn decision_kind_of(decision: &Value) -> String {
    decision
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("deny")
        .to_owned()
}

fn decision_reason(decision: &Value) -> String {
    decision
        .get("reasonCode")
        .and_then(Value::as_str)
        .unwrap_or("deny")
        .to_owned()
}

fn decision_explanation(decision: &Value) -> String {
    decision
        .get("explanation")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| decision_reason(decision))
}

fn policy_error_status(decision_kind: &str) -> StatusCode {
    if decision_kind == "rate_limited" {
        StatusCode::TOO_MANY_REQUESTS
    } else {
        StatusCode::FORBIDDEN
    }
}

fn policy_throw(
    decision: &Value,
    invocation_id: Option<Uuid>,
    tool_name: &str,
) -> GatewayHttpError {
    let kind = decision_kind_of(decision);
    let mut details = json!({
        "tool": tool_name,
        "decision": kind,
        "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
        "rateLimitState": decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
    });
    if let (Some(id), Some(map)) = (invocation_id, details.as_object_mut()) {
        map.insert("invocationId".to_owned(), Value::String(id.to_string()));
    }
    GatewayHttpError::new(
        policy_error_status(&kind),
        &decision_explanation(decision),
        &decision_reason(decision),
        details,
    )
}

fn side_effect_idempotency_key(
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    arguments_hash: &str,
) -> String {
    let mut scope = serde_json::Map::new();
    scope.insert(
        "actorType".to_owned(),
        Value::String(session.actor_type.clone()),
    );
    scope.insert(
        "actorId".to_owned(),
        Value::String(session.actor_id.clone()),
    );
    scope.insert(
        "agentId".to_owned(),
        session
            .agent_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    scope.insert(
        "companyId".to_owned(),
        Value::String(session.company_id.to_string()),
    );
    scope.insert(
        "runId".to_owned(),
        session
            .run_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    scope.insert(
        "issueId".to_owned(),
        session
            .issue_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    scope.insert(
        "applicationId".to_owned(),
        descriptor
            .application_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    scope.insert(
        "connectionId".to_owned(),
        descriptor
            .connection_id
            .map(|id| Value::String(id.to_string()))
            .unwrap_or(Value::Null),
    );
    scope.insert(
        "catalogEntryId".to_owned(),
        Value::String(descriptor.catalog_entry_id.to_string()),
    );
    scope.insert(
        "toolName".to_owned(),
        Value::String(descriptor.name.clone()),
    );
    scope.insert(
        "argumentsHash".to_owned(),
        Value::String(arguments_hash.to_owned()),
    );
    format!(
        "side_effect:v2:{}",
        crate::routes_tool_profiles::sha256_hex(&stable_stringify_value(&Value::Object(scope)))
    )
}

fn stable_stringify_value(value: &Value) -> String {
    crate::routes_tool_profiles::stable_stringify(value)
}

#[allow(clippy::too_many_arguments)]
async fn write_session_call_event(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    event_type: &str,
    outcome: &str,
    decision: Option<&str>,
    reason_code: Option<&str>,
    error_code: Option<&str>,
    error_message: Option<&str>,
    metadata: Option<Value>,
) -> GatewayResult<()> {
    write_session_call_event_for(
        state,
        session,
        invocation,
        None,
        event_type,
        outcome,
        decision,
        reason_code,
        error_code,
        error_message,
        metadata,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn write_session_call_event_for(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    action_request_id: Option<Uuid>,
    event_type: &str,
    outcome: &str,
    decision: Option<&str>,
    reason_code: Option<&str>,
    error_code: Option<&str>,
    error_message: Option<&str>,
    metadata: Option<Value>,
) -> GatewayResult<()> {
    state
        .store
        .insert_call_event(&paperclip_db::NewToolCallEvent {
            company_id: session.company_id,
            event_type: event_type.to_owned(),
            actor_type: session.actor_type.clone(),
            actor_id: Some(session.actor_id.clone()),
            agent_id: session.agent_id,
            run_id: session.run_id,
            issue_id: session.issue_id,
            gateway_id: session.gateway_id,
            gateway_token_id: session.gateway_token_id,
            gateway_public_id: session.gateway_public_id.clone(),
            client_subject_type: session.client_subject_type.clone(),
            client_subject_id: session.client_subject_id.clone(),
            client_name: session.client_name.clone(),
            mcp_session_id: session.mcp_session_id.clone(),
            correlation_id: session.correlation_id.clone(),
            application_id: invocation.application_id,
            connection_id: invocation.connection_id,
            catalog_entry_id: invocation.catalog_entry_id,
            invocation_id: Some(invocation.id),
            action_request_id,
            runtime_slot_id: None,
            tool_name: Some(invocation.tool_name.clone()),
            decision: decision.map(str::to_owned),
            matched_policy_ids: json!([]),
            reason_code: reason_code.map(str::to_owned),
            policy_explanation: invocation.policy_explanation.clone(),
            credential_scope_summary: invocation.credential_scope_summary.clone(),
            header_policy_summary: invocation.header_policy_summary.clone(),
            outcome: outcome.to_owned(),
            latency_ms: None,
            arguments_summary: invocation.arguments_summary.clone(),
            request_hash: invocation
                .arguments_summary
                .as_ref()
                .and_then(|s| s.get("sha256").and_then(Value::as_str).map(str::to_owned)),
            request_summary: invocation.arguments_summary.clone(),
            result_hash: invocation.result_hash.clone(),
            result_summary: invocation.result_summary.clone(),
            result_size_bytes: invocation.result_size_bytes,
            redaction_plan: None,
            rate_limit_state: None,
            metadata,
            error_code: error_code.map(str::to_owned),
            error_message: error_message.map(str::to_owned),
        })
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(())
}

pub(crate) struct RecordedInvocation {
    pub(crate) invocation: ToolInvocationRow,
}

pub(crate) async fn record_invocation(
    state: &AppState,
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    input: &DecideInput,
    outcome: &crate::routes_tool_profiles::DecideOutcome,
    redaction_summary: Value,
    explicit_idempotency_key: Option<&str>,
) -> GatewayResult<RecordedInvocation> {
    let decision = &outcome.decision;
    let kind = decision_kind_of(decision);
    let side_effecting = input.side_effecting;
    let request_identity_hash = crate::routes_tool_profiles::tool_request_identity_hash(
        &input.arguments,
        &redaction_summary,
    );
    let arguments_hash = if side_effecting {
        request_identity_hash.clone()
    } else {
        outcome
            .ctx_arguments_hash()
            .unwrap_or_else(|| request_identity_hash.clone())
    };
    // The caller picks an explicit key, and one agent's must not reach
    // another's call. Not tied to the run: a run woken after approval
    // retries the call of the one before it.
    let explicit_key = explicit_idempotency_key.map(|key| {
        let caller = json!([
            session.actor_type,
            session
                .agent_id
                .map_or_else(|| session.actor_id.clone(), |id| id.to_string()),
            session.issue_id,
        ]);
        format!(
            "{key}:called_by:{}",
            crate::routes_tool_profiles::sha256_hex(&caller.to_string())
        )
    });
    let unscoped_key = explicit_key.or_else(|| {
        side_effecting
            .then(|| side_effect_idempotency_key(session, descriptor, &request_identity_hash))
    });
    let opener = session.created_by_user_id.clone();
    let idempotency_key = match (&unscoped_key, &opener) {
        (Some(key), Some(opener)) => Some(format!(
            "{key}:opened_by:{}",
            crate::routes_tool_profiles::sha256_hex(opener)
        )),
        (Some(key), None) => Some(key.clone()),
        (None, _) => None,
    };
    if let Some(key) = &idempotency_key
        && let Some(existing) = state
            .store
            .find_invocation_by_idempotency_key(session.company_id, key)
            .await
            .map_err(GatewayHttpError::from)?
    {
        // A key that the caller chose may stand for something else by now.
        if existing.tool_name != descriptor.name
            || existing.arguments_hash.as_ref() != Some(&arguments_hash)
        {
            return Err(GatewayHttpError::new(
                StatusCode::CONFLICT,
                "This idempotency key was used for another call",
                "idempotency_key_reused",
                json!({ "invocationId": existing.id }),
            ));
        }
        return Ok(RecordedInvocation {
            invocation: existing,
        });
    }
    let status = match kind.as_str() {
        "allow" => "authorized",
        "require_approval" => "awaiting_approval",
        "rate_limited" => "rate_limited",
        _ => "denied",
    };
    let terminal = !(decision
        .get("allowed")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || kind == "require_approval");
    let matched = decision
        .get("matchedPolicyIds")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let mut explanation = decision
        .get("explanation")
        .map(|e| json!({ "explanation": e }))
        .or_else(|| decision.get("policyExplanation").cloned());
    if kind == "require_approval" {
        // For whom and where it was asked for is what a person approves.
        let mut whole = explanation.filter(Value::is_object).unwrap_or(json!({}));
        let connection = descriptor.connection_id;
        let entry = descriptor.catalog_entry_id;
        let pinned = tool_servers::pinned(state, session, connection, entry).await?;
        for (name, value) in pinned.as_object().into_iter().flatten() {
            whole[name.as_str()] = value.clone();
        }
        if let Some(opener) = &session.created_by_user_id {
            whole["sessionOpenedByUserId"] = json!(opener);
        }
        if let Some(issuer) = session.originating_agent_id {
            whole["delegatedGatewayIssuer"] = json!(issuer);
        }
        explanation = Some(whole);
    }
    let invocation = state
        .store
        .insert_invocation(&NewToolInvocation {
            company_id: session.company_id,
            idempotency_key,
            actor_type: session.actor_type.clone(),
            actor_id: Some(session.actor_id.clone()),
            agent_id: session.agent_id,
            issue_id: session.issue_id,
            run_id: session.run_id,
            execution_run_id: None,
            gateway_id: session.gateway_id,
            gateway_token_id: session.gateway_token_id,
            gateway_public_id: session.gateway_public_id.clone(),
            client_subject_type: session.client_subject_type.clone(),
            client_subject_id: session.client_subject_id.clone(),
            client_name: session.client_name.clone(),
            mcp_session_id: session.mcp_session_id.clone(),
            correlation_id: session.correlation_id.clone(),
            application_id: descriptor.application_id,
            connection_id: descriptor.connection_id,
            catalog_entry_id: Some(descriptor.catalog_entry_id),
            catalog_version_hash: outcome.ctx_catalog_version_hash(),
            catalog_schema_hash: outcome.ctx_catalog_schema_hash(),
            provider_type: Some(descriptor.provider_type.clone()),
            application_key: descriptor.application_key.clone(),
            upstream_tool_name: Some(descriptor.upstream_tool_name.clone()),
            risk_level: Some(descriptor.risk.clone()),
            tool_name: descriptor.name.clone(),
            arguments_hash: Some(arguments_hash),
            arguments_summary: Some(redaction_summary.clone()),
            policy_decision: Some(kind.clone()),
            matched_policy_ids: matched,
            policy_explanation: explanation,
            credential_scope_summary: None,
            header_policy_summary: None,
            approval_state: if kind == "require_approval" {
                "pending".to_owned()
            } else {
                "not_required".to_owned()
            },
            status: status.to_owned(),
            error_code: if terminal {
                Some(decision_reason(decision))
            } else {
                None
            },
            error_message: if terminal {
                Some(decision_explanation(decision))
            } else {
                None
            },
            started_at: None,
            completed_at: terminal.then(|| rfc3339(OffsetDateTime::now_utc())),
        })
        .await
        .map_err(GatewayHttpError::from)?;
    if kind == "require_approval" {
        state
            .store
            .insert_action_request(&paperclip_db::NewToolActionRequest {
                company_id: session.company_id,
                invocation_id: invocation.id,
                issue_id: session.issue_id,
                status: "pending".to_owned(),
                canonical_arguments_hash: request_identity_hash,
                canonical_arguments_summary: redaction_summary,
                requested_by_agent_id: (session.actor_type == "agent")
                    .then_some(session.agent_id)
                    .flatten(),
                requested_by_user_id: (session.actor_type == "user")
                    .then(|| session.actor_id.clone()),
                expires_at: None,
            })
            .await
            .map_err(GatewayHttpError::from)?;
    }
    Ok(RecordedInvocation { invocation })
}

pub(crate) enum ExecOutcome {
    Completed {
        invocation_id: Uuid,
        result_content: String,
        result_data: Value,
    },
    /// There is no result, and why.
    Failed {
        invocation_id: Uuid,
        error: GatewayHttpError,
    },
    Replay {
        invocation: Box<ToolInvocationRow>,
    },
}

/// Does a call that is allowed, once, and files what came of it.
pub(crate) async fn dispatch(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    arguments: &Value,
) -> GatewayResult<ExecOutcome> {
    let (state, session) = (state.clone(), session.clone());
    let (invocation, arguments) = (invocation.clone(), arguments.clone());
    // Also when whoever asked does not wait for it.
    let done =
        tokio::spawn(async move { begin_and_end(&state, &session, &invocation, &arguments).await });
    let done = done.await;
    done.map_err(|_| plain_error(StatusCode::INTERNAL_SERVER_ERROR, "The call broke off"))?
}

async fn begin_and_end(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    arguments: &Value,
) -> GatewayResult<ExecOutcome> {
    let (store, company) = (&state.store, session.company_id);
    if !store.begin_tool_call(company, invocation.id).await? {
        return Err(not_begun(state, invocation).await);
    }
    let done = tool_servers::call(state, session, invocation, arguments, false).await;
    file_call(state, session, invocation, &done).await;
    let invocation_id = invocation.id;
    Ok(match done {
        Ok(answer) => ExecOutcome::Completed {
            invocation_id,
            result_content: answer.content,
            result_data: answer.data,
        },
        Err(error) => ExecOutcome::Failed {
            invocation_id,
            error,
        },
    })
}

/// Files what came of a call. It is done by then, so whoever asked hears of it
/// also when this fails.
async fn file_call(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    done: &GatewayResult<tool_servers::Answer>,
) {
    let ended = match done {
        Ok(answer) => EndedCall {
            status: "succeeded",
            summary: Some(answer.summary.clone()),
            ..EndedCall::default()
        },
        Err(err) => EndedCall {
            status: match err.reason_code.as_str() {
                "tool_timeout" => "timed_out",
                _ => "failed",
            },
            code: Some(code_of(err)),
            message: Some(tool_servers::cut(&err.message)),
            summary: None,
            is_uncertain: tool_servers::is_uncertain(err),
        },
    };
    if let Err(err) = try_to_file_call(state, session, invocation, (done, &ended)).await {
        tracing::error!(?err, call = %invocation.id, "what came of a tool call is not filed");
    }
}

/// The reason of an error, also of one that has none.
pub(crate) fn code_of(err: &GatewayHttpError) -> String {
    match err.reason_code.as_str() {
        "" => "tool_error".to_owned(),
        code => code.to_owned(),
    }
}

async fn try_to_file_call(
    state: &AppState,
    session: &ExecutionSession,
    invocation: &ToolInvocationRow,
    (done, ended): (&GatewayResult<tool_servers::Answer>, &EndedCall),
) -> GatewayResult<()> {
    let (store, company) = (&state.store, session.company_id);
    store.end_tool_call(company, invocation.id, ended).await?;
    let filed = store.get_invocation_in_company(company, invocation.id);
    let filed = filed.await?.unwrap_or_else(|| invocation.clone());
    let (event, outcome, asked) = match done {
        Ok(answer) => ("call_completed", "success", answer.asked.clone()),
        Err(_) => ("call_failed", "failure", Value::Null),
    };
    let code = ended.code.as_deref();
    let reason = code.unwrap_or("tool_completed");
    write_session_call_event(
        state,
        session,
        &filed,
        event,
        outcome,
        filed.policy_decision.as_deref(),
        Some(reason),
        code,
        ended.message.as_deref(),
        (!asked.is_null()).then(|| json!({ "execution": asked })),
    )
    .await?;
    let details = json!({
        "invocationId": filed.id,
        "tool": filed.tool_name,
        "reasonCode": reason,
        "argumentsSummary": filed.arguments_summary,
        "resultSummary": filed.result_summary,
        "applicationId": filed.application_id,
        "connectionId": filed.connection_id,
        "catalogEntryId": filed.catalog_entry_id,
        "upstreamToolName": filed.upstream_tool_name,
        "providerType": filed.provider_type,
        "risk": filed.risk_level,
        "riskLevel": filed.risk_level,
    });
    let action = format!("tool_gateway.{event}");
    write_gateway_audit(
        state,
        session,
        Some(&filed),
        &action,
        outcome,
        Some(reason),
        details,
    )
    .await
}

/// Why a call cannot begin.
async fn not_begun(state: &AppState, invocation: &ToolInvocationRow) -> GatewayHttpError {
    let now = state
        .store
        .get_invocation_in_company(invocation.company_id, invocation.id);
    let status = match now.await {
        Ok(now) => now.map_or_else(String::new, |now| now.status),
        Err(err) => return err.into(),
    };
    let (code, why) = match status.as_str() {
        "awaiting_approval" => (
            "approval_required",
            "This call waits for a person to approve it",
        ),
        "denied" => ("action_declined", "The human declined this action."),
        _ => (
            "tool_call_in_progress",
            "The same call is being done already, or was done",
        ),
    };
    GatewayHttpError::new(
        StatusCode::CONFLICT,
        why,
        code,
        json!({ "invocationId": invocation.id }),
    )
}

/// What came of the same call before, if it was done.
fn came_before(invocation: &ToolInvocationRow) -> Option<GatewayResult<ExecOutcome>> {
    match invocation.status.as_str() {
        "succeeded" => Some(Ok(ExecOutcome::Replay {
            invocation: Box::new(invocation.clone()),
        })),
        "failed" | "timed_out" => {
            let status = match invocation.status.as_str() {
                "timed_out" => StatusCode::GATEWAY_TIMEOUT,
                _ => StatusCode::BAD_GATEWAY,
            };
            let why = invocation.error_message.as_deref();
            let code = invocation.error_code.as_deref();
            Some(Ok(ExecOutcome::Failed {
                invocation_id: invocation.id,
                error: GatewayHttpError::new(
                    status,
                    why.unwrap_or("The call didn't complete."),
                    code.unwrap_or("tool_error"),
                    json!({ "replayed": true }),
                ),
            }))
        }
        "executing" => Some(Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "The same call is being done already",
            "tool_call_in_progress",
            json!({ "invocationId": invocation.id }),
        ))),
        _ => None,
    }
}

/// Uses a tool that a person approved, if it may still be used.
pub(crate) async fn use_approved(
    state: &AppState,
    call: &ToolInvocationRow,
    project_id: Option<Uuid>,
    arguments: &Value,
) -> GatewayResult<tool_servers::Answer> {
    let session = ExecutionSession {
        project_id,
        ..approved_session(call)
    };
    let descriptors = build_descriptors(state, call.company_id).await?;
    let descriptor = descriptors.iter().find(|descriptor| {
        Some(descriptor.catalog_entry_id) == call.catalog_entry_id
            && descriptor.connection_id == call.connection_id
    });
    let descriptor = descriptor.ok_or_else(|| {
        GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{}\" is no longer connected", call.tool_name),
            "tool_not_found",
            json!({}),
        )
    })?;
    let input = decide_input_for_session(&session, descriptor, arguments.clone(), false);
    let outcome = decide_tool_access(&state.store, &input).await?;
    let is_allowed = outcome.decision["allowed"] == true;
    if !is_allowed && decision_kind_of(&outcome.decision) != "require_approval" {
        return Err(policy_throw(
            &outcome.decision,
            Some(call.id),
            &call.tool_name,
        ));
    }
    assert_current_gateway_issuer(state, &session, descriptor).await?;
    let of_view = call.policy_explanation.as_ref();
    if of_view.is_some_and(|why| why["mcpAppViewCall"].is_object()) {
        crate::routes_mcp_app_views::still_callable(state, call).await?;
    }
    tool_servers::call(state, &session, call, arguments, true).await
}

/// Shared recorded execution (HTTP + protocol). `descriptor`
/// is resolved by the caller (404 tool_not_found there).
pub(crate) async fn execute_recorded(
    state: &AppState,
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    arguments: Value,
    explicit_idempotency_key: Option<&str>,
    approved_action_request_id: Option<Uuid>,
) -> GatewayResult<ExecOutcome> {
    // Approved-action replay (legacy interaction path): the
    // signed payload is authoritative.
    if let Some(action_request_id) = approved_action_request_id {
        return execute_approved_replay(state, session, descriptor, action_request_id).await;
    }
    let input = decide_input_for_session(session, descriptor, arguments.clone(), true);
    let outcome = decide_tool_access(&state.store, &input)
        .await
        .map_err(GatewayHttpError::from)?;
    let redaction = crate::routes_tool_profiles::summarize_and_redact(&arguments);
    let recorded = record_invocation(
        state,
        session,
        descriptor,
        &input,
        &outcome,
        redaction.summary.clone(),
        explicit_idempotency_key,
    )
    .await?;
    let invocation = &recorded.invocation;
    let kind = decision_kind_of(&outcome.decision);
    // The same is not done again.
    if matches!(kind.as_str(), "allow" | "require_approval")
        && let Some(before) = came_before(invocation)
    {
        return before;
    }
    write_session_call_event(
        state,
        session,
        invocation,
        "policy_decision",
        audit_outcome_for_decision(&kind),
        Some(kind.as_str()),
        Some(decision_reason(&outcome.decision).as_str()),
        None,
        None,
        None,
    )
    .await?;
    write_session_call_event(
        state,
        session,
        invocation,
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
            // Delegated issuer double-decide (simplified): an
            // originating-agent named session re-decides as the
            // issuer before dispatch. That both sign in as the same is
            // looked at where the tool is used.
            if session.is_named() && session.originating_agent_id.is_some() {
                assert_current_gateway_issuer(state, session, descriptor).await?;
            }
            dispatch(state, session, invocation, &arguments).await
        }
        "require_approval" => {
            request_approval_outcome(
                state,
                session,
                descriptor,
                &arguments,
                &outcome.decision,
                invocation,
            )
            .await
        }
        _ => {
            write_session_call_event(
                state,
                session,
                invocation,
                "call_denied",
                "denied",
                Some(kind.as_str()),
                Some(decision_reason(&outcome.decision).as_str()),
                Some(decision_reason(&outcome.decision).as_str()),
                Some(decision_explanation(&outcome.decision).as_str()),
                Some(json!({ "decision": decision_to_audit_value(&outcome.decision, &kind) })),
            )
            .await?;
            Err(policy_throw(
                &outcome.decision,
                Some(invocation.id),
                &descriptor.name,
            ))
        }
    }
}

fn decision_to_audit_value(decision: &Value, kind: &str) -> Value {
    json!({
        "decision": kind,
        "reasonCode": decision.get("reasonCode").cloned().unwrap_or(Value::Null),
        "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
        "rateLimitState": decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
    })
}

async fn assert_current_gateway_issuer(
    state: &AppState,
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
) -> GatewayResult<()> {
    let Some(issuer) = session.originating_agent_id else {
        return Ok(());
    };
    let mut issuer_session = session.clone();
    issuer_session.actor_type = "agent".to_owned();
    issuer_session.actor_id = issuer.to_string();
    issuer_session.agent_id = Some(issuer);
    issuer_session.originating_agent_id = None;
    let input = decide_input_for_session(&issuer_session, descriptor, json!({}), true);
    let outcome = decide_tool_access(&state.store, &input)
        .await
        .map_err(GatewayHttpError::from)?;
    let kind = decision_kind_of(&outcome.decision);
    let allowed = outcome
        .decision
        .get("allowed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if allowed || kind == "require_approval" {
        return Ok(());
    }
    Err(policy_throw(&outcome.decision, None, &descriptor.name))
}

async fn execute_approved_replay(
    state: &AppState,
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    action_request_id: Uuid,
) -> GatewayResult<ExecOutcome> {
    let request = state
        .store
        .get_action_request_in_company(session.company_id, action_request_id)
        .await
        .map_err(GatewayHttpError::from)?
        .ok_or_else(|| {
            GatewayHttpError::new(
                StatusCode::NOT_FOUND,
                "Tool action request not found",
                "action_request_not_found",
                json!({}),
            )
        })?;
    let invocation = state
        .store
        .get_invocation_in_company(session.company_id, request.invocation_id)
        .await
        .map_err(GatewayHttpError::from)?
        .ok_or_else(|| {
            GatewayHttpError::new(
                StatusCode::NOT_FOUND,
                "Tool invocation not found",
                "invocation_not_found",
                json!({}),
            )
        })?;
    if invocation.tool_name != descriptor.name {
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Approved tool action does not match the requested tool",
            "action_tool_mismatch",
            json!({}),
        ));
    }
    if invocation.agent_id != session.agent_id
        || invocation.run_id != session.run_id
        || invocation.issue_id != session.issue_id
    {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Approved tool action is outside the current session scope",
            "action_scope_mismatch",
            json!({}),
        ));
    }
    match request.status.as_str() {
        "executed" | "failed" if invocation.completed_at.is_some() => came_before(&invocation)
            .unwrap_or_else(|| {
                Err(GatewayHttpError::new(
                    StatusCode::CONFLICT,
                    "Approved tool action was already consumed",
                    "action_already_consumed",
                    json!({}),
                ))
            }),
        "approved" => {
            carry_out(state, &request, &Slack::default()).await?;
            let done = state
                .store
                .get_invocation_in_company(session.company_id, invocation.id)
                .await?;
            done.as_ref().and_then(came_before).unwrap_or_else(|| {
                Err(GatewayHttpError::new(
                    StatusCode::CONFLICT,
                    "Approved tool action was already consumed",
                    "action_already_consumed",
                    json!({}),
                ))
            })
        }
        "executing" => Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Approved tool action is already executing",
            "action_already_consumed",
            json!({}),
        )),
        "rejected" => Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool action was rejected",
            "action_declined",
            json!({}),
        )),
        _ => Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool action request is not approved",
            "action_not_approved",
            json!({}),
        )),
    }
}

pub(crate) async fn tools_call_http(
    state: &AppState,
    session_token: &str,
    tool_name: &str,
    parameters: Value,
    idempotency_key: Option<&str>,
    approved_action_request_id: Option<Uuid>,
) -> GatewayResult<Value> {
    let session = get_active_session(state, session_token).await?;
    let descriptors = build_descriptors(state, session.company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(descriptor) = descriptors.iter().find(|item| item.name == tool_name) else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{tool_name}\" not found"),
            "tool_not_found",
            json!({ "tool": tool_name }),
        ));
    };
    let descriptor = descriptor.clone();
    match execute_recorded(
        state,
        &session,
        &descriptor,
        parameters,
        idempotency_key,
        approved_action_request_id,
    )
    .await?
    {
        ExecOutcome::Completed {
            invocation_id,
            result_content,
            result_data,
        } => Ok(json!({
            "invocationId": invocation_id.to_string(),
            "status": "completed",
            "tool": tool_name,
            "result": { "content": result_content, "data": result_data },
        })),
        ExecOutcome::Failed {
            invocation_id,
            mut error,
        } => {
            error.details["invocationId"] = json!(invocation_id);
            error.details["tool"] = json!(tool_name);
            error.reason_code = code_of(&error);
            Err(error)
        }
        ExecOutcome::Replay { invocation } => Ok(json!({
            "invocationId": invocation.id.to_string(),
            "status": "replayed",
            "tool": tool_name,
            "result": invocation.result_summary.clone().unwrap_or(Value::Null),
        })),
    }
}

// -- approval signing (W3-22 step 5) ---------------------
//
// TS `signToolArguments` (tool-content-guards.ts): HS256
// envelope `base64url(JSON{version:1,alg,payload,signature})`
// over the stable-serialized payload. Sensitive-argument
// rows use an encrypted (A256GCM/HKDF) envelope in TS; the
// house signs the plain HS256 envelope for every row and
// verifies only that variant (plan U4 divergence). Secret:
// env `PAPERCLIP_TOOL_ACTION_SIGNING_SECRET`, else the
// house fallback below (plan U3; TS derives a persisted
// instance secret).

fn signing_secret() -> String {
    std::env::var("PAPERCLIP_TOOL_ACTION_SIGNING_SECRET")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "paperclip-tool-action-signing-fallback".to_owned())
}

fn hmac_sha256_b64(secret: &str, payload: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(payload.as_bytes());
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes())
}

pub(crate) fn sign_tool_arguments(
    invocation_id: Uuid,
    tool_name: &str,
    canonical_arguments: &str,
) -> String {
    let payload_value = json!({
        "invocationId": invocation_id.to_string(),
        "toolName": tool_name,
        "canonicalArguments": canonical_arguments,
        "executionOnApprove": true,
    });
    let payload = crate::routes_tool_profiles::stable_stringify(&payload_value);
    let signature = hmac_sha256_b64(&signing_secret(), &payload);
    let envelope = json!({
        "version": 1,
        "alg": "HS256",
        "payload": payload,
        "signature": signature,
    });
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_string(&envelope).unwrap_or_default())
}

/// Verify a house HS256 envelope; returns the canonical
/// arguments string on success.
pub(crate) fn verify_signed_arguments(
    signed: &str,
    invocation_id: Uuid,
    tool_name: &str,
) -> Option<String> {
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signed)
        .ok()?;
    let envelope: Value = serde_json::from_slice(&raw).ok()?;
    if envelope.get("version").and_then(Value::as_i64) != Some(1)
        || envelope.get("alg").and_then(Value::as_str) != Some("HS256")
    {
        return None;
    }
    let payload = envelope.get("payload").and_then(Value::as_str)?;
    let signature = envelope.get("signature").and_then(Value::as_str)?;
    let payload_value: Value = serde_json::from_str(payload).ok()?;
    if payload_value.get("invocationId").and_then(Value::as_str)
        != Some(invocation_id.to_string().as_str())
        || payload_value.get("toolName").and_then(Value::as_str) != Some(tool_name)
    {
        return None;
    }
    let expected = hmac_sha256_b64(&signing_secret(), payload);
    let (a, b) = (signature.as_bytes(), expected.as_bytes());
    if a.len() != b.len() {
        return None;
    }
    let mut diff = 0u8;
    for i in 0..a.len() {
        diff |= a[i] ^ b[i];
    }
    if diff != 0 {
        return None;
    }
    payload_value
        .get("canonicalArguments")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

// -- humanized preview (TS buildHumanizedActionPreview) ---

fn humanize_argument_key(key: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = key.chars().collect();
    for (i, ch) in chars.iter().enumerate() {
        if *ch == '_' || *ch == '-' {
            if !current.is_empty() {
                words.push(std::mem::take(&mut current));
            }
            continue;
        }
        if ch.is_uppercase()
            && i > 0
            && (chars[i - 1].is_lowercase() || chars[i - 1].is_ascii_digit())
            && !current.is_empty()
        {
            words.push(std::mem::take(&mut current));
        }
        current.push(*ch);
    }
    if !current.is_empty() {
        words.push(current);
    }
    if words.is_empty() {
        return key.to_owned();
    }
    words
        .iter()
        .map(|word| {
            let mut cs = word.chars();
            match cs.next() {
                Some(first) => first.to_uppercase().collect::<String>() + cs.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_identifier_argument_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    let tail = lower.rsplit(['_', '-']).next().unwrap_or(&lower);
    matches!(
        tail,
        "id" | "ids" | "uuid" | "guid" | "key" | "token" | "hash"
    ) || tail.starts_with("sha") && tail[3..].chars().all(|c| c.is_ascii_digit()) && tail.len() > 3
}

fn humanize_argument_value(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return None;
            }
            if trimmed == "[REDACTED]" {
                return Some("hidden for privacy".to_owned());
            }
            if trimmed.chars().count() > 140 {
                let head: String = trimmed.chars().take(137).collect();
                return Some(format!("{head}…"));
            }
            Some(trimmed.to_owned())
        }
        Value::Number(_) => Some(value.to_string()),
        Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

pub(crate) fn build_humanized_preview(
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    summary_text: &str,
) -> String {
    let action_name = if descriptor.display_name.trim().is_empty() {
        descriptor.name.clone()
    } else {
        descriptor.display_name.clone()
    };
    let trust_line = if descriptor.risk == "destructive" {
        format!("{action_name}. This can permanently change or remove data.")
    } else {
        action_name
    };
    let Ok(parsed) = serde_json::from_str::<Value>(summary_text) else {
        return trust_line;
    };
    let Some(object) = parsed.as_object() else {
        return trust_line;
    };
    let mut field_lines: Vec<String> = Vec::new();
    for (key, value) in object {
        if field_lines.len() >= 6 {
            break;
        }
        if is_identifier_argument_key(key) {
            continue;
        }
        let Some(rendered) = humanize_argument_value(value) else {
            continue;
        };
        field_lines.push(format!("**{}:** {}", humanize_argument_key(key), rendered));
    }
    if field_lines.is_empty() {
        trust_line
    } else {
        format!("{} · {}", trust_line, field_lines.join(" · "))
    }
}

pub(crate) fn tool_audit_metadata(
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
) -> Value {
    json!({
        "applicationId": descriptor.application_id,
        "applicationKey": descriptor.application_key,
        "connectionId": descriptor.connection_id,
        "catalogEntryId": descriptor.catalog_entry_id,
        "upstreamToolName": descriptor.upstream_tool_name,
        "providerType": descriptor.provider_type,
        "risk": descriptor.risk,
        "riskLevel": descriptor.risk,
    })
}

pub(crate) async fn write_gateway_audit(
    state: &AppState,
    session: &ExecutionSession,
    invocation: Option<&ToolInvocationRow>,
    action: &str,
    outcome: &str,
    reason_code: Option<&str>,
    details: Value,
) -> GatewayResult<()> {
    state
        .store
        .insert_audit_event(
            session.company_id,
            &paperclip_db::NewToolAccessAuditEvent {
                gateway_id: session.gateway_id,
                gateway_token_id: session.gateway_token_id,
                gateway_public_id: session.gateway_public_id.clone(),
                client_name: session.client_name.clone(),
                correlation_id: session.correlation_id.clone(),
                connection_id: invocation.and_then(|row| row.connection_id),
                catalog_entry_id: invocation.and_then(|row| row.catalog_entry_id),
                actor_type: session.actor_type.clone(),
                actor_id: Some(session.actor_id.clone()),
                action: action.to_owned(),
                outcome: outcome.to_owned(),
                reason_code: reason_code.map(str::to_owned),
                details,
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(())
}

async fn request_approval_outcome(
    state: &AppState,
    session: &ExecutionSession,
    descriptor: &crate::routes_tool_gateways::GatewayDescriptor,
    arguments: &Value,
    decision: &Value,
    invocation: &ToolInvocationRow,
) -> GatewayResult<ExecOutcome> {
    let action_request = state
        .store
        .get_action_request_by_invocation(session.company_id, invocation.id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(action_request) = action_request else {
        let now = rfc3339(OffsetDateTime::now_utc());
        state
            .store
            .update_invocation(
                session.company_id,
                invocation.id,
                &InvocationPatch {
                    status: Some("denied".to_owned()),
                    error_code: Some(Some("approval_request_missing".to_owned())),
                    error_message: Some(Some(
                        "Approval-required policy decision did not create an action request"
                            .to_owned(),
                    )),
                    completed_at: Some(Some(now)),
                    ..Default::default()
                },
            )
            .await
            .map_err(GatewayHttpError::from)?;
        return Err(GatewayHttpError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Approval request was not created",
            "approval_request_missing",
            json!({
                "invocationId": invocation.id.to_string(),
                "tool": invocation.tool_name,
            }),
        ));
    };
    let canonical_arguments = crate::routes_tool_profiles::stable_stringify(arguments);
    let summary = invocation
        .arguments_summary
        .clone()
        .unwrap_or_else(|| json!({}));
    let canonical_hash =
        crate::routes_tool_profiles::tool_request_identity_hash(arguments, &summary);
    let summary_text = summary
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if session.issue_id.is_none() {
        let now = rfc3339(OffsetDateTime::now_utc());
        state
            .store
            .update_invocation(
                session.company_id,
                invocation.id,
                &InvocationPatch {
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
            .get_invocation_in_company(session.company_id, invocation.id)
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
    let signed_arguments =
        sign_tool_arguments(invocation.id, &invocation.tool_name, &canonical_arguments);
    let details_markdown = format!(
        "Tool: `{}`\nRisk: `{}`\n\nArguments reviewed for execution:\n\n```json\n{}\n```",
        invocation.tool_name, descriptor.risk, summary_text
    );
    let preview_markdown = match action_request.preview_markdown.as_deref() {
        Some(existing) if !existing.trim().is_empty() => existing.to_owned(),
        _ => build_humanized_preview(descriptor, &summary_text),
    };
    // Formal board approval for destructive tools (TS
    // `toolRequiresFormalApproval`).
    let mut formal_approval_id: Option<Uuid> = None;
    if descriptor.risk == "destructive" {
        let payload = json!({
            "title": format!("Approve high-risk tool action: {}", invocation.tool_name),
            "summary": format!(
                "{} is classified as {} and requires formal board approval before execution.",
                invocation.tool_name, descriptor.risk
            ),
            "recommendedAction": "Approve only if the reviewed arguments match the intended operation.",
            "risks": [
                "The tool may perform irreversible or externally visible side effects.",
                "Execution will use the stored reviewed arguments exactly once.",
            ],
            "source": "tool_gateway",
            "invocationId": invocation.id.to_string(),
            "actionRequestId": action_request.id.to_string(),
            "tool": invocation.tool_name,
            "risk": descriptor.risk,
            "argumentsHash": canonical_hash,
        });
        let approval = state
            .store
            .create_approval(
                session.company_id,
                paperclip_domain::ApprovalType::RequestBoardApproval,
                session.originating_agent_id.or(session.agent_id),
                None,
                &payload,
            )
            .await
            .map_err(GatewayHttpError::from)?;
        formal_approval_id = Some(approval.id);
        let stamp = rfc3339(OffsetDateTime::now_utc());
        sqlx::query(
            "INSERT OR IGNORE INTO issue_approvals (issue_id, approval_id, company_id, created_by_agent_id, created_at) VALUES (?, ?, ?, ?, ?)",
        )
        .bind(issue_id.to_string())
        .bind(approval.id.to_string())
        .bind(session.company_id.to_string())
        .bind(session.agent_id.map(|v| v.to_string()))
        .bind(&stamp)
        .execute(state.store.pool())
        .await
        .map_err(|e| GatewayHttpError::from(paperclip_db::StoreError::from(e)))?;
    }
    let display_name = if descriptor.display_name.trim().is_empty() {
        invocation.tool_name.clone()
    } else {
        descriptor.display_name.clone()
    };
    let risk_word = match descriptor.risk.as_str() {
        "read" => "read",
        "destructive" => "destructive",
        _ => "write",
    };
    let mut tool_action = json!({
        "version": 1,
        "actionRequestId": action_request.id.to_string(),
        "invocationId": invocation.id.to_string(),
        "toolName": invocation.tool_name,
        "toolDisplayName": display_name,
        "connectionId": descriptor.connection_id,
        "applicationId": descriptor.application_id,
        "appDisplayName": descriptor.application_name,
        "risk": risk_word,
        "previewMarkdown": preview_markdown,
        "argumentsSummaryJson": summary_text,
        "argumentsHash": canonical_hash,
        "expiresAt": action_request.expires_at,
    });
    if formal_approval_id.is_none()
        && session.agent_id.is_some()
        && descriptor.connection_id.is_some()
    {
        let scope = format!(
            "This agent may use this action with different arguments on this connection{}.",
            if session.project_id.is_some() {
                " within this project"
            } else {
                ""
            }
        );
        tool_action["rememberActionScope"] = Value::String(scope);
    }
    let interaction_payload = json!({
        "version": 1,
        "prompt": format!("Approve {}?", display_name),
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
            session.company_id,
            action_request.id,
            &signed_arguments,
            Some(&preview_markdown),
            Some(interaction_id),
            formal_approval_id,
        )
        .await
        .map_err(GatewayHttpError::from)?;
    if !signed {
        let now = rfc3339(OffsetDateTime::now_utc());
        state
            .store
            .update_invocation(
                session.company_id,
                invocation.id,
                &InvocationPatch {
                    status: Some("failed".to_owned()),
                    approval_state: Some("expired".to_owned()),
                    error_code: Some(Some("approval_request_superseded".to_owned())),
                    error_message: Some(Some(
                        "The approval request was resolved before it could be signed".to_owned(),
                    )),
                    completed_at: Some(Some(now)),
                    ..Default::default()
                },
            )
            .await
            .map_err(GatewayHttpError::from)?;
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
        .insert_action_delivery(
            session.company_id,
            action_request.id,
            issue_id,
            interaction_id,
        )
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
            "approvalId": formal_approval_id,
        })),
    )
    .await?;
    let mut audit_details = json!({
        "invocationId": invocation.id.to_string(),
        "actionRequestId": action_request.id.to_string(),
        "interactionId": interaction_id.to_string(),
        "approvalId": formal_approval_id,
        "decision": "require_approval",
        "reasonCode": "requires_approval_policy",
        "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
        "tool": invocation.tool_name,
        "argumentsSummary": summary,
    });
    if let (Some(base), Some(extra)) = (
        audit_details.as_object_mut(),
        tool_audit_metadata(descriptor).as_object(),
    ) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    write_gateway_audit(
        state,
        session,
        Some(invocation),
        "tool_gateway.approval_requested",
        "pending",
        Some("requires_approval_policy"),
        audit_details,
    )
    .await?;
    let task_ref = match state.store.get_issue(issue_id).await {
        Ok(issue) => issue.identifier.unwrap_or_else(|| issue_id.to_string()),
        Err(_) => issue_id.to_string(),
    };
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
            "argumentsHash": canonical_hash,
            "instructions": format!(
                "A human approval card was posted on task {task_ref}. Do not retry this call now. Wrap up other work and end your run noting you are waiting on tool approval (status in_review). You will be woken when it is decided; if approved, the action runs automatically and your wake includes the result."
            ),
        }),
    ))
}

/// Post (or reuse by idempotency key) the request_confirmation
/// interaction card for a tool action request.
pub(crate) async fn ensure_tool_action_interaction(
    state: &AppState,
    session: &ExecutionSession,
    issue_id: Uuid,
    action_request_id: Uuid,
    payload_json: &str,
) -> GatewayResult<Uuid> {
    let key = format!("tool-action:{action_request_id}");
    let existing: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issue_thread_interactions WHERE company_id = ? AND issue_id = ? AND idempotency_key = ? ORDER BY created_at, id LIMIT 1",
    )
    .bind(session.company_id.to_string())
    .bind(issue_id.to_string())
    .bind(&key)
    .fetch_optional(state.store.pool())
    .await
    .map_err(|e| GatewayHttpError::from(paperclip_db::StoreError::from(e)))?;
    if let Some(raw) = existing
        && let Ok(id) = Uuid::parse_str(&raw)
    {
        return Ok(id);
    }
    let interaction_id = Uuid::new_v4();
    let stamp = rfc3339(OffsetDateTime::now_utc());
    sqlx::query(
        "INSERT INTO issue_thread_interactions (id, company_id, issue_id, kind, status, continuation_policy, requested_resolver_policy, effective_resolver_policy, resolver_policy_provenance, effective_resolver_policy_source, idempotency_key, origin_comment_ids, source_comment_id, source_run_id, title, summary, created_by_agent_id, addressee_agent_id, addressee_user_id, created_by_user_id, resolved_by_agent_id, resolved_by_run_id, resolved_by_user_id, payload, result, resolved_at, dismissed_at, dismissed_by_user_id, created_at, updated_at) VALUES (?, ?, ?, 'request_confirmation', 'pending', 'wake_assignee', 'human_only', 'human_only', 'explicit', 'requested', ?, '[]', NULL, ?, 'Approve tool action', 'This action needs your approval before it runs.', ?, NULL, NULL, NULL, NULL, NULL, NULL, ?, NULL, NULL, NULL, NULL, ?, ?)",
    )
    .bind(interaction_id.to_string())
    .bind(session.company_id.to_string())
    .bind(issue_id.to_string())
    .bind(&key)
    .bind(session.run_id.map(|v| v.to_string()))
    .bind(session.agent_id.map(|v| v.to_string()))
    .bind(payload_json)
    .bind(&stamp)
    .bind(&stamp)
    .execute(state.store.pool())
    .await
    .map_err(|e| GatewayHttpError::from(paperclip_db::StoreError::from(e)))?;
    Ok(interaction_id)
}

// -- review commit / approve / decline / list (step 5) ----

pub(crate) fn to_tool_action_request(row: &paperclip_db::ToolActionRequestRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "invocationId": row.invocation_id.to_string(),
        "issueId": row.issue_id,
        "interactionId": row.interaction_id,
        "approvalId": row.approval_id,
        "status": row.status,
        "canonicalArgumentsHash": row.canonical_arguments_hash,
        "canonicalArgumentsSummary": row.canonical_arguments_summary,
        // All of the arguments stand in it, also what is left out above.
        "signedArguments": null,
        "previewMarkdown": row.preview_markdown,
        "requestedByAgentId": row.requested_by_agent_id,
        "requestedByUserId": row.requested_by_user_id,
        "resolvedByAgentId": row.resolved_by_agent_id,
        "resolvedByUserId": row.resolved_by_user_id,
        "decidedByAgentId": row.decided_by_agent_id,
        "decidedByUserId": row.decided_by_user_id,
        "decidedAt": row.decided_at,
        "expiresAt": row.expires_at,
        "resolvedAt": row.resolved_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

async fn action_request_resolution(
    state: &AppState,
    row: &paperclip_db::ToolActionRequestRow,
) -> GatewayResult<Value> {
    let mut value = to_tool_action_request(row);
    if row.status == "executed" || row.status == "failed" {
        let invocation = state
            .store
            .get_invocation_in_company(row.company_id, row.invocation_id)
            .await
            .map_err(GatewayHttpError::from)?;
        let (summary, error) = match &invocation {
            Some(inv) => (
                inv.result_summary
                    .as_ref()
                    .and_then(|s| s.get("summary").cloned())
                    .unwrap_or(Value::Null),
                inv.error_message
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            ),
            None => (Value::Null, Value::Null),
        };
        if let Some(object) = value.as_object_mut() {
            object.insert("resultSummary".to_owned(), summary);
            object.insert("error".to_owned(), error);
        }
    }
    Ok(value)
}

fn plain_error(status: StatusCode, message: &str) -> GatewayHttpError {
    GatewayHttpError::new(status, message, "", json!({}))
}

fn human_review_required() -> GatewayHttpError {
    GatewayHttpError::new(
        StatusCode::FORBIDDEN,
        "Only a human can resolve a tool review",
        "human_review_required",
        json!({}),
    )
}

fn issue_is_closed(issue: &paperclip_domain::Issue) -> bool {
    matches!(issue.status.as_str(), "done" | "cancelled")
}

pub(crate) async fn load_company_issue(
    state: &AppState,
    company_id: Uuid,
    issue_id: Uuid,
) -> GatewayResult<Option<paperclip_domain::Issue>> {
    match state.store.get_issue(issue_id).await {
        Ok(issue) if issue.company_id == company_id => Ok(Some(issue)),
        _ => Ok(None),
    }
}

/// The held call, if this caller may read its task and run.
pub(crate) async fn readable_action_request(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    id: Uuid,
) -> GatewayResult<Option<paperclip_db::ToolActionRequestRow>> {
    let scope = crate::services::authorization::require_read_scope(actor)?;
    if !state
        .store
        .tool_request_readable(company_id, &scope, id)
        .await
        .map_err(GatewayHttpError::from)?
    {
        return Ok(None);
    }
    state
        .store
        .get_action_request_in_company(company_id, id)
        .await
        .map_err(GatewayHttpError::from)
}

/// House simplification of TS `assertHumanMayActOnToolReview`
/// (plan U5): the resolver-audience / conversation-owner
/// evaluation is not ported; a board actor passes, and the
/// no-issue/no-interaction involved-user rule is kept.
async fn assert_human_may_act(
    state: &AppState,
    row: &paperclip_db::ToolActionRequestRow,
    user_id: &str,
) -> GatewayResult<()> {
    if row.issue_id.is_none() || row.interaction_id.is_none() {
        let involved = row.status == "pending"
            || row.requested_by_user_id.as_deref() == Some(user_id)
            || row.decided_by_user_id.as_deref() == Some(user_id)
            || row.resolved_by_user_id.as_deref() == Some(user_id);
        if involved {
            return Ok(());
        }
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        ));
    }
    let issue_id = row.issue_id.expect("checked above");
    let interaction_id = row.interaction_id.expect("checked above");
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM issue_thread_interactions WHERE id = ? AND company_id = ? AND issue_id = ?",
    )
    .bind(interaction_id.to_string())
    .bind(row.company_id.to_string())
    .bind(issue_id.to_string())
    .fetch_optional(state.store.pool())
    .await
    .map_err(|e| GatewayHttpError::from(paperclip_db::StoreError::from(e)))?;
    let issue = load_company_issue(state, row.company_id, issue_id).await?;
    if found.is_none() || issue.is_none() {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        ));
    }
    Ok(())
}

struct ReviewActor {
    user_id: Option<String>,
    agent_id: Option<Uuid>,
}

/// TS `commitToolActionReview` core (notifications and the
/// delivery-work notify are substrate-only in the house).
async fn commit_tool_action_review(
    state: &AppState,
    company_id: Uuid,
    action_request_id: Uuid,
    decision: &str,
    remember_action: bool,
    reason: Option<&str>,
    actor: &ReviewActor,
) -> GatewayResult<paperclip_db::ToolActionRequestRow> {
    let Some(user_id) = actor.user_id.clone().filter(|v| !v.is_empty()) else {
        return Err(human_review_required());
    };
    if actor.agent_id.is_some() {
        return Err(human_review_required());
    }
    let Some(source) = state
        .store
        .get_action_request_in_company(company_id, action_request_id)
        .await
        .map_err(GatewayHttpError::from)?
    else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
        ));
    };
    let issue = match source.issue_id {
        Some(issue_id) => load_company_issue(state, company_id, issue_id).await?,
        None => None,
    };
    if source.status != "pending" {
        let idempotent = (decision == "approved"
            && matches!(
                source.status.as_str(),
                "approved" | "executing" | "executed" | "failed"
            ))
            || source.status == decision;
        if idempotent {
            return Ok(source);
        }
        return Err(plain_error(
            StatusCode::CONFLICT,
            "This review has already been resolved",
        ));
    }
    if source.issue_id.is_some() && (issue.is_none() || issue.as_ref().is_some_and(issue_is_closed))
    {
        return Err(plain_error(StatusCode::CONFLICT, "This task is closed"));
    }
    let invocation = state
        .store
        .get_invocation_in_company(company_id, source.invocation_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(invocation) = invocation else {
        return Err(plain_error(
            StatusCode::CONFLICT,
            "Tool invocation context does not match",
        ));
    };
    let identity = if invocation.actor_type == "agent" {
        invocation.actor_id.clone()
    } else {
        invocation.agent_id.map(|v| v.to_string())
    };
    if invocation.issue_id != source.issue_id
        || source
            .requested_by_agent_id
            .is_some_and(|agent| identity.as_deref() != Some(agent.to_string().as_str()))
    {
        return Err(plain_error(
            StatusCode::CONFLICT,
            "Tool invocation context does not match",
        ));
    }
    if let Some(expires_at) = source.expires_at.as_deref()
        && let Some(expiry) = parse_rfc3339(expires_at)
        && expiry <= OffsetDateTime::now_utc()
    {
        return Err(plain_error(StatusCode::CONFLICT, "This review has expired"));
    }
    // Interaction payload/status checks.
    let mut interaction: Option<(Uuid, String, Value)> = None;
    if let Some(interaction_id) = source.interaction_id {
        let record = sqlx::query(
            "SELECT issue_id, status, payload FROM issue_thread_interactions WHERE id = ? AND company_id = ?",
        )
        .bind(interaction_id.to_string())
        .bind(company_id.to_string())
        .fetch_optional(state.store.pool())
        .await
        .map_err(|e| GatewayHttpError::from(paperclip_db::StoreError::from(e)))?;
        let Some(record) = record else {
            return Err(plain_error(
                StatusCode::CONFLICT,
                "Tool review context does not match",
            ));
        };
        use sqlx::Row;
        let payload: Value = record
            .try_get::<String, _>("payload")
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or(Value::Null);
        let payload_ok = payload
            .get("toolAction")
            .and_then(|ta| ta.get("actionRequestId"))
            .and_then(Value::as_str)
            == Some(source.id.to_string().as_str())
            && payload
                .get("toolAction")
                .and_then(|ta| ta.get("invocationId"))
                .and_then(Value::as_str)
                == Some(source.invocation_id.to_string().as_str());
        let record_issue: Option<String> = record.try_get("issue_id").ok();
        if !payload_ok
            || record_issue.as_deref() != source.issue_id.map(|v| v.to_string()).as_deref()
            || issue.is_none()
        {
            return Err(plain_error(
                StatusCode::CONFLICT,
                "Tool review context does not match",
            ));
        }
        let status: String = record.try_get("status").unwrap_or_default();
        if status != "pending" {
            return Err(plain_error(
                StatusCode::CONFLICT,
                "This review has already been resolved",
            ));
        }
        interaction = Some((interaction_id, status, payload));
    }
    if remember_action && decision != "approved" {
        return Err(plain_error(
            StatusCode::CONFLICT,
            "Only an approval can remember permission",
        ));
    }
    let decided = Decided {
        is_yes: decision == "approved",
        person: &user_id,
        reason,
        remembers: remember_action,
    };
    let updated = state
        .store
        .decide_tool_action(company_id, source.id, decided)
        .await
        .map_err(GatewayHttpError::from)?
        .ok_or_else(|| {
            plain_error(
                StatusCode::CONFLICT,
                "This review has already been resolved",
            )
        })?;
    if remember_action {
        create_trust_rule_from_action(state, company_id, &updated, &invocation, &user_id).await?;
    }
    if let (Some((interaction_id, _, _)), Some(issue_row)) = (&interaction, &issue) {
        state
            .store
            .log_activity(
                company_id,
                "user",
                &user_id,
                if decision == "approved" {
                    "issue.thread_interaction_accepted"
                } else {
                    "issue.thread_interaction_rejected"
                },
                "issue",
                &issue_row.id.to_string(),
                None,
                None,
                &json!({
                    "interactionId": interaction_id.to_string(),
                    "actionRequestId": source.id.to_string(),
                    "rememberAction": remember_action,
                }),
            )
            .await
            .map_err(GatewayHttpError::from)?;
    }
    Ok(updated)
}

pub(crate) fn trust_selector_matches(
    selectors: &Value,
    invocation: &ToolInvocationRow,
    issue_project_id: Option<Uuid>,
) -> bool {
    let Some(object) = selectors.as_object() else {
        return true;
    };
    for (key, value) in object {
        let expected: Option<String> = match key.as_str() {
            "agentId" => invocation.agent_id.map(|v| v.to_string()),
            "projectId" => issue_project_id.map(|v| v.to_string()),
            "issueId" => invocation.issue_id.map(|v| v.to_string()),
            "applicationId" => invocation.application_id.map(|v| v.to_string()),
            "connectionId" => invocation.connection_id.map(|v| v.to_string()),
            "catalogEntryId" => invocation.catalog_entry_id.map(|v| v.to_string()),
            "toolName" => Some(invocation.tool_name.clone()),
            _ => return false,
        };
        if value.as_str() != expected.as_deref() {
            return false;
        }
    }
    true
}

/// TS `createTrustRuleFromActionRequest` for the
/// rememberAction path (threshold 1, argumentMode "action").
async fn create_trust_rule_from_action(
    state: &AppState,
    company_id: Uuid,
    action_request: &paperclip_db::ToolActionRequestRow,
    invocation: &ToolInvocationRow,
    user_id: &str,
) -> GatewayResult<()> {
    if !matches!(action_request.status.as_str(), "approved" | "executed") {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Trust rules can only be created from approved or executed action requests",
        ));
    }
    if invocation.policy_decision.as_deref() != Some("require_approval") {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Trust rules must be promoted from approval-required tool actions",
        ));
    }
    if invocation.catalog_entry_id.is_some() && invocation.catalog_version_hash.is_none() {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Trust rule promotion requires a reviewed tool catalog version on the source action request",
        ));
    }
    let issue_project_id = match invocation.issue_id {
        Some(issue_id) => load_company_issue(state, company_id, issue_id)
            .await?
            .and_then(|issue| issue.project_id),
        None => None,
    };
    let mut selectors = json!({});
    let mut set_selector = |key: &str, value: Option<String>| {
        if let (Some(object), Some(value)) = (selectors.as_object_mut(), value) {
            object.insert(key.to_owned(), Value::String(value));
        }
    };
    set_selector("agentId", invocation.agent_id.map(|v| v.to_string()));
    set_selector("projectId", issue_project_id.map(|v| v.to_string()));
    set_selector(
        "applicationId",
        invocation.application_id.map(|v| v.to_string()),
    );
    set_selector(
        "connectionId",
        invocation.connection_id.map(|v| v.to_string()),
    );
    set_selector("toolName", Some(invocation.tool_name.clone()));
    if invocation.agent_id.is_none()
        || invocation.connection_id.is_none()
        || action_request.approval_id.is_some()
    {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Action-wide permission requires a human-approved agent connection action without a formal approval gate",
        ));
    }
    let mut approved_count = 0usize;
    for status in ["approved", "executed"] {
        let rows = state
            .store
            .list_action_requests(
                company_id,
                &paperclip_db::resource_visibility::ReadScope::System,
                status,
            )
            .await
            .map_err(GatewayHttpError::from)?;
        for row in rows {
            let Some(candidate) = state
                .store
                .get_invocation_in_company(company_id, row.invocation_id)
                .await
                .map_err(GatewayHttpError::from)?
            else {
                continue;
            };
            if candidate.tool_name != invocation.tool_name
                || candidate.application_id != invocation.application_id
                || candidate.connection_id != invocation.connection_id
                || candidate.catalog_entry_id != invocation.catalog_entry_id
                || candidate.catalog_version_hash != invocation.catalog_version_hash
                || candidate.catalog_schema_hash != invocation.catalog_schema_hash
            {
                continue;
            }
            let candidate_project = match candidate.issue_id {
                Some(issue_id) => load_company_issue(state, company_id, issue_id)
                    .await?
                    .and_then(|issue| issue.project_id),
                None => None,
            };
            if trust_selector_matches(&selectors, &candidate, candidate_project) {
                approved_count += 1;
            }
        }
    }
    if approved_count < 1 {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Trust rule requires 1 matching approved actions in the final rule scope",
        ));
    }
    let short: String = action_request.id.to_string().chars().take(8).collect();
    let name = format!("Trust {} {}", invocation.tool_name, short);
    let description = format!(
        "Progressive-autonomy trust rule promoted from action request {}.",
        action_request.id
    );
    let config = json!({
        "trustRule": {
            "sourceActionRequestId": action_request.id.to_string(),
            "sourceInvocationId": invocation.id.to_string(),
            "sourceApprovalCount": approved_count,
            "approvalThreshold": 1,
            "argumentFilters": { "allowAny": true },
            "expiresAt": Value::Null,
            "revokedAt": Value::Null,
            "hitCount": 0,
            "lastHitAt": Value::Null,
            "catalogVersionHash": invocation.catalog_version_hash,
            "schemaHash": invocation.catalog_schema_hash,
            "batchApproval": Value::Null,
        }
    });
    let policy = state
        .store
        .create_policy(
            company_id,
            &paperclip_db::NewToolPolicy {
                name,
                description: Some(description),
                policy_type: "trust_rule".to_owned(),
                priority: 40,
                enabled: true,
                selectors: selectors.clone(),
                conditions: None,
                config: Some(config),
                created_by_agent_id: None,
                created_by_user_id: Some(user_id.to_owned()),
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    state
        .store
        .insert_audit_event(
            company_id,
            &paperclip_db::NewToolAccessAuditEvent {
                gateway_id: None,
                gateway_token_id: None,
                gateway_public_id: None,
                client_name: None,
                correlation_id: None,
                connection_id: invocation.connection_id,
                catalog_entry_id: invocation.catalog_entry_id,
                actor_type: "user".to_owned(),
                actor_id: Some(user_id.to_owned()),
                action: "tool_access.trust_rule_created".to_owned(),
                outcome: "success".to_owned(),
                reason_code: Some("trust_rule_promoted_from_approval".to_owned()),
                details: json!({
                    "policyId": policy.id.to_string(),
                    "actionRequestId": action_request.id.to_string(),
                    "invocationId": invocation.id.to_string(),
                    "approvalThreshold": 1,
                    "approvedCount": approved_count,
                    "selectors": selectors,
                    "argumentFilters": { "allowAny": true },
                    "expiresAt": Value::Null,
                }),
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    state
        .store
        .insert_call_event(&paperclip_db::NewToolCallEvent {
            company_id,
            event_type: "trust_rule_created".to_owned(),
            actor_type: "user".to_owned(),
            actor_id: Some(user_id.to_owned()),
            agent_id: invocation.agent_id,
            run_id: invocation.run_id,
            issue_id: invocation.issue_id,
            gateway_id: None,
            gateway_token_id: None,
            gateway_public_id: None,
            client_subject_type: None,
            client_subject_id: None,
            client_name: None,
            mcp_session_id: None,
            correlation_id: None,
            application_id: invocation.application_id,
            connection_id: invocation.connection_id,
            catalog_entry_id: invocation.catalog_entry_id,
            invocation_id: Some(invocation.id),
            action_request_id: Some(action_request.id),
            runtime_slot_id: None,
            tool_name: Some(invocation.tool_name.clone()),
            decision: Some("allow".to_owned()),
            matched_policy_ids: json!([policy.id.to_string()]),
            reason_code: Some("trust_rule_promoted_from_approval".to_owned()),
            policy_explanation: None,
            credential_scope_summary: None,
            header_policy_summary: None,
            outcome: "success".to_owned(),
            latency_ms: None,
            arguments_summary: invocation.arguments_summary.clone(),
            request_hash: invocation.arguments_hash.clone(),
            request_summary: invocation.arguments_summary.clone(),
            result_hash: None,
            result_summary: None,
            result_size_bytes: None,
            redaction_plan: None,
            rate_limit_state: None,
            metadata: Some(json!({
                "approvalThreshold": 1,
                "approvedCount": approved_count,
                "selectors": selectors,
                "expiresAt": Value::Null,
            })),
            error_code: None,
            error_message: None,
        })
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(())
}

// -- approve / decline / list routes (step 5) -------------

fn review_actor(actor: &Actor) -> ReviewActor {
    match actor {
        Actor::Agent { agent_id, .. } => ReviewActor {
            user_id: None,
            agent_id: Some(*agent_id),
        },
        Actor::Board { .. } => ReviewActor {
            user_id: Some(board_actor_id(actor)),
            agent_id: None,
        },
        Actor::None => ReviewActor {
            user_id: None,
            agent_id: None,
        },
    }
}

fn review_company_id(
    actor: &Actor,
    body: &Value,
    query_company: Option<&str>,
) -> GatewayResult<Uuid> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let raw = body_string(body, "companyId").or_else(|| query_company.map(str::to_owned));
    let Some(raw) = raw else {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "companyId is required",
        ));
    };
    let Some(company_id) = Uuid::parse_str(&raw).ok() else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        ));
    };
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, "resource not found"))
        .map_err(GatewayHttpError::from)?;
    Ok(company_id)
}

fn parse_action_request_id(raw: &str) -> GatewayResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| {
        GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        )
    })
}

/// The session that a call was made in, for the log of what came of it.
pub(crate) fn approved_session(invocation: &ToolInvocationRow) -> ExecutionSession {
    let originating = invocation
        .policy_explanation
        .as_ref()
        .and_then(|e| e.get("delegatedGatewayIssuer"))
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .or_else(|| {
            (invocation.actor_type == "agent"
                && invocation.gateway_id.is_some()
                && invocation.run_id.is_none()
                && invocation.gateway_token_id.is_none())
            .then_some(invocation.actor_id.as_deref())
            .flatten()
            .and_then(|raw| Uuid::parse_str(raw).ok())
        });
    ExecutionSession {
        company_id: invocation.company_id,
        agent_id: invocation.agent_id,
        run_id: invocation.run_id,
        issue_id: invocation.issue_id,
        project_id: None,
        gateway_id: invocation.gateway_id,
        gateway_token_id: invocation.gateway_token_id,
        gateway_public_id: invocation.gateway_public_id.clone(),
        client_subject_type: invocation.client_subject_type.clone(),
        client_subject_id: invocation.client_subject_id.clone(),
        client_name: invocation.client_name.clone(),
        correlation_id: invocation.correlation_id.clone(),
        mcp_session_id: invocation.mcp_session_id.clone(),
        originating_agent_id: originating,
        responsible_user_id: None,
        created_by_user_id: session_opener_from_invocation(invocation),
        actor_type: invocation.actor_type.clone(),
        actor_id: invocation
            .actor_id
            .clone()
            .or_else(|| invocation.agent_id.map(|v| v.to_string()))
            .unwrap_or_default(),
        source: SessionSource::Named,
    }
}

fn session_opener_from_invocation(invocation: &ToolInvocationRow) -> Option<String> {
    invocation
        .policy_explanation
        .as_ref()
        .and_then(|e| e.get("sessionOpenedByUserId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

pub(crate) async fn approve_action_request_inner(
    state: &AppState,
    actor: &Actor,
    action_request_id: Uuid,
    company_id: Uuid,
    remember_action: bool,
) -> GatewayResult<Value> {
    let review = review_actor(actor);
    if review.agent_id.is_some() {
        return Err(human_review_required());
    }
    let Some(row) = readable_action_request(state, actor, company_id, action_request_id).await?
    else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        ));
    };
    let user_id = review.user_id.clone().unwrap_or_default();
    assert_human_may_act(state, &row, &user_id).await?;
    let Some(invocation) = state
        .store
        .get_invocation_in_company(company_id, row.invocation_id)
        .await
        .map_err(GatewayHttpError::from)?
    else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool invocation not found",
            "invocation_not_found",
            json!({}),
        ));
    };
    if matches!(row.status.as_str(), "executing" | "executed" | "failed")
        && row.decided_at.is_some()
    {
        return action_request_resolution(state, &row).await;
    }
    if !matches!(row.status.as_str(), "pending" | "approved") {
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool action request is no longer pending",
            "action_not_pending",
            json!({}),
        ));
    }
    let signed = row
        .signed_arguments
        .as_deref()
        .and_then(|value| verify_signed_arguments(value, invocation.id, &invocation.tool_name));
    if signed.is_none() {
        if row.status == "pending" {
            cancel_pending_action_request(state, company_id, row.id).await?;
        }
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool action request is no longer approvable; refresh the review queue",
            "action_request_invalidated",
            json!({}),
        ));
    }
    if let Some(approval_id) = row.approval_id {
        let formal = state.store.get_approval(approval_id).await.ok();
        let approved = formal
            .as_ref()
            .is_some_and(|approval| approval.status.as_str() == "approved");
        if !approved {
            return Err(GatewayHttpError::new(
                StatusCode::CONFLICT,
                "Tool action request requires formal board approval before execution",
                "formal_approval_required",
                json!({ "approvalId": approval_id.to_string() }),
            ));
        }
    }
    // Else it would be approved by then, and refused.
    if remember_action
        && (invocation.agent_id.is_none()
            || invocation.connection_id.is_none()
            || row.approval_id.is_some())
    {
        return Err(plain_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Permission for this action cannot be remembered. Approve it for this time only",
        ));
    }
    if row.status == "approved" {
        carry_out(state, &row, &Slack::default()).await?;
        let fresh = state
            .store
            .get_action_request_in_company(company_id, row.id)
            .await
            .map_err(GatewayHttpError::from)?
            .unwrap_or(row);
        return action_request_resolution(state, &fresh).await;
    }
    if let Some(expires_at) = row.expires_at.as_deref()
        && let Some(expiry) = parse_rfc3339(expires_at)
        && expiry <= OffsetDateTime::now_utc()
    {
        return Err(GatewayHttpError::new(
            StatusCode::CONFLICT,
            "Tool review has expired",
            "action_expired",
            json!({}),
        ));
    }
    if let Some(issue_id) = invocation.issue_id {
        let issue = load_company_issue(state, company_id, issue_id).await?;
        if issue.as_ref().is_none_or(issue_is_closed) {
            return Err(GatewayHttpError::new(
                StatusCode::CONFLICT,
                "Task is closed",
                "action_task_closed",
                json!({}),
            ));
        }
    }
    let updated = commit_tool_action_review(
        state,
        company_id,
        row.id,
        "approved",
        remember_action,
        None,
        &review,
    )
    .await?;
    // Somebody may have declined it in the same moment.
    carry_out(state, &updated, &Slack::default()).await?;
    let fresh = state
        .store
        .get_action_request_in_company(company_id, row.id)
        .await
        .map_err(GatewayHttpError::from)?
        .unwrap_or(updated);
    action_request_resolution(state, &fresh).await
}

pub(crate) async fn decline_action_request_inner(
    state: &AppState,
    actor: &Actor,
    action_request_id: Uuid,
    company_id: Uuid,
    reason: Option<&str>,
) -> GatewayResult<Value> {
    let review = review_actor(actor);
    let Some(row) = readable_action_request(state, actor, company_id, action_request_id).await?
    else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
        ));
    };
    if review.agent_id.is_none() {
        let user_id = review.user_id.clone().unwrap_or_default();
        assert_human_may_act(state, &row, &user_id).await?;
    }
    let updated = commit_tool_action_review(
        state, company_id, row.id, "rejected", false, reason, &review,
    )
    .await?;
    tell_agents(state, updated.issue_id).await;
    Ok(to_tool_action_request(&updated))
}

async fn approve_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(action_request_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let remember_action = match body.get("rememberAction") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return plain_error(StatusCode::BAD_REQUEST, "rememberAction must be a boolean")
                .render()
                .into_response();
        }
    };
    render_gateway_result(
        async {
            let company_id =
                review_company_id(&actor, &body, query.get("companyId").map(String::as_str))?;
            let action_request_id = parse_action_request_id(&action_request_id)?;
            approve_action_request_inner(
                &state,
                &actor,
                action_request_id,
                company_id,
                remember_action,
            )
            .await
        }
        .await,
        |value| Json(value).into_response(),
    )
}

async fn decline_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(action_request_id): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    Json(body): Json<Value>,
) -> Response {
    let reason = match body.get("reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        Some(_) => {
            return plain_error(
                StatusCode::BAD_REQUEST,
                "reason must be a string up to 4000 characters",
            )
            .render()
            .into_response();
        }
    };
    render_gateway_result(
        async {
            let company_id =
                review_company_id(&actor, &body, query.get("companyId").map(String::as_str))?;
            let action_request_id = parse_action_request_id(&action_request_id)?;
            decline_action_request_inner(
                &state,
                &actor,
                action_request_id,
                company_id,
                reason.as_deref(),
            )
            .await
        }
        .await,
        |value| Json(value).into_response(),
    )
}

const ACTION_REQUEST_STATUSES: [&str; 8] = [
    "pending",
    "approved",
    "executing",
    "rejected",
    "expired",
    "cancelled",
    "executed",
    "failed",
];

async fn list_action_requests_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_id_raw): Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    render_gateway_result(
        list_action_requests_inner(&state, &actor, &company_id_raw, &query).await,
        |value| Json(value).into_response(),
    )
}

async fn list_action_requests_inner(
    state: &AppState,
    actor: &Actor,
    company_id_raw: &str,
    query: &std::collections::HashMap<String, String>,
) -> GatewayResult<Value> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let Some(company_id) = Uuid::parse_str(company_id_raw).ok() else {
        return Err(ApiError::not_found("resource not found".to_owned()).into());
    };
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, "resource not found"))
        .map_err(GatewayHttpError::from)?;
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let status_raw = query
        .get("status")
        .cloned()
        .unwrap_or_else(|| "pending".to_owned());
    let status = if ACTION_REQUEST_STATUSES.contains(&status_raw.as_str()) {
        status_raw
    } else {
        "pending".to_owned()
    };
    let rows = state
        .store
        .list_action_requests(company_id, &scope, &status)
        .await
        .map_err(GatewayHttpError::from)?;
    // Pending hygiene (TS review queue): hide unsigned rows
    // inside the 2-minute signing grace; cancel invalid ones.
    let mut visible: Vec<paperclip_db::ToolActionRequestRow> = Vec::new();
    for row in rows {
        if status == "pending" {
            let invocation = state
                .store
                .get_invocation_in_company(company_id, row.invocation_id)
                .await
                .map_err(GatewayHttpError::from)?;
            let Some(invocation) = invocation else {
                cancel_pending_action_request(state, company_id, row.id).await?;
                continue;
            };
            match row.signed_arguments.as_deref() {
                None => {
                    let age_ms = parse_rfc3339(&row.created_at)
                        .map(|created| (OffsetDateTime::now_utc() - created).whole_milliseconds())
                        .unwrap_or(0);
                    if age_ms >= 120_000 {
                        cancel_pending_action_request(state, company_id, row.id).await?;
                    }
                    continue;
                }
                Some(signed) => {
                    if verify_signed_arguments(signed, invocation.id, &invocation.tool_name)
                        .is_none()
                    {
                        cancel_pending_action_request(state, company_id, row.id).await?;
                        continue;
                    }
                }
            }
        }
        visible.push(row);
    }
    let catalog_entries = state
        .store
        .list_company_catalog_entries(company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let mut items: Vec<Value> = Vec::new();
    for row in &visible {
        let invocation = state
            .store
            .get_invocation_in_company(company_id, row.invocation_id)
            .await
            .map_err(GatewayHttpError::from)?;
        let connection = match invocation.as_ref().and_then(|inv| inv.connection_id) {
            Some(connection_id) => state
                .store
                .get_tool_connection_in_company(company_id, connection_id)
                .await
                .map_err(GatewayHttpError::from)?,
            None => None,
        };
        let application = match connection.as_ref().map(|c| c.application_id) {
            Some(application_id) => state
                .store
                .get_tool_application(company_id, application_id)
                .await
                .map_err(GatewayHttpError::from)?,
            None => None,
        };
        let catalog_entry = invocation
            .as_ref()
            .and_then(|inv| inv.catalog_entry_id)
            .and_then(|entry_id| catalog_entries.iter().find(|entry| entry.id == entry_id));
        let tool_name = invocation
            .as_ref()
            .map(|inv| inv.tool_name.clone())
            .or_else(|| catalog_entry.map(|entry| entry.tool_name.clone()))
            .unwrap_or_default();
        let tool_title = catalog_entry
            .and_then(|entry| entry.title.clone())
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| tool_name.clone());
        items.push(json!({
            "request": to_tool_action_request(row),
            "toolName": tool_name,
            "toolTitle": tool_title,
            "connectionId": connection.as_ref().map(|c| c.id).or_else(|| invocation.as_ref().and_then(|inv| inv.connection_id)),
            "connectionName": connection.as_ref().map(|c| c.name.clone()),
            "applicationName": application.as_ref().map(|app| app.name.clone()),
            "riskLevel": catalog_entry.map(|entry| entry.risk_level.clone()),
            "requestedByAgentId": row.requested_by_agent_id,
        }));
    }
    Ok(json!({ "actionRequests": items }))
}

async fn cancel_pending_action_request(
    state: &AppState,
    company_id: Uuid,
    action_request_id: Uuid,
) -> GatewayResult<()> {
    let gone = state
        .store
        .cancel_tool_action(company_id, action_request_id);
    gone.await.map_err(GatewayHttpError::from)?;
    Ok(())
}

async fn call_tool_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let Some(token) = gateway_token_from_headers(&headers) else {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Tool gateway session token is required" })),
        )
            .into_response();
    };
    let tool_name = body
        .get("tool")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    if tool_name.is_empty() {
        return ApiError::bad_request("\"tool\" is required and must be a string").into_response();
    }
    let parameters = body.get("parameters").cloned().unwrap_or_else(|| json!({}));
    let idempotency_key = body
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let approved_id = body
        .get("approvedActionRequestId")
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok());
    render_gateway_result(
        tools_call_http(
            &state,
            &token,
            &tool_name,
            parameters,
            idempotency_key.as_deref(),
            approved_id,
        )
        .await,
        |value| Json(value).into_response(),
    )
}

// -- audit feed (step 6) ----------------------------------
//
// TS `GET /tool-gateway/audit` (routes/tool-gateway.ts).
// House divergences: `filterConnectionManagementRows`
// connection-visibility narrowing is not applied (board
// company access only); lifecycle search/agent narrowing is
// a post-filter approximation over the store ops; actor
// user display names use the fallback (no users lookup);
// UUID filter validation accepts any parseable UUID (TS
// restricts to versions 1-5).

pub(crate) const LIFECYCLE_ACTIONS: [&str; 8] = [
    "tool_app.connected",
    "tool_app.oauth_connected",
    "tool_example.installed",
    "tool_app.reconnected",
    "tool_connection.archived",
    "tool_connection.updated",
    "tool_connection.google_access_ended",
    "tool_connection.google_access_not_ended",
];

pub(crate) fn lifecycle_type(action: &str, details: Option<&Value>) -> Option<&'static str> {
    match action {
        "tool_app.connected" | "tool_app.oauth_connected" | "tool_example.installed" => {
            Some("app_connected")
        }
        "tool_app.reconnected" => Some("reconnected"),
        "tool_connection.archived" => Some("disconnected"),
        "tool_connection.google_access_ended" => Some("google_access_ended"),
        "tool_connection.google_access_not_ended" => Some("google_access_not_ended"),
        "tool_connection.updated" => {
            let lifecycle = details
                .and_then(|d| d.get("lifecycle"))
                .and_then(Value::as_str);
            match lifecycle {
                Some("paused") => Some("app_paused"),
                Some("resumed") => Some("app_resumed"),
                Some("allowlist_changed") => Some("allowlist_changed"),
                _ => None,
            }
        }
        _ => None,
    }
}

fn normalized_audit_outcome(
    event_type: &str,
    outcome: &str,
    decision: Option<&str>,
) -> &'static str {
    if event_type == "approval_requested" {
        return "asked_first";
    }
    if decision == Some("defer_runtime") {
        return "waiting";
    }
    if event_type == "call_denied" || outcome == "denied" || decision == Some("deny") {
        return "blocked";
    }
    if event_type == "call_failed" || matches!(outcome, "failure" | "timeout" | "cancelled") {
        return "failed";
    }
    if event_type == "call_completed"
        || event_type == "approval_resolved"
        || outcome == "success"
        || decision == Some("allow")
    {
        return "allowed";
    }
    "unknown"
}

fn outcome_group(raw: &str) -> Option<&'static str> {
    match raw {
        "allowed" => Some("allowed"),
        "blocked" | "denied" => Some("blocked"),
        "asked_first" | "approval" => Some("asked_first"),
        "waiting" | "deferred" => Some("waiting"),
        "failed" => Some("failed"),
        _ => None,
    }
}

fn looks_like_network_address(raw: &str) -> bool {
    let v = raw.to_lowercase();
    if v.contains("://") || v == "localhost" || v.starts_with("localhost:") {
        return true;
    }
    let host = v.split(':').next().unwrap_or(&v);
    let ipv4 = host.split('.').count() == 4
        && host.split('.').all(|part| {
            !part.is_empty() && part.len() <= 3 && part.bytes().all(|b| b.is_ascii_digit())
        });
    if ipv4 {
        return true;
    }
    // host:port shape
    v.contains(':')
        && v.rsplit(':')
            .next()
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        && !v.contains('/')
}

fn title_case_identifier(value: &str) -> String {
    value
        .split(|c: char| c.is_whitespace() || c == '.' || c == '_' || c == '-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn humanize_connection_display_name(raw_input: &str) -> String {
    let raw = raw_input.trim();
    if raw.is_empty() {
        return "Custom app".to_owned();
    }
    if looks_like_network_address(raw) {
        return "Custom app".to_owned();
    }
    let lower = raw.to_lowercase();
    if let Some(rest) = lower.strip_prefix("plugin:") {
        let rest = rest.trim();
        let leaf = rest.rsplit('.').next().unwrap_or(rest);
        let leaf = leaf
            .strip_prefix("plugin-")
            .or_else(|| leaf.strip_prefix("plugin_"))
            .unwrap_or(leaf);
        let label = title_case_identifier(leaf);
        return if label.is_empty() {
            "Custom app".to_owned()
        } else {
            label
        };
    }
    if raw.contains(':') && !raw.contains("://") {
        let tool = raw.rsplit(':').next().unwrap_or("").trim();
        if !tool.is_empty() {
            return title_case_identifier(tool);
        }
    }
    if raw.chars().any(char::is_whitespace) || raw.chars().any(|c| c.is_ascii_uppercase()) {
        return raw.to_owned();
    }
    if raw.contains(['.', '_', '-']) {
        return title_case_identifier(raw);
    }
    raw.to_owned()
}

fn encode_audit_cursor(created_at: &str, id: &str) -> String {
    let json = json!({ "createdAt": created_at, "id": id }).to_string();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
}

fn decode_audit_cursor(raw: &str) -> Option<(String, String)> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .ok()?;
    let parsed: Value = serde_json::from_slice(&bytes).ok()?;
    let created_at = parsed.get("createdAt").and_then(Value::as_str)?;
    let id = parsed.get("id").and_then(Value::as_str)?;
    parse_rfc3339(created_at)?;
    if id.is_empty() {
        return None;
    }
    Some((created_at.to_owned(), id.to_owned()))
}

fn audit_query_uuid(
    query: &HashMap<String, String>,
    key: &str,
    message: &str,
) -> GatewayResult<Option<Uuid>> {
    let raw = query
        .get(key)
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let Some(raw) = raw else {
        return Ok(None);
    };
    Uuid::parse_str(&raw)
        .map(Some)
        .map_err(|_| plain_error(StatusCode::BAD_REQUEST, message))
}

struct LifecycleCandidate {
    id: String,
    created_at: String,
    type_name: &'static str,
    actor_type: String,
    actor_id: Option<String>,
    agent_id: Option<Uuid>,
    connection_id: Option<Uuid>,
    details: Option<Value>,
}

async fn audit_feed_handler(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    render_gateway_result(audit_feed_inner(&state, &actor, &query).await, |value| {
        Json(value).into_response()
    })
}

async fn audit_feed_inner(
    state: &AppState,
    actor: &Actor,
    query: &HashMap<String, String>,
) -> GatewayResult<Value> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let company_raw = query
        .get("companyId")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let Some(company_raw) = company_raw else {
        return Err(plain_error(
            StatusCode::BAD_REQUEST,
            "companyId is required",
        ));
    };
    let Some(company_id) = Uuid::parse_str(&company_raw).ok() else {
        return Err(ApiError::not_found("resource not found".to_owned()).into());
    };
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, "resource not found"))
        .map_err(GatewayHttpError::from)?;
    let limit = query
        .get("limit")
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.floor() as i64)
        .map(|v| v.clamp(1, 100))
        .unwrap_or(100);
    let gateway_filter = audit_query_uuid(query, "gateway", "gateway must be a gateway UUID")?;
    let app_filter = audit_query_uuid(
        query,
        "app",
        "app must be an applicationId or connectionId UUID",
    )?;
    let agent_filter = audit_query_uuid(query, "agent", "agent must be an agentId UUID")?;
    let window_raw = query
        .get("window")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "all".to_owned());
    let window_ms: Option<i64> = match window_raw.as_str() {
        "1h" => Some(3_600_000),
        "24h" => Some(86_400_000),
        "7d" => Some(604_800_000),
        "30d" => Some(2_592_000_000),
        "all" => None,
        _ => {
            return Err(plain_error(
                StatusCode::BAD_REQUEST,
                "window must be one of 1h, 24h, 7d, 30d, all",
            ));
        }
    };
    let window_started_at =
        window_ms.map(|ms| rfc3339(OffsetDateTime::now_utc() - time::Duration::milliseconds(ms)));
    let cursor_raw = query
        .get("cursor")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let cursor = match &cursor_raw {
        None => None,
        Some(raw) => match decode_audit_cursor(raw) {
            Some(decoded) => Some(decoded),
            None => return Err(plain_error(StatusCode::BAD_REQUEST, "Invalid audit cursor")),
        },
    };
    let outcome_raw = query
        .get("outcome")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let search_raw = query
        .get("search")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let (search_agent_ids, search_application_ids, search_connection_ids, search_pattern) =
        match &search_raw {
            None => (Vec::new(), Vec::new(), Vec::new(), None),
            Some(term) => {
                let matches = state
                    .store
                    .search_audit_names(company_id, term)
                    .await
                    .map_err(GatewayHttpError::from)?;
                let pattern = format!("%{}%", like_escape_audit(term));
                (
                    matches.agent_ids,
                    matches.application_ids,
                    matches.connection_ids,
                    Some(pattern),
                )
            }
        };
    let filter = paperclip_db::AuditFeedFilter {
        gateway_id: gateway_filter,
        application_id: app_filter,
        agent_id: agent_filter,
        window_started_at: window_started_at.clone(),
        cursor: cursor.clone(),
        outcome_group: outcome_raw
            .as_deref()
            .and_then(outcome_group)
            .map(str::to_owned),
        search_pattern,
        search_agent_ids: search_agent_ids.clone(),
        search_application_ids: search_application_ids.clone(),
        search_connection_ids: search_connection_ids.clone(),
    };
    let scope = crate::services::authorization::require_read_scope(actor)?;
    let call_page = state
        .store
        .list_audit_feed_call_events(company_id, &scope, &filter, limit + 1)
        .await
        .map_err(GatewayHttpError::from)?;

    // Lifecycle candidates (merged only when no gateway and
    // no raw outcome filter, per TS).
    let mut lifecycle: Vec<LifecycleCandidate> = Vec::new();
    if gateway_filter.is_none() && outcome_raw.is_none() {
        let lifecycle_connection_ids: Option<Vec<Uuid>> = match app_filter {
            None => None,
            Some(app_id) => {
                let connections = state
                    .store
                    .list_tool_connections(company_id)
                    .await
                    .map_err(GatewayHttpError::from)?;
                Some(
                    connections
                        .iter()
                        .filter(|c| c.id == app_id || c.application_id == app_id)
                        .map(|c| c.id)
                        .collect(),
                )
            }
        };
        let activity_rows = state
            .store
            .list_audit_lifecycle_activity(
                company_id,
                &LIFECYCLE_ACTIONS.map(str::to_owned),
                lifecycle_connection_ids.as_deref(),
                window_started_at.as_deref(),
                cursor.as_ref(),
                limit + 1,
            )
            .await
            .map_err(GatewayHttpError::from)?;
        for row in activity_rows {
            let Some(type_name) = lifecycle_type(&row.action, row.details.as_ref()) else {
                continue;
            };
            lifecycle.push(LifecycleCandidate {
                id: row.id,
                created_at: row.created_at,
                type_name,
                actor_type: row.actor_type,
                actor_id: row.actor_id,
                agent_id: row.agent_id,
                connection_id: row
                    .entity_id
                    .as_deref()
                    .and_then(|raw| Uuid::parse_str(raw).ok()),
                details: row.details,
            });
        }
        if agent_filter.is_none() {
            let quarantine_rows = state
                .store
                .list_audit_lifecycle_quarantine(
                    company_id,
                    None,
                    window_started_at.as_deref(),
                    cursor.as_ref(),
                    limit + 1,
                )
                .await
                .map_err(GatewayHttpError::from)?;
            for row in quarantine_rows {
                let Some(connection_id) = row
                    .entity_id
                    .as_deref()
                    .and_then(|raw| Uuid::parse_str(raw).ok())
                else {
                    continue;
                };
                if let Some(ids) = &lifecycle_connection_ids
                    && !ids.contains(&connection_id)
                {
                    continue;
                }
                let count = row
                    .details
                    .as_ref()
                    .and_then(|d| d.get("quarantinedCount"))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let count_value = if count.fract() == 0.0 {
                    json!(count as i64)
                } else {
                    json!(count)
                };
                lifecycle.push(LifecycleCandidate {
                    id: row.id,
                    created_at: row.created_at,
                    type_name: "actions_quarantined",
                    actor_type: row.actor_type,
                    actor_id: row.actor_id,
                    agent_id: None,
                    connection_id: Some(connection_id),
                    details: Some(json!({ "count": count_value })),
                });
            }
        }
        // Post-filters approximating TS lifecycle conditions.
        if let Some(agent_id) = agent_filter {
            lifecycle.retain(|c| c.agent_id == Some(agent_id));
        }
        if let Some(term) = &search_raw {
            let needle = term.to_lowercase();
            lifecycle.retain(|c| {
                let action_text = format!("tool_connection.{}", c.type_name).to_lowercase();
                let details_text = c
                    .details
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_default()
                    .to_lowercase();
                action_text.contains(&needle)
                    || details_text.contains(&needle)
                    || c.agent_id.is_some_and(|id| search_agent_ids.contains(&id))
                    || c.connection_id
                        .is_some_and(|id| search_connection_ids.contains(&id))
            });
        }
    }

    enum Candidate {
        Call(Box<paperclip_db::AuditFeedCallRow>),
        Lifecycle(LifecycleCandidate),
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for row in call_page {
        candidates.push(Candidate::Call(Box::new(row)));
    }
    for item in lifecycle {
        candidates.push(Candidate::Lifecycle(item));
    }
    let candidate_key = |c: &Candidate| -> (String, String) {
        match c {
            Candidate::Call(row) => (row.event.created_at.clone(), row.event.id.to_string()),
            Candidate::Lifecycle(item) => (item.created_at.clone(), item.id.clone()),
        }
    };
    candidates.sort_by(|a, b| {
        let (at, ai) = candidate_key(a);
        let (bt, bi) = candidate_key(b);
        bt.cmp(&at).then(bi.cmp(&ai))
    });
    let has_more = candidates.len() as i64 > limit;
    candidates.truncate(limit as usize);
    let last_key = candidates.last().map(candidate_key);

    // Name resolution (agents / connections / applications).
    let mut agent_names: std::collections::HashMap<Uuid, String> = std::collections::HashMap::new();
    let mut connection_cache: std::collections::HashMap<Uuid, Option<(String, Uuid)>> =
        std::collections::HashMap::new();
    let mut application_cache: std::collections::HashMap<Uuid, Option<String>> =
        std::collections::HashMap::new();
    let mut events: Vec<Value> = Vec::new();
    for candidate in &candidates {
        match candidate {
            Candidate::Lifecycle(item) => {
                let connection_info = match item.connection_id {
                    Some(connection_id) => {
                        if let Some(cached) = connection_cache.get(&connection_id) {
                            cached.clone()
                        } else {
                            let fetched = state
                                .store
                                .get_tool_connection_in_company(company_id, connection_id)
                                .await
                                .map_err(GatewayHttpError::from)?;
                            let info = fetched.as_ref().map(|c| (c.name.clone(), c.application_id));
                            connection_cache.insert(connection_id, info.clone());
                            info
                        }
                    }
                    None => None,
                };
                let application_id = connection_info.as_ref().map(|(_, app)| *app);
                let application_name = match application_id {
                    Some(application_id) => {
                        if let Some(cached) = application_cache.get(&application_id) {
                            cached.clone()
                        } else {
                            let fetched = state
                                .store
                                .get_tool_application(company_id, application_id)
                                .await
                                .map_err(GatewayHttpError::from)?;
                            let name = fetched.map(|a| a.name);
                            application_cache.insert(application_id, name.clone());
                            name
                        }
                    }
                    None => None,
                };
                let agent_display = match item.agent_id {
                    Some(agent_id) => {
                        if let Some(name) = agent_names.get(&agent_id) {
                            Some(name.clone())
                        } else {
                            let fetched = state.store.get_agent(agent_id).await.ok();
                            let name = fetched
                                .as_ref()
                                .filter(|a| a.company_id == company_id)
                                .map(|a| a.name.clone());
                            if let Some(name) = &name {
                                agent_names.insert(agent_id, name.clone());
                            }
                            name
                        }
                    }
                    None => None,
                };
                let actor_display_name = lifecycle_actor_display_name(
                    item,
                    agent_display.as_deref(),
                    state,
                    company_id,
                    &mut agent_names,
                )
                .await?;
                let mut details = item.details.clone().unwrap_or_else(|| json!({}));
                if details.as_object().is_none() {
                    details = json!({});
                }
                if let Some(object) = details.as_object_mut() {
                    object.insert(
                        "lifecycleType".to_owned(),
                        Value::String(item.type_name.to_owned()),
                    );
                }
                events.push(json!({
                    "id": item.id,
                    "companyId": company_id.to_string(),
                    "action": format!("tool_connection.{}", item.type_name),
                    "actorType": item.actor_type,
                    "actorId": item.actor_id,
                    "entityType": "tool_connection",
                    "entityId": item.connection_id,
                    "details": details,
                    "createdAt": item.created_at,
                    "runId": Value::Null,
                    "agentId": item.agent_id,
                    "agentDisplayName": match item.agent_id {
                        Some(_) => Value::String(agent_display.clone().unwrap_or_else(|| "Unknown agent".to_owned())),
                        None => Value::Null,
                    },
                    "actorDisplayName": actor_display_name,
                    "applicationId": application_id,
                    "connectionId": item.connection_id,
                    "appDisplayName": match (&connection_info, &application_name) {
                        (Some((name, _)), _) => Value::String(humanize_connection_display_name(name)),
                        (None, Some(name)) => Value::String(humanize_connection_display_name(name)),
                        _ => Value::Null,
                    },
                    "applicationDisplayName": application_name.as_ref().map(|name| Value::String(humanize_connection_display_name(name))),
                    "connectionDisplayName": connection_info.as_ref().map(|(name, _)| Value::String(humanize_connection_display_name(name))),
                    "toolDisplayName": Value::Null,
                    "lifecycleType": item.type_name,
                    "normalizedOutcome": "unknown",
                    "invocation": Value::Null,
                }));
            }
            Candidate::Call(row) => {
                let event = &row.event;
                let agent_id = event.agent_id;
                let agent_display = match agent_id {
                    Some(id) => {
                        if let Some(name) = agent_names.get(&id) {
                            Some(name.clone())
                        } else {
                            let fetched = state.store.get_agent(id).await.ok();
                            let name = fetched
                                .as_ref()
                                .filter(|a| a.company_id == company_id)
                                .map(|a| a.name.clone());
                            if let Some(name) = &name {
                                agent_names.insert(id, name.clone());
                            }
                            name
                        }
                    }
                    None => None,
                };
                let connection_id = event.connection_id;
                let connection_info = match connection_id {
                    Some(id) => {
                        if let Some(cached) = connection_cache.get(&id) {
                            cached.clone()
                        } else {
                            let fetched = state
                                .store
                                .get_tool_connection_in_company(company_id, id)
                                .await
                                .map_err(GatewayHttpError::from)?;
                            let info = fetched.as_ref().map(|c| (c.name.clone(), c.application_id));
                            connection_cache.insert(id, info.clone());
                            info
                        }
                    }
                    None => None,
                };
                let application_id = event
                    .application_id
                    .or_else(|| connection_info.as_ref().map(|(_, app)| *app));
                let application_name = match application_id {
                    Some(id) => {
                        if let Some(cached) = application_cache.get(&id) {
                            cached.clone()
                        } else {
                            let fetched = state
                                .store
                                .get_tool_application(company_id, id)
                                .await
                                .map_err(GatewayHttpError::from)?;
                            let name = fetched.map(|a| a.name);
                            application_cache.insert(id, name.clone());
                            name
                        }
                    }
                    None => None,
                };
                let raw_tool_name = event.tool_name.clone();
                let mut details = event.metadata.clone().unwrap_or_else(|| json!({}));
                if details.as_object().is_none() {
                    details = json!({});
                }
                let explicit = json!({
                    "invocationId": event.invocation_id,
                    "actionRequestId": event.action_request_id,
                    "gatewayId": event.gateway_id,
                    "agentId": agent_id,
                    "issueId": event.issue_id,
                    "runId": event.run_id,
                    "applicationId": application_id,
                    "connectionId": connection_id,
                    "tool": raw_tool_name,
                    "toolName": raw_tool_name,
                    "decision": event.decision,
                    "matchedPolicyIds": event.matched_policy_ids,
                    "reasonCode": event.reason_code,
                    "argumentsSummary": event.arguments_summary.clone().or_else(|| event.request_summary.clone()),
                    "resultSummary": event.result_summary,
                    "latencyMs": event.latency_ms,
                    "errorCode": event.error_code,
                    "errorMessage": event.error_message,
                });
                if let (Some(base), Some(extra)) = (details.as_object_mut(), explicit.as_object()) {
                    for (key, value) in extra {
                        base.insert(key.clone(), value.clone());
                    }
                }
                let invocation_block = match (
                    event.invocation_id,
                    &row.inv_tool_name,
                    &row.inv_status,
                    &row.inv_approval_state,
                ) {
                    (Some(invocation_id), Some(tool_name), Some(status), Some(approval_state)) => {
                        json!({
                            "id": invocation_id.to_string(),
                            "toolName": tool_name,
                            "status": status,
                            "policyDecision": row.inv_policy_decision,
                            "approvalState": approval_state,
                            "argumentsSummary": row.inv_arguments_summary,
                            "resultSummary": row.inv_result_summary,
                            "resultSizeBytes": row.inv_result_size_bytes,
                            "errorCode": row.inv_error_code,
                            "errorMessage": row.inv_error_message,
                            "startedAt": row.inv_started_at,
                            "completedAt": row.inv_completed_at,
                        })
                    }
                    _ => Value::Null,
                };
                events.push(json!({
                    "id": event.id.to_string(),
                    "companyId": event.company_id.to_string(),
                    "action": format!("tool_gateway.{}", event.event_type),
                    "actorType": event.actor_type,
                    "actorId": event.actor_id,
                    "entityType": "tool_connection",
                    "entityId": connection_id,
                    "details": details,
                    "createdAt": event.created_at,
                    "runId": event.run_id,
                    "agentId": agent_id,
                    "agentDisplayName": match agent_id {
                        Some(_) => Value::String(agent_display.clone().unwrap_or_else(|| "Unknown agent".to_owned())),
                        None => Value::Null,
                    },
                    "actorDisplayName": match agent_id {
                        Some(_) => Value::String(agent_display.clone().unwrap_or_else(|| "Unknown agent".to_owned())),
                        None => Value::Null,
                    },
                    "applicationId": application_id,
                    "connectionId": connection_id,
                    "appDisplayName": match (&connection_info, &application_name) {
                        (Some((name, _)), _) => Value::String(humanize_connection_display_name(name)),
                        (None, Some(name)) => Value::String(humanize_connection_display_name(name)),
                        _ => Value::Null,
                    },
                    "applicationDisplayName": application_name.as_ref().map(|name| Value::String(humanize_connection_display_name(name))),
                    "connectionDisplayName": connection_info.as_ref().map(|(name, _)| Value::String(humanize_connection_display_name(name))),
                    "toolDisplayName": raw_tool_name.as_ref().map(|name| Value::String(humanize_connection_display_name(name))),
                    "lifecycleType": Value::Null,
                    "normalizedOutcome": normalized_audit_outcome(&event.event_type, &event.outcome, event.decision.as_deref()),
                    "invocation": invocation_block,
                }));
            }
        }
    }
    let next_cursor = if has_more {
        last_key.map(|(created_at, id)| encode_audit_cursor(&created_at, &id))
    } else {
        None
    };
    Ok(json!({
        "events": events,
        "nextCursor": next_cursor.map(Value::String).unwrap_or(Value::Null),
    }))
}

async fn lifecycle_actor_display_name(
    item: &LifecycleCandidate,
    agent_display: Option<&str>,
    state: &AppState,
    company_id: Uuid,
    agent_names: &mut std::collections::HashMap<Uuid, String>,
) -> GatewayResult<Option<String>> {
    if item.agent_id.is_some() {
        return Ok(agent_display.map(str::to_owned));
    }
    if item.actor_type == "agent"
        && let Some(raw) = item.actor_id.as_deref()
        && let Ok(agent_id) = Uuid::parse_str(raw)
    {
        if let Some(name) = agent_names.get(&agent_id) {
            return Ok(Some(name.clone()));
        }
        let fetched = state.store.get_agent(agent_id).await.ok();
        let name = fetched
            .as_ref()
            .filter(|a| a.company_id == company_id)
            .map(|a| a.name.clone());
        if let Some(name) = &name {
            agent_names.insert(agent_id, name.clone());
        }
        return Ok(name);
    }
    if item.actor_type == "user"
        && let Some(user_id) = item.actor_id.as_deref()
    {
        if user_id == "board" {
            return Ok(Some("The board".to_owned()));
        }
        return Ok(Some(user_fallback_name(user_id)));
    }
    Ok(None)
}

pub(crate) fn user_fallback_name(user_id: &str) -> String {
    if user_id == "local-board" {
        "Board".to_owned()
    } else {
        user_id.to_owned()
    }
}

fn like_escape_audit(term: &str) -> String {
    let mut out = String::with_capacity(term.len());
    for ch in term.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use paperclip_db::{NewToolProfile, NewToolProfileEntry, Store};
    use paperclip_domain::{AdapterType, AgentRole};
    use std::net::{IpAddr, SocketAddr};

    use axum::Router;
    use axum::body::Body;
    use axum::extract::ConnectInfo;
    use axum::http::{Method, Request};
    use tower::ServiceExt;

    const SEED_AT: &str = "2026-06-01T12:00:00.000Z";

    fn peer(octet: u8) -> SocketAddr {
        SocketAddr::new(IpAddr::from([127, 0, 0, octet]), 49152)
    }

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-gateway-execution-test-{}-{}",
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

    fn request(
        method: Method,
        uri: &str,
        body: Option<Value>,
        board: bool,
        session_token: Option<&str>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header("host", "localhost");
        if let Some(token) = session_token {
            builder = builder.header("x-paperclip-tool-gateway-token", token);
        }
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

    async fn seed_run(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        status: &str,
        snapshot: Value,
    ) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'company', ?, ?, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .bind(status)
        .bind(snapshot.to_string())
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    async fn create_session_ok(router: Router, cid: Uuid, agent: Uuid, run: Uuid) -> Value {
        let (status, created) = send(
            router,
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({
                    "companyId": cid.to_string(),
                    "agentId": agent.to_string(),
                    "runId": run.to_string(),
                })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created
    }

    #[tokio::test]
    async fn create_session_board_flow_and_ttl() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS1").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        assert_eq!(created["toolsUrl"], "/api/tool-gateway/tools");
        assert_eq!(created["callUrl"], "/api/tool-gateway/tools/call");
        let session_id = created["sessionId"]
            .as_str()
            .expect("session id")
            .to_owned();
        let token = created["token"].as_str().expect("token");
        assert!(token.starts_with(&format!("pcgt_{session_id}.")), "{token}");
        assert!(created["expiresAt"].as_str().expect("expires").len() > 10);

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({})),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "companyId, agentId, and runId are required");
        assert!(body.get("reasonCode").is_none(), "{body}");

        // TTL clamps to the 1s floor.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({
                    "companyId": cid.to_string(),
                    "agentId": agent.to_string(),
                    "runId": run.to_string(),
                    "ttlMs": 10,
                })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let expires = parse_rfc3339(body["expiresAt"].as_str().expect("expires")).expect("rfc3339");
        assert!(expires <= OffsetDateTime::now_utc() + time::Duration::seconds(5));
    }

    #[tokio::test]
    async fn create_session_run_fences() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS2").await;
        let other = seed_company(&state, "GWSESS2B").await;
        let agent = seed_agent(&state, cid).await;
        let other_agent = seed_agent(&state, other).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let queued = seed_run(&state, cid, agent, "queued", json!({})).await;

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({
                    "companyId": cid.to_string(),
                    "agentId": other_agent.to_string(),
                    "runId": run.to_string(),
                })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["reasonCode"], "agent_not_found");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({
                    "companyId": cid.to_string(),
                    "agentId": agent.to_string(),
                    "runId": queued.to_string(),
                })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["reasonCode"], "run_inactive");

        let mismatched_agent = seed_agent(&state, cid).await;
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                "/api/tool-gateway/sessions",
                Some(json!({
                    "companyId": cid.to_string(),
                    "agentId": mismatched_agent.to_string(),
                    "runId": run.to_string(),
                })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["reasonCode"], "run_agent_mismatch");
    }

    /// A session ends for the task once its run or its opener may no
    /// longer read it.
    #[tokio::test]
    async fn a_session_ends_with_access_to_its_task() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS4").await;
        let agent = seed_agent(&state, cid).await;
        let (issue, _) = seed_issue(&state, cid, agent, "GWSESS4").await;
        let snapshot = json!({ "issueId": issue.to_string() });
        let run = seed_run(&state, cid, agent, "running", snapshot).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        const PRIVATE: &str = "UPDATE issues SET visibility = 'private', \
             privacy_root_issue_id = id WHERE id = ?";
        const TAKEN: &str = "UPDATE issues SET assignee_agent_id = NULL WHERE id = ?";
        const GIVEN: &str = "UPDATE issues SET assignee_agent_id = \
             (SELECT agent_id FROM tool_gateway_sessions WHERE issue_id = issues.id) WHERE id = ?";
        const OPENED: &str = "UPDATE tool_gateway_sessions \
             SET created_by_user_id = 'someone' WHERE issue_id = ?";
        for (change, expected) in [
            (PRIVATE, StatusCode::OK),
            (TAKEN, StatusCode::UNAUTHORIZED),
            (GIVEN, StatusCode::OK),
            (OPENED, StatusCode::UNAUTHORIZED),
        ] {
            sqlx::query(change)
                .bind(issue.to_string())
                .execute(state.store.pool())
                .await
                .expect(change);
            let uri = "/api/tool-gateway/tools";
            let asked = request(Method::GET, uri, None, false, Some(&token));
            let (status, body) = send(router.clone(), asked).await;
            assert_eq!(status, expected, "{change} {body}");
            if expected == StatusCode::UNAUTHORIZED {
                assert_eq!(body["reasonCode"], "session_access_lost", "{body}");
            }
        }
    }

    #[tokio::test]
    async fn revoke_and_session_auth_errors() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS3").await;
        let other = seed_company(&state, "GWSESS3B").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let session_id = created["sessionId"].as_str().expect("id").to_owned();
        let token = created["token"].as_str().expect("token").to_owned();
        let uri = format!("/api/tool-gateway/sessions/{session_id}/revoke");

        let (status, body) = send(
            router.clone(),
            request(Method::POST, &uri, Some(json!({})), true, None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "companyId is required");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({ "companyId": other.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["reasonCode"], "session_not_found");

        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/tool-gateway/tools", None, false, None),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(body["error"], "Tool gateway session token is required");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &uri,
                Some(json!({ "companyId": cid.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["sessionId"], session_id);
        assert!(body["revokedAt"].is_string());

        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                "/api/tool-gateway/tools",
                None,
                false,
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["error"], "Tool gateway session is expired or invalid");
        assert_eq!(body["reasonCode"], "session_revoked");

        let (status, body) = send(
            router,
            request(
                Method::GET,
                "/api/tool-gateway/tools",
                None,
                false,
                Some("pcgt_garbage-token"),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
        assert_eq!(body["reasonCode"], "session_invalid");
    }

    #[tokio::test]
    async fn list_tools_empty_without_catalog() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS4").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        let (status, body) = send(
            router,
            request(
                Method::GET,
                "/api/tool-gateway/tools",
                None,
                false,
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, json!([]));
    }

    #[tokio::test]
    async fn list_tools_with_catalog_allow_and_deny() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWSESS5").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;

        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some("mailapp".to_owned()),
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
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, enabled, created_at, updated_at) VALUES (?, ?, ?, 'Mail Conn', ?, 'mcp_remote', 'active', 1, ?, ?)",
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
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, name, tool_name, description, input_schema, risk_level, version_hash, first_seen_at, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, 'send_email', 'send_email', 'Send mail', '{\"type\":\"object\",\"properties\":{}}', 'write', 'vh', ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(conn_id.to_string())
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        let expected_name = format!(
            "mcp.mailapp-{}:send-email",
            conn_id.simple().to_string()[..8].to_owned()
        );

        let profile_id = state
            .store
            .create_tool_profile(
                cid,
                &NewToolProfile {
                    profile_key: "sess-allow".to_owned(),
                    name: "sess-allow".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![NewToolProfileEntry {
                        selector_type: "tool_name".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: None,
                        tool_name: Some(expected_name.clone()),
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

        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                "/api/tool-gateway/tools",
                None,
                false,
                Some(&token),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let tools = body.as_array().expect("bare array");
        assert_eq!(tools.len(), 1, "{body}");
        assert_eq!(tools[0]["name"], expected_name);
        assert_eq!(tools[0]["pluginId"], "mcp:mailapp");
        assert_eq!(tools[0]["displayName"], "send_email");
        assert_eq!(tools[0]["providerType"], "mcp_remote_http");
    }

    // -- step 4/5 helpers ------------------------------------

    async fn seed_catalog_tool(
        state: &AppState,
        cid: Uuid,
        app_key: &str,
        tool_slug: &str,
        risk: &str,
    ) -> (String, Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(app_key.to_owned()),
                    name: format!("Mail App {}", &Uuid::new_v4().simple().to_string()[..8]),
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
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, enabled, created_at, updated_at) VALUES (?, ?, ?, 'Mail Conn', ?, 'mcp_remote', 'active', 1, ?, ?)",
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
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, name, tool_name, description, input_schema, risk_level, version_hash, first_seen_at, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'Desc', '{\"type\":\"object\",\"properties\":{}}', ?, 'vh1', ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(conn_id.to_string())
        .bind(tool_slug.replace('-', "_"))
        .bind(tool_slug.replace('-', "_"))
        .bind(risk)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        let expected_name = format!(
            "mcp.{app_key}-{}:{}",
            conn_id.simple().to_string()[..8].to_owned(),
            tool_slug
        );
        (expected_name, conn_id)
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
                &NewToolProfile {
                    profile_key: key.to_owned(),
                    name: key.to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![NewToolProfileEntry {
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

    async fn seed_issue(state: &AppState, cid: Uuid, agent: Uuid, prefix: &str) -> (Uuid, String) {
        let issue = state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: format!("Task {prefix}"),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: Some(agent),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        let identifier = issue.identifier.clone().unwrap_or_default();
        (issue.id, identifier)
    }

    async fn call_tool(
        router: Router,
        token: &str,
        tool: &str,
        parameters: Value,
    ) -> (StatusCode, Value) {
        send(
            router,
            request(
                Method::POST,
                "/api/tool-gateway/tools/call",
                Some(json!({ "tool": tool, "parameters": parameters })),
                false,
                Some(token),
            ),
        )
        .await
    }

    async fn invocation_status(state: &AppState, cid: Uuid, tool: &str) -> Option<Value> {
        let rows: Vec<(String, Option<String>)> = sqlx::query_as(
            "SELECT status, error_code FROM tool_invocations WHERE company_id = ? AND tool_name = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(cid.to_string())
        .bind(tool)
        .fetch_all(state.store.pool())
        .await
        .expect("invocations");
        rows.first()
            .map(|(status, error)| json!({ "status": status, "errorCode": error }))
    }

    #[tokio::test]
    async fn a_call_without_an_address_fails_and_a_blocked_one_is_refused() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWCALL1").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let (send_name, _) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        let (delete_name, _) =
            seed_catalog_tool(&state, cid, "mailapp2", "delete-file", "write").await;
        seed_include_profile(&state, cid, agent, "call-allow", &send_name).await;
        seed_policy(&state, cid, "BlockDelete", "block", &delete_name).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) =
            call_tool(router.clone(), &token, &send_name, json!({ "to": "a@b.c" })).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["reasonCode"], "mcp_remote_endpoint_refused");
        let why = "This connection has no address of a server.";
        assert_eq!(body["error"], why);
        let recorded = invocation_status(&state, cid, &send_name)
            .await
            .expect("recorded");
        assert_eq!(recorded["status"], "failed");
        assert_eq!(recorded["errorCode"], "mcp_remote_endpoint_refused");

        let (status, body) = call_tool(
            router.clone(),
            &token,
            &delete_name,
            json!({ "path": "/tmp/x" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let recorded = invocation_status(&state, cid, &delete_name)
            .await
            .expect("recorded");
        assert_eq!(recorded["status"], "denied");
    }

    /// The connection leads to this server, and signs in with this key.
    async fn lead_to(state: &AppState, cid: Uuid, connection: Uuid, address: &str) {
        let provider = crate::services::secrets::global_provider(&state.config).expect("provider");
        let sealed = provider
            .encrypt(&cid.to_string(), "plain-key-4711")
            .expect("sealed");
        let name = format!("key-{connection}");
        let secret = state
            .store
            .create_secret(cid, &name, "company", &sealed, None)
            .await
            .expect("secret");
        let refs = json!([{ "name": "api_key", "placement": "header", "key": "Authorization", "prefix": "Bearer " }]);
        let saved = json!([{ "secretId": secret, "configPath": "credentials.api_key" }]);
        sqlx::query(
            "UPDATE tool_connections SET config = ?, credential_refs = ?, credential_secret_refs = ? WHERE id = ?",
        )
        .bind(json!({ "url": address }).to_string())
        .bind(refs.to_string())
        .bind(saved.to_string())
        .bind(connection.to_string())
        .execute(state.store.pool())
        .await
        .expect("connection");
    }

    #[tokio::test]
    async fn a_tool_of_a_server_is_used_once() {
        let server = tool_servers::fake::Server::start().await;
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWREAL1").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let (tool, connection) =
            seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        lead_to(&state, cid, connection, &server.address).await;
        seed_include_profile(&state, cid, agent, "real", &tool).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        let call = async |what: &str| {
            call_tool(router.clone(), &token, &tool, json!({ "do": what })).await
        };

        let (status, body) = call("send").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "completed");
        // The server says our key. Nobody else hears it.
        assert_eq!(body["result"]["content"], "sent as Bearer [REDACTED]");
        assert_eq!(body["result"]["data"]["isError"], false);
        let by = "Bearer plain-key-4711".to_owned();
        assert_eq!(server.calls(), [(by, json!({ "do": "send" }))]);
        let recorded = invocation_status(&state, cid, &tool).await;
        assert_eq!(recorded.expect("recorded")["status"], "succeeded");
        let reads: Vec<(String, String)> = sqlx::query_as(
            "SELECT outcome, config_path FROM secret_access_events WHERE consumer_id = ?",
        )
        .bind(connection.to_string())
        .fetch_all(state.store.pool())
        .await
        .expect("reads");
        assert_eq!(reads, [("success".into(), "credentials.api_key".into())]);

        // The same again in the same run is not sent again.
        let (status, body) = call("send").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "replayed");
        assert_eq!(server.calls().len(), 1);
        let (status, body) = call("stream").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["result"]["content"], "streamed");
        assert_eq!(server.calls().len(), 2);
    }

    #[tokio::test]
    async fn only_what_surely_failed_is_tried_again() {
        let server = tool_servers::fake::Server::start().await;
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWREAL2").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let (tool, connection) =
            seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        lead_to(&state, cid, connection, &server.address).await;
        seed_include_profile(&state, cid, agent, "real", &tool).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        for (what, code, calls) in [
            ("fail", "tool_error", 2),
            ("refuse", "remote_mcp_error", 2),
            ("crash", "remote_mcp_error", 1),
            ("forget", "mcp_remote_status", 2),
            ("break", "mcp_remote_status", 1),
            ("order", "prompt_injection_blocked", 1),
        ] {
            let before = server.calls().len();
            for _ in 0..2 {
                let input = json!({ "do": what });
                let (status, body) = call_tool(router.clone(), &token, &tool, input).await;
                assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
                assert_eq!(body["reasonCode"], code, "{body}");
                assert!(!body.to_string().contains("wire money"), "{body}");
            }
            assert_eq!(server.calls().len() - before, calls, "{what}");
        }

        // The same twice at once goes out once.
        let before = server.calls().len();
        let input = json!({ "to": "both" });
        let (one, two) = tokio::join!(
            call_tool(router.clone(), &token, &tool, input.clone()),
            call_tool(router.clone(), &token, &tool, input),
        );
        assert!(
            one.0 == StatusCode::OK || two.0 == StatusCode::OK,
            "{one:?} {two:?}"
        );
        assert_eq!(server.calls().len() - before, 1);

        // Where nobody answers, nothing is done, and it may be tried again.
        let nobody = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("port");
        let address = format!("http://{}/mcp", nobody.local_addr().expect("address"));
        drop(nobody);
        lead_to_same_key(&state, connection, &address).await;
        let input = json!({ "to": "nobody" });
        let (_, body) = call_tool(router.clone(), &token, &tool, input.clone()).await;
        let why = body["error"].as_str().expect("why");
        assert!(why.contains("Nothing was done"), "{body}");
        lead_to_same_key(&state, connection, &server.address).await;
        let (status, body) = call_tool(router.clone(), &token, &tool, input).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn what_was_approved_is_done_as_it_was_shown() {
        let server = tool_servers::fake::Server::start().await;
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWREAL3").await;
        let agent = seed_agent(&state, cid).await;
        let (issue, _) = seed_issue(&state, cid, agent, "GWREAL3").await;
        let bound = json!({ "issueId": issue.to_string() });
        let run = seed_run(&state, cid, agent, "running", bound).await;
        let (tool, connection) =
            seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        lead_to(&state, cid, connection, &server.address).await;
        seed_include_profile(&state, cid, agent, "real", &tool).await;
        seed_policy(&state, cid, "AskFirst", "require_approval", &tool).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();
        let mut asked = Vec::new();
        for to in ["a", "b", "c"] {
            let input = json!({ "to": to });
            let (status, body) = call_tool(router.clone(), &token, &tool, input).await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            asked.push(body["actionRequestId"].as_str().expect("id").to_owned());
        }
        assert!(server.calls().is_empty());
        let approve = async |id: &str| {
            let uri = format!("/api/tool-gateway/action-requests/{id}/approve");
            let body = json!({ "companyId": cid.to_string() });
            let request = request(Method::POST, &uri, Some(body), true, None);
            let (status, body) = send(router.clone(), request).await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body
        };
        assert_eq!(approve(&asked[0]).await["status"], "executed");
        assert_eq!(server.calls().len(), 1);
        assert_eq!(approve(&asked[0]).await["status"], "executed");
        assert_eq!(server.calls().len(), 1);

        // What may be done is not done again, and what surely failed is asked for.
        for (what, then) in [
            ("break", StatusCode::BAD_GATEWAY),
            ("fail", StatusCode::CONFLICT),
        ] {
            let before = server.calls().len();
            let input = json!({ "do": what });
            let (_, body) = call_tool(router.clone(), &token, &tool, input.clone()).await;
            let id = body["actionRequestId"].as_str().expect("id").to_owned();
            assert_eq!(approve(&id).await["status"], "failed", "{what}");
            let (status, body) = call_tool(router.clone(), &token, &tool, input).await;
            assert_eq!(status, then, "{body}");
            assert_eq!(server.calls().len() - before, 1, "{what}");
        }
        let so_far = server.calls().len();

        // Blocked since then.
        sqlx::query("DELETE FROM tool_policies WHERE name = 'AskFirst'")
            .execute(state.store.pool())
            .await
            .expect("no questions");
        seed_policy(&state, cid, "NoMore", "block", &tool).await;
        assert_eq!(approve(&asked[1]).await["status"], "failed");
        sqlx::query("DELETE FROM tool_policies WHERE name = 'NoMore'")
            .execute(state.store.pool())
            .await
            .expect("allowed again");
        // Somewhere else than what was shown.
        let elsewhere = tool_servers::fake::Server::start().await;
        lead_to_same_key(&state, connection, &elsewhere.address).await;
        let body = approve(&asked[2]).await;
        assert_eq!(body["status"], "failed", "{body}");
        let why = body["error"].as_str().expect("why");
        assert!(why.contains("changed since this was asked for"), "{body}");
        assert!(elsewhere.calls().is_empty());
        assert_eq!(server.calls().len(), so_far);
    }

    async fn lead_to_same_key(state: &AppState, connection: Uuid, address: &str) {
        sqlx::query("UPDATE tool_connections SET config = ? WHERE id = ?")
            .bind(json!({ "url": address }).to_string())
            .bind(connection.to_string())
            .execute(state.store.pool())
            .await
            .expect("moved");
    }

    #[tokio::test]
    async fn approval_flow_card_decline_approve_and_list() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAPP1").await;
        let agent = seed_agent(&state, cid).await;
        let (issue_id, identifier) = seed_issue(&state, cid, agent, "GWAPP1").await;
        let run = seed_run(
            &state,
            cid,
            agent,
            "running",
            json!({ "issueId": issue_id.to_string() }),
        )
        .await;
        let (send_name, _) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        seed_include_profile(&state, cid, agent, "app-allow", &send_name).await;
        seed_policy(&state, cid, "AskFirst", "require_approval", &send_name).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) = call_tool(
            router.clone(),
            &token,
            &send_name,
            json!({ "to": "a@b.c", "subject": "Hi" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reasonCode"], "approval_required");
        let ar1 = body["actionRequestId"].as_str().expect("ar1").to_owned();
        let interaction1 = body["interactionId"]
            .as_str()
            .expect("interaction")
            .to_owned();
        let instructions = body["instructions"].as_str().expect("instructions");
        assert!(instructions.contains(&identifier), "{instructions}");
        assert_eq!(body["issueId"], issue_id.to_string());

        // Card + signature + delivery persisted.
        let payload_raw: String =
            sqlx::query_scalar("SELECT payload FROM issue_thread_interactions WHERE id = ?")
                .bind(&interaction1)
                .fetch_one(state.store.pool())
                .await
                .expect("interaction");
        let payload: Value = serde_json::from_str(&payload_raw).expect("payload");
        assert_eq!(payload["toolAction"]["actionRequestId"], ar1);
        assert_eq!(payload["toolAction"]["toolName"], send_name);
        let ar_row = state
            .store
            .get_action_request_in_company(cid, Uuid::parse_str(&ar1).expect("uuid"))
            .await
            .expect("ar")
            .expect("ar row");
        assert!(ar_row.signed_arguments.is_some(), "signed");
        let deliveries: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_action_deliveries WHERE action_request_id = ?",
        )
        .bind(&ar1)
        .fetch_one(state.store.pool())
        .await
        .expect("deliveries");
        assert_eq!(deliveries, 1);

        // Second call (different args) -> second request to decline.
        let (status, body) =
            call_tool(router.clone(), &token, &send_name, json!({ "to": "x@y.z" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let ar2 = body["actionRequestId"].as_str().expect("ar2").to_owned();
        assert_ne!(ar1, ar2);

        // List pending (board).
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/action-requests?status=pending"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let items = body["actionRequests"].as_array().expect("items");
        assert_eq!(items.len(), 2, "{body}");
        assert_eq!(items[0]["toolName"], send_name);
        assert_eq!(items[0]["request"]["status"], "pending");

        // Decline ar2.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar2}/decline"),
                Some(json!({ "companyId": cid.to_string(), "reason": "nope" })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "rejected");
        assert!(
            body.get("resultSummary").is_none(),
            "decline unenriched: {body}"
        );

        // Approve ar1 -> it is tried, and fails without an address.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar1}/approve"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");
        assert_eq!(body["error"], "This connection has no address of a server.");
        assert_eq!(body["resultSummary"], Value::Null);

        // Idempotent re-approve returns the settled resolution.
        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar1}/approve"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");
    }

    /// Two agents that pick the same key on two tasks do not meet.
    #[tokio::test]
    async fn an_explicit_key_belongs_to_its_caller_and_task() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWKEY1").await;
        let mut sessions = Vec::new();
        let first = seed_agent(&state, cid).await;
        let (send_name, _) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        seed_policy(&state, cid, "AskFirst", "require_approval", &send_name).await;
        for (agent, name) in [(first, "first"), (seed_agent(&state, cid).await, "second")] {
            let (issue, _) = seed_issue(&state, cid, agent, name).await;
            seed_include_profile(&state, cid, agent, name, &send_name).await;
            let bound = json!({ "issueId": issue.to_string() });
            let run = seed_run(&state, cid, agent, "running", bound).await;
            let created = create_session_ok(router.clone(), cid, agent, run).await;
            sessions.push(created["token"].as_str().expect("token").to_owned());
        }
        let call = async |token: &str, to: &str| {
            let body = json!({
                "tool": send_name,
                "parameters": { "to": to },
                "idempotencyKey": "send-the-report",
            });
            let uri = "/api/tool-gateway/tools/call";
            let (status, body) = send(
                router.clone(),
                request(Method::POST, uri, Some(body), false, Some(token)),
            )
            .await;
            assert_eq!(status, StatusCode::CONFLICT, "{body}");
            assert_eq!(body["reasonCode"], "approval_required", "{body}");
            Uuid::parse_str(body["actionRequestId"].as_str().expect("request")).expect("uuid")
        };
        let signed = async |id: Uuid| {
            let row = state.store.get_action_request_in_company(cid, id).await;
            let row = row.expect("read").expect("request");
            (row.signed_arguments, row.interaction_id, row.issue_id)
        };
        let held = call(&sessions[0], "a@b.c").await;
        let before = signed(held).await;
        assert!(before.0.is_some());
        let other = call(&sessions[1], "x@y.z").await;
        assert_ne!(held, other);
        assert_eq!(signed(held).await, before);
        // The same caller still replays its own.
        assert_eq!(call(&sessions[0], "a@b.c").await, held);
    }

    #[tokio::test]
    async fn approval_path_missing_without_issue() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAPP2").await;
        let agent = seed_agent(&state, cid).await;
        let run = seed_run(&state, cid, agent, "running", json!({})).await;
        let (send_name, _) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        seed_include_profile(&state, cid, agent, "app2-allow", &send_name).await;
        seed_policy(&state, cid, "AskFirst2", "require_approval", &send_name).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) =
            call_tool(router.clone(), &token, &send_name, json!({ "to": "a@b.c" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reasonCode"], "approval_path_missing");
        assert!(
            body["instructions"]
                .as_str()
                .expect("instructions")
                .contains("not attached")
        );
        let recorded = invocation_status(&state, cid, &send_name)
            .await
            .expect("recorded");
        assert_eq!(recorded["status"], "denied");
        assert_eq!(recorded["errorCode"], "approval_path_missing");
    }

    #[tokio::test]
    async fn destructive_formal_approval_gate() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAPP3").await;
        let agent = seed_agent(&state, cid).await;
        let (issue_id, _) = seed_issue(&state, cid, agent, "GWAPP3").await;
        let run = seed_run(
            &state,
            cid,
            agent,
            "running",
            json!({ "issueId": issue_id.to_string() }),
        )
        .await;
        let (wipe_name, _) =
            seed_catalog_tool(&state, cid, "mailapp", "wipe-data", "destructive").await;
        seed_include_profile(&state, cid, agent, "app3-allow", &wipe_name).await;
        seed_policy(&state, cid, "AskFirst3", "require_approval", &wipe_name).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) = call_tool(
            router.clone(),
            &token,
            &wipe_name,
            json!({ "scope": "all" }),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reasonCode"], "approval_required");
        let ar_id = body["actionRequestId"].as_str().expect("ar").to_owned();
        let ar_row = state
            .store
            .get_action_request_in_company(cid, Uuid::parse_str(&ar_id).expect("uuid"))
            .await
            .expect("ar")
            .expect("ar row");
        let approval_id = ar_row.approval_id.expect("formal approval");
        let formal = state.store.get_approval(approval_id).await.expect("formal");
        assert_eq!(formal.status.as_str(), "pending");
        assert_eq!(formal.payload["source"], "tool_gateway");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar_id}/approve"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["reasonCode"], "formal_approval_required");
        assert_eq!(body["approvalId"], approval_id.to_string());

        state
            .store
            .decide_approval(
                approval_id,
                paperclip_domain::ApprovalStatus::Approved,
                "local-board",
                None,
            )
            .await
            .expect("decide formal");

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar_id}/approve"),
                Some(json!({ "companyId": cid.to_string() })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");
    }

    #[tokio::test]
    async fn remember_action_creates_trust_rule() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAPP4").await;
        let agent = seed_agent(&state, cid).await;
        let (issue_id, _) = seed_issue(&state, cid, agent, "GWAPP4").await;
        let run = seed_run(
            &state,
            cid,
            agent,
            "running",
            json!({ "issueId": issue_id.to_string() }),
        )
        .await;
        let (send_name, _) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        seed_include_profile(&state, cid, agent, "app4-allow", &send_name).await;
        seed_policy(&state, cid, "AskFirst4", "require_approval", &send_name).await;
        let created = create_session_ok(router.clone(), cid, agent, run).await;
        let token = created["token"].as_str().expect("token").to_owned();

        let (status, body) =
            call_tool(router.clone(), &token, &send_name, json!({ "to": "a@b.c" })).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let ar_id = body["actionRequestId"].as_str().expect("ar").to_owned();

        let (status, body) = send(
            router.clone(),
            request(
                Method::POST,
                &format!("/api/tool-gateway/action-requests/{ar_id}/approve"),
                Some(json!({ "companyId": cid.to_string(), "rememberAction": true })),
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "failed");

        let trust_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_policies WHERE company_id = ? AND policy_type = 'trust_rule'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("trust policies");
        assert_eq!(trust_count, 1);
        let audit_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_access_audit_events WHERE company_id = ? AND action = 'tool_access.trust_rule_created'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("trust audit");
        assert_eq!(audit_count, 1);
    }

    // -- step 6 helpers --------------------------------------

    #[allow(clippy::too_many_arguments)]
    async fn seed_feed_event(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        conn: Uuid,
        invocation_id: Option<Uuid>,
        event_type: &str,
        outcome: &str,
        decision: Option<&str>,
        tool: &str,
    ) -> Uuid {
        state
            .store
            .insert_call_event(&paperclip_db::NewToolCallEvent {
                company_id: cid,
                event_type: event_type.to_owned(),
                actor_type: "agent".to_owned(),
                actor_id: Some(agent.to_string()),
                agent_id: Some(agent),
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
                application_id: None,
                connection_id: Some(conn),
                catalog_entry_id: None,
                invocation_id,
                action_request_id: None,
                runtime_slot_id: None,
                tool_name: Some(tool.to_owned()),
                decision: decision.map(str::to_owned),
                matched_policy_ids: json!([]),
                reason_code: None,
                policy_explanation: None,
                credential_scope_summary: None,
                header_policy_summary: None,
                outcome: outcome.to_owned(),
                latency_ms: None,
                arguments_summary: None,
                request_hash: None,
                request_summary: None,
                result_hash: None,
                result_summary: None,
                result_size_bytes: None,
                redaction_plan: None,
                rate_limit_state: None,
                metadata: None,
                error_code: None,
                error_message: None,
            })
            .await
            .expect("feed event")
            .id
    }

    async fn seed_invocation_row(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        conn: Uuid,
        tool: &str,
    ) -> Uuid {
        state
            .store
            .insert_invocation(&NewToolInvocation {
                company_id: cid,
                idempotency_key: None,
                actor_type: "agent".to_owned(),
                actor_id: Some(agent.to_string()),
                agent_id: Some(agent),
                issue_id: None,
                run_id: None,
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
                connection_id: Some(conn),
                catalog_entry_id: None,
                catalog_version_hash: None,
                catalog_schema_hash: None,
                provider_type: Some("mcp_remote_http".to_owned()),
                application_key: None,
                upstream_tool_name: Some(tool.to_owned()),
                risk_level: Some("write".to_owned()),
                tool_name: tool.to_owned(),
                arguments_hash: None,
                arguments_summary: None,
                policy_decision: Some("deny".to_owned()),
                matched_policy_ids: json!([]),
                policy_explanation: None,
                credential_scope_summary: None,
                header_policy_summary: None,
                approval_state: "not_required".to_owned(),
                status: "denied".to_owned(),
                error_code: None,
                error_message: None,
                started_at: None,
                completed_at: None,
            })
            .await
            .expect("invocation")
            .id
    }

    fn feed_ids(body: &Value) -> Vec<String> {
        body["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| e["id"].as_str().expect("id").to_owned())
            .collect()
    }

    #[tokio::test]
    async fn audit_feed_call_events_filters_and_cursor() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAUD1").await;
        let agent = seed_agent(&state, cid).await;
        let (_name, conn) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        let inv = seed_invocation_row(&state, cid, agent, conn, "send_email").await;
        let denied = seed_feed_event(
            &state,
            cid,
            agent,
            conn,
            Some(inv),
            "call_denied",
            "denied",
            Some("deny"),
            "send_email",
        )
        .await;
        let failed = seed_feed_event(
            &state,
            cid,
            agent,
            conn,
            Some(inv),
            "call_failed",
            "failure",
            Some("allow"),
            "send_email",
        )
        .await;
        let asked = seed_feed_event(
            &state,
            cid,
            agent,
            conn,
            Some(inv),
            "approval_requested",
            "pending",
            Some("require_approval"),
            "send_email",
        )
        .await;
        // Non-feed event type never appears.
        seed_feed_event(
            &state,
            cid,
            agent,
            conn,
            Some(inv),
            "policy_decision",
            "denied",
            Some("deny"),
            "send_email",
        )
        .await;

        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let ids = feed_ids(&body);
        assert_eq!(ids.len(), 3, "{body}");
        assert!(ids.contains(&denied.to_string()));
        assert!(ids.contains(&failed.to_string()));
        assert!(ids.contains(&asked.to_string()));
        let by_id: std::collections::HashMap<String, Value> = body["events"]
            .as_array()
            .expect("events")
            .iter()
            .map(|e| (e["id"].as_str().expect("id").to_owned(), e.clone()))
            .collect();
        assert_eq!(
            by_id[&denied.to_string()]["action"],
            "tool_gateway.call_denied"
        );
        assert_eq!(by_id[&denied.to_string()]["normalizedOutcome"], "blocked");
        assert_eq!(by_id[&failed.to_string()]["normalizedOutcome"], "failed");
        assert_eq!(
            by_id[&asked.to_string()]["normalizedOutcome"],
            "asked_first"
        );
        assert_eq!(by_id[&denied.to_string()]["entityType"], "tool_connection");
        assert_eq!(by_id[&denied.to_string()]["entityId"], conn.to_string());
        assert_eq!(by_id[&denied.to_string()]["invocation"]["status"], "denied");

        // Pagination: limit=2 then cursor page.
        let (status, page1) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&limit=2"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page1}");
        assert_eq!(feed_ids(&page1).len(), 2);
        let cursor = page1["nextCursor"].as_str().expect("cursor").to_owned();
        let (status, page2) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&limit=2&cursor={cursor}"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{page2}");
        assert_eq!(feed_ids(&page2).len(), 1, "{page2}");
        assert_eq!(page2["nextCursor"], Value::Null);
        let mut all = feed_ids(&page1);
        all.extend(feed_ids(&page2));
        all.sort();
        let mut expected = vec![denied.to_string(), failed.to_string(), asked.to_string()];
        expected.sort();
        assert_eq!(all, expected);

        // Outcome filter.
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&outcome=blocked"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(feed_ids(&body), vec![denied.to_string()]);

        // Search by tool name.
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&search=send"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(feed_ids(&body).len(), 3, "{body}");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&search=nomatchxyz"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(feed_ids(&body).len(), 0, "{body}");

        // Validation errors.
        let (status, body) = send(
            router.clone(),
            request(Method::GET, "/api/tool-gateway/audit", None, true, None),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "companyId is required");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&window=9x"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "window must be one of 1h, 24h, 7d, 30d, all");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&cursor=%%%"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Invalid audit cursor");
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&gateway=nope"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "gateway must be a gateway UUID");
    }

    #[tokio::test]
    async fn audit_feed_lifecycle_merge_and_suppression() {
        let (router, state) = local_router().await;
        let cid = seed_company(&state, "GWAUD2").await;
        let agent = seed_agent(&state, cid).await;
        let (_name, conn) = seed_catalog_tool(&state, cid, "mailapp", "send-email", "write").await;
        state
            .store
            .log_activity(
                cid,
                "agent",
                &agent.to_string(),
                "tool_app.connected",
                "tool_connection",
                &conn.to_string(),
                Some(agent),
                None,
                &json!({ "via": "test" }),
            )
            .await
            .expect("activity");
        state
            .store
            .insert_audit_event(
                cid,
                &paperclip_db::NewToolAccessAuditEvent {
                    gateway_id: None,
                    gateway_token_id: None,
                    gateway_public_id: None,
                    client_name: None,
                    correlation_id: None,
                    connection_id: Some(conn),
                    catalog_entry_id: None,
                    actor_type: "system".to_owned(),
                    actor_id: None,
                    action: "tool_connection.catalog_refresh".to_owned(),
                    outcome: "success".to_owned(),
                    reason_code: None,
                    details: json!({ "quarantinedCount": 3 }),
                },
            )
            .await
            .expect("quarantine audit");
        seed_feed_event(
            &state,
            cid,
            agent,
            conn,
            None,
            "call_completed",
            "success",
            Some("allow"),
            "send_email",
        )
        .await;

        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let events = body["events"].as_array().expect("events");
        assert_eq!(events.len(), 3, "{body}");
        let actions: Vec<&str> = events
            .iter()
            .map(|e| e["action"].as_str().expect("action"))
            .collect();
        assert!(
            actions.contains(&"tool_gateway.call_completed"),
            "{actions:?}"
        );
        assert!(
            actions.contains(&"tool_connection.app_connected"),
            "{actions:?}"
        );
        assert!(
            actions.contains(&"tool_connection.actions_quarantined"),
            "{actions:?}"
        );
        let lifecycle_row = events
            .iter()
            .find(|e| e["action"] == "tool_connection.app_connected")
            .expect("lifecycle row");
        assert_eq!(lifecycle_row["entityType"], "tool_connection");
        assert_eq!(lifecycle_row["entityId"], conn.to_string());
        assert_eq!(lifecycle_row["normalizedOutcome"], "unknown");
        assert_eq!(lifecycle_row["invocation"], Value::Null);
        assert_eq!(lifecycle_row["agentDisplayName"], "Agent A");
        let quarantine_row = events
            .iter()
            .find(|e| e["action"] == "tool_connection.actions_quarantined")
            .expect("quarantine row");
        assert_eq!(quarantine_row["details"]["count"], 3);
        assert_eq!(
            quarantine_row["details"]["lifecycleType"],
            "actions_quarantined"
        );

        // Outcome filter suppresses lifecycle entirely.
        let (status, body) = send(
            router.clone(),
            request(
                Method::GET,
                &format!("/api/tool-gateway/audit?companyId={cid}&outcome=allowed"),
                None,
                true,
                None,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let events = body["events"].as_array().expect("events");
        assert_eq!(events.len(), 1, "{body}");
        assert_eq!(events[0]["action"], "tool_gateway.call_completed");
    }
}
