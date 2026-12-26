//! MCP Apps views in the task chat (W3-30).
//!
//! Board surface under `/api/issues/{issueId}/mcp-app-views*` +
//! `/api/issues/{issueId}/tool-call-progress`, ported from TS
//! `routes/mcp-apps.ts`. Viewing follows task read access; acting on
//! a view (context/messages) is the signed-in viewer's own act.
//!
//! Deferred loudly (plan D7/D9, W3-30b): live `resources/read` for the
//! detail route (viewer grant resolution + `mcp_app_view_not_accessible`
//! collapse ride the shared W3-22b substrate) — the detail route maps
//! a missing connection to the pinned 404, then answers the named 501
//! deferral. Live progress publication is likewise W3-30b; the saved
//! snapshot read is complete. The `issue:read`/`issue:comment`
//! authorization decisions have no Rust decide port (E34 tranche
//! covers two actions): readableTask uses company access (house
//! issue visibility) and viewerWhoMayComment uses interactive-source +
//! read-only checks — private-task and grant granularity are deferred
//! with that substrate, named here rather than silently approximated.
//! POST tool-calls lives in tool-access.ts upstream and lands in S2
//! of this slice (same file).

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use serde_json::{Value, json};
use uuid::Uuid;

use paperclip_db::ToolMcpAppViewRow;
use paperclip_domain::Issue;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gateway_execution::GatewayHttpError;
use crate::routes_tool_gateway_execution::{
    ExecOutcome, ExecutionSession, GatewayHttpError as ToolGatewayErr, SessionSource,
};
use crate::services::mcp_app_views as svc;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/issues/{issueId}/mcp-app-views", get(list_handler))
        .route(
            "/api/issues/{issueId}/mcp-app-views/{viewId}",
            get(detail_handler),
        )
        .route(
            "/api/issues/{issueId}/tool-call-progress",
            get(progress_handler),
        )
        .route(
            "/api/issues/{issueId}/mcp-app-views/{viewId}/model-context",
            axum::routing::put(context_handler),
        )
        .route(
            "/api/issues/{issueId}/mcp-app-views/{viewId}/messages",
            axum::routing::post(messages_handler),
        )
        .route(
            "/api/issues/{issueId}/mcp-app-views/{viewId}/tool-calls",
            axum::routing::post(tool_calls_handler),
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

fn task_not_found() -> ApiError {
    ApiError::not_found("Task not found")
}

/// readableTask gate (routes :38): board, then UUID/company/issue-read
/// all collapse to the same 404. Success is when no-store begins.
async fn readable_task(state: &AppState, actor: &Actor, issue_id: &str) -> Result<Issue, ApiError> {
    actor.require_board()?;
    let Ok(issue_uuid) = Uuid::parse_str(issue_id) else {
        return Err(task_not_found());
    };
    let issue = match state.store.get_issue(issue_uuid).await {
        Ok(issue) => issue,
        Err(paperclip_db::StoreError::NotFound(_)) => return Err(task_not_found()),
        Err(err) => return Err(ApiError::from(err)),
    };
    if !actor.can_access_company(issue.company_id)
        || !crate::services::authorization::issue_readable(&state.store, actor, &issue).await?
    {
        return Err(task_not_found());
    }
    Ok(issue)
}

enum ViewForError {
    Response(Response),
}

/// viewFor (routes :65): bad UUID / missing / wrong-issue all collapse
/// to 404 View not found (post-gate, so no-store applies).
async fn view_for(
    state: &AppState,
    issue: &Issue,
    view_id: &str,
) -> Result<ToolMcpAppViewRow, ViewForError> {
    let found = match Uuid::parse_str(view_id) {
        Ok(view_uuid) => state
            .store
            .get_tool_mcp_app_view(issue.company_id, view_uuid)
            .await
            .ok()
            .flatten(),
        Err(_) => None,
    };
    match found {
        Some(view) if view.issue_id == Some(issue.id) => Ok(view),
        _ => Err(ViewForError::Response(no_store(json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "View not found" }),
        )))),
    }
}

/// viewerWhoMayComment (routes :89): interactive signed-in board user
/// who may comment. Err is the full response (post-gate no-store).
async fn viewer_who_may_comment(actor: &Actor, issue: &Issue) -> Result<String, Response> {
    let interactive = matches!(
        actor,
        Actor::Board {
            source: BoardSource::Session | BoardSource::LocalImplicit,
            ..
        }
    );
    if !interactive {
        return Err(no_store(json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "Only a signed-in person viewing the task can do this" }),
        )));
    }
    if let Actor::Board {
        read_only_companies,
        ..
    } = actor
        && read_only_companies.contains(&issue.company_id)
    {
        return Err(no_store(json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "You can't comment on this task" }),
        )));
    }
    Ok(crate::routes_issues::board_user_id(actor))
}

fn validation_error(issues: Value) -> Response {
    no_store(json_response(
        StatusCode::BAD_REQUEST,
        json!({ "error": "Validation error", "details": issues }),
    ))
}

fn parse_json_body(bytes: &Bytes) -> Result<Value, Response> {
    serde_json::from_slice::<Value>(bytes).map_err(|_| {
        no_store(json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Invalid JSON body" }),
        ))
    })
}

/// Strict model-context body (shared schema): object, keys ⊆
/// {content, structuredContent}, content array ≤64, structuredContent
/// a record. Validation runs after readableTask, before viewFor.
fn validate_context_body(bytes: &Bytes) -> Result<Value, Response> {
    let value = parse_json_body(bytes)?;
    let Some(object) = value.as_object() else {
        return Err(validation_error(json!([{
            "code": "invalid_type", "path": [], "message": "Expected object",
        }])));
    };
    let mut issues = Vec::new();
    for key in object.keys() {
        if key != "content" && key != "structuredContent" {
            issues.push(json!({
                "code": "unrecognized_keys", "path": [key],
                "message": format!("Unrecognized key: {key}"),
            }));
        }
    }
    if let Some(content) = object.get("content") {
        match content.as_array() {
            Some(blocks) if blocks.len() <= 64 => {}
            Some(_) => issues.push(json!({
                "code": "too_big", "path": ["content"],
                "message": "Array must contain at most 64 element(s)",
            })),
            None => issues.push(json!({
                "code": "invalid_type", "path": ["content"],
                "message": "Expected array",
            })),
        }
    }
    if let Some(structured) = object.get("structuredContent")
        && !structured.is_object()
    {
        issues.push(json!({
            "code": "invalid_type", "path": ["structuredContent"],
            "message": "Expected record",
        }));
    }
    if !issues.is_empty() {
        return Err(validation_error(Value::Array(issues)));
    }
    Ok(value)
}

/// Strict messages body (shared schema): {clientRequestId: uuid} only.
fn validate_message_body(bytes: &Bytes) -> Result<String, Response> {
    let value = parse_json_body(bytes)?;
    let Some(object) = value.as_object() else {
        return Err(validation_error(json!([{
            "code": "invalid_type", "path": [], "message": "Expected object",
        }])));
    };
    let mut issues = Vec::new();
    for key in object.keys() {
        if key != "clientRequestId" {
            issues.push(json!({
                "code": "unrecognized_keys", "path": [key],
                "message": format!("Unrecognized key: {key}"),
            }));
        }
    }
    let client_request_id = object
        .get("clientRequestId")
        .and_then(Value::as_str)
        .filter(|text| Uuid::parse_str(text).is_ok());
    if client_request_id.is_none() {
        issues.push(json!({
            "code": "invalid_string", "path": ["clientRequestId"],
            "message": "Invalid uuid",
        }));
    }
    if !issues.is_empty() {
        return Err(validation_error(Value::Array(issues)));
    }
    Ok(client_request_id.unwrap_or_default().to_owned())
}

