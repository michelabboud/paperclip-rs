//! Tool runtime slots + runtime health (W3-26; plan
//! `docs/plans/parity/w3-26-runtime-slots.md`): company and
//! gateway slot control over migration 0097. Stop/restart are
//! DB-only row transitions exactly as TS
//! (`tool-runtime-supervisor.ts`): no process is spawned or
//! killed here (live per-call spawn stays W3-22b, D26).
//! Guards are board-only `tools:manage_runtime` (D5 pinned
//! divergence from TS agent admission); runtime-health
//! enforces it too (wave-3-split finding-2 fix).

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{NewToolRuntimeSlot, ToolConnectionRow, ToolRuntimeSlotRow};
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::config::DeploymentMode;
use crate::error::ApiError;
use crate::routes_access::permission_held;
use crate::routes_github_oauth::rfc3339_now;
use crate::routes_tool_gallery::{board_membership, parse_company};

/// TS supervisor defaults (tool-runtime-supervisor.ts:9-18).
const RESTART_BACKOFF_MS: i64 = 1_000;
const RESTART_BACKOFF_MAX_MS: i64 = 60_000;
const RESTART_STORM_WINDOW_MS: i64 = 60_000;
const RESTART_STORM_LIMIT: i64 = 3;
const STUCK_SLOT_MS: i64 = 5 * 60 * 1000;
const HEALTH_WINDOW_MS: i64 = 3_600_000;
/// TS TOOL_RUNTIME_AUDIT_WRITE_FAILURE_METRIC (tool-runtime-metrics.ts:5).
const AUDIT_WRITE_FAILURE_METRIC: &str = "audit_write_failed";
const RUNBOOK_PATH: &str = "doc/MCP-RUNTIME-OPERATIONS.md";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{company_id}/tools/runtime-slots",
            get(list_company_slots),
        )
        .route(
            "/api/companies/{company_id}/tools/runtime-slots/{slot_id}/stop",
            post(stop_company_slot),
        )
        .route(
            "/api/companies/{company_id}/tools/runtime-slots/{slot_id}/restart",
            post(restart_company_slot),
        )
        .route(
            "/api/companies/{company_id}/tools/runtime-health",
            get(runtime_health),
        )
        .route("/api/tool-gateway/runtime-slots", get(list_gateway_slots))
        .route(
            "/api/tool-gateway/runtime-slots/{slot_id}/stop",
            post(stop_gateway_slot),
        )
        .route(
            "/api/tool-gateway/runtime-slots/{slot_id}/restart",
            post(restart_gateway_slot),
        )
}

fn json_response(status: StatusCode, value: Value) -> Response {
    (status, Json(value)).into_response()
}

// ----------------------------------------------------------------
// Time helpers (RFC3339 stamps are TEXT; parse for arithmetic)
// ----------------------------------------------------------------

fn parse_stamp(value: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(value, &Rfc3339).ok()
}

fn format_stamp(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).expect("OffsetDateTime formats Rfc3339")
}

fn parse_map(value: Option<&String>) -> Option<OffsetDateTime> {
    value.and_then(|text| parse_stamp(text))
}

// ----------------------------------------------------------------
// Supervisor-shaped control error (TS ToolRuntimeSupervisorError)
// ----------------------------------------------------------------

#[derive(Debug)]
pub(crate) struct SlotControlError {
    pub status: StatusCode,
    pub message: String,
    pub reason_code: String,
    pub details: Value,
}

impl SlotControlError {
    fn new(status: StatusCode, message: &str, reason_code: &str, details: Value) -> Self {
        Self {
            status,
            message: message.to_owned(),
            reason_code: reason_code.to_owned(),
            details,
        }
    }

    /// Company envelope: TS HttpError {error, code, details:{code,...}}.
    fn into_company(self) -> ApiError {
        let mut details = match self.details {
            Value::Object(map) => map,
            other => {
                let mut map = Map::new();
                map.insert("value".to_owned(), other);
                map
            }
        };
        details.insert("code".to_owned(), Value::String(self.reason_code.clone()));
        ApiError::detailed(
            self.status,
            self.message,
            self.reason_code,
            Value::Object(details),
        )
    }

    /// Gateway envelope: TS sendGatewayError {error, reasonCode, ...details}.
    fn into_gateway_response(self) -> Response {
        let mut body = Map::new();
        body.insert("error".to_owned(), Value::String(self.message));
        body.insert("reasonCode".to_owned(), Value::String(self.reason_code));
        if let Value::Object(details) = self.details {
            for (key, value) in details {
                body.insert(key, value);
            }
        }
        (self.status, Json(Value::Object(body))).into_response()
    }
}

// ----------------------------------------------------------------
// Guards + lookup (D5/D6 pinned order)
// ----------------------------------------------------------------

async fn require_tools_runtime(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<String, ApiError> {
    let membership = board_membership(state, actor, company_id).await?;
    if !permission_held(state, actor, company_id, "tools:manage_runtime").await? {
        return Err(ApiError::forbidden(
            "Missing permission: tools:manage_runtime",
        ));
    }
    Ok(membership.user_id)
}

fn parse_slot_id(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::bad_request("Expected a resource identifier"))
}

/// Slot existence/company fence (TS guard binding stage);
/// masked 404 with the TS guard text.
async fn load_slot(
    state: &AppState,
    company_id: Uuid,
    slot_id: Uuid,
) -> Result<ToolRuntimeSlotRow, ApiError> {
    state
        .store
        .get_runtime_slot(company_id, slot_id)
        .await?
        .ok_or_else(|| ApiError::not_found("Connection management resource not found"))
}

// ----------------------------------------------------------------
// Projections (TS slots.ts:10-47 = 32 fields; supervisor = 10)
// ----------------------------------------------------------------

fn metadata_value(row: &ToolRuntimeSlotRow) -> Value {
    serde_json::from_str(&row.metadata).unwrap_or(Value::Null)
}

fn metadata_object(row: &ToolRuntimeSlotRow) -> Map<String, Value> {
    match metadata_value(row) {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

pub(crate) fn to_runtime_slot_json(row: &ToolRuntimeSlotRow) -> Value {
    let opt_uuid = |value: Option<Uuid>| match value {
        Some(id) => Value::String(id.to_string()),
        None => Value::Null,
    };
    let opt_str = |value: &Option<String>| match value {
        Some(text) => Value::String(text.clone()),
        None => Value::Null,
    };
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "applicationId": opt_uuid(row.application_id),
        "connectionId": opt_uuid(row.connection_id),
        "projectWorkspaceId": opt_uuid(row.project_workspace_id),
        "executionWorkspaceId": opt_uuid(row.execution_workspace_id),
        "issueId": opt_uuid(row.issue_id),
        "ownerScopeType": row.owner_scope_type,
        "ownerScopeId": opt_str(&row.owner_scope_id),
        "runtimeKind": row.runtime_kind,
        "slotKey": row.slot_key,
        "status": row.status,
        "reuseKey": opt_str(&row.reuse_key),
        "workspaceScope": opt_str(&row.workspace_scope),
        "credentialScopeHash": opt_str(&row.credential_scope_hash),
        "provider": opt_str(&row.provider),
        "providerRef": opt_str(&row.provider_ref),
        "processId": row.process_id,
        "commandTemplateKey": opt_str(&row.command_template_key),
        "healthStatus": row.health_status,
        "healthMessage": opt_str(&row.health_message),
        "lastHealthCheckAt": opt_str(&row.last_health_check_at),
        "lastStartedAt": opt_str(&row.last_started_at),
        "startedAt": opt_str(&row.started_at),
        "stoppedAt": opt_str(&row.stopped_at),
        "lastUsedAt": opt_str(&row.last_used_at),
        "idleExpiresAt": opt_str(&row.idle_expires_at),
        "idleDeadlineAt": opt_str(&row.idle_deadline_at),
        "lastError": opt_str(&row.last_error),
        "metadata": metadata_value(row),
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

fn slot_view_json(row: &ToolRuntimeSlotRow) -> Value {
    let metadata = metadata_object(row);
    let use_count = metadata
        .get("useCount")
        .and_then(number_value)
        .map_or(Value::Null, number_json);
    let opt_str = |value: &Option<String>| match value {
        Some(text) => Value::String(text.clone()),
        None => Value::Null,
    };
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "connectionKey": row.slot_key,
        "providerType": "mcp_stdio_fixture",
        "status": row.status,
        "startedAt": opt_str(&row.started_at),
        "lastUsedAt": opt_str(&row.last_used_at),
        "stoppedAt": opt_str(&row.stopped_at),
        "useCount": use_count,
        "metadata": Value::Object(metadata),
    })
}

/// TS numberValue: numeric coercion, null when not finite.
fn number_value(value: &Value) -> Option<f64> {
    let parsed = match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    parsed.is_finite().then_some(parsed)
}

fn number_json(value: f64) -> Value {
    if value == value.trunc() && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

// ----------------------------------------------------------------
// Supervisor audit/activity writers (TS writeAudit/writeActivity)
// ----------------------------------------------------------------

async fn write_slot_audit(
    state: &AppState,
    company_id: Uuid,
    slot_id: Option<Uuid>,
    action: &str,
    outcome: &str,
    reason_code: Option<&str>,
    details: Value,
) -> Result<(), ApiError> {
    let mut merged = Map::new();
    merged.insert(
        "slotId".to_owned(),
        slot_id.map_or(Value::Null, |id| Value::String(id.to_string())),
    );
    merged.insert(
        "hostId".to_owned(),
        Value::String(state.runtime_host_id.clone()),
    );
    merged.insert("runId".to_owned(), Value::Null);
    merged.insert("issueId".to_owned(), Value::Null);
    if let Value::Object(extra) = details {
        for (key, value) in extra {
            merged.insert(key, value);
        }
    }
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
                connection_id: None,
                catalog_entry_id: None,
                actor_type: "system".to_owned(),
                actor_id: Some("tool-runtime-supervisor".to_owned()),
                action: action.to_owned(),
                outcome: outcome.to_owned(),
                reason_code: reason_code.map(str::to_owned),
                details: Value::Object(merged),
            },
        )
        .await?;
    Ok(())
}

