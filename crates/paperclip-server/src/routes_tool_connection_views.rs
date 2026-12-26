//! Tool connection test calls, trust-rule promotion, and
//! audit views (W3-23; plan
//! `docs/plans/parity/w3-23-tool-connection-tests-activity.md`).
//!
//! Guard divergences (plan U1/U5): TS `managementGuard`
//! capability evaluation is not ported; the house company
//! fence and `permission_held` checks substitute, and agent
//! row filtering is simplified per plan U5.

use std::collections::HashMap;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use time::OffsetDateTime;

use crate::routes_tool_gateway_execution::{
    ExecOutcome, GatewayHttpError, GatewayResult, load_company_issue, masked, render_gateway_result,
};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/tool-connections/{connectionId}/test-agents",
            get(list_test_agents_handler),
        )
        .route(
            "/api/tool-connections/{connectionId}/test-agents/{agentId}/access",
            get(test_agent_access_handler),
        )
        .route(
            "/api/tool-connections/{connectionId}/test-calls",
            post(post_test_call_handler),
        )
        .route(
            "/api/tool-connections/{connectionId}/test-calls/{actionRequestId}",
            get(get_test_call_status_handler),
        )
        .route(
            "/api/companies/{companyId}/tools/action-requests/{actionRequestId}/trust-rule",
            post(create_trust_rule_route_handler),
        )
        .route(
            "/api/companies/{companyId}/tools/runs/{runId}/decisions",
            get(run_decisions_handler),
        )
        .route(
            "/api/tool-connections/{connectionId}/activity",
            get(connection_activity_handler),
        )
        .route(
            "/api/companies/{companyId}/tools/apps/attention",
            get(apps_attention_handler),
        )
}

// -- test-agents (step 1) ---------------------------------

fn plain_error(status: StatusCode, message: &str) -> GatewayHttpError {
    GatewayHttpError::new(status, message, "", json!({}))
}

pub(crate) fn assignable_agent_status(status: &str) -> bool {
    // TS ASSIGNABLE_AGENT_STATUSES minus NON_ASSIGNABLE
    // (packages/shared/src/agent-eligibility.ts:72-74).
    matches!(status, "active" | "paused" | "idle" | "running" | "error")
}

/// TS `agentOrgDepths` (tool-access.ts:144): depth 0 for
/// roots, missing parents, and cycle members.
fn agent_org_depths(agents: &[paperclip_domain::Agent]) -> HashMap<Uuid, i64> {
    let parent_by_id: HashMap<Uuid, Option<Uuid>> = agents
        .iter()
        .map(|agent| (agent.id, agent.reports_to))
        .collect();
    let mut memo: HashMap<Uuid, i64> = HashMap::new();
    fn depth_for(
        agent_id: Uuid,
        parent_by_id: &HashMap<Uuid, Option<Uuid>>,
        memo: &mut HashMap<Uuid, i64>,
        path: &mut std::collections::HashSet<Uuid>,
    ) -> i64 {
        if let Some(known) = memo.get(&agent_id) {
            return *known;
        }
        let parent = parent_by_id.get(&agent_id).copied().flatten();
        if parent.is_none()
            || parent.is_some_and(|p| !parent_by_id.contains_key(&p))
            || path.contains(&agent_id)
        {
            memo.insert(agent_id, 0);
            return 0;
        }
        path.insert(agent_id);
        let depth = depth_for(parent.expect("checked above"), parent_by_id, memo, path) + 1;
        path.remove(&agent_id);
        memo.insert(agent_id, depth);
        depth
    }
    for agent in agents {
        let mut path = std::collections::HashSet::new();
        depth_for(agent.id, &parent_by_id, &mut memo, &mut path);
    }
    memo
}

/// Connection fence for the test routes: anonymous 401,
/// missing/foreign connection masked 404 (identical body),
/// then tools permission for board actors (TS
/// `assertBoardAnyToolPermission`; agent actors pass on the
/// company fence — plan U1 divergence).
async fn test_route_connection(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
) -> GatewayResult<paperclip_db::ToolConnectionRow> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let Some(connection_id) = Uuid::parse_str(connection_raw).ok() else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool connection not found",
        ));
    };
    let connection = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(connection) = connection else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool connection not found",
        ));
    };
    if let Err(error) = actor.require_company(connection.company_id) {
        if error.status() == StatusCode::NOT_FOUND {
            return Err(plain_error(
                StatusCode::NOT_FOUND,
                "Tool connection not found",
            ));
        }
        return Err(GatewayHttpError::from(error));
    }
    if matches!(actor, Actor::Board { .. }) {
        let use_held =
            crate::routes_access::permission_held(state, actor, connection.company_id, "tools:use")
                .await
                .map_err(GatewayHttpError::from)?;
        let manage_held = !use_held
            && crate::routes_access::permission_held(
                state,
                actor,
                connection.company_id,
                "tools:manage_connections",
            )
            .await
            .map_err(GatewayHttpError::from)?;
        if !use_held && !manage_held {
            return Err(plain_error(
                StatusCode::FORBIDDEN,
                "Missing one of permissions: tools:use, tools:manage_connections",
            ));
        }
    }
    Ok(connection)
}

pub(crate) async fn assert_can_test_as_agent(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    agent_id: Uuid,
    known: Option<&paperclip_domain::Agent>,
) -> GatewayResult<()> {
    let agent = match known {
        Some(agent) => Some(agent.clone()),
        None => state
            .store
            .get_agent(agent_id)
            .await
            .ok()
            .filter(|agent| agent.company_id == company_id),
    };
    let Some(agent) = agent else {
        return Err(plain_error(
            StatusCode::FORBIDDEN,
            "This agent is not available for testing",
        ));
    };
    if !assignable_agent_status(agent.status.as_str()) {
        return Err(plain_error(
            StatusCode::FORBIDDEN,
            "This agent is not available for testing",
        ));
    }
    let allowed = crate::routes_access::can_assign_agent(state, actor, company_id, agent_id)
        .await
        .map_err(GatewayHttpError::from)?;
    if !allowed {
        // TS surfaces the decide explanation; house uses the
        // same not-available wording (recorded divergence).
        return Err(plain_error(
            StatusCode::FORBIDDEN,
            "This agent is not available for testing",
        ));
    }
    Ok(())
}