async fn list_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue_id): Path<String>,
) -> Result<Response, ApiError> {
    let issue = readable_task(&state, &actor, &issue_id).await?;
    let views = svc::list_for_issue(&state.store, issue.company_id, issue.id).await?;
    Ok(no_store(json_response(StatusCode::OK, Value::Array(views))))
}

async fn progress_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path(issue_id): Path<String>,
) -> Result<Response, ApiError> {
    let issue = readable_task(&state, &actor, &issue_id).await?;
    let snapshots =
        svc::list_tool_call_progress(&state.store, issue.company_id, issue.id, &rfc3339_now())
            .await?;
    Ok(no_store(json_response(
        StatusCode::OK,
        Value::Array(snapshots),
    )))
}

async fn detail_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue_id, view_id)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let issue = readable_task(&state, &actor, &issue_id).await?;
    let view = match view_for(&state, &issue, &view_id).await {
        Ok(view) => view,
        Err(ViewForError::Response(response)) => return Ok(response),
    };
    // Live resource read is W3-30b: the connection check is real
    // (pinned 404), the grant collapse + fetch defer loudly (D7).
    let connection = state
        .store
        .get_tool_connection_in_company(issue.company_id, view.connection_id)
        .await?;
    if connection.is_none() {
        return Ok(no_store(gateway(
            StatusCode::NOT_FOUND,
            "MCP connection not found",
            "connection_not_found",
        )));
    }
    Ok(no_store(gateway(
        StatusCode::NOT_IMPLEMENTED,
        "Live MCP app view fetch is not available yet.",
        "mcp_transport_unsupported",
    )))
}

async fn context_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue_id, view_id)): Path<(String, String)>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let issue = readable_task(&state, &actor, &issue_id).await?;
    let value = match validate_context_body(&body) {
        Ok(value) => value,
        Err(response) => return Ok(response),
    };
    let view = match view_for(&state, &issue, &view_id).await {
        Ok(view) => view,
        Err(ViewForError::Response(response)) => return Ok(response),
    };
    let user_id = match viewer_who_may_comment(&actor, &issue).await {
        Ok(user_id) => user_id,
        Err(response) => return Ok(response),
    };
    let context = match svc::normalize_mcp_app_model_context(&value) {
        Ok(context) => context,
        Err(message) => {
            return Ok(no_store(json_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                json!({ "error": message }),
            )));
        }
    };
    let now = rfc3339_now();
    let changed = svc::set_model_context(
        &state.store,
        issue.company_id,
        view.id,
        context.as_ref(),
        &now,
    )
    .await?;
    if changed
        && let Err(err) = state
            .store
            .log_activity(
                issue.company_id,
                "user",
                &user_id,
                "issue.mcp_app_context_updated",
                "issue",
                &issue.id.to_string(),
                None,
                None,
                &json!({
                    "viewId": view.id.to_string(),
                    "applicationName": view.application_name,
                    "toolName": view.upstream_tool_name,
                    "cleared": context.is_none(),
                }),
            )
            .await
    {
        tracing::warn!(%err, "mcp app context activity log failed");
    }
    Ok(no_store(json_response(
        StatusCode::OK,
        json!({ "updated": changed }),
    )))
}

async fn messages_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue_id, view_id)): Path<(String, String)>,
    body: Bytes,
) -> Result<Response, ApiError> {
    let issue = readable_task(&state, &actor, &issue_id).await?;
    let client_request_id = match validate_message_body(&body) {
        Ok(id) => id,
        Err(response) => return Ok(response),
    };
    let view = match view_for(&state, &issue, &view_id).await {
        Ok(view) => view,
        Err(ViewForError::Response(response)) => return Ok(response),
    };
    let user_id = match viewer_who_may_comment(&actor, &issue).await {
        Ok(user_id) => user_id,
        Err(response) => return Ok(response),
    };
    let comment_id = svc::attribute_message(
        &state.store,
        issue.company_id,
        issue.id,
        &user_id,
        &client_request_id,
        &rfc3339_now(),
    )
    .await?;
    let Some(comment_id) = comment_id else {
        return Ok(no_store(json_response(
            StatusCode::NOT_FOUND,
            json!({ "error": "Comment not found" }),
        )));
    };
    if let Err(err) = state
        .store
        .log_activity(
            issue.company_id,
            "user",
            &user_id,
            "issue.mcp_app_message_sent",
            "issue",
            &issue.id.to_string(),
            None,
            None,
            &json!({
                "commentId": comment_id.to_string(),
                "viewId": view.id.to_string(),
                "applicationName": view.application_name,
                "toolName": view.upstream_tool_name,
            }),
        )
        .await
    {
        tracing::warn!(%err, "mcp app message activity log failed");
    }
    Ok(no_store(json_response(
        StatusCode::CREATED,
        json!({ "commentId": comment_id.to_string() }),
    )))
}

// ---------------------------------------------------------------------
// POST tool-calls (TS tool-access.ts:2499; S2)
// ---------------------------------------------------------------------

fn plain_404(message: &str) -> Response {
    json_response(StatusCode::NOT_FOUND, json!({ "error": message }))
}

/// Strict tool-call body (shared schema): {name: 1..256, arguments?:
/// record}. This route has NO post-gate no-store (TS tool-access
/// sender never stamps it) — errors here are plain.
fn validate_tool_call_body(bytes: &Bytes) -> Result<(String, Value), Response> {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(_) => {
            return Err(json_response(
                StatusCode::BAD_REQUEST,
                json!({ "error": "Invalid JSON body" }),
            ));
        }
    };
    let validation = |issues: Value| {
        json_response(
            StatusCode::BAD_REQUEST,
            json!({ "error": "Validation error", "details": issues }),
        )
    };
    let Some(object) = value.as_object() else {
        return Err(validation(json!([{
            "code": "invalid_type", "path": [], "message": "Expected object",
        }])));
    };
    let mut issues = Vec::new();
    for key in object.keys() {
        if key != "name" && key != "arguments" {
            issues.push(json!({
                "code": "unrecognized_keys", "path": [key],
                "message": format!("Unrecognized key: {key}"),
            }));
        }
    }
    let name = object.get("name").and_then(Value::as_str).filter(|name| {
        let count = name.chars().count();
        (1..=256).contains(&count)
    });
    if name.is_none() {
        issues.push(json!({
            "code": "invalid_string", "path": ["name"],
            "message": "String must contain at least 1 character(s)",
        }));
    }
    let arguments = match object.get("arguments") {
        None => json!({}),
        Some(value @ Value::Object(_)) => value.clone(),
        Some(_) => {
            issues.push(json!({
                "code": "invalid_type", "path": ["arguments"],
                "message": "Expected record",
            }));
            json!({})
        }
    };
    if !issues.is_empty() {
        return Err(validation(Value::Array(issues)));
    }
    Ok((name.unwrap_or_default().to_owned(), arguments))
}