async fn write_slot_activity(
    state: &AppState,
    company_id: Uuid,
    slot_id: Uuid,
    action: &str,
    details: Value,
) -> Result<(), ApiError> {
    let mut merged = Map::new();
    merged.insert(
        "hostId".to_owned(),
        Value::String(state.runtime_host_id.clone()),
    );
    if let Value::Object(extra) = details {
        for (key, value) in extra {
            merged.insert(key, value);
        }
    }
    state
        .store
        .log_activity(
            company_id,
            "system",
            "tool-runtime-supervisor",
            action,
            "tool_runtime_slot",
            &slot_id.to_string(),
            None,
            None,
            &Value::Object(merged),
        )
        .await?;
    Ok(())
}

async fn write_user_activity(
    state: &AppState,
    company_id: Uuid,
    actor_user: &str,
    action: &str,
    slot_id: Uuid,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            company_id,
            "user",
            actor_user,
            action,
            "tool_runtime_slot",
            &slot_id.to_string(),
            None,
            None,
            &details,
        )
        .await?;
    Ok(())
}

fn merged_metadata(row: &ToolRuntimeSlotRow, edits: Value) -> String {
    let mut metadata = metadata_object(row);
    if let Value::Object(extra) = edits {
        for (key, value) in extra {
            metadata.insert(key, value);
        }
    }
    Value::Object(metadata).to_string()
}

fn assert_local_stdio_available(state: &AppState) -> Result<(), SlotControlError> {
    if state.config.deployment_mode == DeploymentMode::Authenticated
        && state.config.deployment_exposure == "public"
        && state.trusted_runtime_host.is_none()
    {
        return Err(SlotControlError::new(
            StatusCode::FORBIDDEN,
            "Local stdio MCP runtime is unavailable in authenticated public deployments without a trusted runtime host",
            "local_stdio_unavailable_in_public_mode",
            json!({
                "deploymentMode": state.config.deployment_mode.as_str(),
                "deploymentExposure": state.config.deployment_exposure,
            }),
        ));
    }
    Ok(())
}

async fn load_slot_for_control(
    state: &AppState,
    company_id: Uuid,
    slot_id: Uuid,
) -> Result<ToolRuntimeSlotRow, SlotControlError> {
    let row = state
        .store
        .get_runtime_slot(company_id, slot_id)
        .await
        .map_err(store_control_error)?;
    row.ok_or_else(|| {
        SlotControlError::new(
            StatusCode::NOT_FOUND,
            "Runtime slot not found",
            "runtime_slot_not_found",
            json!({ "slotId": slot_id.to_string() }),
        )
    })
}

fn assert_local_stdio_kind(row: &ToolRuntimeSlotRow) -> Result<(), SlotControlError> {
    if row.runtime_kind == "local_stdio" {
        return Ok(());
    }
    Err(SlotControlError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "Runtime control is only supported for local stdio slots",
        "runtime_control_unsupported",
        json!({
            "slotId": row.id.to_string(),
            "runtimeKind": row.runtime_kind,
        }),
    ))
}

/// TS supervisor stopSlot (tool-runtime-supervisor.ts:768-829).
pub(crate) async fn stop_slot(
    state: &AppState,
    company_id: Uuid,
    slot_id: Uuid,
    reason: &str,
) -> Result<ToolRuntimeSlotRow, SlotControlError> {
    let row = load_slot_for_control(state, company_id, slot_id).await?;
    assert_local_stdio_kind(&row)?;
    let at = rfc3339_now();
    let mut next = row.clone();
    next.status = "stopped".to_owned();
    next.stopped_at = Some(at.clone());
    next.idle_deadline_at = None;
    next.idle_expires_at = None;
    next.health_status = "ok".to_owned();
    next.health_message = Some("Runtime slot stopped.".to_owned());
    next.metadata = merged_metadata(&row, json!({ "stoppedReason": reason, "stoppedAt": at }));
    next.updated_at = at;
    let stopped = state
        .store
        .update_runtime_slot(company_id, &next)
        .await
        .map_err(store_control_error)?;
    write_slot_audit(
        state,
        company_id,
        Some(slot_id),
        "runtime_stopped",
        "success",
        Some(reason),
        json!({ "slotKey": stopped.slot_key }),
    )
    .await
    .map_err(api_control_error)?;
    write_slot_activity(
        state,
        company_id,
        slot_id,
        "tool_runtime_slot.stopped",
        json!({ "slotKey": stopped.slot_key, "reason": reason }),
    )
    .await
    .map_err(api_control_error)?;
    Ok(stopped)
}

fn store_control_error(err: paperclip_db::StoreError) -> SlotControlError {
    SlotControlError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err.to_string(),
        "internal_error",
        json!({}),
    )
}

fn api_control_error(err: ApiError) -> SlotControlError {
    SlotControlError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        &err.to_string(),
        "internal_error",
        json!({}),
    )
}

fn assert_restart_allowed(
    row: &ToolRuntimeSlotRow,
    metadata: &Map<String, Value>,
    at: OffsetDateTime,
) -> Result<(), SlotControlError> {
    if let Some(until) = metadata
        .get("restartSuppressedUntil")
        .and_then(Value::as_str)
        .and_then(parse_stamp)
        && until > at
    {
        return Err(SlotControlError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Runtime restart storm suppression is active",
            "runtime_restart_suppressed",
            json!({
                "slotId": row.id.to_string(),
                "suppressedUntil": format_stamp(until),
            }),
        ));
    }
    if let Some(until) = metadata
        .get("restartBackoffUntil")
        .and_then(Value::as_str)
        .and_then(parse_stamp)
        && until > at
    {
        return Err(SlotControlError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Runtime restart backoff is active",
            "runtime_restart_backoff",
            json!({
                "slotId": row.id.to_string(),
                "backoffUntil": format_stamp(until),
            }),
        ));
    }
    Ok(())
}

/// TS restartMetadata (tool-runtime-supervisor.ts:329-349).
fn restart_metadata(
    state: &AppState,
    row: &ToolRuntimeSlotRow,
    metadata: &Map<String, Value>,
    reason: &str,
    at: OffsetDateTime,
) -> Map<String, Value> {
    let mut next = metadata.clone();
    let window_started = metadata
        .get("restartWindowStartedAt")
        .and_then(Value::as_str)
        .and_then(parse_stamp);
    let in_same_window = window_started.is_some_and(|started| {
        (at - started).whole_milliseconds() <= RESTART_STORM_WINDOW_MS as i128
    });
    let prior_count = metadata
        .get("restartCount")
        .and_then(number_value)
        .unwrap_or(0.0) as i64;
    let restart_count = if in_same_window { prior_count + 1 } else { 1 };
    let suppressed = restart_count > RESTART_STORM_LIMIT;
    let backoff_ms = i64::min(
        RESTART_BACKOFF_MAX_MS,
        RESTART_BACKOFF_MS * 2i64.pow(u32::try_from(restart_count - 1).unwrap_or(0)),
    );
    next.insert(
        "hostId".to_owned(),
        Value::String(state.runtime_host_id.clone()),
    );
    next.insert("restartCount".to_owned(), json!(restart_count));
    next.insert(
        "restartWindowStartedAt".to_owned(),
        Value::String(format_stamp(if in_same_window {
            window_started.expect("same window has a start")
        } else {
            at
        })),
    );
    next.insert(
        "restartBackoffUntil".to_owned(),
        if backoff_ms > 0 {
            Value::String(format_stamp(at + Duration::milliseconds(backoff_ms)))
        } else {
            Value::Null
        },
    );
    next.insert(
        "restartSuppressedUntil".to_owned(),
        if suppressed {
            Value::String(format_stamp(
                at + Duration::milliseconds(RESTART_STORM_WINDOW_MS),
            ))
        } else {
            Value::Null
        },
    );
    next.insert("lastRestartAt".to_owned(), Value::String(format_stamp(at)));
    next.insert(
        "lastRestartReason".to_owned(),
        Value::String(reason.to_owned()),
    );
    next.insert(
        "previousProviderRef".to_owned(),
        row.provider_ref.clone().map_or(Value::Null, Value::String),
    );
    next
}