async fn list_test_agents_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
) -> Response {
    render_gateway_result(
        list_test_agents_inner(&state, &actor, &connection_id).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn list_test_agents_inner(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
) -> GatewayResult<Value> {
    let connection = test_route_connection(state, actor, connection_raw).await?;
    let agents = state
        .store
        .list_agents(connection.company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let depths = agent_org_depths(&agents);
    let mut candidates: Vec<Value> = Vec::new();
    for agent in &agents {
        if assert_can_test_as_agent(state, actor, connection.company_id, agent.id, Some(agent))
            .await
            .is_err()
        {
            continue;
        }
        candidates.push(json!({
            "id": agent.id.to_string(),
            "name": agent.name,
            "role": agent.role.as_str(),
            "title": agent.title,
            "status": agent.status.as_str(),
            "orgDepth": depths.get(&agent.id).copied().unwrap_or(0),
        }));
    }
    candidates.sort_by(|a, b| {
        let da = a["orgDepth"].as_i64().unwrap_or(0);
        let db = b["orgDepth"].as_i64().unwrap_or(0);
        let na = a["name"].as_str().unwrap_or("");
        let nb = b["name"].as_str().unwrap_or("");
        da.cmp(&db).then_with(|| na.cmp(nb))
    });
    Ok(json!({ "agents": candidates }))
}

async fn test_agent_access_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, agent_id)): Path<(String, String)>,
) -> Response {
    render_gateway_result(
        test_agent_access_inner(&state, &actor, &connection_id, &agent_id).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn test_agent_access_inner(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
    agent_raw: &str,
) -> GatewayResult<Value> {
    let connection = test_route_connection(state, actor, connection_raw).await?;
    let Some(agent_id) = Uuid::parse_str(agent_raw).ok() else {
        return Err(plain_error(
            StatusCode::FORBIDDEN,
            "This agent is not available for testing",
        ));
    };
    assert_can_test_as_agent(state, actor, connection.company_id, agent_id, None).await?;
    let access = summarize_connection_access_for_agent(
        state,
        connection.company_id,
        connection.id,
        agent_id,
    )
    .await?;
    Ok(json!({ "access": access }))
}

/// TS `summarizeConnectionAccessForAgent` (tool-gateway.ts:12507):
/// per connected tool, decide with agent-as-actor and empty
/// arguments (no rate-limit consumption), bucketed
/// allowed/ask_first/off, plus the lastChanged hint.
pub(crate) async fn summarize_connection_access_for_agent(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    agent_id: Uuid,
) -> GatewayResult<Value> {
    let descriptors = crate::routes_tool_gateways::build_descriptors(state, company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let tools: Vec<&crate::routes_tool_gateways::GatewayDescriptor> = descriptors
        .iter()
        .filter(|d| d.connection_id == Some(connection_id))
        .collect();
    let mut decisions: Vec<Value> = Vec::new();
    let mut policy_ids: Vec<String> = Vec::new();
    let mut profile_ids: Vec<String> = Vec::new();
    for descriptor in &tools {
        let input = crate::routes_tool_profiles::DecideInput {
            company_id,
            actor_type: "agent".to_owned(),
            actor_id: agent_id.to_string(),
            agent_id: Some(agent_id.to_string()),
            run: None,
            application_id: descriptor.application_id.map(|v| v.to_string()),
            connection_id: descriptor.connection_id.map(|v| v.to_string()),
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
        let outcome = crate::routes_tool_profiles::decide_tool_access(&state.store, &input)
            .await
            .map_err(GatewayHttpError::from)?;
        let decision = &outcome.decision;
        let decision_kind = decision.get("decision").and_then(Value::as_str);
        let bucket = if decision_kind == Some("require_approval") {
            "ask_first"
        } else if decision_kind == Some("allow")
            || decision.get("allowed").and_then(Value::as_bool) == Some(true)
        {
            "allowed"
        } else {
            "off"
        };
        let matched: Vec<String> = string_array(decision.get("matchedPolicyIds"));
        let effective: Vec<String> = string_array(decision.get("effectiveProfileIds"));
        for id in &matched {
            if !policy_ids.contains(id) {
                policy_ids.push(id.clone());
            }
        }
        for id in &effective {
            if !profile_ids.contains(id) {
                profile_ids.push(id.clone());
            }
        }
        decisions.push(json!({
            "toolName": descriptor.upstream_tool_name,
            "gatewayToolName": descriptor.name,
            "displayName": descriptor.display_name,
            "risk": descriptor.risk,
            "decision": bucket,
            "reasonCode": decision.get("reasonCode").cloned().unwrap_or(Value::Null),
            "matchedPolicyIds": decision.get("matchedPolicyIds").cloned().unwrap_or_else(|| json!([])),
        }));
    }
    let last_change = summarize_access_last_change(
        state,
        company_id,
        connection_id,
        agent_id,
        &policy_ids,
        &profile_ids,
    )
    .await?;
    let count = |bucket: &str| decisions.iter().filter(|d| d["decision"] == bucket).count();
    Ok(json!({
        "connectionId": connection_id.to_string(),
        "toolCount": decisions.len(),
        "allowedCount": count("allowed"),
        "askFirstCount": count("ask_first"),
        "offCount": count("off"),
        "lastChangedAt": last_change.0,
        "lastChangedByAgentId": last_change.1,
        "lastChangedByName": last_change.2,
        "tools": decisions,
    }))
}

fn string_array(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// TS `summarizeAccessLastChange` (tool-gateway.ts:2236):
/// latest updated_at across matched policies, effective
/// profiles, their connection entries, and the agent's
/// bindings; actor attribution only from policies/bindings.
async fn summarize_access_last_change(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    agent_id: Uuid,
    policy_ids: &[String],
    profile_ids: &[String],
) -> GatewayResult<(Option<String>, Option<String>, Option<String>)> {
    let mut candidates: Vec<(String, Option<String>)> = Vec::new();
    if !policy_ids.is_empty() {
        let placeholders: Vec<&str> = policy_ids.iter().map(|_| "?").collect();
        let sql = format!(
            "SELECT updated_at, created_by_agent_id FROM tool_policies WHERE company_id = ? AND id IN ({})",
            placeholders.join(",")
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string());
        for id in policy_ids {
            query = query.bind(id.clone());
        }
        let rows: Vec<(String, Option<String>)> = query
            .fetch_all(state.store.pool())
            .await
            .map_err(store_error)?;
        candidates.extend(rows);
    }
    if !profile_ids.is_empty() {
        let placeholders: Vec<&str> = profile_ids.iter().map(|_| "?").collect();
        let in_list = placeholders.join(",");
        let mut push_rows = |rows: Vec<(String, Option<String>)>| {
            candidates.extend(rows);
        };
        // profiles (no actor)
        let sql = format!(
            "SELECT updated_at, NULL FROM tool_profiles WHERE company_id = ? AND id IN ({in_list})"
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string());
        for id in profile_ids {
            query = query.bind(id.clone());
        }
        push_rows(
            query
                .fetch_all(state.store.pool())
                .await
                .map_err(store_error)?,
        );
        // entries scoped to this connection (no actor)
        let sql = format!(
            "SELECT updated_at, NULL FROM tool_profile_entries WHERE company_id = ? AND profile_id IN ({in_list}) AND connection_id = ?"
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string());
        for id in profile_ids {
            query = query.bind(id.clone());
        }
        query = query.bind(connection_id.to_string());
        push_rows(
            query
                .fetch_all(state.store.pool())
                .await
                .map_err(store_error)?,
        );
        // bindings for this agent (actor)
        let sql = format!(
            "SELECT updated_at, created_by_agent_id FROM tool_profile_bindings WHERE company_id = ? AND profile_id IN ({in_list}) AND target_type = 'agent' AND target_id = ?"
        );
        let mut query = sqlx::query_as::<_, (String, Option<String>)>(sqlx::AssertSqlSafe(sql))
            .bind(company_id.to_string());
        for id in profile_ids {
            query = query.bind(id.clone());
        }
        query = query.bind(agent_id.to_string());
        push_rows(
            query
                .fetch_all(state.store.pool())
                .await
                .map_err(store_error)?,
        );
    }
    let mut latest: Option<(String, Option<String>)> = None;
    for candidate in candidates {
        let replace = match &latest {
            None => true,
            Some((at, _)) => candidate.0.as_str() > at.as_str(),
        };
        if replace {
            latest = Some(candidate);
        }
    }
    let Some((updated_at, agent_id_raw)) = latest else {
        return Ok((None, None, None));
    };
    let mut by_name: Option<String> = None;
    if let Some(raw) = &agent_id_raw
        && let Ok(actor_id) = Uuid::parse_str(raw)
        && let Ok(agent) = state.store.get_agent(actor_id).await
    {
        by_name = Some(agent.name);
    }
    Ok((Some(updated_at), agent_id_raw, by_name))
}

fn store_error(error: sqlx::Error) -> GatewayHttpError {
    GatewayHttpError::from(paperclip_db::StoreError::from(error))
}

// -- test-calls (step 2) ----------------------------------

pub(crate) fn is_test_origin_invocation(invocation: &paperclip_db::ToolInvocationRow) -> bool {
    let has = |key: &str| {
        invocation
            .policy_explanation
            .as_ref()
            .and_then(|e| e.get(key))
            .is_some_and(|v| !v.is_null())
    };
    if has("delegatedConnectionTest") || has("testCall") {
        return invocation.connection_id.is_some() && invocation.gateway_id.is_none();
    }
    if has("mcpAppViewCall") {
        return invocation.actor_type == "user"
            && invocation.run_id.is_none()
            && invocation.gateway_id.is_none()
            && invocation.connection_id.is_some();
    }
    invocation.actor_type == "user"
        && invocation.run_id.is_none()
        && invocation.issue_id.is_none()
        && invocation.gateway_id.is_none()
        && invocation.connection_id.is_some()
}

fn test_call_session(
    actor: &Actor,
    company_id: Uuid,
    target_agent_id: Uuid,
) -> crate::routes_tool_gateway_execution::ExecutionSession {
    let (actor_type, actor_id, originating, responsible, created_by) = match actor {
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => (
            "agent".to_owned(),
            agent_id.to_string(),
            Some(*agent_id),
            (!responsible_user_id.is_empty()).then(|| responsible_user_id.clone()),
            None,
        ),
        Actor::Board { user_id, .. } => {
            let user = if *user_id == Uuid::nil() {
                "board".to_owned()
            } else {
                user_id.to_string()
            };
            (
                "user".to_owned(),
                user.clone(),
                None,
                Some(user.clone()),
                Some(user),
            )
        }
        Actor::None => (
            "user".to_owned(),
            "board".to_owned(),
            None,
            Some("board".to_owned()),
            Some("board".to_owned()),
        ),
    };
    crate::routes_tool_gateway_execution::ExecutionSession {
        company_id,
        agent_id: Some(target_agent_id),
        run_id: None,
        issue_id: None,
        project_id: None,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        correlation_id: None,
        mcp_session_id: None,
        originating_agent_id: originating,
        responsible_user_id: responsible,
        created_by_user_id: created_by,
        actor_type,
        actor_id,
        source: crate::routes_tool_gateway_execution::SessionSource::Named,
    }
}

async fn post_test_call_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    render_gateway_result(
        post_test_call_inner(&state, &actor, &connection_id, &body).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn post_test_call_inner(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
    body: &Value,
) -> GatewayResult<Value> {
    crate::services::tool_servers::may_know_more(state, actor.run_id()).await?;
    let connection = test_route_connection(state, actor, connection_raw).await?;
    let company_id = connection.company_id;
    let agent_raw = body
        .get("agentId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let tool_name_raw = body
        .get("toolName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty() && v.chars().count() <= 240);
    let (Some(agent_raw), Some(tool_name_raw)) = (agent_raw, tool_name_raw) else {
        return Err(plain_error(StatusCode::BAD_REQUEST, "Validation error"));
    };
    let Some(target_agent_id) = Uuid::parse_str(agent_raw).ok() else {
        return Err(plain_error(StatusCode::BAD_REQUEST, "Validation error"));
    };
    let parameters = body
        .get("parameters")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| json!({}));
    assert_can_test_as_agent(state, actor, company_id, target_agent_id, None).await?;

    let descriptors = crate::routes_tool_gateways::build_descriptors(state, company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(descriptor) = descriptors.iter().find(|d| {
        d.connection_id == Some(connection.id)
            && (d.name == tool_name_raw || d.upstream_tool_name == tool_name_raw)
    }) else {
        return Err(GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{tool_name_raw}\" not found"),
            "tool_not_found",
            json!({
                "connectionId": connection.id.to_string(),
                "tool": tool_name_raw,
            }),
        ));
    };
    let descriptor = descriptor.clone();

    let session = test_call_session(actor, company_id, target_agent_id);
    let target_input = crate::routes_tool_gateway_execution::decide_input_for_session(
        &session,
        &descriptor,
        parameters.clone(),
        true,
    );
    let target_outcome =
        crate::routes_tool_profiles::decide_tool_access(&state.store, &target_input)
            .await
            .map_err(GatewayHttpError::from)?;

    // Delegated (agent caller) dual decide, TS `executeTestCall`
    // chosen-decision merge: non-approval deny wins (caller
    // first), then target deny, then caller require_approval.
    let (chosen_input, chosen_outcome) = match session.originating_agent_id {
        Some(caller_id) if Some(caller_id) != session.agent_id => {
            let mut caller_session = session.clone();
            caller_session.agent_id = Some(caller_id);
            caller_session.originating_agent_id = None;
            let caller_input = crate::routes_tool_gateway_execution::decide_input_for_session(
                &caller_session,
                &descriptor,
                parameters.clone(),
                true,
            );
            let caller_outcome =
                crate::routes_tool_profiles::decide_tool_access(&state.store, &caller_input)
                    .await
                    .map_err(GatewayHttpError::from)?;
            let caller_kind =
                crate::routes_tool_gateway_execution::decision_kind_of(&caller_outcome.decision);
            let caller_allowed = caller_outcome
                .decision
                .get("allowed")
                .and_then(Value::as_bool)
                == Some(true);
            let target_allowed = target_outcome
                .decision
                .get("allowed")
                .and_then(Value::as_bool)
                == Some(true);
            if !caller_allowed && caller_kind != "require_approval" {
                (caller_input, caller_outcome)
            } else if !target_allowed {
                (target_input, target_outcome)
            } else if caller_kind == "require_approval" {
                (caller_input, caller_outcome)
            } else {
                (target_input, target_outcome)
            }
        }
        _ => (target_input, target_outcome),
    };
    let decision = &chosen_outcome.decision;
    let kind = crate::routes_tool_gateway_execution::decision_kind_of(decision);
    let reason_code = decision
        .get("reasonCode")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let explanation = decision
        .get("explanation")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let matched_policy_ids = decision
        .get("matchedPolicyIds")
        .cloned()
        .unwrap_or_else(|| json!([]));
    let summary = crate::routes_tool_profiles::summarize_and_redact(&parameters).summary;
    let summary_text = summary
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let recorded = crate::routes_tool_gateway_execution::record_invocation(
        state,
        &session,
        &descriptor,
        &chosen_input,
        &chosen_outcome,
        summary.clone(),
        Some(&format!("test-call:{}", Uuid::new_v4())),
    )
    .await?;
    let invocation_id = recorded.invocation.id;
    // Stamp test origin (house predicate key; TS stamps
    // delegatedConnectionTest for agent callers).
    let mut explanation_obj = recorded
        .invocation
        .policy_explanation
        .clone()
        .unwrap_or_else(|| json!({}));
    if let Some(object) = explanation_obj.as_object_mut() {
        object.insert("testCall".to_owned(), Value::Bool(true));
        if let Some(caller_id) = session.originating_agent_id {
            object.insert(
                "delegatedConnectionTest".to_owned(),
                json!({ "agentId": caller_id.to_string() }),
            );
        }
    }
    state
        .store
        .update_invocation(
            company_id,
            invocation_id,
            &paperclip_db::InvocationPatch {
                policy_explanation: Some(Some(explanation_obj)),
                ..Default::default()
            },
        )
        .await
        .map_err(GatewayHttpError::from)?;
    let invocation = state
        .store
        .get_invocation_in_company(company_id, invocation_id)
        .await
        .map_err(GatewayHttpError::from)?
        .unwrap_or(recorded.invocation.clone());

    if kind == "require_approval" {
        let action_request = state
            .store
            .get_action_request_by_invocation(company_id, invocation_id)
            .await
            .map_err(GatewayHttpError::from)?;
        let Some(action_request) = action_request else {
            return Err(GatewayHttpError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Approval request was not created",
                "approval_request_missing",
                json!({
                    "invocationId": invocation_id.to_string(),
                    "tool": descriptor.name,
                }),
            ));
        };
        let canonical = crate::routes_tool_profiles::stable_stringify(&parameters);
        let signed = crate::routes_tool_gateway_execution::sign_tool_arguments(
            invocation_id,
            &descriptor.name,
            &canonical,
        );
        let preview = crate::routes_tool_gateway_execution::build_humanized_preview(
            &descriptor,
            &summary_text,
        );
        state
            .store
            .sign_action_request(
                company_id,
                action_request.id,
                &signed,
                Some(&preview),
                None,
                None,
            )
            .await
            .map_err(GatewayHttpError::from)?;
        crate::routes_tool_gateway_execution::write_session_call_event_for(
            state,
            &session,
            &invocation,
            Some(action_request.id),
            "approval_requested",
            "pending",
            Some("require_approval"),
            Some(&reason_code),
            None,
            None,
            Some(json!({
                "source": "test",
                "actionRequestId": action_request.id.to_string(),
            })),
        )
        .await?;
        let mut audit_details = json!({
            "source": "test",
            "invocationId": invocation_id.to_string(),
            "actionRequestId": action_request.id.to_string(),
            "decision": "require_approval",
            "reasonCode": reason_code,
            "matchedPolicyIds": matched_policy_ids,
            "tool": descriptor.name,
            "argumentsSummary": summary,
        });
        if let (Some(base), Some(extra)) = (
            audit_details.as_object_mut(),
            crate::routes_tool_gateway_execution::tool_audit_metadata(&descriptor).as_object(),
        ) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        crate::routes_tool_gateway_execution::write_gateway_audit(
            state,
            &session,
            Some(&invocation),
            "tool_gateway.approval_requested",
            "pending",
            Some(&reason_code),
            audit_details,
        )
        .await?;
        return Ok(json!({
            "decision": "ask_first",
            "invocationId": invocation_id.to_string(),
            "actionRequestId": action_request.id.to_string(),
        }));
    }

    if kind != "allow" {
        crate::routes_tool_gateway_execution::write_session_call_event_for(
            state,
            &session,
            &invocation,
            None,
            "call_denied",
            crate::routes_tool_gateway_execution::audit_outcome_for_decision(&kind),
            Some(&kind),
            Some(&reason_code),
            Some(&reason_code),
            Some(&explanation),
            Some(json!({ "source": "test" })),
        )
        .await?;
        let mut audit_details = json!({
            "source": "test",
            "invocationId": invocation_id.to_string(),
            "decision": kind,
            "reasonCode": reason_code,
            "matchedPolicyIds": matched_policy_ids,
            "tool": descriptor.name,
            "argumentsSummary": summary,
            "rateLimitState": decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
        });
        if let (Some(base), Some(extra)) = (
            audit_details.as_object_mut(),
            crate::routes_tool_gateway_execution::tool_audit_metadata(&descriptor).as_object(),
        ) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        crate::routes_tool_gateway_execution::write_gateway_audit(
            state,
            &session,
            Some(&invocation),
            "tool_gateway.call_denied",
            crate::routes_tool_gateway_execution::audit_outcome_for_decision(&kind),
            Some(&reason_code),
            audit_details,
        )
        .await?;
        return Ok(json!({
            "decision": "off",
            "invocationId": invocation_id.to_string(),
            "error": { "message": explanation, "reasonCode": reason_code },
        }));
    }

    let mut allowed_details = json!({
        "source": "test",
        "invocationId": invocation_id.to_string(),
        "decision": "allow",
        "reasonCode": reason_code,
        "matchedPolicyIds": matched_policy_ids,
        "tool": descriptor.name,
        "argumentsSummary": summary,
    });
    if let (Some(base), Some(extra)) = (
        allowed_details.as_object_mut(),
        crate::routes_tool_gateway_execution::tool_audit_metadata(&descriptor).as_object(),
    ) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    crate::routes_tool_gateway_execution::write_gateway_audit(
        state,
        &session,
        Some(&invocation),
        "tool_gateway.call_allowed",
        "success",
        Some(&reason_code),
        allowed_details,
    )
    .await?;
    let done =
        crate::routes_tool_gateway_execution::dispatch(state, &session, &invocation, &parameters);
    let mut told = json!({
        "decision": "allowed",
        "invocationId": invocation_id.to_string(),
    });
    match done.await? {
        ExecOutcome::Completed {
            result_content,
            result_data,
            ..
        } => told["result"] = json!({ "content": result_content, "data": result_data }),
        ExecOutcome::Failed { error, .. } => {
            told["error"] = json!({
                "message": error.message,
                "reasonCode": crate::routes_tool_gateway_execution::code_of(&error),
            });
        }
        // Each test has its own key.
        ExecOutcome::Replay { invocation } => told["result"] = json!(invocation.result_summary),
    }
    Ok(told)
}

async fn get_test_call_status_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((connection_id, action_request_id)): Path<(String, String)>,
) -> Response {
    render_gateway_result(
        get_test_call_status_inner(&state, &actor, &connection_id, &action_request_id).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn get_test_call_status_inner(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
    action_request_raw: &str,
) -> GatewayResult<Value> {
    let connection = test_route_connection(state, actor, connection_raw).await?;
    let company_id = connection.company_id;
    let not_found = || {
        GatewayHttpError::new(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
            "action_request_not_found",
            json!({}),
        )
    };
    let Some(action_request_id) = Uuid::parse_str(action_request_raw).ok() else {
        return Err(not_found());
    };
    let Some(action_request) = crate::routes_tool_gateway_execution::readable_action_request(
        state,
        actor,
        company_id,
        action_request_id,
    )
    .await?
    else {
        return Err(not_found());
    };
    let Some(invocation) = state
        .store
        .get_invocation_in_company(company_id, action_request.invocation_id)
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
    if invocation.connection_id != Some(connection.id) || !is_test_origin_invocation(&invocation) {
        return Err(not_found());
    }
    if let Actor::Agent { agent_id, .. } = actor
        && invocation.actor_id.as_deref() != Some(agent_id.to_string().as_str())
    {
        return Err(GatewayHttpError::new(
            StatusCode::FORBIDDEN,
            "Test belongs to another principal",
            "test_principal_access_denied",
            json!({}),
        ));
    }
    // Finding 4 fix (plan U2): tasks:assign scope against the
    // tested agent, without the assignable-status half.
    if let Some(target_agent_id) = invocation.agent_id {
        let allowed =
            crate::routes_access::can_assign_agent(state, actor, company_id, target_agent_id)
                .await
                .map_err(GatewayHttpError::from)?;
        if !allowed {
            return Err(GatewayHttpError::new(
                StatusCode::FORBIDDEN,
                "Test belongs to another principal",
                "test_principal_access_denied",
                json!({}),
            ));
        }
    }
    build_test_call_status(state, &action_request, &invocation).await
}

async fn build_test_call_status(
    state: &AppState,
    action_request: &paperclip_db::ToolActionRequestRow,
    invocation: &paperclip_db::ToolInvocationRow,
) -> GatewayResult<Value> {
    let invocation_done = matches!(
        invocation.status.as_str(),
        "succeeded" | "failed" | "timed_out" | "rate_limited" | "denied"
    );
    let phase = match action_request.status.as_str() {
        "rejected" => "denied",
        "cancelled" => "cancelled",
        "expired" => "expired",
        "approved" | "executed" | "failed" => {
            if invocation_done {
                "done"
            } else {
                "running"
            }
        }
        _ => "waiting",
    };
    let parameters: Value = action_request
        .signed_arguments
        .as_deref()
        .and_then(|signed| {
            crate::routes_tool_gateway_execution::verify_signed_arguments(
                signed,
                invocation.id,
                &invocation.tool_name,
            )
        })
        .and_then(|canonical| serde_json::from_str::<Value>(&canonical).ok())
        .map(|parsed| crate::routes_tool_profiles::summarize_and_redact(&parsed).redacted)
        .filter(|value| value.is_object())
        .unwrap_or(Value::Null);
    let mut out = json!({
        "actionRequestId": action_request.id.to_string(),
        "invocationId": invocation.id.to_string(),
        "phase": phase,
        "parameters": parameters,
    });
    if phase == "done" {
        if invocation.status == "succeeded" {
            let result = match invocation
                .result_summary
                .as_ref()
                .and_then(|s| s.get("summary").cloned())
            {
                Some(Value::String(text)) => {
                    serde_json::from_str::<Value>(&text).unwrap_or(Value::String(text))
                }
                Some(other) => other,
                None => Value::Null,
            };
            out["result"] = result;
        } else {
            out["error"] = json!({
                "message": invocation.error_message.clone().unwrap_or_else(|| "The call didn't complete.".to_owned()),
                "reasonCode": invocation.error_code,
            });
        }
    }
    let duration_ms = match (
        invocation.started_at.as_deref(),
        invocation.completed_at.as_deref(),
    ) {
        (Some(started), Some(completed)) => match (
            crate::routes_tool_gateway_execution::parse_rfc3339(started),
            crate::routes_tool_gateway_execution::parse_rfc3339(completed),
        ) {
            (Some(start), Some(end)) => Some((end - start).whole_milliseconds().max(0)),
            _ => None,
        },
        _ => None,
    };
    out["durationMs"] = duration_ms.map(|v| json!(v)).unwrap_or(Value::Null);
    out["requestedAt"] = Value::String(action_request.created_at.clone());
    out["resolvedAt"] = action_request
        .resolved_at
        .clone()
        .map(Value::String)
        .unwrap_or(Value::Null);
    let _ = state;
    Ok(out)
}

// -- trust-rule promotion (step 3) ------------------------

struct TrustRuleBody {
    argument_mode_action: bool,
    name: Option<String>,
    description: Option<String>,
    priority: i64,
    threshold: i64,
    selectors: Value,
    scope: Value,
    argument_filters: Option<Value>,
    expires_at: Option<String>,
    batch_approval: Value,
}

fn parse_trust_rule_body(body: &Value) -> GatewayResult<TrustRuleBody> {
    let mut issues: Vec<Value> = Vec::new();
    let issue = |issues: &mut Vec<Value>, path: &str, message: &str| {
        issues.push(json!({ "path": [path], "message": message }));
    };
    let argument_mode_action = match body.get("argumentMode") {
        None | Some(Value::Null) => false,
        Some(Value::String(m)) if m == "action" => true,
        Some(Value::String(m)) if m == "exact" => false,
        _ => {
            issue(&mut issues, "argumentMode", "Invalid option");
            false
        }
    };
    let name = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 {
                issue(&mut issues, "name", "Invalid string");
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        _ => {
            issue(&mut issues, "name", "Expected string");
            None
        }
    };
    let description = match body.get("description") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.chars().count() <= 4000 => Some(text.clone()),
        _ => {
            issue(&mut issues, "description", "Invalid string");
            None
        }
    };
    let int_field = |key: &str, issues: &mut Vec<Value>| -> Option<i64> {
        match body.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::Number(n)) => match n.as_i64() {
                Some(v) => Some(v),
                None => {
                    issue(issues, key, "Expected integer");
                    None
                }
            },
            _ => {
                issue(issues, key, "Expected number");
                None
            }
        }
    };
    let priority = int_field("priority", &mut issues);
    let priority = match priority {
        Some(v) if (0..=10000).contains(&v) => v,
        Some(_) => {
            issue(&mut issues, "priority", "Out of range");
            40
        }
        None => 40,
    };
    let threshold = int_field("approvalThreshold", &mut issues);
    let threshold = match threshold {
        Some(v) if (1..=50).contains(&v) => v,
        Some(_) => {
            issue(&mut issues, "approvalThreshold", "Out of range");
            2
        }
        None => 2,
    };
    let selectors = match body.get("selectors") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            issue(&mut issues, "selectors", "Expected object");
            json!({})
        }
    };
    let scope = match body.get("scope") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        _ => {
            issue(&mut issues, "scope", "Expected object");
            json!({})
        }
    };
    if let Some(object) = scope.as_object() {
        for key in [
            "includeAgent",
            "includeProject",
            "includeIssue",
            "includeApplication",
            "includeConnection",
            "includeCatalogEntry",
            "includeTool",
        ] {
            if let Some(v) = object.get(key)
                && !v.is_boolean()
            {
                issue(&mut issues, &format!("scope.{key}"), "Expected boolean");
            }
        }
    }
    let argument_filters = match body.get("argumentFilters") {
        None | Some(Value::Null) => None,
        Some(v @ Value::Object(object)) => {
            const PREDICATES: [&str; 9] = [
                "allowAny",
                "exactHash",
                "allowedHashes",
                "fieldEquals",
                "fieldNotEquals",
                "fieldIn",
                "fieldMatches",
                "fieldExists",
                "fieldAbsent",
            ];
            if !PREDICATES.iter().any(|k| object.contains_key(*k)) {
                issue(
                    &mut issues,
                    "argumentFilters",
                    "At least one predicate is required",
                );
            }
            if let Some(exact) = object.get("exactHash")
                && !exact.is_null()
            {
                let ok = exact
                    .as_str()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
                if !ok {
                    issue(&mut issues, "argumentFilters.exactHash", "Invalid hash");
                }
            }
            Some(v.clone())
        }
        _ => {
            issue(&mut issues, "argumentFilters", "Expected object");
            None
        }
    };
    let expires_at = match body.get("expiresAt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            match crate::routes_tool_gateway_execution::parse_rfc3339(text.trim()) {
                Some(parsed) => Some(crate::routes_tool_gateway_execution::rfc3339(parsed)),
                None => {
                    issue(&mut issues, "expiresAt", "Invalid date");
                    None
                }
            }
        }
        _ => {
            issue(&mut issues, "expiresAt", "Invalid date");
            None
        }
    };
    let batch_approval = body.get("batchApproval").cloned().unwrap_or(Value::Null);
    if !issues.is_empty() {
        return Err(GatewayHttpError::new(
            StatusCode::BAD_REQUEST,
            "Validation error",
            "",
            json!({ "details": issues }),
        ));
    }
    Ok(TrustRuleBody {
        argument_mode_action,
        name,
        description,
        priority,
        threshold,
        selectors,
        scope,
        argument_filters,
        expires_at,
        batch_approval,
    })
}