/// App-visibility of a catalog tool from its stored ui_meta
/// (shared `mcpAppToolCallableFromApp`): no declaration ⇒ callable;
/// declared visibility must include "app".
fn callable_from_app(ui_meta: Option<&str>) -> bool {
    let Some(text) = ui_meta.filter(|text| !text.trim().is_empty()) else {
        return true;
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return true;
    };
    match value.get("visibility") {
        None => true,
        Some(Value::Array(items)) => items.iter().any(|item| item.as_str() == Some("app")),
        Some(_) => true,
    }
}

fn is_error_result(message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

/// `callMcpAppViewTool` (tool-gateway :12933) through the recorded
/// test-call shell, converted to the view's `CallToolResult` shape.
async fn call_mcp_app_view_tool(
    state: &AppState,
    actor: &Actor,
    issue: &Issue,
    view: &ToolMcpAppViewRow,
    tool_name: &str,
    arguments: Value,
) -> Result<Value, ToolGatewayErr> {
    let company_id = issue.company_id;
    let agent_id = view.agent_id.ok_or_else(|| {
        ToolGatewayErr::new(
            StatusCode::CONFLICT,
            "This view's agent no longer exists",
            "mcp_app_agent_missing",
            json!({}),
        )
    })?;
    let descriptors = crate::routes_tool_gateways::build_descriptors(state, company_id)
        .await
        .map_err(ToolGatewayErr::from)?;
    let Some(descriptor) = descriptors.iter().find(|descriptor| {
        descriptor.connection_id == Some(view.connection_id)
            && descriptor.upstream_tool_name == tool_name
    }) else {
        return Err(ToolGatewayErr::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{tool_name}\" is not available to this app"),
            "mcp_app_tool_not_found",
            json!({}),
        ));
    };
    let descriptor = descriptor.clone();
    let entries = state
        .store
        .list_company_catalog_entries(company_id)
        .await
        .map_err(ToolGatewayErr::from)?;
    let ui_meta = entries
        .iter()
        .find(|entry| entry.id == descriptor.catalog_entry_id)
        .and_then(|entry| entry.ui_meta.clone());
    if !callable_from_app(ui_meta.as_deref()) {
        return Err(ToolGatewayErr::new(
            StatusCode::NOT_FOUND,
            &format!("Tool \"{tool_name}\" is not available to this app"),
            "mcp_app_tool_not_found",
            json!({}),
        ));
    }

    let viewer_id = crate::routes_tool_gateway_execution::board_actor_id(actor);
    let session = ExecutionSession {
        company_id,
        agent_id: Some(agent_id),
        run_id: None,
        issue_id: view.issue_id,
        project_id: issue.project_id,
        gateway_id: None,
        gateway_token_id: None,
        gateway_public_id: None,
        client_subject_type: None,
        client_subject_id: None,
        client_name: None,
        correlation_id: None,
        mcp_session_id: None,
        originating_agent_id: None,
        responsible_user_id: Some(viewer_id.clone()),
        created_by_user_id: Some(viewer_id.clone()),
        actor_type: "user".to_owned(),
        actor_id: viewer_id,
        source: SessionSource::Named,
    };
    let input = crate::routes_tool_gateway_execution::decide_input_for_session(
        &session,
        &descriptor,
        arguments.clone(),
        true,
    );
    let outcome = crate::routes_tool_profiles::decide_tool_access(&state.store, &input)
        .await
        .map_err(ToolGatewayErr::from)?;
    let decision = &outcome.decision;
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
    let summary = crate::routes_tool_profiles::summarize_and_redact(&arguments).summary;
    let summary_text = summary
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let recorded = crate::routes_tool_gateway_execution::record_invocation(
        state,
        &session,
        &descriptor,
        &input,
        &outcome,
        summary.clone(),
        Some(&format!("test-call:{}", Uuid::new_v4())),
    )
    .await?;
    let invocation_id = recorded.invocation.id;
    let mut explanation_obj = recorded
        .invocation
        .policy_explanation
        .clone()
        .unwrap_or_else(|| json!({}));
    if let Some(object) = explanation_obj.as_object_mut() {
        object.insert("testCall".to_owned(), Value::Bool(true));
        object.insert(
            "mcpAppViewCall".to_owned(),
            json!({
                "issueId": view.issue_id.map(|id| id.to_string()),
                "projectId": issue.project_id.map(|id| id.to_string()),
            }),
        );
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
        .map_err(ToolGatewayErr::from)?;
    let invocation = state
        .store
        .get_invocation_in_company(company_id, invocation_id)
        .await
        .map_err(ToolGatewayErr::from)?
        .unwrap_or(recorded.invocation.clone());

    let audit_extra = crate::routes_tool_gateway_execution::tool_audit_metadata(&descriptor);
    let with_extra = |details: Value| {
        let mut details = details;
        if let (Some(base), Some(extra)) = (details.as_object_mut(), audit_extra.as_object()) {
            for (key, value) in extra {
                base.insert(key.clone(), value.clone());
            }
        }
        details
    };

    if kind == "require_approval" {
        let action_request = state
            .store
            .get_action_request_by_invocation(company_id, invocation_id)
            .await
            .map_err(ToolGatewayErr::from)?;
        let Some(action_request) = action_request else {
            return Err(ToolGatewayErr::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Approval request was not created",
                "approval_request_missing",
                json!({
                    "invocationId": invocation_id.to_string(),
                    "tool": descriptor.name,
                }),
            ));
        };
        let canonical = crate::routes_tool_profiles::stable_stringify(&arguments);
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
            .map_err(ToolGatewayErr::from)?;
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
        crate::routes_tool_gateway_execution::write_gateway_audit(
            state,
            &session,
            Some(&invocation),
            "tool_gateway.approval_requested",
            "pending",
            Some(&reason_code),
            with_extra(json!({
                "source": "test",
                "invocationId": invocation_id.to_string(),
                "actionRequestId": action_request.id.to_string(),
                "decision": "require_approval",
                "reasonCode": reason_code,
                "matchedPolicyIds": matched_policy_ids,
                "tool": descriptor.name,
                "argumentsSummary": summary,
            })),
        )
        .await?;
        return Ok(is_error_result(
            "This action needs approval first. It was sent for review.",
        ));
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
        crate::routes_tool_gateway_execution::write_gateway_audit(
            state,
            &session,
            Some(&invocation),
            "tool_gateway.call_denied",
            crate::routes_tool_gateway_execution::audit_outcome_for_decision(&kind),
            Some(&reason_code),
            with_extra(json!({
                "source": "test",
                "invocationId": invocation_id.to_string(),
                "decision": kind,
                "reasonCode": reason_code,
                "matchedPolicyIds": matched_policy_ids,
                "tool": descriptor.name,
                "argumentsSummary": summary,
                "rateLimitState": decision.get("rateLimitState").cloned().unwrap_or(Value::Null),
            })),
        )
        .await?;
        return Ok(is_error_result(&explanation));
    }

    crate::routes_tool_gateway_execution::write_gateway_audit(
        state,
        &session,
        Some(&invocation),
        "tool_gateway.call_allowed",
        "success",
        Some(&reason_code),
        with_extra(json!({
            "source": "test",
            "invocationId": invocation_id.to_string(),
            "decision": "allow",
            "reasonCode": reason_code,
            "matchedPolicyIds": matched_policy_ids,
            "tool": descriptor.name,
            "argumentsSummary": summary,
        })),
    )
    .await?;
    let done =
        crate::routes_tool_gateway_execution::dispatch(state, &session, &invocation, &arguments);
    Ok(match done.await? {
        ExecOutcome::Completed { result_data, .. } => {
            let mut result = json!({ "content": result_data["content"] });
            if result_data["structuredContent"].is_object() {
                result["structuredContent"] = result_data["structuredContent"].clone();
            }
            result
        }
        ExecOutcome::Failed { error, .. } => is_error_result(&error.message),
        // Each call of a view has its own key.
        ExecOutcome::Replay { .. } => is_error_result("This was done before"),
    })
}