/// TS startSlot (tool-runtime-supervisor.ts:351-460), restart
/// reasons only reach here from restart_slot.
async fn start_slot(
    state: &AppState,
    company_id: Uuid,
    row: &ToolRuntimeSlotRow,
    reason: &str,
) -> Result<ToolRuntimeSlotRow, SlotControlError> {
    let at = OffsetDateTime::now_utc();
    let at_stamp = format_stamp(at);
    let current = metadata_object(row);
    let counts_as_restart = reason != "lazy_start";
    let next_metadata = if counts_as_restart {
        assert_restart_allowed(row, &current, at)?;
        restart_metadata(state, row, &current, reason, at)
    } else {
        let mut next = current.clone();
        next.insert(
            "hostId".to_owned(),
            Value::String(state.runtime_host_id.clone()),
        );
        next.insert("lastStartAt".to_owned(), Value::String(at_stamp.clone()));
        next.insert(
            "lastStartReason".to_owned(),
            Value::String(reason.to_owned()),
        );
        next.insert("restartBackoffUntil".to_owned(), Value::Null);
        next.insert("restartSuppressedUntil".to_owned(), Value::Null);
        next
    };
    if counts_as_restart
        && next_metadata
            .get("restartSuppressedUntil")
            .is_some_and(Value::is_string)
    {
        let suppressed_until = next_metadata
            .get("restartSuppressedUntil")
            .cloned()
            .unwrap_or(Value::Null);
        let mut failed = row.clone();
        failed.status = "failed".to_owned();
        failed.health_status = "error".to_owned();
        failed.health_message = Some("Restart storm suppression is active.".to_owned());
        failed.last_error = Some("restart_storm_suppressed".to_owned());
        failed.metadata = Value::Object(next_metadata).to_string();
        failed.updated_at = at_stamp;
        state
            .store
            .update_runtime_slot(company_id, &failed)
            .await
            .map_err(store_control_error)?;
        write_slot_audit(
            state,
            company_id,
            Some(row.id),
            "runtime_restart_suppressed",
            "failure",
            Some("runtime_restart_suppressed"),
            json!({ "slotKey": row.slot_key }),
        )
        .await
        .map_err(api_control_error)?;
        return Err(SlotControlError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Runtime restart storm suppression is active",
            "runtime_restart_suppressed",
            json!({
                "slotId": row.id.to_string(),
                "suppressedUntil": suppressed_until,
            }),
        ));
    }
    let provider_ref = format!("local-stdio:{}:{}", state.runtime_host_id, Uuid::now_v7());
    let mut merged = next_metadata;
    merged.insert(
        "hostId".to_owned(),
        Value::String(state.runtime_host_id.clone()),
    );
    merged.insert(
        "process".to_owned(),
        json!({
            "simulated": true,
            "supervisorPid": std::process::id(),
            "spawnedPid": Value::Null,
            "providerRef": provider_ref,
            "startedAt": at_stamp,
        }),
    );
    merged.insert(
        "resourceLimits".to_owned(),
        json!({
            "memoryMb": Value::Null,
            "memoryCeilingSupported": cfg!(target_os = "linux"),
        }),
    );
    let mut started = row.clone();
    started.status = "running".to_owned();
    started.provider = Some("paperclip".to_owned());
    started.provider_ref = Some(provider_ref.clone());
    started.process_id = None;
    started.health_status = "ok".to_owned();
    started.health_message = Some("Local stdio runtime is running.".to_owned());
    started.started_at = Some(at_stamp.clone());
    started.last_started_at = Some(at_stamp.clone());
    started.stopped_at = None;
    started.idle_deadline_at = None;
    started.idle_expires_at = None;
    started.last_error = None;
    started.metadata = Value::Object(merged).to_string();
    started.updated_at = at_stamp;
    let started = state
        .store
        .update_runtime_slot(company_id, &started)
        .await
        .map_err(store_control_error)?;
    write_slot_audit(
        state,
        company_id,
        Some(started.id),
        "runtime_started",
        "success",
        Some(reason),
        json!({ "slotKey": started.slot_key, "providerRef": provider_ref }),
    )
    .await
    .map_err(api_control_error)?;
    write_slot_activity(
        state,
        company_id,
        started.id,
        "tool_runtime_slot.started",
        json!({ "slotKey": started.slot_key, "reason": reason }),
    )
    .await
    .map_err(api_control_error)?;
    Ok(started)
}

/// TS supervisor restartSlot (tool-runtime-supervisor.ts:831-885).
async fn restart_slot(
    state: &AppState,
    company_id: Uuid,
    slot_id: Uuid,
) -> Result<ToolRuntimeSlotRow, SlotControlError> {
    assert_local_stdio_available(state)?;
    let row = load_slot_for_control(state, company_id, slot_id).await?;
    assert_local_stdio_kind(&row)?;
    let at = rfc3339_now();
    let mut prestopped = row.clone();
    prestopped.status = "stopped".to_owned();
    prestopped.stopped_at = Some(at.clone());
    prestopped.idle_deadline_at = None;
    prestopped.idle_expires_at = None;
    prestopped.health_status = "ok".to_owned();
    prestopped.health_message = Some("Runtime slot stopped for restart.".to_owned());
    prestopped.metadata = merged_metadata(
        &row,
        json!({ "stoppedReason": "explicit_restart", "stoppedAt": at }),
    );
    prestopped.updated_at = at;
    let prestopped = state
        .store
        .update_runtime_slot(company_id, &prestopped)
        .await
        .map_err(store_control_error)?;
    write_slot_audit(
        state,
        company_id,
        Some(slot_id),
        "runtime_stopped",
        "success",
        Some("explicit_restart"),
        json!({ "slotKey": prestopped.slot_key }),
    )
    .await
    .map_err(api_control_error)?;
    start_slot(state, company_id, &prestopped, "explicit_restart").await
}

/// TS stopExpiredIdleSlots (tool-runtime-supervisor.ts:217-260):
/// lazily stop running/idle slots past their idle deadline.
async fn reap_expired_slots(state: &AppState, company_id: Uuid) -> Result<(), ApiError> {
    let at = rfc3339_now();
    let rows = state
        .store
        .list_runtime_slots_expiring(company_id, &at)
        .await?;
    for row in rows {
        let mut next = row.clone();
        next.status = "stopped".to_owned();
        next.stopped_at = Some(at.clone());
        next.idle_deadline_at = None;
        next.idle_expires_at = None;
        next.health_status = "ok".to_owned();
        next.health_message = Some("Stopped after idle TTL.".to_owned());
        next.metadata = merged_metadata(
            &row,
            json!({ "stoppedReason": "idle_ttl_expired", "stoppedAt": at }),
        );
        next.updated_at = at.clone();
        let stopped = state.store.update_runtime_slot(company_id, &next).await?;
        write_slot_audit(
            state,
            company_id,
            Some(stopped.id),
            "runtime_stopped",
            "success",
            Some("idle_ttl_expired"),
            json!({ "slotKey": stopped.slot_key }),
        )
        .await?;
    }
    Ok(())
}

// ----------------------------------------------------------------
// Company handlers (R1-R4)
// ----------------------------------------------------------------

async fn list_company_slots(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_company): Path<String>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    require_tools_runtime(&state, &actor, company_id).await?;
    let slots = state.store.list_runtime_slots(company_id).await?;
    let views: Vec<Value> = slots.iter().map(to_runtime_slot_json).collect();
    Ok(json_response(
        StatusCode::OK,
        json!({ "runtimeSlots": views }),
    ))
}

/// D6 order: membership visibility → slot parse/existence →
/// permission → service.
async fn company_control_prelude(
    state: &AppState,
    actor: &Actor,
    raw_company: &str,
    raw_slot: &str,
) -> Result<(Uuid, String), ApiError> {
    let company_id = parse_company(raw_company)?;
    let membership = board_membership(state, actor, company_id).await?;
    let slot_id = parse_slot_id(raw_slot)?;
    load_slot(state, company_id, slot_id).await?;
    if !permission_held(state, actor, company_id, "tools:manage_runtime").await? {
        return Err(ApiError::forbidden(
            "Missing permission: tools:manage_runtime",
        ));
    }
    Ok((company_id, membership.user_id))
}

fn operator_details(row: &ToolRuntimeSlotRow) -> Value {
    json!({
        "runtimeKind": row.runtime_kind,
        "status": row.status,
        "slotKey": row.slot_key,
    })
}

async fn stop_company_slot(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, raw_slot)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (company_id, actor_user) =
        company_control_prelude(&state, &actor, &raw_company, &raw_slot).await?;
    let slot_id = parse_slot_id(&raw_slot)?;
    let stopped = stop_slot(&state, company_id, slot_id, "operator_stop")
        .await
        .map_err(SlotControlError::into_company)?;
    write_user_activity(
        &state,
        company_id,
        &actor_user,
        "tool_runtime_slot.operator_stopped",
        slot_id,
        operator_details(&stopped),
    )
    .await?;
    Ok(json_response(
        StatusCode::OK,
        to_runtime_slot_json(&stopped),
    ))
}