fn unprocessable(message: &str) -> GatewayHttpError {
    plain_error(StatusCode::UNPROCESSABLE_ENTITY, message)
}

async fn create_trust_rule_route_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_raw, action_request_raw)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    render_gateway_result(
        create_trust_rule_route_inner(&state, &actor, &company_raw, &action_request_raw, &body)
            .await,
        |policy| {
            (
                axum::http::StatusCode::CREATED,
                Json(crate::routes_tool_profiles::policy_json(&policy)),
            )
                .into_response()
        },
    )
}

pub(crate) async fn create_trust_rule_route_inner(
    state: &AppState,
    actor: &Actor,
    company_raw: &str,
    action_request_raw: &str,
    body: &Value,
) -> GatewayResult<paperclip_db::ToolPolicyRow> {
    let parsed = parse_trust_rule_body(body)?;
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    if matches!(actor, Actor::Agent { .. }) {
        return Err(plain_error(
            StatusCode::FORBIDDEN,
            "An authorized connection management operation is required",
        ));
    }
    let Some(company_id) = Uuid::parse_str(company_raw).ok() else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
        ));
    };
    if let Err(error) = actor.require_company(company_id) {
        if error.status() == StatusCode::NOT_FOUND {
            return Err(plain_error(
                StatusCode::NOT_FOUND,
                "Tool action request not found",
            ));
        }
        return Err(GatewayHttpError::from(error));
    }
    let Some(action_request_id) = Uuid::parse_str(action_request_raw).ok() else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
        ));
    };
    let user_id = crate::routes_tool_gateway_execution::board_actor_id(actor);
    let policy = promote_trust_rule_from_action(
        state,
        actor,
        company_id,
        action_request_id,
        &parsed,
        &user_id,
    )
    .await?;
    state
        .store
        .log_activity(
            company_id,
            "user",
            &user_id,
            "tool_trust_rule.created",
            "tool_policy",
            &policy.id.to_string(),
            None,
            None,
            &json!({
                "name": policy.name,
                "selectors": policy.selectors,
                "sourceActionRequestId": action_request_id.to_string(),
            }),
        )
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(policy)
}

/// TS `createTrustRuleFromActionRequest` (tool-access-policy.ts:2239)
/// for the standalone promotion route. Sequential non-transactional
/// writes mirror TS; duplicate names allowed (no-dedup insert).
async fn promote_trust_rule_from_action(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    action_request_id: Uuid,
    body: &TrustRuleBody,
    user_id: &str,
) -> GatewayResult<paperclip_db::ToolPolicyRow> {
    let Some(action_request) = crate::routes_tool_gateway_execution::readable_action_request(
        state,
        actor,
        company_id,
        action_request_id,
    )
    .await?
    else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool action request not found",
        ));
    };
    if !matches!(action_request.status.as_str(), "approved" | "executed") {
        return Err(unprocessable(
            "Trust rules can only be created from approved or executed action requests",
        ));
    }
    let Some(invocation) = state
        .store
        .get_invocation_in_company(company_id, action_request.invocation_id)
        .await
        .map_err(GatewayHttpError::from)?
    else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool invocation not found",
        ));
    };
    if invocation.policy_decision.as_deref() != Some("require_approval") {
        return Err(unprocessable(
            "Trust rules must be promoted from approval-required tool actions",
        ));
    }
    if invocation.catalog_entry_id.is_some() && invocation.catalog_version_hash.is_none() {
        return Err(unprocessable(
            "Trust rule promotion requires a reviewed tool catalog version on the source action request",
        ));
    }
    let issue_project_id = match invocation.issue_id {
        Some(issue_id) => load_company_issue(state, company_id, issue_id)
            .await?
            .and_then(|issue| issue.project_id),
        None => None,
    };
    // Reviewed selector values (present-only).
    let mut reviewed: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut put = |key: &str, value: Option<String>| {
        if let Some(value) = value.filter(|v| !v.is_empty()) {
            reviewed.insert(key.to_owned(), value);
        }
    };
    put("agentId", invocation.agent_id.map(|v| v.to_string()));
    put("projectId", issue_project_id.map(|v| v.to_string()));
    put(
        "applicationId",
        invocation.application_id.map(|v| v.to_string()),
    );
    put(
        "connectionId",
        invocation.connection_id.map(|v| v.to_string()),
    );
    put("toolName", Some(invocation.tool_name.clone()));
    put("issueId", invocation.issue_id.map(|v| v.to_string()));
    put(
        "catalogEntryId",
        invocation.catalog_entry_id.map(|v| v.to_string()),
    );
    // Final selectors: body copy + scope defaults for absent keys.
    let mut selectors = body.selectors.as_object().cloned().unwrap_or_default();
    let scope_flag = |key: &str, default: bool| -> bool {
        match body.scope.get(key) {
            Some(Value::Bool(flag)) => *flag,
            _ => default,
        }
    };
    let apply = |selectors: &mut serde_json::Map<String, Value>,
                 key: &str,
                 value: Option<String>,
                 enabled: bool| {
        if !enabled {
            return;
        }
        let Some(value) = value.filter(|v| !v.is_empty()) else {
            return;
        };
        let plural = format!("{key}s");
        if selectors.get(key).is_none() && selectors.get(&plural).is_none() {
            selectors.insert(key.to_owned(), Value::String(value));
        }
    };
    apply(
        &mut selectors,
        "agentId",
        invocation.agent_id.map(|v| v.to_string()),
        scope_flag("includeAgent", true),
    );
    apply(
        &mut selectors,
        "projectId",
        issue_project_id.map(|v| v.to_string()),
        scope_flag("includeProject", true),
    );
    apply(
        &mut selectors,
        "issueId",
        invocation.issue_id.map(|v| v.to_string()),
        scope_flag("includeIssue", false),
    );
    apply(
        &mut selectors,
        "applicationId",
        invocation.application_id.map(|v| v.to_string()),
        scope_flag("includeApplication", true),
    );
    apply(
        &mut selectors,
        "connectionId",
        invocation.connection_id.map(|v| v.to_string()),
        scope_flag("includeConnection", true),
    );
    apply(
        &mut selectors,
        "catalogEntryId",
        invocation.catalog_entry_id.map(|v| v.to_string()),
        scope_flag("includeCatalogEntry", false),
    );
    apply(
        &mut selectors,
        "toolName",
        Some(invocation.tool_name.clone()),
        scope_flag("includeTool", true),
    );
    // Selector assertions.
    const ALLOWED_KEYS: [&str; 7] = [
        "agentId",
        "projectId",
        "applicationId",
        "connectionId",
        "toolName",
        "issueId",
        "catalogEntryId",
    ];
    for (key, value) in &selectors {
        if !ALLOWED_KEYS.contains(&key.as_str()) {
            return Err(unprocessable(&format!(
                "Trust rule promotion only supports the reviewed actor/tool scope. Unsupported selector '{key}'."
            )));
        }
        let expected = reviewed.get(key);
        if expected.is_none() || value.as_str() != expected.map(String::as_str) {
            return Err(unprocessable(&format!(
                "Trust rule promotion selector '{key}' must exactly match the reviewed scope."
            )));
        }
    }
    for key in [
        "agentId",
        "projectId",
        "applicationId",
        "connectionId",
        "toolName",
    ] {
        if let Some(expected) = reviewed.get(key)
            && selectors.get(key).and_then(Value::as_str) != Some(expected.as_str())
        {
            return Err(unprocessable(&format!(
                "Trust rule promotion must keep the reviewed actor/tool scope. Missing exact selector '{key}'."
            )));
        }
    }
    if body.argument_mode_action
        && (invocation.agent_id.is_none()
            || invocation.connection_id.is_none()
            || action_request.approval_id.is_some())
    {
        return Err(unprocessable(
            "Action-wide permission requires a human-approved agent connection action without a formal approval gate",
        ));
    }
    let filters: Value = if body.argument_mode_action {
        json!({ "allowAny": true })
    } else {
        let Some(hash) = invocation.arguments_hash.clone() else {
            return Err(unprocessable(
                "Trust rule promotion requires an exact reviewed argument hash on the source action request",
            ));
        };
        if let Some(f) = &body.argument_filters {
            let present = |k: &str| f.get(k).is_some_and(|v| !v.is_null());
            let non_empty_array = |k: &str| {
                f.get(k)
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
            };
            if f.get("allowAny").and_then(Value::as_bool) == Some(true)
                || non_empty_array("allowedHashes")
                || present("fieldEquals")
                || present("fieldNotEquals")
                || present("fieldIn")
                || present("fieldMatches")
                || non_empty_array("fieldExists")
                || non_empty_array("fieldAbsent")
            {
                return Err(unprocessable(
                    "Trust rule promotion only supports the exact reviewed argument hash.",
                ));
            }
            if f.get("exactHash").and_then(Value::as_str) != Some(hash.as_str()) {
                return Err(unprocessable(
                    "Trust rule promotion exactHash must match the reviewed argument hash.",
                ));
            }
        }
        json!({ "exactHash": hash })
    };
    let selectors_value = Value::Object(selectors.clone());
    let approved_count =
        count_matching_approved_actions(state, company_id, &invocation, &selectors_value, &filters)
            .await?;
    if (approved_count as i64) < body.threshold {
        return Err(unprocessable(&format!(
            "Trust rule requires {} matching approved actions in the final rule scope",
            body.threshold
        )));
    }
    let short: String = action_request.id.to_string().chars().take(8).collect();
    let name = body
        .name
        .clone()
        .unwrap_or_else(|| format!("Trust {} {}", invocation.tool_name, short));
    let description = body.description.clone().unwrap_or_else(|| {
        format!(
            "Progressive-autonomy trust rule promoted from action request {}.",
            action_request.id
        )
    });
    let config = json!({
        "trustRule": {
            "sourceActionRequestId": action_request.id.to_string(),
            "sourceInvocationId": invocation.id.to_string(),
            "sourceApprovalCount": approved_count,
            "approvalThreshold": body.threshold,
            "argumentFilters": filters,
            "expiresAt": body.expires_at,
            "revokedAt": Value::Null,
            "hitCount": 0,
            "lastHitAt": Value::Null,
            "catalogVersionHash": invocation.catalog_version_hash,
            "schemaHash": invocation.catalog_schema_hash,
            "batchApproval": body.batch_approval,
        }
    });
    // House tool_policies has a UNIQUE(company_id, name) index
    // (migration 0086) that TS lacks; uniquify on collision so
    // promotion stays repeatable (recorded divergence).
    let name = {
        let mut candidate = name.clone();
        let mut suffix = 2u32;
        loop {
            let taken: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM tool_policies WHERE company_id = ? AND name = ?",
            )
            .bind(company_id.to_string())
            .bind(&candidate)
            .fetch_one(state.store.pool())
            .await
            .map_err(store_error)?;
            if taken == 0 {
                break candidate;
            }
            candidate = format!("{name} ({suffix})");
            suffix += 1;
        }
    };
    let policy = state
        .store
        .create_policy_no_dedup(
            company_id,
            &paperclip_db::NewToolPolicy {
                name: name.clone(),
                description: Some(description),
                policy_type: "trust_rule".to_owned(),
                priority: body.priority,
                enabled: true,
                selectors: selectors_value.clone(),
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
                    "approvalThreshold": body.threshold,
                    "approvedCount": approved_count,
                    "selectors": selectors_value,
                    "argumentFilters": filters,
                    "expiresAt": body.expires_at,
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
                "approvalThreshold": body.threshold,
                "approvedCount": approved_count,
                "selectors": selectors_value,
                "expiresAt": body.expires_at,
            })),
            error_code: None,
            error_message: None,
        })
        .await
        .map_err(GatewayHttpError::from)?;
    Ok(policy)
}