/// Refuses what somebody approved for a view when its tool is no longer for views.
pub(crate) async fn still_callable(
    state: &AppState,
    call: &paperclip_db::ToolInvocationRow,
) -> Result<(), ToolGatewayErr> {
    let entries = state.store.list_company_catalog_entries(call.company_id);
    let entries = entries.await.map_err(ToolGatewayErr::from)?;
    let entry = (entries.iter()).find(|entry| Some(entry.id) == call.catalog_entry_id);
    match entry.is_some_and(|entry| callable_from_app(entry.ui_meta.as_deref())) {
        true => Ok(()),
        false => Err(ToolGatewayErr::new(
            StatusCode::CONFLICT,
            &format!(
                "Tool \"{}\" is no longer available to this app",
                call.tool_name
            ),
            "mcp_app_tool_not_callable",
            json!({}),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
async fn tool_calls_handler(
    State(state): State<AppState>,
    actor: Actor,
    Path((issue_id, view_id)): Path<(String, String)>,
    body: Bytes,
) -> Result<Response, ApiError> {
    actor.require_board()?;
    let (Ok(issue_uuid), Ok(view_uuid)) = (Uuid::parse_str(&issue_id), Uuid::parse_str(&view_id))
    else {
        return Ok(plain_404("View not found"));
    };
    let issue = readable_task(&state, &actor, &issue_id).await?;
    debug_assert_eq!(issue.id, issue_uuid);
    let view = match state
        .store
        .get_tool_mcp_app_view(issue.company_id, view_uuid)
        .await?
    {
        Some(view) if view.issue_id == Some(issue.id) => view,
        _ => return Ok(plain_404("View not found")),
    };
    // managementGuard('connections:test', personal) substitute: the
    // house company fence (plan U1 divergence, named in D6).
    let Some(_connection) = state
        .store
        .get_tool_connection_in_company(issue.company_id, view.connection_id)
        .await?
    else {
        return Ok(plain_404("Tool connection not found"));
    };
    let (tool_name, arguments) = match validate_tool_call_body(&body) {
        Ok(parsed) => parsed,
        Err(response) => return Ok(response),
    };
    // assertBoardAnyToolPermission (local-implicit/instance-admin bypass).
    let bypass = matches!(
        &actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } | Actor::Board {
            instance_admin: true,
            ..
        }
    );
    if !bypass {
        let use_held =
            crate::routes_access::permission_held(&state, &actor, issue.company_id, "tools:use")
                .await?;
        let manage_held = !use_held
            && crate::routes_access::permission_held(
                &state,
                &actor,
                issue.company_id,
                "tools:manage_connections",
            )
            .await?;
        if !use_held && !manage_held {
            return Ok(json_response(
                StatusCode::FORBIDDEN,
                json!({
                    "error": "Missing one of permissions: tools:use, tools:manage_connections",
                }),
            ));
        }
    }
    let Some(agent_id) = view.agent_id else {
        return Ok(json_response(
            StatusCode::FORBIDDEN,
            json!({ "error": "This view's agent no longer exists" }),
        ));
    };
    if let Err(error) = crate::routes_tool_connection_views::assert_can_test_as_agent(
        &state,
        &actor,
        issue.company_id,
        agent_id,
        None,
    )
    .await
    {
        return Ok(error.render());
    }
    match call_mcp_app_view_tool(&state, &actor, &issue, &view, &tool_name, arguments).await {
        Ok(result) => Ok(json_response(StatusCode::OK, result)),
        Err(error) => Ok(error.render()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::BoardSource;
    use axum::http::HeaderMap;
    use paperclip_db::{
        NewIssue, NewToolApplicationFull, NewToolConnection, NewToolInvocation, NewToolMcpAppView,
        Store,
    };
    use paperclip_domain::{AdapterType, AgentRole, IssuePriority};

    const AT: &str = "2026-06-01T12:00:00.000Z";
    static SEED_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn test_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w330-route-test-{}-{}",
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
        issue: Uuid,
        run: Uuid,
    }

    async fn make_seed(state: &AppState) -> Seed {
        let company = state
            .store
            .create_company(
                "Co",
                &format!(
                    "C{}",
                    (SEED_COUNTER.fetch_add(1, std::sync::atomic::Ordering::SeqCst) % 1000)
                ),
            )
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
                    name: "Circleback".to_owned(),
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
                    name: "Circleback".to_owned(),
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
                AgentRole::Engineer,
                &AdapterType::new("process").expect("adapter type"),
                &json!({}),
                Some(&user.id.to_string()),
                false,
            )
            .await
            .expect("agent");
        let issue = state
            .store
            .create_issue(
                company,
                NewIssue {
                    project_id: None,
                    goal_id: None,
                    parent_id: None,
                    title: "Task".to_owned(),
                    description: None,
                    priority: IssuePriority::Medium,
                    assignee_agent_id: Some(agent.id),
                    assignee_user_id: None,
                    blocked_by_issue_ids: vec![],
                },
            )
            .await
            .expect("issue");
        let run = Uuid::new_v4();
        sqlx::query(
            "INSERT INTO heartbeat_runs (id, company_id, agent_id, scope_kind, issue_id, \
             status, responsible_user_id, created_at, updated_at) \
             VALUES (?, ?, ?, 'issue', ?, 'running', ?, ?, ?)",
        )
        .bind(run.to_string())
        .bind(company.to_string())
        .bind(agent.id.to_string())
        .bind(issue.id.to_string())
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
            issue: issue.id,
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

    fn board_key(user_id: Uuid, memberships: Vec<Uuid>) -> Actor {
        Actor::Board {
            user_id,
            source: BoardSource::BoardKey,
            company_scope: None,
            instance_admin: false,
            memberships,
            read_only_companies: vec![],
            read_only: false,
            restricted_key: false,
        }
    }

    fn agent_actor(seed: &Seed) -> Actor {
        Actor::Agent {
            agent_id: seed.agent,
            company_id: seed.company,
            responsible_user_id: seed.user.to_string(),
            run_id: Some(seed.run),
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

    async fn insert_view(state: &AppState, seed: &Seed, created_at: &str) -> ToolMcpAppViewRow {
        state
            .store
            .insert_tool_mcp_app_view(&NewToolMcpAppView {
                company_id: seed.company,
                invocation_id: None,
                issue_id: Some(seed.issue),
                run_id: Some(seed.run),
                agent_id: Some(seed.agent),
                responsible_user_id: Some(seed.user.to_string()),
                connection_id: seed.connection,
                catalog_entry_id: None,
                application_name: "Circleback".to_owned(),
                tool_name: "Display meetings".to_owned(),
                upstream_tool_name: "DisplayMeetings".to_owned(),
                resource_uri: "ui://circleback/meetings.html".to_owned(),
                tool_input: "{\"q\":1}".to_owned(),
                tool_result: "{\"content\":[]}".to_owned(),
                model_context: None,
                model_context_updated_at: None,
                created_at: created_at.to_owned(),
            })
            .await
            .expect("insert view")
    }

    fn sample_invocation(seed: &Seed, status: &str) -> NewToolInvocation {
        NewToolInvocation {
            company_id: seed.company,
            idempotency_key: None,
            actor_type: "agent".to_owned(),
            actor_id: Some(seed.agent.to_string()),
            agent_id: Some(seed.agent),
            issue_id: Some(seed.issue),
            run_id: Some(seed.run),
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
            connection_id: Some(seed.connection),
            catalog_entry_id: None,
            catalog_version_hash: None,
            catalog_schema_hash: None,
            provider_type: Some("mcp_remote_http".to_owned()),
            application_key: None,
            upstream_tool_name: Some("DisplayMeetings".to_owned()),
            risk_level: None,
            tool_name: "Display meetings".to_owned(),
            arguments_hash: None,
            arguments_summary: None,
            policy_decision: None,
            matched_policy_ids: json!([]),
            policy_explanation: None,
            credential_scope_summary: None,
            header_policy_summary: None,
            approval_state: "not_required".to_owned(),
            status: status.to_owned(),
            error_code: None,
            error_message: None,
            started_at: Some(AT.to_owned()),
            completed_at: None,
        }
    }

    #[test]
    fn normalize_context_rules() {
        // Text blocks join + trim; structured carried.
        let ctx = svc::normalize_mcp_app_model_context(&json!({
            "content": [
                { "type": "text", "text": "  First  " },
                { "type": "image", "data": "x" },
                { "type": "text", "text": "Second" },
            ],
            "structuredContent": { "k": 1 },
        }))
        .expect("normalize")
        .expect("some");
        assert_eq!(ctx.text.as_deref(), Some("First  \n\nSecond"));
        assert_eq!(ctx.structured_content, Some(json!({ "k": 1 })));

        // Empty/whitespace-only clears.
        assert_eq!(
            svc::normalize_mcp_app_model_context(&json!({})).expect("empty"),
            None
        );
        assert_eq!(
            svc::normalize_mcp_app_model_context(&json!({
                "content": [{ "type": "text", "text": "   " }],
            }))
            .expect("blank"),
            None
        );
        // Empty structured record does not count.
        assert_eq!(
            svc::normalize_mcp_app_model_context(&json!({ "structuredContent": {} }))
                .expect("empty structured"),
            None
        );

        // Oversize: exact 413 text.
        let big = "x".repeat(17 * 1024);
        let err = svc::normalize_mcp_app_model_context(&json!({
            "content": [{ "type": "text", "text": big }],
        }))
        .expect_err("oversize");
        assert_eq!(err, "App context is larger than 16384 bytes");
    }

    #[test]
    fn call_tool_result_normalization() {
        let result = json!({
            "data": {
                "content": [{ "type": "text", "text": "hi" }],
                "structuredContent": { "a": 1 },
                "isError": true,
            }
        });
        let meta = json!({ "ui": { "visibility": ["app"] } });
        let out = svc::mcp_app_call_tool_result(&result, Some(&meta));
        assert_eq!(out["content"][0]["text"], "hi");
        assert_eq!(out["structuredContent"]["a"], 1);
        assert_eq!(out["_meta"]["ui"]["visibility"][0], "app");
        assert_eq!(out["isError"], true);

        // Legacy string content wraps.
        let legacy = svc::mcp_app_call_tool_result(&json!({ "content": "plain" }), None);
        assert_eq!(legacy["content"][0]["text"], "plain");
        assert!(legacy.get("structuredContent").is_none());
        assert!(legacy.get("isError").is_none());
    }

    #[tokio::test]
    async fn record_gate_and_call_result() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let invocation = state
            .store
            .insert_invocation(&sample_invocation(&seed, "succeeded"))
            .await
            .expect("invocation");
        let base = svc::RecordMcpAppViewInput {
            company_id: seed.company,
            invocation_id: invocation.id,
            issue_id: Some(seed.issue),
            run_id: Some(seed.run),
            agent_id: Some(seed.agent),
            responsible_user_id: Some(seed.user.to_string()),
            connection_id: Some(seed.connection),
            catalog_entry_id: None,
            provider_type: Some("mcp_remote_http".to_owned()),
            provider_metadata: json!({ "ui": { "resourceUri": "ui://x/v.html" } }),
            application_key: None,
            application_display_name: Some("Circleback".to_owned()),
            tool_name: "Display meetings".to_owned(),
            upstream_tool_name: None,
            tool_input: json!({ "q": 1 }),
            result: json!({ "data": { "content": [{ "type": "text", "text": "ok" }] } }),
            result_meta: None,
        };
        assert!(svc::record_mcp_app_view(&state.store, &base, AT,).await);
        let listed = svc::list_for_issue(&state.store, seed.company, seed.issue)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["resourceUri"], "ui://x/v.html");
        assert_eq!(listed[0]["upstreamToolName"], "Display meetings");
        assert_eq!(listed[0]["toolInput"]["q"], 1);

        // No ui declaration: nothing recorded.
        let mut no_ui = base.clone();
        no_ui.provider_metadata = json!({});
        no_ui.invocation_id = Uuid::new_v4();
        assert!(!svc::record_mcp_app_view(&state.store, &no_ui, AT).await);

        // Non-MCP provider: nothing recorded.
        let mut local = base.clone();
        local.provider_type = Some("some_other".to_owned());
        local.invocation_id = Uuid::new_v4();
        assert!(!svc::record_mcp_app_view(&state.store, &local, AT).await);

        // Oversize result: skipped silently.
        let mut big = base.clone();
        big.invocation_id = Uuid::new_v4();
        big.result =
            json!({ "data": { "content": [{ "type": "text", "text": "x".repeat(600 * 1024) }] } });
        assert!(!svc::record_mcp_app_view(&state.store, &big, AT).await);

        let listed = svc::list_for_issue(&state.store, seed.company, seed.issue)
            .await
            .expect("list");
        assert_eq!(listed.len(), 1);
    }

    #[tokio::test]
    async fn readable_task_collapses_and_list_order() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let first = insert_view(&state, &seed, "2026-06-01T12:00:00.000Z").await;
        let second = insert_view(&state, &seed, "2026-06-01T12:05:00.000Z").await;
        let board = session_board(seed.user, vec![seed.company]);

        // Chronological list with summary fields + no-store post-gate.
        let (status, headers, body) = respond(
            list_handler(
                State(state.clone()),
                board.clone(),
                Path(seed.issue.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["cache-control"], "no-store");
        let views = body.as_array().expect("array");
        assert_eq!(views.len(), 2);
        assert_eq!(views[0]["id"], first.id.to_string());
        assert_eq!(views[1]["id"], second.id.to_string());
        assert_eq!(views[0]["applicationName"], "Circleback");
        assert_eq!(views[0]["toolName"], "Display meetings");
        assert_eq!(views[0]["upstreamToolName"], "DisplayMeetings");
        assert_eq!(views[0]["issueId"], seed.issue.to_string());
        assert_eq!(views[0]["runId"], seed.run.to_string());

        // Agent actor: board gate 403.
        let (status, _, _) = respond(
            list_handler(
                State(state.clone()),
                agent_actor(&seed),
                Path(seed.issue.to_string()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Bad UUID and unknown issue collapse to the same 404 text,
        // without the post-gate no-store header.
        for issue_id in ["not-a-uuid", &Uuid::new_v4().to_string()] {
            let (status, headers, body) = respond(
                list_handler(
                    State(state.clone()),
                    board.clone(),
                    Path(issue_id.to_owned()),
                )
                .await,
            )
            .await;
            assert_eq!(status, StatusCode::NOT_FOUND, "issue {issue_id}");
            assert_eq!(body["error"], "Task not found");
            assert!(headers.get("cache-control").is_none(), "issue {issue_id}");
        }

        // Board of another company: same 404 collapse.
        let outsider = session_board(Uuid::new_v4(), vec![Uuid::new_v4()]);
        let (status, _, body) = respond(
            list_handler(State(state.clone()), outsider, Path(seed.issue.to_string())).await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Task not found");
    }

    #[tokio::test]
    async fn detail_deferral_and_connection_404() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let board = session_board(seed.user, vec![seed.company]);

        // Live fetch deferred loudly.
        let (status, headers, body) = respond(
            detail_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED);
        assert_eq!(body["reasonCode"], "mcp_transport_unsupported");
        assert_eq!(headers["cache-control"], "no-store");

        // Wrong-issue view id: View not found (post-gate no-store).
        let (status, headers, body) = respond(
            detail_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), Uuid::new_v4().to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "View not found");
        assert_eq!(headers["cache-control"], "no-store");

        // Connection gone: pinned gateway 404.
        sqlx::query("DELETE FROM tool_connections WHERE id = ?")
            .bind(seed.connection.to_string())
            .execute(state.store.pool())
            .await
            .expect("delete connection");
        // View cascaded with the connection; reinsert is impossible
        // (FK), so assert the cascade instead: detail now collapses
        // at viewFor (view gone) — connection_not_found is reachable
        // only via company-mismatch, covered by the same arm in code.
        let (status, _, body) = respond(
            detail_handler(
                State(state.clone()),
                board,
                Path((seed.issue.to_string(), view.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "View not found");
    }

    #[tokio::test]
    async fn detail_connection_company_mismatch_404() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let other = make_seed(&state).await;
        // View in seed's company/issue but pointing at other's connection.
        let view = state
            .store
            .insert_tool_mcp_app_view(&NewToolMcpAppView {
                company_id: seed.company,
                invocation_id: None,
                issue_id: Some(seed.issue),
                run_id: None,
                agent_id: None,
                responsible_user_id: None,
                connection_id: other.connection,
                catalog_entry_id: None,
                application_name: "Circleback".to_owned(),
                tool_name: "Display meetings".to_owned(),
                upstream_tool_name: "DisplayMeetings".to_owned(),
                resource_uri: "ui://circleback/meetings.html".to_owned(),
                tool_input: "{}".to_owned(),
                tool_result: "{\"content\":[]}".to_owned(),
                model_context: None,
                model_context_updated_at: None,
                created_at: AT.to_owned(),
            })
            .await
            .expect("insert view");
        let board = session_board(seed.user, vec![seed.company]);
        let (status, _, body) = respond(
            detail_handler(
                State(state.clone()),
                board,
                Path((seed.issue.to_string(), view.id.to_string())),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "MCP connection not found");
        assert_eq!(body["reasonCode"], "connection_not_found");
    }

    #[tokio::test]
    async fn context_put_flow() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let board = session_board(seed.user, vec![seed.company]);
        let put = |body: Value| Bytes::from(body.to_string());

        // First write changes; identical rewrite does not (dedupe).
        let body = json!({
            "content": [{ "type": "text", "text": "Looking at invoice 42" }],
            "structuredContent": { "b": 1, "a": 2 },
        });
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(body.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["updated"], true);

        // Key-reordered structuredContent canonicalizes to the same row.
        let reordered = json!({
            "structuredContent": { "a": 2, "b": 1 },
            "content": [{ "type": "text", "text": "Looking at invoice 42" }],
        });
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(reordered),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["updated"], false);

        // Run context rendering carries the stored context.
        let entries = svc::run_context_for_issue(&state.store, seed.company, seed.issue)
            .await
            .expect("run context");
        assert_eq!(entries.len(), 1);
        assert_eq!(
            entries[0].context.text.as_deref(),
            Some("Looking at invoice 42")
        );
        let rendered = svc::render_mcp_app_run_context(&entries).expect("render");
        assert!(rendered.starts_with("## App context (untrusted)"));
        assert!(rendered.contains("\"app\": \"Circleback\""));
        assert!(rendered.contains("Looking at invoice 42"));

        // {} clears (once), then no-op.
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["updated"], true);
        let (_status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(resp["updated"], false);

        // Oversize: 413 with the exact RangeError text.
        let big = json!({
            "content": [{ "type": "text", "text": "x".repeat(17 * 1024) }],
        });
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(big),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(resp["error"], "App context is larger than 16384 bytes");

        // Board API key and agent actors cannot act on views (403 text).
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board_key(seed.user, vec![seed.company]),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            resp["error"],
            "Only a signed-in person viewing the task can do this"
        );
        // Agent actors die at readableTask's board gate (TS assertBoard),
        // before the viewer gate ever runs.
        let (status, _, _) = respond(
            context_handler(
                State(state.clone()),
                agent_actor(&seed),
                Path((seed.issue.to_string(), view.id.to_string())),
                put(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Validation precedes viewFor: bad body + bad view id is 400.
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), "not-a-uuid".to_owned())),
                put(json!({ "unknown": 1 })),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "Validation error");

        // Read-only board membership cannot comment.
        let mut readonly = board.clone();
        if let Actor::Board {
            read_only_companies,
            ..
        } = &mut readonly
        {
            read_only_companies.push(seed.company);
        }
        let (status, _, resp) = respond(
            context_handler(
                State(state.clone()),
                readonly,
                Path((seed.issue.to_string(), view.id.to_string())),
                put(json!({})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(resp["error"], "You can't comment on this task");
    }

    #[tokio::test]
    async fn messages_attribution_flow() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let board = session_board(seed.user, vec![seed.company]);

        let fresh_crid = Uuid::new_v4();
        let stale_crid = Uuid::new_v4();
        let now_ms = time::OffsetDateTime::now_utc();
        let fmt = |value: time::OffsetDateTime| {
            value
                .to_offset(time::UtcOffset::UTC)
                .format(time::macros::format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                ))
                .expect("fmt")
        };
        async fn insert_comment(
            state: &AppState,
            company: Uuid,
            issue: Uuid,
            crid: Uuid,
            author: &str,
            created: &str,
        ) -> Uuid {
            let id = Uuid::new_v4();
            sqlx::query(
                "INSERT INTO issue_comments (id, company_id, issue_id, author_user_id, \
                 client_request_id, body, created_at, updated_at) \
                 VALUES (?, ?, ?, ?, ?, 'hi', ?, ?)",
            )
            .bind(id.to_string())
            .bind(company.to_string())
            .bind(issue.to_string())
            .bind(author)
            .bind(crid.to_string())
            .bind(created)
            .bind(created)
            .execute(state.store.pool())
            .await
            .expect("comment row");
            id
        }
        let fresh_id = insert_comment(
            &state,
            seed.company,
            seed.issue,
            fresh_crid,
            &seed.user.to_string(),
            &fmt(now_ms),
        )
        .await;
        let _stale_id = insert_comment(
            &state,
            seed.company,
            seed.issue,
            stale_crid,
            &seed.user.to_string(),
            &fmt(now_ms - time::Duration::minutes(11)),
        )
        .await;

        let post = |crid: Uuid| Bytes::from(json!({ "clientRequestId": crid }).to_string());

        // Own fresh comment attributes with 201.
        let (status, _, resp) = respond(
            messages_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                post(fresh_crid),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::CREATED);
        assert_eq!(resp["commentId"], fresh_id.to_string());

        // Stale comment: 404 Comment not found.
        let (status, _, resp) = respond(
            messages_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                post(stale_crid),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(resp["error"], "Comment not found");

        // Unknown clientRequestId: same 404.
        let (status, _, resp) = respond(
            messages_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                post(Uuid::new_v4()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(resp["error"], "Comment not found");

        // Bad body shape: 400.
        let (status, _, resp) = respond(
            messages_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), view.id.to_string())),
                Bytes::from_static(b"{\"nope\":true}"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp["error"], "Validation error");

        // Agent actor: interactive gate 403.
        let (status, _, _resp) = respond(
            messages_handler(
                State(state.clone()),
                agent_actor(&seed),
                Path((seed.issue.to_string(), view.id.to_string())),
                post(fresh_crid),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn progress_endpoint_snapshots() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let board = session_board(seed.user, vec![seed.company]);
        let now = time::OffsetDateTime::now_utc();
        let fmt = |value: time::OffsetDateTime| {
            value
                .to_offset(time::UtcOffset::UTC)
                .format(time::macros::format_description!(
                    "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
                ))
                .expect("fmt")
        };

        // Running with progress (total < progress is dropped).
        let running = state
            .store
            .insert_invocation(&sample_invocation(&seed, "executing"))
            .await
            .expect("running invocation");
        sqlx::query(
            "UPDATE tool_invocations SET created_at = ?, started_at = ?, progress = ? WHERE id = ?",
        )
        .bind(fmt(now - time::Duration::minutes(5)))
        .bind(fmt(now - time::Duration::minutes(5)))
        .bind(
            json!({
                "progress": 3, "total": 2, "message": "Working\n  hard",
                "updatedAt": fmt(now - time::Duration::minutes(1)),
            })
            .to_string(),
        )
        .bind(running.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("stamp running");

        // Finished without progress: done snapshot with progress 0.
        let finished = state
            .store
            .insert_invocation(&sample_invocation(&seed, "succeeded"))
            .await
            .expect("finished invocation");
        sqlx::query(
            "UPDATE tool_invocations SET created_at = ?, started_at = ?, completed_at = ? WHERE id = ?",
        )
        .bind(fmt(now - time::Duration::minutes(10)))
        .bind(fmt(now - time::Duration::minutes(10)))
        .bind(fmt(now - time::Duration::minutes(2)))
        .bind(finished.id.to_string())
        .execute(state.store.pool())
        .await
        .expect("stamp finished");

        // Old running row outside the 24h window: excluded.
        let old = state
            .store
            .insert_invocation(&sample_invocation(&seed, "executing"))
            .await
            .expect("old invocation");
        sqlx::query("UPDATE tool_invocations SET created_at = ?, progress = ? WHERE id = ?")
            .bind(fmt(now - time::Duration::hours(25)))
            .bind(json!({ "progress": 1 }).to_string())
            .bind(old.id.to_string())
            .execute(state.store.pool())
            .await
            .expect("stamp old");

        let (status, _, body) = respond(
            progress_handler(State(state.clone()), board, Path(seed.issue.to_string())).await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let snapshots = body.as_array().expect("snapshots");
        assert_eq!(snapshots.len(), 2);
        let running_snap = &snapshots[0];
        assert_eq!(running_snap["invocationId"], running.id.to_string());
        assert_eq!(running_snap["runId"], seed.run.to_string());
        assert_eq!(running_snap["done"], false);
        assert_eq!(running_snap["progress"], 3.0);
        assert_eq!(running_snap["total"], Value::Null);
        assert_eq!(running_snap["message"], "Working hard");
        assert_eq!(
            running_snap["updatedAt"],
            fmt(now - time::Duration::minutes(1))
        );
        assert!(
            running_snap["nativeToolName"]
                .as_str()
                .is_some_and(|n| n.starts_with("app_"))
        );
        let finished_snap = &snapshots[1];
        assert_eq!(finished_snap["invocationId"], finished.id.to_string());
        assert_eq!(finished_snap["done"], true);
        assert_eq!(finished_snap["progress"], 0.0);
        assert_eq!(finished_snap["message"], Value::Null);
    }

    async fn seed_catalog(
        state: &AppState,
        seed: &Seed,
        tool_name: &str,
        ui_meta: Option<&str>,
    ) -> String {
        let app_id: String =
            sqlx::query_scalar("SELECT application_id FROM tool_connections WHERE id = ?")
                .bind(seed.connection.to_string())
                .fetch_one(state.store.pool())
                .await
                .expect("app id");
        let entry_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO tool_catalog_entries (id, company_id, application_id, connection_id, \
             name, tool_name, description, input_schema, ui_meta, risk_level, version_hash, \
             first_seen_at, last_seen_at, created_at, updated_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'Desc', '{\"type\":\"object\",\"properties\":{}}', ?, 'write', 'vh1', ?, ?, ?, ?)",
        )
        .bind(entry_id.to_string())
        .bind(seed.company.to_string())
        .bind(&app_id)
        .bind(seed.connection.to_string())
        .bind(tool_name.to_lowercase())
        .bind(tool_name)
        .bind(ui_meta)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .bind(AT)
        .execute(state.store.pool())
        .await
        .expect("catalog entry");
        let descriptors = crate::routes_tool_gateways::build_descriptors(state, seed.company)
            .await
            .expect("descriptors");
        descriptors
            .iter()
            .find(|descriptor| descriptor.upstream_tool_name == tool_name)
            .expect("descriptor")
            .name
            .clone()
    }

    async fn seed_include_profile(state: &AppState, seed: &Seed, key: &str, tool_name: &str) {
        let profile_id = state
            .store
            .create_tool_profile(
                seed.company,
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
                seed.company,
                profile_id,
                "agent",
                &seed.agent.to_string(),
                100,
                &json!({}),
                None,
                None,
            )
            .await
            .expect("binding");
    }

    async fn seed_policy(state: &AppState, seed: &Seed, policy_type: &str, tool_name: &str) {
        state
            .store
            .create_policy(
                seed.company,
                &paperclip_db::NewToolPolicy {
                    name: "ViewAsk".to_owned(),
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

    async fn grant(state: &AppState, seed: &Seed, keys: &[&str]) {
        grant_for(state, seed, seed.user, keys).await
    }

    async fn grant_for(state: &AppState, seed: &Seed, user: Uuid, keys: &[&str]) {
        state
            .store
            .set_principal_grants(
                seed.company,
                "user",
                &user.to_string(),
                &keys
                    .iter()
                    .map(|key| ((*key).to_owned(), None))
                    .collect::<Vec<_>>(),
                None,
            )
            .await
            .expect("grants");
    }

    async fn tool_call(
        state: &AppState,
        actor: Actor,
        seed: &Seed,
        view: Uuid,
        body: Value,
    ) -> (StatusCode, HeaderMap, Value) {
        respond(
            tool_calls_handler(
                State(state.clone()),
                actor,
                Path((seed.issue.to_string(), view.to_string())),
                Bytes::from(body.to_string()),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn tool_calls_are_tried_and_stamped() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let gateway_name = seed_catalog(
            &state,
            &seed,
            "DisplayMeetings",
            Some("{\"resourceUri\":\"ui://circleback/meetings.html\",\"visibility\":[\"model\",\"app\"]}"),
        )
        .await;
        seed_include_profile(&state, &seed, "tc-view", &gateway_name).await;
        grant(&state, &seed, &["tools:use", "tasks:assign"]).await;
        let board = session_board(seed.user, vec![seed.company]);

        let (status, headers, body) = tool_call(
            &state,
            board,
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings", "arguments": { "q": 1 } }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["isError"], true);
        assert_eq!(body["content"][0]["type"], "text");
        // No post-gate no-store on this route (TS tool-access sender).
        assert!(headers.get("cache-control").is_none());

        // Invocation stamped as a test-origin MCP Apps view call.
        let row: Option<String> = sqlx::query_scalar(
            "SELECT policy_explanation FROM tool_invocations \
             WHERE company_id = ? AND connection_id = ? ORDER BY created_at DESC LIMIT 1",
        )
        .bind(seed.company.to_string())
        .bind(seed.connection.to_string())
        .fetch_optional(state.store.pool())
        .await
        .expect("latest invocation");
        let explanation: Value =
            serde_json::from_str(&row.expect("row")).expect("explanation json");
        assert_eq!(explanation["testCall"], true);
        assert_eq!(
            explanation["mcpAppViewCall"]["issueId"],
            seed.issue.to_string()
        );
    }

    #[tokio::test]
    async fn tool_calls_ask_first_text() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let gateway_name = seed_catalog(&state, &seed, "DisplayMeetings", None).await;
        seed_include_profile(&state, &seed, "tc-view", &gateway_name).await;
        seed_policy(&state, &seed, "require_approval", &gateway_name).await;
        grant(&state, &seed, &["tools:use", "tasks:assign"]).await;
        let board = session_board(seed.user, vec![seed.company]);

        let (status, _, body) = tool_call(
            &state,
            board,
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["isError"], true);
        assert_eq!(
            body["content"][0]["text"],
            "This action needs approval first. It was sent for review."
        );
    }

    #[tokio::test]
    async fn tool_calls_guard_matrix() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let gateway_name = seed_catalog(&state, &seed, "DisplayMeetings", None).await;
        seed_include_profile(&state, &seed, "tc-view", &gateway_name).await;
        let member = state
            .store
            .create_user("member", &format!("member-{}@x.io", Uuid::new_v4()), None)
            .await
            .expect("member user");
        state
            .store
            .ensure_membership(seed.company, "user", &member.id.to_string(), Some("viewer"))
            .await
            .expect("member membership");
        let board = session_board(member.id, vec![seed.company]);

        // No tool permission: exact 403 text.
        let (status, _, body) = tool_call(
            &state,
            board.clone(),
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            body["error"],
            "Missing one of permissions: tools:use, tools:manage_connections"
        );

        // tools:use without tasks:assign: test-as-agent 403.
        grant_for(&state, &seed, member.id, &["tools:use"]).await;
        let (status, _, body) = tool_call(
            &state,
            board.clone(),
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "This agent is not available for testing");

        // Full grants: unknown tool name is the pinned 404.
        grant_for(&state, &seed, member.id, &["tools:use", "tasks:assign"]).await;
        let (status, _, body) = tool_call(
            &state,
            board.clone(),
            &seed,
            view.id,
            json!({ "name": "Nope" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "Tool \"Nope\" is not available to this app");
        assert_eq!(body["reasonCode"], "mcp_app_tool_not_found");

        // Bad view uuid collapses to View not found (never Task).
        let (status, _, body) = respond(
            tool_calls_handler(
                State(state.clone()),
                board.clone(),
                Path((seed.issue.to_string(), "not-a-uuid".to_owned())),
                Bytes::from_static(b"{}"),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["error"], "View not found");

        // Agent actor dies at the board gate.
        let (status, _, _) = tool_call(
            &state,
            agent_actor(&seed),
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        // Validation: unknown key 400.
        let (status, _, body) = tool_call(
            &state,
            board.clone(),
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings", "extra": 1 }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "Validation error");

        // View without an agent: route-level 403 (before test-as).
        let orphan = state
            .store
            .insert_tool_mcp_app_view(&NewToolMcpAppView {
                company_id: seed.company,
                invocation_id: None,
                issue_id: Some(seed.issue),
                run_id: None,
                agent_id: None,
                responsible_user_id: None,
                connection_id: seed.connection,
                catalog_entry_id: None,
                application_name: "Circleback".to_owned(),
                tool_name: "Display meetings".to_owned(),
                upstream_tool_name: "DisplayMeetings".to_owned(),
                resource_uri: "ui://circleback/meetings.html".to_owned(),
                tool_input: "{}".to_owned(),
                tool_result: "{\"content\":[]}".to_owned(),
                model_context: None,
                model_context_updated_at: None,
                created_at: AT.to_owned(),
            })
            .await
            .expect("orphan view");
        let (status, _, body) = tool_call(
            &state,
            board,
            &seed,
            orphan.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["error"], "This view's agent no longer exists");
    }

    #[tokio::test]
    async fn tool_calls_model_only_tool_404() {
        let state = local_state().await;
        let seed = make_seed(&state).await;
        let view = insert_view(&state, &seed, AT).await;
        let gateway_name = seed_catalog(
            &state,
            &seed,
            "DisplayMeetings",
            Some("{\"visibility\":[\"model\"]}"),
        )
        .await;
        seed_include_profile(&state, &seed, "tc-view", &gateway_name).await;
        grant(&state, &seed, &["tools:use", "tasks:assign"]).await;
        let board = session_board(seed.user, vec![seed.company]);

        let (status, _, body) = tool_call(
            &state,
            board,
            &seed,
            view.id,
            json!({ "name": "DisplayMeetings" }),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["reasonCode"], "mcp_app_tool_not_found");
    }
}