async fn restart_company_slot(
    State(state): State<AppState>,
    actor: Actor,
    Path((raw_company, raw_slot)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let (company_id, actor_user) =
        company_control_prelude(&state, &actor, &raw_company, &raw_slot).await?;
    let slot_id = parse_slot_id(&raw_slot)?;
    let started = restart_slot(&state, company_id, slot_id)
        .await
        .map_err(SlotControlError::into_company)?;
    write_user_activity(
        &state,
        company_id,
        &actor_user,
        "tool_runtime_slot.operator_restarted",
        slot_id,
        operator_details(&started),
    )
    .await?;
    Ok(json_response(
        StatusCode::OK,
        to_runtime_slot_json(&started),
    ))
}

// ----------------------------------------------------------------
// Gateway handlers (R5-R7)
// ----------------------------------------------------------------

fn gateway_query_company(query: &HashMap<String, String>) -> Option<String> {
    query.get("companyId").cloned()
}

fn gateway_body_company(
    body: &Option<Json<Value>>,
    query: &HashMap<String, String>,
) -> Option<String> {
    body.as_ref()
        .and_then(|Json(value)| value.get("companyId"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| gateway_query_company(query))
}

async fn gateway_membership(
    state: &AppState,
    actor: &Actor,
    raw_company: Option<String>,
) -> Result<(Uuid, String), ApiError> {
    let raw = raw_company
        .filter(|value| !value.is_empty())
        .ok_or_else(|| ApiError::bad_request("companyId is required"))?;
    let company_id =
        Uuid::parse_str(&raw).map_err(|_| ApiError::bad_request("companyId is required"))?;
    let membership = board_membership(state, actor, company_id).await?;
    Ok((company_id, membership.user_id))
}

async fn assert_runtime_permission(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    if !permission_held(state, actor, company_id, "tools:manage_runtime").await? {
        return Err(ApiError::forbidden(
            "Missing permission: tools:manage_runtime",
        ));
    }
    Ok(())
}

async fn list_gateway_slots(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let (company_id, _) = gateway_membership(&state, &actor, gateway_query_company(&query)).await?;
    assert_runtime_permission(&state, &actor, company_id).await?;
    reap_expired_slots(&state, company_id).await?;
    let slots = state.store.list_runtime_slots(company_id).await?;
    let views: Vec<Value> = slots
        .iter()
        .filter(|row| matches!(row.status.as_str(), "starting" | "running" | "idle"))
        .map(slot_view_json)
        .collect();
    Ok(json_response(StatusCode::OK, Value::Array(views)))
}

async fn gateway_control_prelude(
    state: &AppState,
    actor: &Actor,
    raw_company: Option<String>,
    raw_slot: &str,
) -> Result<(Uuid, String), ApiError> {
    let (company_id, actor_user) = gateway_membership(state, actor, raw_company).await?;
    let slot_id = parse_slot_id(raw_slot)?;
    load_slot(state, company_id, slot_id).await?;
    assert_runtime_permission(state, actor, company_id).await?;
    Ok((company_id, actor_user))
}

async fn stop_gateway_slot(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_slot): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (company_id, actor_user) = gateway_control_prelude(
        &state,
        &actor,
        gateway_body_company(&body, &query),
        &raw_slot,
    )
    .await?;
    let slot_id = parse_slot_id(&raw_slot)?;
    match stop_slot(&state, company_id, slot_id, "explicit_stop").await {
        Ok(stopped) => {
            write_user_activity(
                &state,
                company_id,
                &actor_user,
                "tool_runtime.stopped",
                slot_id,
                json!({}),
            )
            .await?;
            Ok(json_response(StatusCode::OK, slot_view_json(&stopped)))
        }
        Err(err) => Ok(err.into_gateway_response()),
    }
}

async fn restart_gateway_slot(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_slot): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Option<Json<Value>>,
) -> Result<Response, ApiError> {
    let (company_id, actor_user) = gateway_control_prelude(
        &state,
        &actor,
        gateway_body_company(&body, &query),
        &raw_slot,
    )
    .await?;
    let slot_id = parse_slot_id(&raw_slot)?;
    match restart_slot(&state, company_id, slot_id).await {
        Ok(started) => {
            write_user_activity(
                &state,
                company_id,
                &actor_user,
                "tool_runtime.restarted",
                slot_id,
                json!({}),
            )
            .await?;
            Ok(json_response(StatusCode::OK, slot_view_json(&started)))
        }
        Err(err) => Ok(err.into_gateway_response()),
    }
}

// ----------------------------------------------------------------
// Runtime health summary (TS runtime/health.ts:19-425 port)
// ----------------------------------------------------------------

fn percent(numerator: i64, denominator: i64) -> f64 {
    if denominator <= 0 {
        return 0.0;
    }
    ((numerator as f64 / denominator as f64) * 1000.0).round() / 10.0
}