async fn count_matching_approved_actions(
    state: &AppState,
    company_id: Uuid,
    source: &paperclip_db::ToolInvocationRow,
    selectors: &Value,
    filters: &Value,
) -> GatewayResult<usize> {
    let mut count = 0usize;
    let allow_any = filters.get("allowAny").and_then(Value::as_bool) == Some(true);
    let mut allowed_hashes: Vec<String> = Vec::new();
    if let Some(items) = filters.get("allowedHashes").and_then(Value::as_array) {
        for item in items {
            if let Some(text) = item.as_str() {
                allowed_hashes.push(text.to_owned());
            }
        }
    }
    if let Some(exact) = filters.get("exactHash").and_then(Value::as_str) {
        allowed_hashes.push(exact.to_owned());
    }
    if let Some(hash) = &source.arguments_hash {
        allowed_hashes.push(hash.clone());
    }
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
            if candidate.tool_name != source.tool_name
                || candidate.application_id != source.application_id
                || candidate.connection_id != source.connection_id
                || candidate.catalog_entry_id != source.catalog_entry_id
                || candidate.catalog_version_hash != source.catalog_version_hash
                || candidate.catalog_schema_hash != source.catalog_schema_hash
            {
                continue;
            }
            let candidate_project = match candidate.issue_id {
                Some(issue_id) => load_company_issue(state, company_id, issue_id)
                    .await?
                    .and_then(|issue| issue.project_id),
                None => None,
            };
            if !crate::routes_tool_gateway_execution::trust_selector_matches(
                selectors,
                &candidate,
                candidate_project,
            ) {
                continue;
            }
            if allow_any
                || candidate
                    .arguments_hash
                    .as_ref()
                    .is_some_and(|hash| allowed_hashes.contains(hash))
            {
                count += 1;
            }
        }
    }
    Ok(count)
}

// -- run decisions (step 4) -------------------------------

fn tool_invocation_json(row: &paperclip_db::ToolInvocationRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "idempotencyKey": row.idempotency_key,
        "actorType": row.actor_type,
        "actorId": row.actor_id,
        "agentId": row.agent_id,
        "issueId": row.issue_id,
        "runId": row.run_id,
        "applicationId": row.application_id,
        "connectionId": row.connection_id,
        "catalogEntryId": row.catalog_entry_id,
        "toolName": row.tool_name,
        "argumentsHash": row.arguments_hash,
        "argumentsSummary": row.arguments_summary,
        "policyDecision": row.policy_decision,
        "matchedPolicyIds": row.matched_policy_ids,
        "approvalState": row.approval_state,
        "status": row.status,
        "upstreamRequestId": row.upstream_request_id,
        "resultHash": row.result_hash,
        "resultSummary": row.result_summary,
        "resultSizeBytes": row.result_size_bytes,
        "resultArtifactId": row.result_artifact_id,
        "errorCode": row.error_code,
        "errorMessage": row.error_message,
        "startedAt": row.started_at,
        "completedAt": row.completed_at,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn tool_call_event_json(row: &paperclip_db::ToolCallEventRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "eventType": row.event_type,
        "actorType": row.actor_type,
        "actorId": row.actor_id,
        "agentId": row.agent_id,
        "runId": row.run_id,
        "issueId": row.issue_id,
        "applicationId": row.application_id,
        "connectionId": row.connection_id,
        "catalogEntryId": row.catalog_entry_id,
        "invocationId": row.invocation_id,
        "actionRequestId": row.action_request_id,
        "runtimeSlotId": row.runtime_slot_id,
        "toolName": row.tool_name,
        "decision": row.decision,
        "matchedPolicyIds": row.matched_policy_ids,
        "reasonCode": row.reason_code,
        "outcome": row.outcome,
        "latencyMs": row.latency_ms,
        "argumentsSummary": row.arguments_summary,
        "requestHash": row.request_hash,
        "requestSummary": row.request_summary,
        "resultHash": row.result_hash,
        "resultSummary": row.result_summary,
        "resultSizeBytes": row.result_size_bytes,
        "redactionPlan": row.redaction_plan,
        "rateLimitState": row.rate_limit_state,
        "metadata": row.metadata,
        "errorCode": row.error_code,
        "errorMessage": row.error_message,
        "createdAt": row.created_at,
    })
}

fn denial_reason_for_decision(
    invocation: &paperclip_db::ToolInvocationRow,
    latest: Option<&paperclip_db::ToolCallEventRow>,
) -> Option<String> {
    if matches!(
        invocation.status.as_str(),
        "denied" | "rate_limited" | "failed" | "timed_out"
    ) {
        return invocation
            .error_message
            .clone()
            .or_else(|| invocation.error_code.clone())
            .or_else(|| latest.and_then(|e| e.reason_code.clone()));
    }
    if let Some(event) = latest
        && matches!(event.outcome.as_str(), "denied" | "failure" | "timeout")
    {
        return event
            .error_message
            .clone()
            .or_else(|| event.reason_code.clone());
    }
    None
}

async fn run_decisions_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((company_raw, run_raw)): Path<(String, String)>,
) -> Response {
    render_gateway_result(
        run_decisions_inner(&state, &actor, &company_raw, &run_raw).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn run_decisions_inner(
    state: &AppState,
    actor: &Actor,
    company_raw: &str,
    run_raw: &str,
) -> GatewayResult<Value> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let Some(company_id) = Uuid::parse_str(company_raw).ok() else {
        return Err(ApiError::not_found("resource not found".to_owned()).into());
    };
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, "resource not found"))
        .map_err(GatewayHttpError::from)?;
    let Some(run_id) = Uuid::parse_str(run_raw).ok() else {
        return Err(plain_error(StatusCode::NOT_FOUND, "Run not found"));
    };
    let Some(run_context) = state
        .store
        .get_run_gateway_context(run_id)
        .await
        .map_err(GatewayHttpError::from)?
    else {
        return Err(plain_error(StatusCode::NOT_FOUND, "Run not found"));
    };
    let scope = crate::services::authorization::require_read_scope(actor)?;
    if run_context.company_id != company_id
        || state
            .store
            .readable_run_ids(
                company_id,
                &scope,
                &std::collections::BTreeSet::from([run_id]),
            )
            .await
            .map_err(GatewayHttpError::from)?
            .is_empty()
    {
        return Err(plain_error(StatusCode::NOT_FOUND, "Run not found"));
    }
    let invocations = state
        .store
        .list_invocations_by_run(company_id, run_id, &scope)
        .await
        .map_err(GatewayHttpError::from)?;
    let invocation_ids: Vec<Uuid> = invocations.iter().map(|row| row.id).collect();
    let action_requests = state
        .store
        .list_action_requests_by_invocations(company_id, &invocation_ids, &scope)
        .await
        .map_err(GatewayHttpError::from)?;
    let events = state
        .store
        .list_call_events_by_run_invocations(company_id, run_id, &invocation_ids, &scope)
        .await
        .map_err(GatewayHttpError::from)?;
    let mut request_by_invocation: HashMap<Uuid, &paperclip_db::ToolActionRequestRow> =
        HashMap::new();
    for row in &action_requests {
        request_by_invocation.insert(row.invocation_id, row);
    }
    let mut events_by_invocation: HashMap<Uuid, Vec<&paperclip_db::ToolCallEventRow>> =
        HashMap::new();
    for event in &events {
        if let Some(invocation_id) = event.invocation_id {
            events_by_invocation
                .entry(invocation_id)
                .or_default()
                .push(event);
        }
    }
    let actor_agent_id = match actor {
        Actor::Agent { agent_id, .. } => Some(*agent_id),
        _ => None,
    };
    let mut decisions: Vec<Value> = Vec::new();
    for invocation in &invocations {
        if let Some(agent_id) = actor_agent_id
            && invocation.agent_id != Some(agent_id)
            && run_context.agent_id != agent_id
        {
            continue;
        }
        let action_request = request_by_invocation.get(&invocation.id).copied();
        let audit_events = events_by_invocation
            .get(&invocation.id)
            .map(|rows| rows.as_slice())
            .unwrap_or(&[]);
        let latest = audit_events.first().copied();
        let pending_action = action_request
            .filter(|row| row.status == "pending")
            .map(|row| {
                json!({
                    "actionRequestId": row.id.to_string(),
                    "issueId": row.issue_id,
                    "interactionId": row.interaction_id,
                    "approvalId": row.approval_id,
                    "status": row.status,
                    "previewMarkdown": row.preview_markdown,
                })
            });
        decisions.push(json!({
            "invocation": tool_invocation_json(invocation),
            "actionRequest": action_request.map(crate::routes_tool_gateway_execution::to_tool_action_request),
            "auditEvents": audit_events.iter().map(|e| tool_call_event_json(e)).collect::<Vec<_>>(),
            "latestAuditEvent": latest.map(tool_call_event_json),
            "decision": latest.and_then(|e| e.decision.clone()).or_else(|| invocation.policy_decision.clone()),
            "outcome": latest.map(|e| e.outcome.clone()),
            "reasonCode": latest.and_then(|e| e.reason_code.clone()).or_else(|| invocation.error_code.clone()),
            "denialReason": denial_reason_for_decision(invocation, latest),
            "pendingAction": pending_action,
        }));
    }
    Ok(json!({
        "runId": run_id.to_string(),
        "decisions": decisions,
    }))
}

// -- connection activity (step 5) ---------------------------

async fn connection_activity_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(connection_id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<HashMap<String, String>>,
) -> Response {
    render_gateway_result(
        connection_activity_inner(&state, &actor, &connection_id, &query).await,
        |value| Json(value).into_response(),
    )
}

async fn activity_connection_fence(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
) -> GatewayResult<paperclip_db::ToolConnectionRow> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let Some(connection_id) = Uuid::parse_str(connection_raw).ok() else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool connection not found",
        ));
    };
    let connection = state
        .store
        .get_tool_connection_by_id(connection_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let Some(connection) = connection else {
        return Err(plain_error(
            StatusCode::NOT_FOUND,
            "Tool connection not found",
        ));
    };
    if let Err(error) = actor.require_company(connection.company_id) {
        if error.status() == StatusCode::NOT_FOUND {
            return Err(plain_error(
                StatusCode::NOT_FOUND,
                "Tool connection not found",
            ));
        }
        return Err(GatewayHttpError::from(error));
    }
    Ok(connection)
}

pub(crate) async fn connection_activity_inner(
    state: &AppState,
    actor: &Actor,
    connection_raw: &str,
    query: &HashMap<String, String>,
) -> GatewayResult<Value> {
    let connection = activity_connection_fence(state, actor, connection_raw).await?;
    let company_id = connection.company_id;
    let limit = query
        .get("limit")
        .and_then(|raw| raw.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.floor() as i64)
        .unwrap_or(20)
        .clamp(1, 100);
    let mut rows = state
        .store
        .list_call_events_by_connection(
            company_id,
            connection.id,
            &crate::services::authorization::require_read_scope(actor)?,
            limit,
        )
        .await
        .map_err(GatewayHttpError::from)?;
    if let Actor::Agent { agent_id, .. } = actor {
        let agent_id = *agent_id;
        let mut visible: Vec<paperclip_db::ToolCallEventRow> = Vec::new();
        for row in rows {
            let allowed = match row.issue_id {
                None => true,
                Some(issue_id) => {
                    row.agent_id == Some(agent_id)
                        || load_company_issue(state, company_id, issue_id)
                            .await?
                            .is_some_and(|issue| issue.assignee_agent_id == Some(agent_id))
                }
            };
            if allowed {
                visible.push(row);
            }
        }
        rows = visible;
    }
    let events: Vec<Value> = rows.iter().map(tool_call_event_json).collect();

    let mut issue_ids: Vec<Uuid> = Vec::new();
    for row in &rows {
        if let Some(issue_id) = row.issue_id
            && !issue_ids.contains(&issue_id)
        {
            issue_ids.push(issue_id);
        }
    }
    let mut issues = serde_json::Map::new();
    for issue_id in &issue_ids {
        if let Some(issue) = load_company_issue(state, company_id, *issue_id).await? {
            issues.insert(
                issue_id.to_string(),
                json!({
                    "identifier": issue.identifier.clone().unwrap_or_else(|| issue_id.to_string()),
                    "title": issue.title,
                }),
            );
        }
    }

    let mut request_ids: Vec<Uuid> = Vec::new();
    for row in &rows {
        if let Some(request_id) = row.action_request_id
            && !request_ids.contains(&request_id)
        {
            request_ids.push(request_id);
        }
    }
    let mut action_requests = serde_json::Map::new();
    for request_id in &request_ids {
        let Some(request) = state
            .store
            .get_action_request_in_company(company_id, *request_id)
            .await
            .map_err(GatewayHttpError::from)?
        else {
            continue;
        };
        let resolver_display_name = if let Some(agent_id) = request.resolved_by_agent_id {
            match state.store.get_agent(agent_id).await {
                Ok(agent) if agent.company_id == company_id => agent.name,
                _ => agent_id.to_string(),
            }
        } else if let Some(user_id) = request.resolved_by_user_id.as_deref() {
            crate::routes_tool_gateway_execution::user_fallback_name(user_id)
        } else {
            String::new()
        };
        action_requests.insert(
            request_id.to_string(),
            json!({
                "status": request.status,
                "resolverDisplayName": if resolver_display_name.is_empty() { Value::Null } else { Value::String(resolver_display_name) },
                "resolvedByAgentId": request.resolved_by_agent_id,
                "resolvedByUserId": request.resolved_by_user_id,
            }),
        );
    }

    let lifecycle_events = list_lifecycle_events(state, company_id, connection.id, limit).await?;

    Ok(json!({
        "connectionId": connection.id.to_string(),
        "events": events,
        "lifecycleEvents": lifecycle_events,
        "issues": Value::Object(issues),
        "actionRequests": Value::Object(action_requests),
    }))
}