fn percentile_95(values: &[f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let index = (((95.0 / 100.0) * sorted.len() as f64).ceil() as usize)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted.get(index).copied()
}

fn format_rate(rate: f64) -> String {
    if rate == rate.trunc() {
        format!("{}", rate as i64)
    } else {
        format!("{rate:.1}")
    }
}

fn runtime_alert(
    name: &str,
    severity: &str,
    firing: bool,
    threshold: &str,
    observed: String,
    description: &str,
    first_responder_action: &str,
) -> Value {
    json!({
        "name": name,
        "severity": severity,
        "status": if firing { "firing" } else { "ok" },
        "threshold": threshold,
        "observed": observed,
        "description": description,
        "firstResponderAction": first_responder_action,
        "runbookSection": RUNBOOK_PATH,
    })
}

async fn runtime_health_summary(state: &AppState, company_id: Uuid) -> Result<Value, ApiError> {
    let generated_at = OffsetDateTime::now_utc();
    let window_start = generated_at - Duration::milliseconds(HEALTH_WINDOW_MS);
    let window_start_stamp = format_stamp(window_start);
    let slots = state.store.list_runtime_slots(company_id).await?;
    let connections = state.store.list_tool_connections(company_id).await?;
    let audit_rows = state
        .store
        .list_tool_access_audit_events_since(company_id, &window_start_stamp)
        .await?;
    let call_events = state
        .store
        .list_tool_call_events_since(company_id, &window_start_stamp)
        .await?;
    let counter_sum = state
        .store
        .sum_runtime_metric(company_id, AUDIT_WRITE_FAILURE_METRIC, &window_start_stamp)
        .await?;

    let count_status = |statuses: &[&str]| {
        slots
            .iter()
            .filter(|slot| statuses.contains(&slot.status.as_str()))
            .count() as i64
    };
    let active_slots: Vec<&ToolRuntimeSlotRow> = slots
        .iter()
        .filter(|slot| matches!(slot.status.as_str(), "starting" | "running" | "idle"))
        .collect();
    let stale = |slot: &ToolRuntimeSlotRow| {
        let progress = parse_map(slot.last_used_at.as_ref())
            .or_else(|| parse_map(slot.started_at.as_ref()))
            .or_else(|| parse_stamp(&slot.updated_at));
        progress.is_some_and(|at| (generated_at - at).whole_milliseconds() > STUCK_SLOT_MS as i128)
    };
    let stuck_starting = active_slots
        .iter()
        .filter(|slot| slot.status == "starting" && stale(slot))
        .count() as i64;
    let stuck_running = active_slots
        .iter()
        .filter(|slot| slot.status == "running" && stale(slot))
        .count() as i64;

    let terminal: Vec<_> = call_events
        .iter()
        .filter(|event| {
            matches!(
                event.event_type.as_str(),
                "call_completed" | "call_failed" | "call_denied"
            )
        })
        .collect();
    let tool_calls = terminal.len() as i64;
    let tool_timeouts = terminal
        .iter()
        .filter(|event| event.outcome == "timeout")
        .count() as i64;
    let tool_failures = terminal
        .iter()
        .filter(|event| event.outcome == "failure")
        .count() as i64;
    let durations: Vec<f64> = audit_rows
        .iter()
        .filter_map(|row| {
            row.details
                .get("durationMs")
                .and_then(number_value)
                .filter(|value| *value >= 0.0)
        })
        .collect();
    let capacity_deferrals = audit_rows
        .iter()
        .filter(|row| {
            row.action == "runtime_deferred"
                || row.reason_code.as_deref() == Some("runtime_company_capacity_exhausted")
                || row.reason_code.as_deref() == Some("runtime_host_capacity_exhausted")
        })
        .count() as i64;
    let restart_attempts = audit_rows
        .iter()
        .filter(|row| {
            row.action == "runtime_started" && row.reason_code.as_deref() != Some("lazy_start")
        })
        .count() as i64;
    let restart_suppressions = audit_rows
        .iter()
        .filter(|row| {
            row.action == "runtime_restart_suppressed"
                || row.reason_code.as_deref() == Some("runtime_restart_suppressed")
        })
        .count() as i64;
    let idle_evictions = audit_rows
        .iter()
        .filter(|row| {
            row.action == "runtime_stopped"
                && row.reason_code.as_deref() == Some("idle_ttl_expired")
        })
        .count() as i64;
    let missing_secret_failures = audit_rows
        .iter()
        .filter(|row| {
            row.reason_code.as_deref() == Some("missing_secret")
                || (row.outcome == "failure"
                    && row
                        .reason_code
                        .as_deref()
                        .is_some_and(|code| code.contains("secret")))
        })
        .count() as i64;
    let legacy_audit_failures = audit_rows
        .iter()
        .filter(|row| {
            row.action == "runtime_audit_write_failed"
                || row.reason_code.as_deref() == Some("audit_write_failed")
        })
        .count() as i64;
    let audit_write_failures = counter_sum + legacy_audit_failures;

    let enabled_path: Vec<_> = connections
        .iter()
        .filter(|conn| conn.status == "active" && conn.enabled)
        .collect();
    let disabled_connections = connections
        .iter()
        .filter(|conn| conn.status == "disabled")
        .count() as i64;
    let degraded_connections = enabled_path
        .iter()
        .filter(|conn| {
            matches!(
                conn.health_status.as_str(),
                "degraded" | "failed" | "error" | "missing_secret"
            )
        })
        .count() as i64;
    let remote_http_connections = connections
        .iter()
        .filter(|conn| conn.status != "archived" && conn.transport == "mcp_remote")
        .count() as i64;
    let local_stdio_connections = connections
        .iter()
        .filter(|conn| conn.status != "archived" && conn.transport == "local_stdio")
        .count() as i64;

    let timeout_rate = percent(tool_timeouts, tool_calls);
    let failure_rate = percent(tool_failures, tool_calls);
    let average_latency = if durations.is_empty() {
        Value::Null
    } else {
        let mean = durations.iter().sum::<f64>() / durations.len() as f64;
        number_json(mean.round())
    };
    let p95_latency = percentile_95(&durations).map_or(Value::Null, number_json);

    let metrics = json!({
        "windowStartedAt": window_start_stamp,
        "windowEndedAt": format_stamp(generated_at),
        "activeSlots": active_slots.len() as i64,
        "startingSlots": count_status(&["starting"]),
        "runningSlots": count_status(&["running"]),
        "idleSlots": count_status(&["idle"]),
        "failedSlots": count_status(&["failed", "error"]),
        "stoppedSlots": count_status(&["stopped", "disabled"]),
        "stuckStartingSlots": stuck_starting,
        "stuckRunningSlots": stuck_running,
        "capacityDeferralsLastHour": capacity_deferrals,
        "restartAttemptsLastHour": restart_attempts,
        "restartSuppressionsLastHour": restart_suppressions,
        "idleEvictionsLastHour": idle_evictions,
        "toolCallsLastHour": tool_calls,
        "toolTimeoutsLastHour": tool_timeouts,
        "toolFailuresLastHour": tool_failures,
        "timeoutRateLastHour": timeout_rate,
        "failureRateLastHour": failure_rate,
        "averageToolLatencyMsLastHour": average_latency,
        "p95ToolLatencyMsLastHour": p95_latency,
        "missingSecretFailuresLastHour": missing_secret_failures,
        "auditWriteFailuresLastHour": audit_write_failures,
        "activeConnections": enabled_path.len() as i64,
        "disabledConnections": disabled_connections,
        "degradedConnections": degraded_connections,
        "remoteHttpConnections": remote_http_connections,
        "localStdioConnections": local_stdio_connections,
    });

    let recommendations = vec![
        runtime_alert(
            "mcp_runtime_stuck_starting_slot",
            "critical",
            stuck_starting > 0,
            "Any starting slot older than 5 minutes.",
            format!("{stuck_starting} stuck starting slot(s)."),
            "A local stdio runtime slot is stuck before it reaches running state.",
            "Inspect the slot health/logs, stop the slot, restart it once, then disable the connection if the slot sticks again.",
        ),
        runtime_alert(
            "mcp_runtime_stuck_running_slot",
            "critical",
            stuck_running > 0,
            "Any running slot with no progress for 5 minutes.",
            format!("{stuck_running} stuck running slot(s)."),
            "A runtime slot is running but has not recorded progress inside the supervisor stuck-slot window.",
            "Inspect recent audit events and active tool calls; restart the slot only after confirming no healthy call is still in progress.",
        ),
        runtime_alert(
            "mcp_runtime_high_timeout_rate",
            if tool_timeouts >= 10 || timeout_rate >= 25.0 {
                "critical"
            } else {
                "warning"
            },
            tool_timeouts >= 3 && timeout_rate >= 10.0,
            "Warning at >=3 timeouts and >=10% timeout rate in 1 hour; critical at >=10 timeouts or >=25%.",
            format!(
                "{tool_timeouts} timeout(s), {}% timeout rate.",
                format_rate(timeout_rate)
            ),
            "Tool gateway calls are timing out or being runtime-deferred at an elevated rate.",
            "Check upstream MCP health, Paperclip runtime capacity, and recent gateway audit failures before retrying workloads.",
        ),
        runtime_alert(
            "mcp_runtime_high_error_rate",
            if tool_failures >= 10 || failure_rate >= 25.0 {
                "critical"
            } else {
                "warning"
            },
            tool_failures >= 5 && failure_rate >= 10.0,
            "Warning at >=5 failures and >=10% failure rate in 1 hour; critical at >=10 failures or >=25%.",
            format!(
                "{tool_failures} failure(s), {}% failure rate.",
                format_rate(failure_rate)
            ),
            "Tool gateway calls are failing after policy authorization.",
            "Group audit failures by reasonCode, then fix credentials/config or disable the affected connection.",
        ),
        runtime_alert(
            "mcp_runtime_capacity_deferrals_repeated",
            if capacity_deferrals >= 10 {
                "critical"
            } else {
                "warning"
            },
            capacity_deferrals >= 3,
            "Warning at >=3 capacity deferrals in 1 hour; critical at >=10.",
            format!("{capacity_deferrals} capacity deferral(s) in 1 hour."),
            "The runtime supervisor is refusing local stdio work because company or host slot capacity is exhausted.",
            "Stop idle/stale slots, lower noisy workloads, or raise slot caps only after confirming host capacity.",
        ),
        runtime_alert(
            "mcp_runtime_restart_storm",
            if restart_suppressions > 0 {
                "critical"
            } else {
                "warning"
            },
            restart_suppressions > 0 || restart_attempts >= 3,
            "Warning at >=3 restarts in 1 hour; critical on any restart suppression.",
            format!(
                "{restart_attempts} restart attempt(s), {restart_suppressions} suppression(s)."
            ),
            "Runtime slots are restarting repeatedly or have hit restart-storm suppression.",
            "Stop the affected slot, inspect stderr/audit reason codes, and keep the connection disabled until the template/upstream is fixed.",
        ),
        runtime_alert(
            "mcp_runtime_connection_health_degraded",
            if degraded_connections > 0 {
                "critical"
            } else {
                "warning"
            },
            degraded_connections > 0 || disabled_connections > 0,
            "Any active enabled connection with degraded/failed/missing-secret health, or any disabled enabled-path connection.",
            format!(
                "{degraded_connections} degraded connection(s), {disabled_connections} disabled connection(s)."
            ),
            "A configured MCP connection is not healthy or has been disabled.",
            "Run a connection health check, refresh catalog after recovery, or keep the connection disabled and route agents to alternatives.",
        ),
        runtime_alert(
            "mcp_runtime_missing_secret_failures",
            if missing_secret_failures >= 3 {
                "critical"
            } else {
                "warning"
            },
            missing_secret_failures > 0,
            "Warning on any missing-secret failure; critical at >=3 in 1 hour.",
            format!("{missing_secret_failures} missing-secret failure(s) in 1 hour."),
            "A connection or tool call needed a bound secret that could not be resolved.",
            "Check secret bindings and provider health without printing secret values; rotate or rebind missing secrets.",
        ),
        runtime_alert(
            "mcp_runtime_audit_write_failures",
            "critical",
            audit_write_failures > 0,
            "Any audit write failure.",
            format!("{audit_write_failures} audit write failure(s) in 1 hour."),
            "Tool gateway audit writes failed, reducing incident traceability.",
            "Treat as a control-plane incident: check database writes, activity log writes, and retry only after audit durability is restored.",
        ),
    ];
    let firing: Vec<Value> = recommendations
        .iter()
        .filter(|alert| alert.get("status").and_then(Value::as_str) == Some("firing"))
        .cloned()
        .collect();
    let status = if firing
        .iter()
        .any(|alert| alert.get("severity").and_then(Value::as_str) == Some("critical"))
    {
        "critical"
    } else if firing.is_empty() {
        "ok"
    } else {
        "degraded"
    };
    let local_stdio_supported = state.config.deployment_mode == DeploymentMode::LocalTrusted
        || state.trusted_runtime_host.is_some();
    let local_stdio_note = if local_stdio_supported {
        "local_stdio is available for local trusted mode or through the configured trusted MCP runtime host.".to_owned()
    } else {
        format!(
            "local_stdio should stay disabled for {}/{}; use mcp_remote or configure a trusted runtime worker.",
            state.config.deployment_mode.as_str(),
            state.config.deployment_exposure
        )
    };
    Ok(json!({
        "status": status,
        "generatedAt": format_stamp(generated_at),
        "runbookPath": RUNBOOK_PATH,
        "metrics": metrics,
        "supportMatrix": {
            "remoteHttp": {
                "supported": true,
                "note": "mcp_remote MCP connections are supported in hosted cloud and local deployments.",
            },
            "localStdio": {
                "supported": local_stdio_supported,
                "note": local_stdio_note,
            },
        },
        "alerts": firing,
        "recommendations": recommendations,
    }))
}

async fn runtime_health(
    State(state): State<AppState>,
    actor: Actor,
    Path(raw_company): Path<String>,
) -> Result<Response, ApiError> {
    let company_id = parse_company(&raw_company)?;
    // D5 / finding-2: runtime-health enforces tools:manage_runtime.
    require_tools_runtime(&state, &actor, company_id).await?;
    let summary = runtime_health_summary(&state, company_id).await?;
    Ok(json_response(StatusCode::OK, summary))
}

// ----------------------------------------------------------------
// Lifecycle wiring helpers (S3): ensure/mirror/stamp/projection
// ----------------------------------------------------------------

/// TS `String(connection.config.templateId)` + the raw value
/// for metadata (slots.ts:65-82).
fn connection_template_id(connection: &ToolConnectionRow) -> (String, Value) {
    let config: Value = serde_json::from_str(&connection.config).unwrap_or(Value::Null);
    match config.get("templateId") {
        Some(Value::String(text)) => (text.clone(), Value::String(text.clone())),
        Some(Value::Null) | None => ("undefined".to_owned(), Value::Null),
        Some(other) => (other.to_string(), other.clone()),
    }
}

fn slot_key_for(connection: &ToolConnectionRow) -> String {
    format!("mcp:{}:{}", connection.company_id, connection.id)
}

/// TS ensureRuntimeSlot (slots.ts:50-84): local_stdio only,
/// never cognee-cloud; existing row returned unchanged.
pub(crate) async fn ensure_slot_for_connection(
    state: &AppState,
    connection: &ToolConnectionRow,
) -> Result<Option<ToolRuntimeSlotRow>, ApiError> {
    if connection.transport != "local_stdio" {
        return Ok(None);
    }
    let (template_key, template_value) = connection_template_id(connection);
    if template_key == "paperclip.cognee-cloud" {
        return Ok(None);
    }
    let new = NewToolRuntimeSlot {
        application_id: Some(connection.application_id),
        connection_id: Some(connection.id),
        project_workspace_id: None,
        execution_workspace_id: None,
        issue_id: None,
        owner_scope_type: "connection".to_owned(),
        owner_scope_id: Some(connection.id.to_string()),
        runtime_kind: "local_stdio".to_owned(),
        slot_key: slot_key_for(connection),
        status: "stopped".to_owned(),
        reuse_key: None,
        workspace_scope: None,
        credential_scope_hash: None,
        provider: Some("paperclip".to_owned()),
        provider_ref: Some(format!("template:{template_key}")),
        process_id: None,
        command_template_key: Some(template_key),
        health_status: "unchecked".to_owned(),
        health_message: None,
        last_health_check_at: None,
        last_started_at: None,
        started_at: None,
        stopped_at: None,
        last_used_at: None,
        idle_expires_at: None,
        idle_deadline_at: None,
        last_error: None,
        metadata: json!({ "templateId": template_value }).to_string(),
    };
    Ok(Some(
        state
            .store
            .ensure_runtime_slot(connection.company_id, &new)
            .await?,
    ))
}

/// TS updateConnectionHealth slot leg (health.ts:173-182):
/// local_stdio only; hits pre-existing rows by connection,
/// never creates one.
pub(crate) async fn mirror_slot_health(
    state: &AppState,
    connection: &ToolConnectionRow,
    status: &str,
    message: Option<&str>,
    at: &str,
) -> Result<(), ApiError> {
    if connection.transport != "local_stdio" {
        return Ok(());
    }
    state
        .store
        .update_runtime_slot_health_by_connection(
            connection.company_id,
            connection.id,
            status,
            message,
            at,
        )
        .await?;
    Ok(())
}

/// TS publication slot leg (publication.ts:355-366):
/// ensure BEFORE the ok stamp, so a just-created slot ends
/// ok/Approved/lastHealthCheckAt set.
pub(crate) async fn stamp_slot_on_publication(
    state: &AppState,
    connection: &ToolConnectionRow,
    refreshed_at: &str,
) -> Result<(), ApiError> {
    if connection.transport != "local_stdio" {
        return Ok(());
    }
    ensure_slot_for_connection(state, connection).await?;
    state
        .store
        .update_runtime_slot_health_by_connection(
            connection.company_id,
            connection.id,
            "ok",
            Some("Approved stdio template is ready."),
            refreshed_at,
        )
        .await?;
    Ok(())
}

/// TS health-result `runtimeSlot` projection: null unless a
/// local_stdio (non-cognee, non-ai) slot row exists.
pub(crate) async fn slot_projection(
    state: &AppState,
    connection: &ToolConnectionRow,
) -> Result<Value, ApiError> {
    if connection.transport != "local_stdio" || connection.connection_purpose == "ai" {
        return Ok(Value::Null);
    }
    let (template_key, _) = connection_template_id(connection);
    if template_key == "paperclip.cognee-cloud" {
        return Ok(Value::Null);
    }
    let row = state
        .store
        .get_runtime_slot_by_key(connection.company_id, &slot_key_for(connection))
        .await?;
    Ok(row.as_ref().map_or(Value::Null, to_runtime_slot_json))
}

#[cfg(test)]
mod runtime_slots_tests {
    use super::*;
    use crate::auth::BoardSource;
    use paperclip_db::{NewToolAccessAuditEvent, NewToolRuntimeSlot, Store};

    fn local_config() -> crate::config::Config {
        let home = std::env::temp_dir().join(format!(
            "paperclip-w326-route-test-{}-{}",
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

    fn sample_slot(slot_key: &str) -> NewToolRuntimeSlot {
        NewToolRuntimeSlot {
            application_id: None,
            connection_id: None,
            project_workspace_id: None,
            execution_workspace_id: None,
            issue_id: None,
            owner_scope_type: "connection".to_owned(),
            owner_scope_id: None,
            runtime_kind: "local_stdio".to_owned(),
            slot_key: slot_key.to_owned(),
            status: "stopped".to_owned(),
            reuse_key: None,
            workspace_scope: None,
            credential_scope_hash: None,
            provider: Some("paperclip".to_owned()),
            provider_ref: Some("template:paperclip.echo-calculator-time".to_owned()),
            process_id: None,
            command_template_key: Some("paperclip.echo-calculator-time".to_owned()),
            health_status: "unchecked".to_owned(),
            health_message: None,
            last_health_check_at: None,
            last_started_at: None,
            started_at: None,
            stopped_at: None,
            last_used_at: None,
            idle_expires_at: None,
            idle_deadline_at: None,
            last_error: None,
            metadata: "{\"templateId\":\"paperclip.echo-calculator-time\"}".to_owned(),
        }
    }

    async fn seed_slot(state: &AppState, cid: Uuid, slot_key: &str) -> ToolRuntimeSlotRow {
        state
            .store
            .create_runtime_slot(cid, &sample_slot(slot_key))
            .await
            .expect("seed slot")
    }

    async fn call_company_list(state: &AppState, actor: Actor, cid: Uuid) -> (StatusCode, Value) {
        respond(list_company_slots(State(state.clone()), actor, Path(cid.to_string())).await).await
    }

    async fn call_company_stop(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        slot: &str,
    ) -> (StatusCode, Value) {
        respond(
            stop_company_slot(
                State(state.clone()),
                actor,
                Path((cid.to_string(), slot.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_company_restart(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        slot: &str,
    ) -> (StatusCode, Value) {
        respond(
            restart_company_slot(
                State(state.clone()),
                actor,
                Path((cid.to_string(), slot.to_owned())),
            )
            .await,
        )
        .await
    }

    async fn call_health(state: &AppState, actor: Actor, cid: Uuid) -> (StatusCode, Value) {
        respond(runtime_health(State(state.clone()), actor, Path(cid.to_string())).await).await
    }

    fn query_with_company(cid: Uuid) -> HashMap<String, String> {
        HashMap::from([("companyId".to_owned(), cid.to_string())])
    }

    async fn call_gateway_list(
        state: &AppState,
        actor: Actor,
        query: HashMap<String, String>,
    ) -> (StatusCode, Value) {
        respond(list_gateway_slots(State(state.clone()), actor, Query(query)).await).await
    }

    async fn call_gateway_stop(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        slot: &str,
    ) -> (StatusCode, Value) {
        respond(
            stop_gateway_slot(
                State(state.clone()),
                actor,
                Path(slot.to_owned()),
                Query(query_with_company(cid)),
                Some(Json(json!({ "companyId": cid.to_string() }))),
            )
            .await,
        )
        .await
    }

    async fn call_gateway_restart(
        state: &AppState,
        actor: Actor,
        cid: Uuid,
        slot: &str,
    ) -> (StatusCode, Value) {
        respond(
            restart_gateway_slot(
                State(state.clone()),
                actor,
                Path(slot.to_owned()),
                Query(query_with_company(cid)),
                Some(Json(json!({ "companyId": cid.to_string() }))),
            )
            .await,
        )
        .await
    }

    #[tokio::test]
    async fn company_list_shape_and_guards() {
        let state = local_state().await;
        let cid = seed_company(&state, "S1").await;
        let admin = member_with_role(&state, cid, "admin", "S1Admin").await;
        let viewer = member_with_role(&state, cid, "viewer", "S1Viewer").await;
        let operator = member_with_role(&state, cid, "operator", "S1Op").await;
        let slot = seed_slot(&state, cid, "mcp:conn-1").await;
        let (status, body) = call_company_list(&state, session_board(admin, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let slots = body["runtimeSlots"].as_array().expect("runtimeSlots");
        assert_eq!(slots.len(), 1);
        let view = &slots[0];
        assert_eq!(view["id"], slot.id.to_string());
        assert_eq!(view["companyId"], cid.to_string());
        assert_eq!(view["runtimeKind"], "local_stdio");
        assert_eq!(view["status"], "stopped");
        assert_eq!(view["slotKey"], "mcp:conn-1");
        assert_eq!(view["healthStatus"], "unchecked");
        assert_eq!(view["processId"], Value::Null);
        assert_eq!(
            view["providerRef"],
            "template:paperclip.echo-calculator-time"
        );
        assert_eq!(
            view["metadata"]["templateId"],
            "paperclip.echo-calculator-time"
        );
        // Viewer: 403 on list, health (finding-2), and stop.
        let (status, body) = call_company_list(&state, session_board(viewer, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        assert_eq!(body["error"], "Missing permission: tools:manage_runtime");
        let (status, body) = call_health(&state, session_board(viewer, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        let (status, body) = call_company_stop(
            &state,
            session_board(viewer, vec![cid]),
            cid,
            &slot.id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // Operator holds tools:manage_runtime by role grant.
        let (status, body) =
            call_company_list(&state, session_board(operator, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }

    #[tokio::test]
    async fn company_stop_restart_flow_and_lookup_errors() {
        let state = local_state().await;
        let cid = seed_company(&state, "S2").await;
        let admin = member_with_role(&state, cid, "admin", "S2Admin").await;
        let slot = seed_slot(&state, cid, "mcp:flow").await;
        let actor = || session_board(admin, vec![cid]);
        // Restart from stopped -> running (simulated start).
        let (status, body) = call_company_restart(&state, actor(), cid, &slot.id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "running");
        assert_eq!(body["healthStatus"], "ok");
        assert_eq!(body["healthMessage"], "Local stdio runtime is running.");
        assert_eq!(body["processId"], Value::Null);
        let provider_ref = body["providerRef"].as_str().expect("providerRef");
        assert!(provider_ref.starts_with("local-stdio:"), "{provider_ref}");
        assert_eq!(body["metadata"]["process"]["simulated"], true);
        assert_eq!(body["metadata"]["process"]["providerRef"], provider_ref);
        assert_eq!(body["metadata"]["restartCount"], 1);
        assert_eq!(body["metadata"]["lastRestartReason"], "explicit_restart");
        assert_eq!(
            body["metadata"]["previousProviderRef"],
            "template:paperclip.echo-calculator-time"
        );
        // Stop -> stopped with operator reason (backoff from the
        // restart above is still listed in metadata but stop
        // never consults it).
        let (status, body) = call_company_stop(&state, actor(), cid, &slot.id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "stopped");
        assert_eq!(body["healthMessage"], "Runtime slot stopped.");
        assert_eq!(body["metadata"]["stoppedReason"], "operator_stop");
        // Idempotent second stop succeeds (no status guard in TS).
        let (status, body) = call_company_stop(&state, actor(), cid, &slot.id.to_string()).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "stopped");
        // Unknown slot -> masked guard 404; malformed id -> 400.
        let (status, body) =
            call_company_stop(&state, actor(), cid, &Uuid::now_v7().to_string()).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
        assert_eq!(body["error"], "Connection management resource not found");
        let (status, body) = call_company_stop(&state, actor(), cid, "not-a-uuid").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "Expected a resource identifier");
    }

    #[tokio::test]
    async fn restart_backoff_then_storm_suppression() {
        let state = local_state().await;
        let cid = seed_company(&state, "S3").await;
        let admin = member_with_role(&state, cid, "admin", "S3Admin").await;
        let actor = || session_board(admin, vec![cid]);
        let now = OffsetDateTime::now_utc();
        let backoff_until = format_stamp(now + Duration::seconds(600));
        let mut seeded = sample_slot("mcp:backoff");
        seeded.metadata = json!({
            "templateId": "paperclip.echo-calculator-time",
            "restartCount": 1,
            "restartWindowStartedAt": format_stamp(now),
            "restartBackoffUntil": backoff_until,
            "restartSuppressedUntil": Value::Null,
        })
        .to_string();
        let slot = state
            .store
            .create_runtime_slot(cid, &seeded)
            .await
            .expect("seed backoff slot");
        let (status, body) = call_company_restart(&state, actor(), cid, &slot.id.to_string()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "runtime_restart_backoff");
        assert_eq!(body["details"]["code"], "runtime_restart_backoff");
        assert_eq!(body["details"]["slotId"], slot.id.to_string());
        // Prestop committed before the backoff assert.
        let after = state
            .store
            .get_runtime_slot(cid, slot.id)
            .await
            .expect("get")
            .expect("present");
        assert_eq!(after.status, "stopped");
        assert_eq!(
            after.health_message.as_deref(),
            Some("Runtime slot stopped for restart.")
        );
        // Storm: count 3 inside the window -> next restart
        // computes count 4 > limit 3 and suppresses.
        let mut stormy = sample_slot("mcp:storm");
        stormy.metadata = json!({
            "templateId": "paperclip.echo-calculator-time",
            "restartCount": 3,
            "restartWindowStartedAt": format_stamp(now),
            "restartBackoffUntil": Value::Null,
            "restartSuppressedUntil": Value::Null,
        })
        .to_string();
        let storm_slot = state
            .store
            .create_runtime_slot(cid, &stormy)
            .await
            .expect("seed storm slot");
        let (status, body) =
            call_company_restart(&state, actor(), cid, &storm_slot.id.to_string()).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
        assert_eq!(body["code"], "runtime_restart_suppressed");
        let failed = state
            .store
            .get_runtime_slot(cid, storm_slot.id)
            .await
            .expect("get storm")
            .expect("present");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.health_status, "error");
        assert_eq!(
            failed.last_error.as_deref(),
            Some("restart_storm_suppressed")
        );
    }

    #[tokio::test]
    async fn non_stdio_kind_rejected_422() {
        let state = local_state().await;
        let cid = seed_company(&state, "S4").await;
        let admin = member_with_role(&state, cid, "admin", "S4Admin").await;
        let mut remote = sample_slot("mcp:remote");
        remote.runtime_kind = "remote_session".to_owned();
        let slot = state
            .store
            .create_runtime_slot(cid, &remote)
            .await
            .expect("seed remote slot");
        let (status, body) = call_company_stop(
            &state,
            session_board(admin, vec![cid]),
            cid,
            &slot.id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["code"], "runtime_control_unsupported");
        assert_eq!(body["details"]["runtimeKind"], "remote_session");
    }

    #[tokio::test]
    async fn gateway_list_reaps_and_filters_active_only() {
        let state = local_state().await;
        let cid = seed_company(&state, "S5").await;
        let admin = member_with_role(&state, cid, "admin", "S5Admin").await;
        let viewer = member_with_role(&state, cid, "viewer", "S5Viewer").await;
        let mut expiring_new = sample_slot("mcp:expiring");
        expiring_new.status = "running".to_owned();
        expiring_new.idle_deadline_at = Some("2026-06-01T12:00:00.000Z".to_owned());
        expiring_new.metadata = "{\"useCount\":2}".to_owned();
        let expiring = state
            .store
            .create_runtime_slot(cid, &expiring_new)
            .await
            .expect("seed expiring");
        let mut idle_new = sample_slot("mcp:idle-live");
        idle_new.status = "idle".to_owned();
        idle_new.idle_deadline_at = Some("2999-01-01T00:00:00.000Z".to_owned());
        idle_new.metadata = "{\"useCount\":7}".to_owned();
        let idle = state
            .store
            .create_runtime_slot(cid, &idle_new)
            .await
            .expect("seed idle");
        seed_slot(&state, cid, "mcp:stopped-one").await;
        // Missing companyId -> 400.
        let (status, body) =
            call_gateway_list(&state, session_board(admin, vec![cid]), HashMap::new()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["error"], "companyId is required");
        // Viewer -> 403.
        let (status, body) = call_gateway_list(
            &state,
            session_board(viewer, vec![cid]),
            query_with_company(cid),
        )
        .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
        // Admin list: lazy reap stops the expired slot; only
        // the live idle slot remains, slim view shape.
        let (status, body) = call_gateway_list(
            &state,
            session_board(admin, vec![cid]),
            query_with_company(cid),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let views = body.as_array().expect("bare array");
        assert_eq!(views.len(), 1);
        assert_eq!(views[0]["id"], idle.id.to_string());
        assert_eq!(views[0]["connectionKey"], "mcp:idle-live");
        assert_eq!(views[0]["providerType"], "mcp_stdio_fixture");
        assert_eq!(views[0]["useCount"], 7);
        let reaped = state
            .store
            .get_runtime_slot(cid, expiring.id)
            .await
            .expect("get reaped")
            .expect("present");
        assert_eq!(reaped.status, "stopped");
        assert_eq!(
            reaped.health_message.as_deref(),
            Some("Stopped after idle TTL.")
        );
        // Gateway stop/restart return the slim view.
        let (status, body) = call_gateway_stop(
            &state,
            session_board(admin, vec![cid]),
            cid,
            &idle.id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["id"], idle.id.to_string());
        assert_eq!(body["status"], "stopped");
        assert_eq!(body["connectionKey"], "mcp:idle-live");
        let (status, body) = call_gateway_restart(
            &state,
            session_board(admin, vec![cid]),
            cid,
            &idle.id.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "running");
    }

    async fn seed_audit(
        state: &AppState,
        cid: Uuid,
        action: &str,
        outcome: &str,
        reason_code: Option<&str>,
        details: Value,
    ) {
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
                    actor_type: "system".to_owned(),
                    actor_id: Some("tool-runtime-supervisor".to_owned()),
                    action: action.to_owned(),
                    outcome: outcome.to_owned(),
                    reason_code: reason_code.map(str::to_owned),
                    details,
                },
            )
            .await
            .expect("seed audit");
    }

    async fn seed_degraded_stdio_connection(state: &AppState, cid: Uuid) {
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some("app-h".to_owned()),
                    name: "App".to_owned(),
                    type_: "mcp_stdio".to_owned(),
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
        let id = Uuid::now_v7();
        let now = rfc3339_now();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, status, health_status, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'local_stdio', 'active', 'error', 1, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{id}"))
        .bind(&now)
        .bind(&now)
        .execute(state.store.pool())
        .await
        .expect("seed connection");
    }

    #[tokio::test]
    async fn health_summary_critical_case() {
        let state = local_state().await;
        let cid = seed_company(&state, "S6").await;
        let admin = member_with_role(&state, cid, "admin", "S6Admin").await;
        seed_degraded_stdio_connection(&state, cid).await;
        let mut stale_new = sample_slot("mcp:stale");
        stale_new.status = "running".to_owned();
        stale_new.started_at = Some(format_stamp(
            OffsetDateTime::now_utc() - Duration::minutes(10),
        ));
        state
            .store
            .create_runtime_slot(cid, &stale_new)
            .await
            .expect("seed stale slot");
        seed_audit(
            &state,
            cid,
            "runtime_deferred",
            "failure",
            Some("runtime_host_capacity_exhausted"),
            json!({ "durationMs": 100 }),
        )
        .await;
        seed_audit(
            &state,
            cid,
            "runtime_restart_suppressed",
            "failure",
            Some("runtime_restart_suppressed"),
            json!({ "durationMs": 300 }),
        )
        .await;
        let now = rfc3339_now();
        for outcome in ["timeout", "success"] {
            sqlx::query(
                "INSERT INTO tool_call_events \
                 (id, company_id, event_type, outcome, created_at) \
                 VALUES (?, ?, 'call_completed', ?, ?)",
            )
            .bind(Uuid::now_v7().to_string())
            .bind(cid.to_string())
            .bind(outcome)
            .bind(&now)
            .execute(state.store.pool())
            .await
            .expect("seed call event");
        }
        state
            .store
            .increment_runtime_metric(cid, AUDIT_WRITE_FAILURE_METRIC, &now, &now)
            .await
            .expect("counter 1");
        state
            .store
            .increment_runtime_metric(cid, AUDIT_WRITE_FAILURE_METRIC, &now, &now)
            .await
            .expect("counter 2");
        let (status, body) = call_health(&state, session_board(admin, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "critical", "{body}");
        let metrics = &body["metrics"];
        assert_eq!(metrics["activeSlots"], 1);
        assert_eq!(metrics["runningSlots"], 1);
        assert_eq!(metrics["stuckRunningSlots"], 1);
        assert_eq!(metrics["capacityDeferralsLastHour"], 1);
        assert_eq!(metrics["restartSuppressionsLastHour"], 1);
        assert_eq!(metrics["toolCallsLastHour"], 2);
        assert_eq!(metrics["toolTimeoutsLastHour"], 1);
        assert_eq!(metrics["timeoutRateLastHour"].as_f64(), Some(50.0));
        assert_eq!(metrics["degradedConnections"], 1);
        assert_eq!(metrics["localStdioConnections"], 1);
        assert_eq!(metrics["auditWriteFailuresLastHour"], 2);
        assert_eq!(metrics["averageToolLatencyMsLastHour"], 200);
        assert_eq!(metrics["p95ToolLatencyMsLastHour"], 300);
        let alert_names: Vec<&str> = body["alerts"]
            .as_array()
            .expect("alerts")
            .iter()
            .filter_map(|alert| alert["name"].as_str())
            .collect();
        assert!(
            alert_names.contains(&"mcp_runtime_stuck_running_slot"),
            "{alert_names:?}"
        );
        assert!(
            alert_names.contains(&"mcp_runtime_restart_storm"),
            "{alert_names:?}"
        );
        assert!(
            alert_names.contains(&"mcp_runtime_connection_health_degraded"),
            "{alert_names:?}"
        );
        assert!(
            alert_names.contains(&"mcp_runtime_audit_write_failures"),
            "{alert_names:?}"
        );
        assert_eq!(body["recommendations"].as_array().expect("recs").len(), 9);
        assert_eq!(body["supportMatrix"]["localStdio"]["supported"], true);
        assert_eq!(body["supportMatrix"]["remoteHttp"]["supported"], true);
        assert_eq!(body["runbookPath"], RUNBOOK_PATH);
    }

    #[tokio::test]
    async fn health_summary_ok_case() {
        let state = local_state().await;
        let cid = seed_company(&state, "S7").await;
        let admin = member_with_role(&state, cid, "admin", "S7Admin").await;
        let (status, body) = call_health(&state, session_board(admin, vec![cid]), cid).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "ok", "{body}");
        assert_eq!(body["metrics"]["activeSlots"], 0);
        assert_eq!(body["metrics"]["degradedConnections"], 0);
        assert_eq!(body["metrics"]["auditWriteFailuresLastHour"], 0);
        assert_eq!(body["metrics"]["averageToolLatencyMsLastHour"], Value::Null);
        assert!(body["alerts"].as_array().expect("alerts").is_empty());
        assert_eq!(body["recommendations"].as_array().expect("recs").len(), 9);
        let degraded = body["recommendations"]
            .as_array()
            .expect("recs")
            .iter()
            .find(|alert| alert["name"] == "mcp_runtime_connection_health_degraded")
            .expect("degraded alert");
        assert_eq!(degraded["status"], "ok");
        assert_eq!(
            degraded["observed"],
            "0 degraded connection(s), 0 disabled connection(s)."
        );
    }

    async fn seed_stdio_connection(state: &AppState, cid: Uuid, config_json: &str) -> Uuid {
        let id = Uuid::now_v7();
        let app = state
            .store
            .create_tool_application(
                cid,
                &paperclip_db::NewToolApplicationFull {
                    application_key: Some(format!("app-s3-{id}")),
                    name: format!("App {id}"),
                    type_: "mcp_stdio".to_owned(),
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
        let now = rfc3339_now();
        sqlx::query(
            "INSERT INTO tool_connections (id, company_id, application_id, name, uid, \
             transport, status, config, health_status, enabled, created_at, updated_at) \
             VALUES (?, ?, ?, 'Conn', ?, 'local_stdio', 'active', ?, 'unchecked', 1, ?, ?)",
        )
        .bind(id.to_string())
        .bind(cid.to_string())
        .bind(app.id.to_string())
        .bind(format!("conn/{id}"))
        .bind(config_json)
        .bind(&now)
        .bind(&now)
        .execute(state.store.pool())
        .await
        .expect("seed stdio connection");
        id
    }

    #[tokio::test]
    async fn first_health_slot_unchecked_then_publication_stamps() {
        let state = local_state().await;
        let cid = seed_company(&state, "S8").await;
        let conn_id = seed_stdio_connection(
            &state,
            cid,
            "{\"templateId\":\"paperclip.echo-calculator-time\"}",
        )
        .await;
        let connection = state
            .store
            .get_tool_connection_in_company(cid, conn_id)
            .await
            .expect("load")
            .expect("present");
        // Health order (mirror BEFORE ensure): first-ever slot
        // is created AFTER the mirror, so it stays unchecked.
        mirror_slot_health(
            &state,
            &connection,
            "ok",
            Some("Approved stdio template is ready."),
            "2026-06-01T12:00:00.000Z",
        )
        .await
        .expect("mirror");
        assert_eq!(
            slot_projection(&state, &connection)
                .await
                .expect("projection"),
            Value::Null
        );
        let ensured = ensure_slot_for_connection(&state, &connection)
            .await
            .expect("ensure")
            .expect("slot created");
        assert_eq!(ensured.health_status, "unchecked");
        assert_eq!(ensured.health_message, None);
        assert_eq!(ensured.last_health_check_at, None);
        assert_eq!(ensured.status, "stopped");
        assert_eq!(ensured.slot_key, format!("mcp:{cid}:{conn_id}"));
        // Publication order (ensure THEN stamp) fixes it.
        stamp_slot_on_publication(&state, &connection, "2026-06-02T12:00:00.000Z")
            .await
            .expect("stamp");
        let projected = slot_projection(&state, &connection)
            .await
            .expect("projection2");
        assert_eq!(projected["healthStatus"], "ok");
        assert_eq!(
            projected["healthMessage"],
            "Approved stdio template is ready."
        );
        assert_eq!(projected["lastHealthCheckAt"], "2026-06-02T12:00:00.000Z");
        assert_eq!(projected["runtimeKind"], "local_stdio");
        // Cognee never materializes a slot.
        let cognee_id =
            seed_stdio_connection(&state, cid, "{\"templateId\":\"paperclip.cognee-cloud\"}").await;
        let cognee = state
            .store
            .get_tool_connection_in_company(cid, cognee_id)
            .await
            .expect("load cognee")
            .expect("present");
        assert!(
            ensure_slot_for_connection(&state, &cognee)
                .await
                .expect("ensure cognee")
                .is_none()
        );
        assert_eq!(
            slot_projection(&state, &cognee)
                .await
                .expect("projection cognee"),
            Value::Null
        );
    }
}