/// TS `listConnectionLifecycleEvents` (tool-connection-activity.ts)
/// restricted to one connection: activity rows mapped by
/// lifecycle type plus quarantine audit rows, merged desc,
/// capped at limit, with actor display names.
async fn list_lifecycle_events(
    state: &AppState,
    company_id: Uuid,
    connection_id: Uuid,
    limit: i64,
) -> GatewayResult<Vec<Value>> {
    struct Pending {
        id: String,
        type_name: &'static str,
        actor_type: String,
        actor_id: Option<String>,
        agent_id: Option<Uuid>,
        details: Option<Value>,
        created_at: String,
    }
    let mut pending: Vec<Pending> = Vec::new();
    let activity_rows = state
        .store
        .list_audit_lifecycle_activity(
            company_id,
            &crate::routes_tool_gateway_execution::LIFECYCLE_ACTIONS.map(str::to_owned),
            Some(&[connection_id]),
            None,
            None,
            limit,
        )
        .await
        .map_err(GatewayHttpError::from)?;
    for row in activity_rows {
        let Some(type_name) =
            crate::routes_tool_gateway_execution::lifecycle_type(&row.action, row.details.as_ref())
        else {
            continue;
        };
        pending.push(Pending {
            id: row.id,
            type_name,
            actor_type: row.actor_type,
            actor_id: row.actor_id,
            agent_id: row.agent_id,
            details: row.details,
            created_at: row.created_at,
        });
    }
    let quarantine_rows = state
        .store
        .list_audit_lifecycle_quarantine(company_id, Some(&[connection_id]), None, None, limit)
        .await
        .map_err(GatewayHttpError::from)?;
    for row in quarantine_rows {
        let count = row
            .details
            .as_ref()
            .and_then(|d| d.get("quarantinedCount"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let count_value = if count.is_finite() && count.fract() == 0.0 {
            json!(count as i64)
        } else if count.is_finite() {
            json!(count)
        } else {
            json!(0)
        };
        pending.push(Pending {
            id: row.id,
            type_name: "actions_quarantined",
            actor_type: row.actor_type,
            actor_id: row.actor_id,
            agent_id: None,
            details: Some(json!({ "count": count_value })),
            created_at: row.created_at,
        });
    }
    pending.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    pending.truncate(limit.max(0) as usize);
    let mut out: Vec<Value> = Vec::new();
    for item in pending {
        let actor_display_name = lifecycle_display_name(
            state,
            company_id,
            &item.actor_type,
            item.actor_id.as_deref(),
            item.agent_id,
        )
        .await?;
        out.push(json!({
            "id": item.id,
            "connectionId": connection_id.to_string(),
            "type": item.type_name,
            "actorType": item.actor_type,
            "actorId": item.actor_id,
            "agentId": item.agent_id,
            "details": item.details,
            "createdAt": item.created_at,
            "actorDisplayName": actor_display_name,
        }));
    }
    Ok(out)
}

async fn lifecycle_display_name(
    state: &AppState,
    company_id: Uuid,
    actor_type: &str,
    actor_id_raw: Option<&str>,
    agent_id: Option<Uuid>,
) -> GatewayResult<Option<String>> {
    if let Some(agent_id) = agent_id {
        return Ok(match state.store.get_agent(agent_id).await {
            Ok(agent) if agent.company_id == company_id => Some(agent.name),
            _ => None,
        });
    }
    if actor_type == "agent"
        && let Some(raw) = actor_id_raw
        && let Ok(agent_id) = Uuid::parse_str(raw)
    {
        return Ok(match state.store.get_agent(agent_id).await {
            Ok(agent) if agent.company_id == company_id => Some(agent.name),
            _ => None,
        });
    }
    if actor_type == "user"
        && let Some(user_id) = actor_id_raw
    {
        if user_id == "board" {
            return Ok(Some("The board".to_owned()));
        }
        return Ok(Some(
            crate::routes_tool_gateway_execution::user_fallback_name(user_id),
        ));
    }
    Ok(None)
}

// -- apps attention (step 6) --------------------------------

fn attention_health(status: &str) -> bool {
    matches!(status, "degraded" | "failed" | "error" | "missing_secret")
}

async fn apps_attention_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(company_raw): Path<String>,
) -> Response {
    render_gateway_result(
        apps_attention_inner(&state, &actor, &company_raw).await,
        |value| Json(value).into_response(),
    )
}

pub(crate) async fn apps_attention_inner(
    state: &AppState,
    actor: &Actor,
    company_raw: &str,
) -> GatewayResult<Value> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required").into());
    }
    let Some(company_id) = Uuid::parse_str(company_raw).ok() else {
        return Err(ApiError::not_found("resource not found".to_owned()).into());
    };
    actor
        .require_company(company_id)
        .map_err(|e| masked(e, "resource not found"))
        .map_err(GatewayHttpError::from)?;
    let generated_at = crate::routes_tool_gateway_execution::rfc3339(OffsetDateTime::now_utc());

    let mut connections = state
        .store
        .list_tool_connections(company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    connections.retain(|c| c.status != "archived");
    connections.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    // Plan U5 agent visibility approximation: draft connections
    // are hidden from agents unless they created them.
    if let Actor::Agent { agent_id, .. } = actor {
        let agent_id = *agent_id;
        connections.retain(|c| c.status != "draft" || c.created_by_agent_id == Some(agent_id));
    }

    let catalog = state
        .store
        .list_company_catalog_entries(company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let mut quarantined_by_connection: HashMap<Uuid, usize> = HashMap::new();
    for entry in &catalog {
        if entry.status == "quarantined" {
            *quarantined_by_connection
                .entry(entry.connection_id)
                .or_default() += 1;
        }
    }
    let active_catalog: Vec<&paperclip_db::ToolCatalogEntryRow> =
        catalog.iter().filter(|e| e.status == "active").collect();

    let pending_requests = state
        .store
        .list_action_requests(
            company_id,
            &crate::services::authorization::require_read_scope(actor)?,
            "pending",
        )
        .await
        .map_err(GatewayHttpError::from)?;
    let mut pending_by_connection: HashMap<Uuid, usize> = HashMap::new();
    let mut invocation_connection_cache: HashMap<Uuid, Option<Uuid>> = HashMap::new();
    for request in &pending_requests {
        if request.signed_arguments.is_none() {
            continue;
        }
        let connection_id = match invocation_connection_cache.get(&request.invocation_id) {
            Some(cached) => *cached,
            None => {
                let fetched = state
                    .store
                    .get_invocation_in_company(company_id, request.invocation_id)
                    .await
                    .map_err(GatewayHttpError::from)?
                    .and_then(|inv| inv.connection_id);
                invocation_connection_cache.insert(request.invocation_id, fetched);
                fetched
            }
        };
        if let Some(connection_id) = connection_id {
            *pending_by_connection.entry(connection_id).or_default() += 1;
        }
    }

    // Profile pending-new-tools per connection (TS
    // pendingNewToolsForProfile over the active catalog).
    let profiles = state
        .store
        .list_tool_profiles(company_id)
        .await
        .map_err(GatewayHttpError::from)?;
    let catalog_by_id: HashMap<Uuid, &paperclip_db::ToolCatalogEntryRow> =
        catalog.iter().map(|e| (e.id, e)).collect();
    let mut pending_profiles_by_connection: HashMap<Uuid, HashMap<Uuid, (String, usize)>> =
        HashMap::new();
    for profile in &profiles {
        let entries = state
            .store
            .list_profile_entries(profile.id)
            .await
            .map_err(GatewayHttpError::from)?;
        let pending =
            pending_new_tools_for_profile(profile, &entries, &active_catalog, &catalog_by_id);
        for tool in pending {
            let per_profile = pending_profiles_by_connection
                .entry(tool.connection_id)
                .or_default();
            let entry = per_profile
                .entry(profile.id)
                .or_insert_with(|| (profile.name.clone(), 0));
            entry.1 += 1;
        }
    }

    let mut apps: Vec<Value> = Vec::new();
    for connection in &connections {
        let health_needs_attention = attention_health(&connection.health_status);
        let quarantined_count = quarantined_by_connection
            .get(&connection.id)
            .copied()
            .unwrap_or(0);
        let pending_count = pending_by_connection
            .get(&connection.id)
            .copied()
            .unwrap_or(0);
        let mut new_tools_profiles: Vec<Value> = pending_profiles_by_connection
            .get(&connection.id)
            .map(|per_profile| {
                per_profile
                    .iter()
                    .map(|(profile_id, (name, count))| {
                        json!({
                            "profileId": profile_id.to_string(),
                            "profileName": name,
                            "pendingCount": count,
                        })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        new_tools_profiles.sort_by(|a, b| {
            let ca = a["pendingCount"].as_u64().unwrap_or(0);
            let cb = b["pendingCount"].as_u64().unwrap_or(0);
            cb.cmp(&ca).then_with(|| {
                a["profileName"]
                    .as_str()
                    .unwrap_or("")
                    .cmp(b["profileName"].as_str().unwrap_or(""))
            })
        });
        let new_tools_count: usize = new_tools_profiles
            .iter()
            .map(|p| p["pendingCount"].as_u64().unwrap_or(0) as usize)
            .sum();
        let mut reasons: Vec<Value> = Vec::new();
        if health_needs_attention {
            reasons.push(json!("health"));
        }
        if quarantined_count > 0 {
            reasons.push(json!("quarantined_catalog_entries"));
        }
        if pending_count > 0 {
            reasons.push(json!("pending_action_requests"));
        }
        if new_tools_count > 0 {
            reasons.push(json!("profile_new_tools"));
        }
        if reasons.is_empty() {
            continue;
        }
        apps.push(json!({
            "connection": crate::routes_tool_connections::connection_json(connection),
            "healthNeedsAttention": health_needs_attention,
            "quarantinedCatalogEntryCount": quarantined_count,
            "pendingActionRequestCount": pending_count,
            "newToolsPendingReviewCount": new_tools_count,
            "newToolsPendingProfiles": new_tools_profiles,
            "reasons": reasons,
        }));
    }

    let distinct_profiles: std::collections::HashSet<String> = apps
        .iter()
        .flat_map(|app| {
            app["newToolsPendingProfiles"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|p| p["profileId"].as_str().map(str::to_owned))
        .collect();
    let sum_field = |field: &str| -> usize {
        apps.iter()
            .map(|app| app[field].as_u64().unwrap_or(0) as usize)
            .sum()
    };
    Ok(json!({
        "generatedAt": generated_at,
        "apps": apps,
        "totals": {
            "connections": apps.len(),
            "health": apps.iter().filter(|a| a["healthNeedsAttention"] == true).count(),
            "quarantinedCatalogEntries": sum_field("quarantinedCatalogEntryCount"),
            "pendingActionRequests": sum_field("pendingActionRequestCount"),
            "newToolsPendingReview": sum_field("newToolsPendingReviewCount"),
            "newToolsPendingProfiles": distinct_profiles.len(),
        },
    }))
}

struct PendingTool {
    connection_id: Uuid,
}

/// TS `pendingNewToolsForProfile` (profiles/projection.ts:218)
/// over the active catalog: deny-default active profiles only,
/// first-seen after the review watermark, covered by an
/// include entry's application/connection scope, and not
/// explicitly matched by any entry selector.
fn pending_new_tools_for_profile(
    profile: &paperclip_db::ToolProfileRow,
    entries: &[paperclip_db::ToolProfileEntryRow],
    active_catalog: &[&paperclip_db::ToolCatalogEntryRow],
    catalog_by_id: &HashMap<Uuid, &paperclip_db::ToolCatalogEntryRow>,
) -> Vec<PendingTool> {
    if profile.status != "active" || profile.default_action != "deny" {
        return Vec::new();
    }
    let watermark = profile
        .new_tools_reviewed_at
        .clone()
        .unwrap_or_else(|| profile.created_at.clone());
    let mut covered_applications: std::collections::HashSet<Option<Uuid>> =
        std::collections::HashSet::new();
    let mut covered_connections: std::collections::HashSet<Option<Uuid>> =
        std::collections::HashSet::new();
    for entry in entries {
        if entry.effect != "include" {
            continue;
        }
        match entry.selector_type.as_str() {
            "application" => {
                covered_applications.insert(entry.application_id);
            }
            "connection" => {
                covered_connections.insert(entry.connection_id);
            }
            "catalog_entry" => {
                if let Some(scoped_id) = entry.catalog_entry_id
                    && let Some(scoped) = catalog_by_id.get(&scoped_id)
                {
                    covered_connections.insert(Some(scoped.connection_id));
                    covered_applications.insert(scoped.application_id);
                }
            }
            _ => {}
        }
    }
    if covered_applications.is_empty() && covered_connections.is_empty() {
        return Vec::new();
    }
    let mut matched_applications: std::collections::HashSet<Option<Uuid>> =
        std::collections::HashSet::new();
    let mut matched_connections: std::collections::HashSet<Option<Uuid>> =
        std::collections::HashSet::new();
    let mut matched_catalog_ids: std::collections::HashSet<Option<Uuid>> =
        std::collections::HashSet::new();
    let mut matched_tool_names: std::collections::HashSet<Option<String>> =
        std::collections::HashSet::new();
    let mut matched_risks: std::collections::HashSet<Option<String>> =
        std::collections::HashSet::new();
    for entry in entries {
        match entry.selector_type.as_str() {
            "application" => {
                matched_applications.insert(entry.application_id);
            }
            "connection" => {
                matched_connections.insert(entry.connection_id);
            }
            "catalog_entry" => {
                matched_catalog_ids.insert(entry.catalog_entry_id);
            }
            "tool_name" => {
                matched_tool_names.insert(entry.tool_name.clone());
            }
            "risk_level" => {
                matched_risks.insert(entry.risk_level.clone());
            }
            _ => {}
        }
    }
    let mut out: Vec<PendingTool> = Vec::new();
    for catalog_entry in active_catalog {
        if catalog_entry.first_seen_at.as_str() <= watermark.as_str() {
            continue;
        }
        if !covered_applications.contains(&catalog_entry.application_id)
            && !covered_connections.contains(&Some(catalog_entry.connection_id))
        {
            continue;
        }
        let explicitly_reviewed = matched_applications.contains(&catalog_entry.application_id)
            || matched_connections.contains(&Some(catalog_entry.connection_id))
            || matched_catalog_ids.contains(&Some(catalog_entry.id))
            || matched_tool_names.contains(&Some(catalog_entry.tool_name.clone()))
            || matched_risks.contains(&Some(catalog_entry.risk_level.clone()));
        if explicitly_reviewed {
            continue;
        }
        out.push(PendingTool {
            connection_id: catalog_entry.connection_id,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{Actor, BoardSource};
    use crate::routes_access::can_assign_agent;
    use paperclip_db::Store;
    use paperclip_domain::{AdapterType, AgentRole};
    use serde_json::json;
    use uuid::Uuid;

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-connection-views-test-{}-{}",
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

    fn board_actor(user_id: Uuid, instance_admin: bool) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin,
            memberships: Vec::new(),
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    fn board_actor_in(user_id: Uuid, instance_admin: bool, company_id: Uuid) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::Session,
            company_scope: None,
            instance_admin,
            memberships: vec![company_id],
            read_only_companies: Vec::new(),
            read_only: false,
            restricted_key: false,
        }
    }

    async fn seed_agent_named(state: &AppState, cid: Uuid, name: &str) -> Uuid {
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

    #[tokio::test]
    async fn can_assign_agent_scoped_grants() {
        let state = local_state().await;
        let cid = state
            .store
            .create_company("Company W23A", "GW23A")
            .await
            .expect("company")
            .id;
        let manager = seed_agent_named(&state, cid, "Manager").await;
        let child = seed_agent_named(&state, cid, "Child").await;
        let grandchild = seed_agent_named(&state, cid, "Grandchild").await;
        let outsider = seed_agent_named(&state, cid, "Outsider").await;
        for (agent, parent) in [(child, manager), (grandchild, child)] {
            sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
                .bind(parent.to_string())
                .bind(agent.to_string())
                .execute(state.store.pool())
                .await
                .expect("reports_to");
        }
        let user = Uuid::new_v4();
        let actor = board_actor(user, false);
        let set_grants = |grants: Vec<(String, Option<serde_json::Value>)>| {
            let state = state.clone();
            async move {
                state
                    .store
                    .set_principal_grants(cid, "user", &user.to_string(), &grants, None)
                    .await
                    .expect("grants");
            }
        };

        // No grants -> deny.
        assert!(
            !can_assign_agent(&state, &actor, cid, child)
                .await
                .expect("decide")
        );

        // Unscoped broad grant -> allow anyone.
        set_grants(vec![("tasks:assign".to_owned(), None)]).await;
        assert!(
            can_assign_agent(&state, &actor, cid, outsider)
                .await
                .expect("decide")
        );

        // Broad grant with assignee list -> only listed.
        set_grants(vec![(
            "tasks:assign".to_owned(),
            Some(json!({ "assigneeAgentIds": [child.to_string()] })),
        )])
        .await;
        assert!(
            can_assign_agent(&state, &actor, cid, child)
                .await
                .expect("decide")
        );
        assert!(
            !can_assign_agent(&state, &actor, cid, grandchild)
                .await
                .expect("decide")
        );
        assert!(
            !can_assign_agent(&state, &actor, cid, manager)
                .await
                .expect("decide")
        );

        // Structured scope grant over a subtree -> root + descendants.
        set_grants(vec![(
            "tasks:assign_scope".to_owned(),
            Some(json!({ "subtreeRootAgentId": manager.to_string() })),
        )])
        .await;
        assert!(
            can_assign_agent(&state, &actor, cid, manager)
                .await
                .expect("decide")
        );
        assert!(
            can_assign_agent(&state, &actor, cid, child)
                .await
                .expect("decide")
        );
        assert!(
            can_assign_agent(&state, &actor, cid, grandchild)
                .await
                .expect("decide")
        );
        assert!(
            !can_assign_agent(&state, &actor, cid, outsider)
                .await
                .expect("decide")
        );

        // tasks:assign_scope with null scope -> structured required, deny.
        set_grants(vec![("tasks:assign_scope".to_owned(), None)]).await;
        assert!(
            !can_assign_agent(&state, &actor, cid, child)
                .await
                .expect("decide")
        );

        // Project-constrained broad grant -> deny assignee-only request.
        set_grants(vec![(
            "tasks:assign".to_owned(),
            Some(json!({ "projectId": Uuid::new_v4().to_string() })),
        )])
        .await;
        assert!(
            !can_assign_agent(&state, &actor, cid, child)
                .await
                .expect("decide")
        );

        // Instance admin bypass -> allow with no grants.
        set_grants(vec![]).await;
        let admin = board_actor(user, true);
        assert!(
            can_assign_agent(&state, &admin, cid, outsider)
                .await
                .expect("decide")
        );
    }

    // -- step 1 helpers --------------------------------------

    use axum::Router as AxumRouter;
    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode as HttpStatus};
    use serde_json::Value as JsonValue;
    use std::net::SocketAddr;
    use tower::ServiceExt;

    const SEED_AT: &str = "2026-01-01T00:00:00.000Z";

    async fn local_router(state: AppState) -> AxumRouter {
        AxumRouter::new().merge(routes()).with_state(state.clone())
    }

    async fn send(router: AxumRouter, request: Request<Body>) -> (HttpStatus, JsonValue) {
        let response = router.oneshot(request).await.expect("response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("body");
        let value = if bytes.is_empty() {
            JsonValue::Null
        } else {
            serde_json::from_slice(&bytes).expect("json body")
        };
        (status, value)
    }

    fn peer_request(method: Method, path: &str, peer_ip: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::empty())
            .expect("request");
        let addr: SocketAddr = format!("{peer_ip}:48123").parse().expect("addr");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        request
    }

    async fn seed_company(state: &AppState, prefix: &str) -> Uuid {
        state
            .store
            .create_company(&format!("Company {prefix}"), prefix)
            .await
            .expect("company")
            .id
    }

    async fn set_agent_status(state: &AppState, agent: Uuid, status: &str) {
        sqlx::query("UPDATE agents SET status = ? WHERE id = ?")
            .bind(status)
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("status");
    }

    async fn set_reports_to(state: &AppState, agent: Uuid, parent: Uuid) {
        sqlx::query("UPDATE agents SET reports_to = ? WHERE id = ?")
            .bind(parent.to_string())
            .bind(agent.to_string())
            .execute(state.store.pool())
            .await
            .expect("reports_to");
    }

    async fn seed_connection(state: &AppState, cid: Uuid, app_key: &str) -> Uuid {
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(app_key.to_owned()),
                    name: format!("App {app_key}"),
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
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, transport, status, enabled, created_at, updated_at) VALUES (?, ?, ?, 'Conn', ?, 'mcp_remote', 'active', 1, ?, ?)",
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
        conn_id
    }

    async fn seed_catalog_entry(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        tool_slug: &str,
    ) -> String {
        let app_id: String =
            sqlx::query_scalar("SELECT application_id FROM tool_connections WHERE id = ?")
                .bind(conn.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("app id");
        let app_key: Option<String> =
            sqlx::query_scalar("SELECT application_key FROM tool_applications WHERE id = ?")
                .bind(&app_id)
                .fetch_one(state.store.pool())
                .await
                .expect("app key");
        let key = app_key.expect("key");
        let entry_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, name, tool_name, description, input_schema, risk_level, version_hash, first_seen_at, last_seen_at, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, 'Desc', '{\"type\":\"object\",\"properties\":{}}', 'write', 'vh1', ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(cid.to_string())
        .bind(&app_id)
        .bind(conn.to_string())
        .bind(tool_slug.replace('-', "_"))
        .bind(tool_slug.replace('-', "_"))
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        format!(
            "mcp.{key}-{}:{tool_slug}",
            conn.simple().to_string()[..8].to_owned()
        )
    }

    #[tokio::test]
    async fn test_agents_list_filters_status_and_depth() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23B").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let manager = seed_agent_named(&state, cid, "Manager").await;
        let child = seed_agent_named(&state, cid, "Child").await;
        let terminated = seed_agent_named(&state, cid, "Old").await;
        let pending = seed_agent_named(&state, cid, "Pend").await;
        set_agent_status(&state, manager, "active").await;
        set_agent_status(&state, child, "idle").await;
        set_agent_status(&state, terminated, "terminated").await;
        set_agent_status(&state, pending, "pending_approval").await;
        set_reports_to(&state, child, manager).await;

        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router,
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/test-agents"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        let agents = body["agents"].as_array().expect("agents");
        let ids: Vec<&str> = agents
            .iter()
            .map(|a| a["id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, vec![manager.to_string(), child.to_string()], "{body}");
        assert_eq!(agents[0]["orgDepth"], 0);
        assert_eq!(agents[1]["orgDepth"], 1);
        assert_eq!(agents[0]["status"], "active");
        assert!(agents[0].get("effectiveAccess").is_none());
    }

    #[tokio::test]
    async fn test_agents_cross_company_and_missing_mask_identically() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23C").await;
        let other = seed_company(&state, "GW23D").await;
        let foreign_conn = seed_connection(&state, other, "foreignapp").await;
        // Regular member board (not local-implicit): foreign and
        // missing connections mask to the identical 404.
        let actor = board_actor_in(Uuid::new_v4(), false, cid);
        let foreign = list_test_agents_inner(&state, &actor, &foreign_conn.to_string())
            .await
            .expect_err("foreign masked");
        let missing = Uuid::now_v7();
        let absent = list_test_agents_inner(&state, &actor, &missing.to_string())
            .await
            .expect_err("missing masked");
        assert_eq!(foreign.status, HttpStatus::NOT_FOUND);
        assert_eq!(foreign.status, absent.status);
        assert_eq!(foreign.message, absent.message);
        assert_eq!(foreign.message, "Tool connection not found");
    }

    #[tokio::test]
    async fn test_agents_scoped_grant_filter_and_access_summary() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23E").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let manager = seed_agent_named(&state, cid, "Manager").await;
        let child = seed_agent_named(&state, cid, "Child").await;
        set_agent_status(&state, manager, "active").await;
        set_agent_status(&state, child, "active").await;
        set_reports_to(&state, child, manager).await;
        let send_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        let delete_name = seed_catalog_entry(&state, cid, conn, "delete-file").await;

        let user = Uuid::new_v4();
        state
            .store
            .set_principal_grants(
                cid,
                "user",
                &user.to_string(),
                &[
                    ("tools:use".to_owned(), None),
                    (
                        "tasks:assign_scope".to_owned(),
                        Some(json!({ "assigneeAgentIds": [child.to_string()] })),
                    ),
                ],
                None,
            )
            .await
            .expect("grants");
        let actor = board_actor_in(user, false, cid);

        // List: only the scoped child.
        let body = list_test_agents_inner(&state, &actor, &conn.to_string())
            .await
            .expect("list");
        let agents = body["agents"].as_array().expect("agents");
        assert_eq!(agents.len(), 1, "{body}");
        assert_eq!(agents[0]["id"], child.to_string());

        // Access for the manager -> 403.
        let err = test_agent_access_inner(&state, &actor, &conn.to_string(), &manager.to_string())
            .await
            .expect_err("manager access denied");
        assert_eq!(err.status, HttpStatus::FORBIDDEN);
        assert_eq!(err.message, "This agent is not available for testing");

        // Profile include for both tools + block policy on delete.
        let profile_id = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: "test-access".to_owned(),
                    name: "test-access".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![
                        paperclip_db::NewToolProfileEntry {
                            selector_type: "tool_name".to_owned(),
                            effect: "include".to_owned(),
                            application_id: None,
                            connection_id: None,
                            catalog_entry_id: None,
                            tool_name: Some(send_name.clone()),
                            risk_level: None,
                            conditions: None,
                        },
                        paperclip_db::NewToolProfileEntry {
                            selector_type: "tool_name".to_owned(),
                            effect: "include".to_owned(),
                            application_id: None,
                            connection_id: None,
                            catalog_entry_id: None,
                            tool_name: Some(delete_name.clone()),
                            risk_level: None,
                            conditions: None,
                        },
                    ],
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
                &child.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("binding");
        // Entry rows scoped to this connection so lastChanged sees them.
        sqlx::query("UPDATE tool_profile_entries SET connection_id = ? WHERE profile_id = ?")
            .bind(conn.to_string())
            .bind(profile_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("entry scope");
        let policy = state
            .store
            .create_policy(
                cid,
                &paperclip_db::NewToolPolicy {
                    name: "BlockDelete23".to_owned(),
                    description: None,
                    policy_type: "block".to_owned(),
                    priority: 1,
                    enabled: true,
                    selectors: json!({ "toolName": delete_name.clone() }),
                    conditions: None,
                    config: None,
                    created_by_agent_id: Some(manager),
                    created_by_user_id: None,
                },
            )
            .await
            .expect("policy");
        sqlx::query(
            "UPDATE tool_policies SET updated_at = '2999-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(policy.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("policy stamp");

        let inv_before: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_invocations WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("invocations");
        let body = test_agent_access_inner(&state, &actor, &conn.to_string(), &child.to_string())
            .await
            .expect("access");
        let access = &body["access"];
        assert_eq!(access["connectionId"], conn.to_string());
        assert_eq!(access["toolCount"], 2, "{access}");
        assert_eq!(access["allowedCount"], 1, "{access}");
        assert_eq!(access["askFirstCount"], 0, "{access}");
        assert_eq!(access["offCount"], 1, "{access}");
        let tools = access["tools"].as_array().expect("tools");
        let by_name: std::collections::HashMap<&str, &JsonValue> = tools
            .iter()
            .map(|t| (t["toolName"].as_str().expect("tool"), t))
            .collect();
        assert_eq!(by_name["send_email"]["decision"], "allowed", "{access}");
        assert_eq!(by_name["delete_file"]["decision"], "off", "{access}");
        assert!(by_name["delete_file"].get("effectiveProfileIds").is_none());
        assert_eq!(access["lastChangedByAgentId"], manager.to_string());
        assert_eq!(access["lastChangedByName"], "Manager");
        assert_eq!(access["lastChangedAt"], "2999-01-01T00:00:00.000Z");

        // Read-only: no invocations written by the summary.
        let inv_after: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM tool_invocations WHERE company_id = ?")
                .bind(cid.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("invocations");
        assert_eq!(inv_before, inv_after);
    }

    // -- step 2 helpers --------------------------------------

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

    async fn seed_simple_policy(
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

    fn post_json(path: &str, body: JsonValue) -> Request<Body> {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .expect("request");
        let addr: SocketAddr = "127.0.0.1:48123".parse().expect("addr");
        request
            .extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        request
    }

    async fn latest_invocation(
        state: &AppState,
        cid: Uuid,
        tool: &str,
    ) -> paperclip_db::ToolInvocationRow {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT id FROM tool_invocations WHERE company_id = ? AND tool_name = ? ORDER BY created_at DESC, id DESC",
        )
        .bind(cid.to_string())
        .bind(tool)
        .fetch_all(state.store.pool())
        .await
        .expect("invocations");
        let id = Uuid::parse_str(&rows[0]).expect("uuid");
        state
            .store
            .get_invocation_in_company(cid, id)
            .await
            .expect("invocation lookup")
            .expect("invocation row")
    }

    #[tokio::test]
    async fn test_call_is_tried_and_attributed() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23F").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        set_agent_status(&state, target, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let send_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        seed_include_profile(&state, cid, target, "tc-allow", &send_name).await;
        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router,
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": target.to_string(), "toolName": send_name, "parameters": { "to": "a@b.c" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["decision"], "allowed");
        let refused = "mcp_remote_endpoint_refused";
        assert_eq!(body["error"]["reasonCode"], refused);
        let invocation = latest_invocation(&state, cid, &send_name).await;
        assert_eq!(invocation.actor_type, "user");
        assert_eq!(invocation.agent_id, Some(target));
        assert_eq!(invocation.run_id, None);
        assert_eq!(invocation.issue_id, None);
        assert_eq!(invocation.connection_id, Some(conn));
        assert_eq!(invocation.gateway_id, None);
        assert_eq!(invocation.status, "failed");
        assert_eq!(invocation.error_code.as_deref(), Some(refused));
        let explanation = invocation.policy_explanation.expect("explanation");
        assert_eq!(explanation["testCall"], true);
        assert_eq!(body["invocationId"], invocation.id.to_string());
    }

    #[tokio::test]
    async fn test_call_unknown_tool_and_validation() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23G").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        set_agent_status(&state, target, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": target.to_string(), "toolName": "nope" }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::NOT_FOUND, "{body}");
        assert_eq!(body["reasonCode"], "tool_not_found");
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({}),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::BAD_REQUEST, "{body}");
        let (status, body) = send(
            router,
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": "junk", "toolName": "x" }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::BAD_REQUEST, "{body}");
    }

    #[tokio::test]
    async fn test_call_deny_off_envelope() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23H").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        set_agent_status(&state, target, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let delete_name = seed_catalog_entry(&state, cid, conn, "delete-file").await;
        seed_include_profile(&state, cid, target, "tc-deny", &delete_name).await;
        seed_simple_policy(&state, cid, "TcBlock", "block", &delete_name).await;
        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router,
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": target.to_string(), "toolName": delete_name, "parameters": { "path": "/tmp/x" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["decision"], "off");
        assert!(
            body["error"]["reasonCode"]
                .as_str()
                .is_some_and(|s| !s.is_empty()),
            "{body}"
        );
        let invocation = latest_invocation(&state, cid, &delete_name).await;
        assert_eq!(invocation.status, "denied");
    }

    #[tokio::test]
    async fn test_call_ask_first_and_status_poll() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23I").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        set_agent_status(&state, target, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let send_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        seed_include_profile(&state, cid, target, "tc-ask", &send_name).await;
        seed_simple_policy(&state, cid, "TcAsk", "require_approval", &send_name).await;
        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": target.to_string(), "toolName": send_name, "parameters": { "to": "a@b.c" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["decision"], "ask_first");
        let ar_id = body["actionRequestId"].as_str().expect("ar").to_owned();
        let ar = state
            .store
            .get_action_request_in_company(cid, Uuid::parse_str(&ar_id).expect("uuid"))
            .await
            .expect("ar lookup")
            .expect("ar row");
        assert!(ar.signed_arguments.is_some(), "signed");
        assert_eq!(ar.interaction_id, None);
        assert_eq!(ar.status, "pending");

        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/test-calls/{ar_id}"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["phase"], "waiting");
        assert_eq!(body["parameters"]["to"], "a@b.c");
        assert_eq!(body["durationMs"], Value::Null);
        assert!(body["requestedAt"].as_str().is_some_and(|s| !s.is_empty()));

        // Settle rejected -> phase denied.
        state
            .store
            .resolve_action_request(
                cid,
                ar.id,
                &paperclip_db::ActionRequestResolvePatch {
                    status: Some("rejected".to_owned()),
                    resolved_at: Some(Some("2026-01-02T00:00:00.000Z".to_owned())),
                    ..Default::default()
                },
            )
            .await
            .expect("resolve");
        state
            .store
            .update_invocation(
                cid,
                ar.invocation_id,
                &paperclip_db::InvocationPatch {
                    status: Some("denied".to_owned()),
                    ..Default::default()
                },
            )
            .await
            .expect("invocation patch");
        let (status, body) = send(
            router,
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/test-calls/{ar_id}"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["phase"], "denied");
        assert_eq!(body["resolvedAt"], "2026-01-02T00:00:00.000Z");
    }

    #[tokio::test]
    async fn test_call_finding4_scope_and_cross_connection() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23J").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        set_agent_status(&state, target, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let other_conn = seed_connection(&state, cid, "otherapp").await;
        let send_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        seed_include_profile(&state, cid, target, "tc-f4", &send_name).await;
        seed_simple_policy(&state, cid, "TcAsk4", "require_approval", &send_name).await;
        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/tool-connections/{conn}/test-calls"),
                json!({ "agentId": target.to_string(), "toolName": send_name, "parameters": { "to": "a@b.c" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        let ar_id = body["actionRequestId"].as_str().expect("ar").to_owned();

        // Cross-connection poll -> identical 404.
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{other_conn}/test-calls/{ar_id}"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::NOT_FOUND, "{body}");
        assert_eq!(body["reasonCode"], "action_request_not_found");

        // Board user with tools:use but no tasks:assign -> 403.
        let user = Uuid::new_v4();
        state
            .store
            .set_principal_grants(
                cid,
                "user",
                &user.to_string(),
                &[("tools:use".to_owned(), None)],
                None,
            )
            .await
            .expect("grants");
        let actor = board_actor_in(user, false, cid);
        let err = get_test_call_status_inner(&state, &actor, &conn.to_string(), &ar_id)
            .await
            .expect_err("finding4 deny");
        assert_eq!(err.status, HttpStatus::FORBIDDEN);
        assert_eq!(err.reason_code, "test_principal_access_denied");

        // Same user with scoped assign grant -> allowed.
        state
            .store
            .set_principal_grants(
                cid,
                "user",
                &user.to_string(),
                &[
                    ("tools:use".to_owned(), None),
                    (
                        "tasks:assign_scope".to_owned(),
                        Some(json!({ "assigneeAgentIds": [target.to_string()] })),
                    ),
                ],
                None,
            )
            .await
            .expect("grants2");
        let body = get_test_call_status_inner(&state, &actor, &conn.to_string(), &ar_id)
            .await
            .expect("status with grant");
        assert_eq!(body["phase"], "waiting");
    }

    // -- step 3 helpers --------------------------------------

    async fn connection_app_id(state: &AppState, conn: Uuid) -> Uuid {
        let raw: String =
            sqlx::query_scalar("SELECT application_id FROM tool_connections WHERE id = ?")
                .bind(conn.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("app id");
        Uuid::parse_str(&raw).expect("uuid")
    }

    async fn entry_id_by_tool(state: &AppState, cid: Uuid, tool: &str) -> Uuid {
        let raw: String = sqlx::query_scalar(
            "SELECT id FROM tool_catalog_entries WHERE company_id = ? AND tool_name = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(cid.to_string())
        .bind(tool)
        .fetch_one(state.store.pool())
        .await
        .expect("entry id");
        Uuid::parse_str(&raw).expect("uuid")
    }

    async fn entry_id_by_tool_and_conn(
        state: &AppState,
        cid: Uuid,
        conn: Uuid,
        tool: &str,
    ) -> Uuid {
        let raw: String = sqlx::query_scalar(
            "SELECT id FROM tool_catalog_entries WHERE company_id = ? AND connection_id = ? AND tool_name = ? ORDER BY created_at DESC, id DESC LIMIT 1",
        )
        .bind(cid.to_string())
        .bind(conn.to_string())
        .bind(tool)
        .fetch_one(state.store.pool())
        .await
        .expect("entry id");
        Uuid::parse_str(&raw).expect("uuid")
    }

    async fn seed_approved_action(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        conn: Uuid,
        gateway_tool_name: &str,
        hash: &str,
        status: &str,
    ) -> Uuid {
        let entry_id = entry_id_by_tool(state, cid, "send_email").await;
        let app_id = connection_app_id(state, conn).await;
        let invocation = state
            .store
            .insert_invocation(&paperclip_db::NewToolInvocation {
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
                application_id: Some(app_id),
                connection_id: Some(conn),
                catalog_entry_id: Some(entry_id),
                catalog_version_hash: Some("vh1".to_owned()),
                catalog_schema_hash: None,
                provider_type: Some("mcp_remote_http".to_owned()),
                application_key: None,
                upstream_tool_name: Some("send_email".to_owned()),
                risk_level: Some("write".to_owned()),
                tool_name: gateway_tool_name.to_owned(),
                arguments_hash: Some(hash.to_owned()),
                arguments_summary: None,
                policy_decision: Some("require_approval".to_owned()),
                matched_policy_ids: json!([]),
                policy_explanation: None,
                credential_scope_summary: None,
                header_policy_summary: None,
                approval_state: "approved".to_owned(),
                status: "succeeded".to_owned(),
                error_code: None,
                error_message: None,
                started_at: None,
                completed_at: None,
            })
            .await
            .expect("invocation");
        state
            .store
            .insert_action_request(&paperclip_db::NewToolActionRequest {
                company_id: cid,
                invocation_id: invocation.id,
                issue_id: None,
                status: status.to_owned(),
                canonical_arguments_hash: hash.to_owned(),
                canonical_arguments_summary: json!({}),
                requested_by_agent_id: Some(agent),
                requested_by_user_id: None,
                expires_at: None,
            })
            .await
            .expect("action request")
            .id
    }

    #[tokio::test]
    async fn trust_rule_promotion_threshold_exact_and_repeatable() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23K").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let gateway_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        let hash = "a".repeat(64);
        let ar_id =
            seed_approved_action(&state, cid, target, conn, &gateway_name, &hash, "approved").await;
        let router = local_router(state.clone()).await;
        let path = format!("/api/companies/{cid}/tools/action-requests/{ar_id}/trust-rule");

        // Default threshold 2 with one matching approval -> 422.
        let (status, body) = send(router.clone(), post_json(&path, json!({}))).await;
        assert_eq!(status, HttpStatus::UNPROCESSABLE_ENTITY, "{body}");
        // How many there are is not told: some may be on hidden tasks.
        let error = "Trust rule requires 2 matching approved actions in the final rule scope";
        assert_eq!(body["error"], error, "{body}");

        // Threshold 1 -> 201 exact-hash rule.
        let (status, body) = send(
            router.clone(),
            post_json(&path, json!({ "approvalThreshold": 1 })),
        )
        .await;
        assert_eq!(status, HttpStatus::CREATED, "{body}");
        assert_eq!(body["policyType"], "trust_rule");
        assert_eq!(
            body["config"]["trustRule"]["argumentFilters"]["exactHash"],
            hash
        );
        assert_eq!(body["config"]["trustRule"]["approvalThreshold"], 1);
        assert_eq!(body["selectors"]["toolName"], gateway_name);
        assert_eq!(body["selectors"]["agentId"], target.to_string());
        assert_eq!(body["selectors"]["connectionId"], conn.to_string());
        assert!(body["name"].as_str().expect("name").starts_with("Trust "));

        // Repeatable (no dedup).
        let (status, _body) =
            send(router, post_json(&path, json!({ "approvalThreshold": 1 }))).await;
        assert_eq!(status, HttpStatus::CREATED);
        let count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM tool_policies WHERE company_id = ? AND policy_type = 'trust_rule'",
        )
        .bind(cid.to_string())
        .fetch_one(state.store.pool())
        .await
        .expect("policies");
        assert_eq!(count, 2);
    }

    #[tokio::test]
    async fn trust_rule_promotion_selector_status_and_missing_422s() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23L").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let gateway_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        let hash = "b".repeat(64);
        let pending_ar =
            seed_approved_action(&state, cid, target, conn, &gateway_name, &hash, "pending").await;
        let approved_ar =
            seed_approved_action(&state, cid, target, conn, &gateway_name, &hash, "approved").await;
        let router = local_router(state.clone()).await;

        // Pending -> 422 status.
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/companies/{cid}/tools/action-requests/{pending_ar}/trust-rule"),
                json!({ "approvalThreshold": 1 }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Trust rules can only be created from approved or executed action requests"
        );

        // Selector value mismatch -> 422 exact-match.
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/companies/{cid}/tools/action-requests/{approved_ar}/trust-rule"),
                json!({ "approvalThreshold": 1, "selectors": { "toolName": "other" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("'toolName'"),
            "{body}"
        );

        // Unsupported selector key -> 422 unsupported.
        let (status, body) = send(
            router.clone(),
            post_json(
                &format!("/api/companies/{cid}/tools/action-requests/{approved_ar}/trust-rule"),
                json!({ "approvalThreshold": 1, "selectors": { "riskLevel": "write" } }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::UNPROCESSABLE_ENTITY, "{body}");
        assert!(
            body["error"]
                .as_str()
                .expect("error")
                .contains("Unsupported selector 'riskLevel'"),
            "{body}"
        );

        // Missing action request -> 404.
        let missing = Uuid::now_v7();
        let (status, body) = send(
            router,
            post_json(
                &format!("/api/companies/{cid}/tools/action-requests/{missing}/trust-rule"),
                json!({ "approvalThreshold": 1 }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Tool action request not found");
    }

    #[tokio::test]
    async fn trust_rule_promotion_action_gate_validation_and_guards() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23M").await;
        let target = seed_agent_named(&state, cid, "Target").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let gateway_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        let hash = "c".repeat(64);
        let ar_id =
            seed_approved_action(&state, cid, target, conn, &gateway_name, &hash, "approved").await;
        let approval = state
            .store
            .create_approval(
                cid,
                paperclip_domain::ApprovalType::RequestBoardApproval,
                Some(target),
                None,
                &json!({ "source": "tool_gateway" }),
            )
            .await
            .expect("approval");
        sqlx::query("UPDATE tool_action_requests SET approval_id = ? WHERE id = ?")
            .bind(approval.id.to_string())
            .bind(ar_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("approval stamp");
        let router = local_router(state.clone()).await;
        let path = format!("/api/companies/{cid}/tools/action-requests/{ar_id}/trust-rule");

        // Action mode with formal approval -> 422 gate.
        let (status, body) = send(
            router.clone(),
            post_json(
                &path,
                json!({ "argumentMode": "action", "approvalThreshold": 1 }),
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(
            body["error"],
            "Action-wide permission requires a human-approved agent connection action without a formal approval gate"
        );

        // Validation -> 400 with details.
        let (status, body) = send(
            router.clone(),
            post_json(&path, json!({ "priority": 99999 })),
        )
        .await;
        assert_eq!(status, HttpStatus::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Validation error");
        assert!(body["details"].is_array(), "{body}");
        let (status, _body) = send(
            router.clone(),
            post_json(&path, json!({ "argumentMode": "bogus" })),
        )
        .await;
        assert_eq!(status, HttpStatus::BAD_REQUEST);

        // Agent actor -> 403 authorized-operation message (inner).
        let agent_actor = Actor::Agent {
            agent_id: target,
            company_id: cid,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let err = create_trust_rule_route_inner(
            &state,
            &agent_actor,
            &cid.to_string(),
            &ar_id.to_string(),
            &json!({ "approvalThreshold": 1 }),
        )
        .await
        .expect_err("agent denied");
        assert_eq!(err.status, HttpStatus::FORBIDDEN);
        assert_eq!(
            err.message,
            "An authorized connection management operation is required"
        );

        // Viewer board -> 403 read-only (inner).
        let user = Uuid::new_v4();
        let mut viewer = board_actor_in(user, false, cid);
        if let Actor::Board {
            read_only_companies,
            ..
        } = &mut viewer
        {
            *read_only_companies = vec![cid];
        }
        let err = create_trust_rule_route_inner(
            &state,
            &viewer,
            &cid.to_string(),
            &ar_id.to_string(),
            &json!({ "approvalThreshold": 1 }),
        )
        .await
        .expect_err("viewer denied");
        assert_eq!(err.status, HttpStatus::FORBIDDEN);
    }

    // -- steps 4-6 helpers -----------------------------------

    async fn seed_run_row(state: &AppState, cid: Uuid, agent: Uuid) -> Uuid {
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, status, context_snapshot, created_at, updated_at) VALUES (?, ?, ?, 'company', 'running', '{}', ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(agent.to_string())
        .bind(SEED_AT)
        .bind(SEED_AT)
        .execute(state.store.pool())
        .await
        .expect("seed run");
        id
    }

    async fn seed_issue_row(state: &AppState, cid: Uuid, agent: Uuid, title: &str) -> Uuid {
        state
            .store
            .create_issue(
                cid,
                paperclip_db::NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: title.to_owned(),
                    description: None,
                    priority: paperclip_domain::IssuePriority::Medium,
                    assignee_agent_id: Some(agent),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue")
            .id
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_event_row(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        conn: Uuid,
        invocation_id: Option<Uuid>,
        event_type: &str,
        outcome: &str,
        decision: Option<&str>,
        tool: &str,
        issue_id: Option<Uuid>,
        action_request_id: Option<Uuid>,
        run_id: Option<Uuid>,
    ) -> Uuid {
        state
            .store
            .insert_call_event(&paperclip_db::NewToolCallEvent {
                company_id: cid,
                event_type: event_type.to_owned(),
                actor_type: "agent".to_owned(),
                actor_id: Some(agent.to_string()),
                agent_id: Some(agent),
                run_id,
                issue_id,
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
                action_request_id,
                runtime_slot_id: None,
                tool_name: Some(tool.to_owned()),
                decision: decision.map(str::to_owned),
                matched_policy_ids: json!([]),
                reason_code: Some("blocked_by_policy".to_owned()),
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
                error_message: Some("blocked by policy".to_owned()),
            })
            .await
            .expect("event")
            .id
    }

    async fn set_event_created(state: &AppState, event: Uuid, stamp: &str) {
        sqlx::query("UPDATE tool_call_events SET created_at = ? WHERE id = ?")
            .bind(stamp)
            .bind(event.to_string())
            .execute(state.store.pool())
            .await
            .expect("event stamp");
    }

    #[allow(clippy::too_many_arguments)]
    async fn seed_invocation_plain(
        state: &AppState,
        cid: Uuid,
        agent: Uuid,
        conn: Uuid,
        tool: &str,
        status: &str,
        policy_decision: Option<&str>,
        error_message: Option<&str>,
        run_id: Option<Uuid>,
    ) -> Uuid {
        state
            .store
            .insert_invocation(&paperclip_db::NewToolInvocation {
                company_id: cid,
                idempotency_key: None,
                actor_type: "agent".to_owned(),
                actor_id: Some(agent.to_string()),
                agent_id: Some(agent),
                issue_id: None,
                run_id,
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
                policy_decision: policy_decision.map(str::to_owned),
                matched_policy_ids: json!([]),
                policy_explanation: None,
                credential_scope_summary: None,
                header_policy_summary: None,
                approval_state: "not_required".to_owned(),
                status: status.to_owned(),
                error_code: (status == "denied").then(|| "blocked_by_policy".to_owned()),
                error_message: error_message.map(str::to_owned),
                started_at: None,
                completed_at: None,
            })
            .await
            .expect("invocation")
            .id
    }

    #[tokio::test]
    async fn run_decisions_shape_fence_and_agent_filter() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23N").await;
        let run_agent = seed_agent_named(&state, cid, "Runner").await;
        let other_agent = seed_agent_named(&state, cid, "Other").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let run_id = seed_run_row(&state, cid, run_agent).await;
        let denied_inv = seed_invocation_plain(
            &state,
            cid,
            run_agent,
            conn,
            "delete_file",
            "denied",
            Some("deny"),
            Some("blocked by policy"),
            Some(run_id),
        )
        .await;
        let allowed_inv = seed_invocation_plain(
            &state,
            cid,
            run_agent,
            conn,
            "send_email",
            "authorized",
            Some("allow"),
            None,
            Some(run_id),
        )
        .await;
        sqlx::query(
            "UPDATE tool_invocations SET created_at = '2026-01-01T00:00:00.000Z' WHERE id = ?",
        )
        .bind(denied_inv.to_string())
        .execute(state.store.pool())
        .await
        .expect("stamp");
        sqlx::query(
            "UPDATE tool_invocations SET created_at = '2026-01-02T00:00:00.000Z' WHERE id = ?",
        )
        .bind(allowed_inv.to_string())
        .execute(state.store.pool())
        .await
        .expect("stamp");
        let e_policy = seed_event_row(
            &state,
            cid,
            run_agent,
            conn,
            Some(denied_inv),
            "policy_decision",
            "denied",
            Some("deny"),
            "delete_file",
            None,
            None,
            Some(run_id),
        )
        .await;
        let e_denied = seed_event_row(
            &state,
            cid,
            run_agent,
            conn,
            Some(denied_inv),
            "call_denied",
            "denied",
            Some("deny"),
            "delete_file",
            None,
            None,
            Some(run_id),
        )
        .await;
        set_event_created(&state, e_policy, "2026-01-01T00:00:01.000Z").await;
        set_event_created(&state, e_denied, "2026-01-01T00:00:02.000Z").await;
        let pending_ar = state
            .store
            .insert_action_request(&paperclip_db::NewToolActionRequest {
                company_id: cid,
                invocation_id: allowed_inv,
                issue_id: None,
                status: "pending".to_owned(),
                canonical_arguments_hash: "h".repeat(64),
                canonical_arguments_summary: json!({}),
                requested_by_agent_id: Some(run_agent),
                requested_by_user_id: None,
                expires_at: None,
            })
            .await
            .expect("pending ar")
            .id;

        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/runs/{run_id}/decisions"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["runId"], run_id.to_string());
        let decisions = body["decisions"].as_array().expect("decisions");
        assert_eq!(decisions.len(), 2, "{body}");
        let by_invocation: std::collections::HashMap<String, &JsonValue> = decisions
            .iter()
            .map(|d| (d["invocation"]["id"].as_str().expect("id").to_owned(), d))
            .collect();
        let denied = by_invocation[&denied_inv.to_string()];
        assert_eq!(denied["decision"], "deny");
        assert_eq!(denied["outcome"], "denied");
        assert_eq!(denied["reasonCode"], "blocked_by_policy");
        assert_eq!(denied["denialReason"], "blocked by policy");
        assert_eq!(denied["pendingAction"], Value::Null);
        assert_eq!(denied["actionRequest"], Value::Null);
        assert_eq!(denied["auditEvents"].as_array().expect("events").len(), 2);
        let allowed = by_invocation[&allowed_inv.to_string()];
        assert_eq!(allowed["decision"], "allow");
        assert_eq!(allowed["denialReason"], Value::Null);
        assert_eq!(
            allowed["pendingAction"]["actionRequestId"],
            pending_ar.to_string()
        );

        // Missing run -> 404 Run not found.
        let missing = Uuid::now_v7();
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/runs/{missing}/decisions"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Run not found");

        // Agent filter: unrelated agent sees no decisions but runId survives.
        let agent_actor = Actor::Agent {
            agent_id: other_agent,
            company_id: cid,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let body = run_decisions_inner(&state, &agent_actor, &cid.to_string(), &run_id.to_string())
            .await
            .expect("agent decisions");
        assert_eq!(body["runId"], run_id.to_string());
        assert_eq!(body["decisions"].as_array().expect("decisions").len(), 0);
    }

    #[tokio::test]
    async fn connection_activity_shape_maps_and_agent_filter() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23O").await;
        let agent_a = seed_agent_named(&state, cid, "Agent A").await;
        let agent_b = seed_agent_named(&state, cid, "Agent B").await;
        set_agent_status(&state, agent_a, "active").await;
        let conn = seed_connection(&state, cid, "mailapp").await;
        let issue_id = seed_issue_row(&state, cid, agent_a, "Activity task").await;
        let gateway_name = seed_catalog_entry(&state, cid, conn, "send-email").await;
        let ar_id = seed_approved_action(
            &state,
            cid,
            agent_a,
            conn,
            &gateway_name,
            &"d".repeat(64),
            "approved",
        )
        .await;
        let ar_row = state
            .store
            .get_action_request_in_company(cid, ar_id)
            .await
            .expect("ar")
            .expect("ar row");
        let e1 = seed_event_row(
            &state,
            cid,
            agent_a,
            conn,
            Some(ar_row.invocation_id),
            "policy_decision",
            "success",
            Some("allow"),
            "send_email",
            Some(issue_id),
            Some(ar_id),
            None,
        )
        .await;
        let e2 = seed_event_row(
            &state,
            cid,
            agent_a,
            conn,
            Some(ar_row.invocation_id),
            "call_completed",
            "success",
            Some("allow"),
            "send_email",
            None,
            None,
            None,
        )
        .await;
        set_event_created(&state, e1, "2026-01-01T00:00:01.000Z").await;
        set_event_created(&state, e2, "2026-01-01T00:00:02.000Z").await;
        state
            .store
            .log_activity(
                cid,
                "agent",
                &agent_a.to_string(),
                "tool_app.connected",
                "tool_connection",
                &conn.to_string(),
                Some(agent_a),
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
                    details: json!({ "quarantinedCount": 2 }),
                },
            )
            .await
            .expect("quarantine audit");

        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/activity"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["connectionId"], conn.to_string());
        let events = body["events"].as_array().expect("events");
        assert_eq!(events.len(), 2, "{body}");
        assert_eq!(events[0]["eventType"], "call_completed");
        assert_eq!(events[1]["eventType"], "policy_decision");
        assert_eq!(
            body["issues"][issue_id.to_string()]["title"],
            "Activity task"
        );
        assert_eq!(
            body["actionRequests"][ar_id.to_string()]["status"],
            "approved"
        );
        assert_eq!(
            body["actionRequests"][ar_id.to_string()]["resolverDisplayName"],
            Value::Null
        );
        let lifecycle = body["lifecycleEvents"].as_array().expect("lifecycle");
        let types: Vec<&str> = lifecycle
            .iter()
            .map(|e| e["type"].as_str().expect("type"))
            .collect();
        assert!(types.contains(&"app_connected"), "{types:?}");
        assert!(types.contains(&"actions_quarantined"), "{types:?}");
        let connected = lifecycle
            .iter()
            .find(|e| e["type"] == "app_connected")
            .expect("connected");
        assert_eq!(connected["actorDisplayName"], "Agent A");
        assert_eq!(connected["connectionId"], conn.to_string());

        // Limit applies to both arrays.
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/tool-connections/{conn}/activity?limit=1"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        assert_eq!(body["events"].as_array().expect("events").len(), 1);
        assert_eq!(
            body["lifecycleEvents"].as_array().expect("lifecycle").len(),
            1
        );

        // Agent filter: other agent loses the issue-scoped event only.
        let agent_actor = Actor::Agent {
            agent_id: agent_b,
            company_id: cid,
            responsible_user_id: String::new(),
            run_id: None,
            relayed_human_user_id: None,
        };
        let body =
            connection_activity_inner(&state, &agent_actor, &conn.to_string(), &HashMap::new())
                .await
                .expect("agent activity");
        let events = body["events"].as_array().expect("events");
        assert_eq!(events.len(), 1, "{body}");
        assert_eq!(events[0]["eventType"], "call_completed");
        assert!(body["issues"].as_object().expect("issues").is_empty());
        let lifecycle = body["lifecycleEvents"].as_array().expect("lifecycle");
        assert_eq!(lifecycle.len(), 2, "{body}");
    }

    #[tokio::test]
    async fn apps_attention_reasons_totals_and_review_watermark() {
        let state = local_state().await;
        let cid = seed_company(&state, "GW23P").await;
        let target = seed_agent_named(&state, cid, "Target").await;

        // A: bad health.
        let conn_a = seed_connection(&state, cid, "appa").await;
        sqlx::query("UPDATE tool_connections SET health_status = 'degraded' WHERE id = ?")
            .bind(conn_a.to_string())
            .execute(state.store.pool())
            .await
            .expect("health");

        // B: quarantined catalog entry.
        let conn_b = seed_connection(&state, cid, "appb").await;
        let b_name = seed_catalog_entry(&state, cid, conn_b, "send-email").await;
        let b_entry = entry_id_by_tool(&state, cid, "send_email").await;
        sqlx::query("UPDATE tool_catalog_entries SET status = 'quarantined' WHERE id = ?")
            .bind(b_entry.to_string())
            .execute(state.store.pool())
            .await
            .expect("quarantine");
        let _ = b_name;

        // C: signed pending action request.
        let conn_c = seed_connection(&state, cid, "appc").await;
        let c_name = seed_catalog_entry(&state, cid, conn_c, "send-email").await;
        let pending_ar = seed_approved_action(
            &state,
            cid,
            target,
            conn_c,
            &c_name,
            &"e".repeat(64),
            "pending",
        )
        .await;
        sqlx::query("UPDATE tool_action_requests SET signed_arguments = 'sig' WHERE id = ?")
            .bind(pending_ar.to_string())
            .execute(state.store.pool())
            .await
            .expect("sign");

        // D: profile pending new tool (catalog-entry inclusion scope,
        // second entry first seen after the profile watermark).
        let conn_d = seed_connection(&state, cid, "appd").await;
        let d_existing = seed_catalog_entry(&state, cid, conn_d, "send-email").await;
        let d_existing_id = entry_id_by_tool_and_conn(&state, cid, conn_d, "send_email").await;
        let d_new_name = seed_catalog_entry(&state, cid, conn_d, "delete-file").await;
        let d_new_id = entry_id_by_tool_and_conn(&state, cid, conn_d, "delete_file").await;
        sqlx::query("UPDATE tool_catalog_entries SET first_seen_at = '2999-01-01T00:00:00.000Z' WHERE id = ?")
            .bind(d_new_id.to_string())
            .execute(state.store.pool())
            .await
            .expect("first seen");
        let profile = state
            .store
            .create_tool_profile(
                cid,
                &paperclip_db::NewToolProfile {
                    profile_key: "attention-profile".to_owned(),
                    name: "attention-profile".to_owned(),
                    description: None,
                    status: "active".to_owned(),
                    default_action: "deny".to_owned(),
                    metadata: json!({}),
                    entries: vec![paperclip_db::NewToolProfileEntry {
                        selector_type: "catalog_entry".to_owned(),
                        effect: "include".to_owned(),
                        application_id: None,
                        connection_id: None,
                        catalog_entry_id: Some(d_existing_id),
                        tool_name: None,
                        risk_level: None,
                        conditions: None,
                    }],
                },
            )
            .await
            .expect("profile");
        let _ = (d_existing, d_new_name);

        // E: archived with bad health -> excluded.
        let conn_e = seed_connection(&state, cid, "appe").await;
        sqlx::query("UPDATE tool_connections SET health_status = 'failed', status = 'archived' WHERE id = ?")
            .bind(conn_e.to_string())
            .execute(state.store.pool())
            .await
            .expect("archive");

        let router = local_router(state.clone()).await;
        let (status, body) = send(
            router.clone(),
            peer_request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/apps/attention"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        let apps = body["apps"].as_array().expect("apps");
        let by_conn: std::collections::HashMap<String, &JsonValue> = apps
            .iter()
            .map(|a| {
                (
                    a["connection"]["id"].as_str().expect("conn id").to_owned(),
                    a,
                )
            })
            .collect();
        assert_eq!(by_conn.len(), 4, "{body}");
        assert_eq!(by_conn[&conn_a.to_string()]["reasons"], json!(["health"]));
        assert_eq!(
            by_conn[&conn_b.to_string()]["reasons"],
            json!(["quarantined_catalog_entries"])
        );
        assert_eq!(
            by_conn[&conn_c.to_string()]["reasons"],
            json!(["pending_action_requests"])
        );
        assert_eq!(
            by_conn[&conn_d.to_string()]["reasons"],
            json!(["profile_new_tools"])
        );
        assert_eq!(
            by_conn[&conn_d.to_string()]["newToolsPendingProfiles"][0]["profileId"],
            profile.id.to_string()
        );
        assert_eq!(body["totals"]["connections"], 4);
        assert_eq!(body["totals"]["health"], 1);
        assert_eq!(body["totals"]["quarantinedCatalogEntries"], 1);
        assert_eq!(body["totals"]["pendingActionRequests"], 1);
        assert_eq!(body["totals"]["newToolsPendingReview"], 1);
        assert_eq!(body["totals"]["newToolsPendingProfiles"], 1);
        assert!(
            body["generatedAt"]
                .as_str()
                .is_some_and(|s| s.ends_with('Z'))
        );

        // Review watermark clears the profile reason.
        sqlx::query("UPDATE tool_profiles SET new_tools_reviewed_at = '2999-06-01T00:00:00.000Z' WHERE id = ?")
            .bind(profile.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("watermark");
        let (status, body) = send(
            router,
            peer_request(
                Method::GET,
                &format!("/api/companies/{cid}/tools/apps/attention"),
                "127.0.0.1",
            ),
        )
        .await;
        assert_eq!(status, HttpStatus::OK, "{body}");
        let ids: Vec<String> = body["apps"]
            .as_array()
            .expect("apps")
            .iter()
            .map(|a| a["connection"]["id"].as_str().expect("id").to_owned())
            .collect();
        assert!(!ids.contains(&conn_d.to_string()), "{body}");
    }
}
