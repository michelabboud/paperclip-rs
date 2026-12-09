//! Environment registry routes (Phase 6 S4 core; Phase 8 S5
//! hardening, contract section 7): instance-scoped `environments`
//! table (migrations 0009 + 0017), company path segment as gate
//! only (rows carry no `company_id`).
//!
//! S5 items, in contract order:
//! 1. Restricted-view redaction: full verbatim config/envVars/
//!    metadata only for `LocalImplicit` or instance-admin board;
//!    everyone else reads `config:{}`, `envVars:{}`, `metadata:
//!    null` (+ `pluginDriver` derived from config; the sandbox
//!    probe metadata key is stripped for every reader).
//! 2. Writes (POST/PATCH/DELETE) require instance admin
//!    (`LocalImplicit` or `instance_admin`, else 403); reads keep
//!    the item-3 org-access gate.
//! 3. Reads require full access, non-empty memberships, or a
//!    company-scoped key, else 403.
//! 4. Enums + strict bodies: `driver` required on create and in
//!    {local, ssh, sandbox, plugin}; `status` in {active,
//!    archived} (default active); unknown top-level keys -> 422.
//! 5. Rename via PATCH `name` (duplicate excluding self -> 409).
//! 6. Blast-radius DELETE: `local` driver and instance-default
//!    rows block with 409 `{error, deleteBlockedReasons}`;
//!    `GET /api/environments/{id}/blast-radius` reports the same
//!    reasons. Lease reasons deferred (no leases table).
//! 7. Single-local backstop lives in migration 0017 (partial
//!    unique index) + store mapping.
//! 8. Platform floor on cloud-managed instances (config signal
//!    `cloud_managed`): secret-like config keys stripped on
//!    platform rows for all readers; client-stamped platform
//!    markers -> 422 on cloud; the sandbox-probe metadata key ->
//!    422 always; patching a platform row -> 403 unless the
//!    patch only clears platform markers.
//! 9. Null-clearing PATCH: `description: null` clears to NULL,
//!    `metadata: null` clears to stored `{}` (read presentation
//!    still shows null for restricted readers).
//! 10. Managed-sandbox-only (`instance_settings.experimental.
//!     enableManagedSandboxOnly`): list hides `local`, get -> 404.
//! 11. Instance settings setters (Phase 9 contract 6.1):
//!     `GET|PATCH /api/instance/settings` (read gate / instance
//!     admin; strict `defaultEnvironmentId` only, upstream
//!     422 messages) and `GET|PATCH
//!     /api/instance/settings/experimental` (strict bool keys;
//!     Phase 10 widening: `enableManagedSandboxOnly` +
//!     `enableResponsibilities` + `enableCases`, at least one).
//!
//! The stored row is never mutated by presentation. A non-UUID
//! `{cid}` answers 400; a non-UUID `{id}` answers 404 (crate
//! convention). Deferred (contract section 10): leases,
//! capabilities/probe routes, secret-binding sync, upstream
//! removed-row DELETE shape. Wired by INT in `lib.rs` (plus the
//! blast-radius catalog row, INT-owned).

use std::collections::HashMap;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use paperclip_db::{EnvironmentRow, StoreError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource};
use crate::error::ApiError;

const MAX_NAME_CHARS: usize = 256;
const MAX_TOKEN_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 4096;
const LOCAL_DRIVER: &str = "local";
const ALLOWED_DRIVERS: [&str; 4] = ["local", "ssh", "sandbox", "plugin"];
const ALLOWED_STATUSES: [&str; 2] = ["active", "archived"];
const BODY_KEYS: [&str; 7] = [
    "name",
    "description",
    "driver",
    "status",
    "config",
    "envVars",
    "metadata",
];
/// Written only by an explicit environment probe (upstream
/// `SANDBOX_PLATFORM_PROBE_METADATA_KEY`); clients may never set it.
const SANDBOX_PROBE_METADATA_KEY: &str = "paperclipSandboxPlatformProbes";
/// Platform-provisioned markers (upstream
/// `PLATFORM_PROVISIONED_MARKER_KEYS`); reserved on cloud.
const PLATFORM_MARKER_KEYS: [&str; 3] = [
    "managedByPaperclip",
    "managedPluginEnvironment",
    "managedKubernetesSandbox",
];
/// Secret-like config key substrings stripped recursively on
/// platform rows (upstream `SECRET_LIKE_CONFIG_KEY_PATTERN`:
/// `/(api[-_]?key|token|secret|password|credential)/i`).
const SECRET_LIKE_KEY_PARTS: [&str; 7] = [
    "api-key",
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "credential",
];
const REASON_MANAGED_LOCAL: &str = "managed_local";
const REASON_INSTANCE_DEFAULT: &str = "instance_default";

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/environments",
            get(list_environments).post(create_environment),
        )
        .route(
            "/api/environments/{id}",
            get(get_environment)
                .patch(patch_environment)
                .delete(delete_environment),
        )
        .route(
            "/api/environments/{id}/blast-radius",
            get(get_environment_blast_radius),
        )
        .route(
            "/api/instance/settings",
            get(get_instance_settings).patch(patch_instance_settings),
        )
        .route(
            "/api/instance/settings/experimental",
            get(get_instance_experimental).patch(patch_instance_experimental),
        )
}

// -- actor gates ---------------------------------------------------------------

/// Full (verbatim) reader: local-implicit board or instance admin
/// (contract item 1).
fn is_full_reader(actor: &Actor) -> bool {
    matches!(
        actor,
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } | Actor::Board {
            instance_admin: true,
            ..
        }
    )
}

/// Item 2 write gate: board first (agent 403 / anonymous 401 keep
/// their codes), then instance-admin (403).
fn require_instance_admin(actor: &Actor) -> Result<(), ApiError> {
    actor.require_board()?;
    if is_full_reader(actor) {
        Ok(())
    } else {
        Err(ApiError::forbidden("instance admin access required"))
    }
}

/// Item 3 read gate (board already required by the caller):
/// full, or memberships non-empty, or a company-scoped key.
fn require_read_access(actor: &Actor) -> Result<(), ApiError> {
    let allowed = match actor {
        Actor::Board {
            memberships,
            company_scope,
            ..
        } => is_full_reader(actor) || !memberships.is_empty() || company_scope.is_some(),
        _ => false,
    };
    if allowed {
        Ok(())
    } else {
        Err(ApiError::forbidden("board organization access required"))
    }
}

/// Board gate first (agent 403 / anonymous 401), then the company
/// gate (cross-company 404). Board-first keeps the agent answer
/// independent of any company or row existence.
fn require_board_company(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company_id)
}

// -- presentation (items 1 + 8) ------------------------------------------------

fn is_platform_provisioned(metadata: &Value) -> bool {
    let Some(object) = metadata.as_object() else {
        return false;
    };
    object.get("managedByPaperclip") == Some(&Value::Bool(true))
        || object.get("managedKubernetesSandbox") == Some(&Value::Bool(true))
        || object
            .get("managedPluginEnvironment")
            .is_some_and(Value::is_string)
}

fn is_tenant_editable_managed_sandbox(env: &EnvironmentRow) -> bool {
    env.driver == "sandbox"
        && env.metadata.get("managedByPaperclip") == Some(&Value::Bool(true))
        && env.metadata.get("managedKubernetesSandbox") != Some(&Value::Bool(true))
}

fn strip_sandbox_probe(metadata: &Value) -> Value {
    match metadata {
        Value::Object(object) => {
            let mut object = object.clone();
            object.remove(SANDBOX_PROBE_METADATA_KEY);
            Value::Object(object)
        }
        other => other.clone(),
    }
}

fn is_secret_like_config_key(key: &str) -> bool {
    let lower = key.to_lowercase();
    SECRET_LIKE_KEY_PARTS
        .iter()
        .any(|part| lower.contains(part))
}

fn strip_secret_like_config_keys(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !is_secret_like_config_key(key))
                .map(|(key, child)| (key.clone(), strip_secret_like_config_keys(child)))
                .collect(),
        ),
        Value::Array(items) => {
            Value::Array(items.iter().map(strip_secret_like_config_keys).collect())
        }
        other => other.clone(),
    }
}

/// Item 1 + 8 presentation. Never mutates the stored row.
/// Full readers get verbatim fields (minus probe key, minus
/// secret-like config keys on cloud platform rows); restricted
/// readers get blanked config/envVars and null metadata.
/// `pluginDriver` is derived from the stored config for plugin
/// environments and survives redaction.
fn present_for_read(actor: &Actor, env: &EnvironmentRow, cloud_managed: bool) -> Value {
    let full = is_full_reader(actor);
    let platform = cloud_managed && is_platform_provisioned(&env.metadata);
    let mut config = env.config.clone();
    let mut env_vars = env.env_vars.clone();
    if platform {
        config = strip_secret_like_config_keys(&config);
        // Tenant env vars round-trip only for full readers on the
        // generalized managed sandbox row (upstream floor).
        if !(full && is_tenant_editable_managed_sandbox(env)) {
            env_vars = json!({});
        }
    }
    let metadata = strip_sandbox_probe(&env.metadata);
    let mut out = if full {
        json!({
            "id": env.id.to_string(),
            "name": env.name,
            "description": env.description,
            "driver": env.driver,
            "status": env.status,
            "config": config,
            "envVars": env_vars,
            "metadata": metadata,
            "createdAt": env.created_at,
            "updatedAt": env.updated_at,
        })
    } else {
        json!({
            "id": env.id.to_string(),
            "name": env.name,
            "description": env.description,
            "driver": env.driver,
            "status": env.status,
            "config": {},
            "envVars": {},
            "metadata": Value::Null,
            "createdAt": env.created_at,
            "updatedAt": env.updated_at,
        })
    };
    if env.driver == "plugin"
        && let (Some(plugin_key), Some(driver_key)) = (
            env.config.get("pluginKey").and_then(Value::as_str),
            env.config.get("driverKey").and_then(Value::as_str),
        )
        && let Some(object) = out.as_object_mut()
    {
        object.insert(
            "pluginDriver".to_owned(),
            json!({ "pluginKey": plugin_key, "driverKey": driver_key }),
        );
    }
    out
}

// -- request helpers ---------------------------------------------------------

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

/// Contract 7.4: a non-UUID company path segment answers 400.
fn bad_company_id() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "company id must be a UUID" })),
    )
        .into_response()
}

fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("environment not found"))
}

fn object(body: &Value) -> Result<(), ApiError> {
    if body.is_object() {
        Ok(())
    } else {
        Err(ApiError::validation("request body must be a JSON object"))
    }
}

/// Item 4 strictness: unknown top-level keys -> 422 (previously
/// silently ignored).
fn reject_unknown_keys(body: &Value) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !BODY_KEYS.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

fn required_name(body: &Value) -> Result<String, ApiError> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .ok_or_else(|| ApiError::validation("field name is required"))?;
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(ApiError::validation(format!(
            "field name must be at most {MAX_NAME_CHARS} characters"
        )));
    }
    Ok(name.to_owned())
}

/// Optional free-string field (`driver`/`status`): absent or null
/// is `None`; a provided value must be a non-empty string.
fn opt_token(body: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) if !text.is_empty() => {
            if text.chars().count() > MAX_TOKEN_CHARS {
                return Err(ApiError::validation(format!(
                    "field {field} must be at most {MAX_TOKEN_CHARS} characters"
                )));
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a non-empty string"
        ))),
    }
}

fn validate_driver(driver: &str) -> Result<(), ApiError> {
    if ALLOWED_DRIVERS.contains(&driver) {
        Ok(())
    } else {
        Err(ApiError::validation(format!(
            "field driver must be one of: {}",
            ALLOWED_DRIVERS.join(", ")
        )))
    }
}

fn validate_status(status: &str) -> Result<(), ApiError> {
    if ALLOWED_STATUSES.contains(&status) {
        Ok(())
    } else {
        Err(ApiError::validation(format!(
            "field status must be one of: {}",
            ALLOWED_STATUSES.join(", ")
        )))
    }
}

/// Create description: absent or null is `None` (stored NULL);
/// any string (including empty) up to the cap verbatim.
fn opt_description(body: &Value) -> Result<Option<String>, ApiError> {
    match body.get("description") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(ApiError::validation(format!(
                    "field description must be at most {MAX_DESCRIPTION_CHARS} characters"
                )));
            }
            Ok(Some(text.clone()))
        }
        Some(_) => Err(ApiError::validation("field description must be a string")),
    }
}

/// Patch description (item 9): absent keeps (`None`), explicit
/// null clears (`Some(None)`), a string sets (`Some(Some(..))`).
fn patch_description(body: &Value) -> Result<Option<Option<String>>, ApiError> {
    match body.get("description") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => {
            if text.chars().count() > MAX_DESCRIPTION_CHARS {
                return Err(ApiError::validation(format!(
                    "field description must be at most {MAX_DESCRIPTION_CHARS} characters"
                )));
            }
            Ok(Some(Some(text.clone())))
        }
        Some(_) => Err(ApiError::validation("field description must be a string")),
    }
}

/// Optional JSON-object field (`config`/`envVars`/`metadata`):
/// absent or null is `None`; a provided value must be an object.
fn opt_json_object(body: &Value, field: &str) -> Result<Option<Value>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(value @ Value::Object(_)) => Ok(Some(value.clone())),
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a JSON object"
        ))),
    }
}

/// Patch metadata (item 9): absent keeps, explicit null clears,
/// an object sets (probe/marker rules apply to the object).
fn patch_metadata(body: &Value, cloud_managed: bool) -> Result<Option<Option<Value>>, ApiError> {
    match body.get("metadata") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(value @ Value::Object(_)) => {
            reject_probe_key(value)?;
            reject_client_markers(value, cloud_managed)?;
            Ok(Some(Some(value.clone())))
        }
        Some(_) => Err(ApiError::validation("field metadata must be a JSON object")),
    }
}

/// The sandbox-probe key is probe-written only: any client
/// metadata object carrying it -> 422, on every instance.
fn reject_probe_key(metadata: &Value) -> Result<(), ApiError> {
    if metadata
        .as_object()
        .is_some_and(|object| object.contains_key(SANDBOX_PROBE_METADATA_KEY))
    {
        return Err(ApiError::validation(
            "Sandbox platform qualification is recorded only by an explicit environment probe.",
        ));
    }
    Ok(())
}

/// Item 8 client-marker rule: on cloud, a metadata object setting
/// any platform marker to a truthy value -> 422 (null/false clear
/// markers stay allowed).
fn reject_client_markers(metadata: &Value, cloud_managed: bool) -> Result<(), ApiError> {
    if !cloud_managed {
        return Ok(());
    }
    if let Some(object) = metadata.as_object() {
        for key in PLATFORM_MARKER_KEYS {
            if let Some(value) = object.get(key)
                && !value.is_null()
                && *value != Value::Bool(false)
            {
                return Err(ApiError::validation(format!(
                    "metadata.{key} is reserved to the platform on cloud-managed instances"
                )));
            }
        }
    }
    Ok(())
}

/// Marker-clear-only patch (item 8 exception): exactly one
/// top-level `metadata` key whose object only nulls/falses
/// platform markers.
fn is_marker_clear_only_patch(body: &Value) -> bool {
    let Some(object) = body.as_object() else {
        return false;
    };
    if object.len() != 1 {
        return false;
    }
    let Some(metadata) = object.get("metadata").and_then(Value::as_object) else {
        return false;
    };
    !metadata.is_empty()
        && metadata.iter().all(|(key, value)| {
            PLATFORM_MARKER_KEYS.contains(&key.as_str())
                && (value.is_null() || *value == Value::Bool(false))
        })
}

fn managed_sandbox_only(settings: &Value) -> bool {
    settings
        .get("experimental")
        .and_then(|experimental| experimental.get("enableManagedSandboxOnly"))
        == Some(&Value::Bool(true))
}

/// Item 6 blocked reasons for one row (lease reasons deferred,
/// contract section 7.6c — never synthesized).
async fn delete_blocked_reasons(
    state: &AppState,
    env: &EnvironmentRow,
) -> Result<Vec<String>, ApiError> {
    let mut reasons = Vec::new();
    if env.driver == LOCAL_DRIVER {
        reasons.push(REASON_MANAGED_LOCAL.to_owned());
    }
    let settings = state.store.get_instance_settings().await?;
    if settings["defaultEnvironmentId"].as_str() == Some(env.id.to_string().as_str()) {
        reasons.push(REASON_INSTANCE_DEFAULT.to_owned());
    }
    Ok(reasons)
}

fn delete_blocked_message(reasons: &[String]) -> String {
    if reasons.iter().any(|reason| reason == REASON_MANAGED_LOCAL) {
        "Cannot delete the managed local environment.".to_owned()
    } else {
        "Cannot delete the current instance default environment. Set a new default environment before deleting this one."
            .to_owned()
    }
}

// -- handlers ----------------------------------------------------------------

async fn list_environments(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let company_id = match Uuid::parse_str(&cid) {
        Ok(id) => id,
        Err(_) => return Ok(bad_company_id()),
    };
    require_board_company(&actor, company_id)?;
    require_read_access(&actor)?;
    let status = query
        .get("status")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let driver = query
        .get("driver")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let rows = state.store.list_environments(status, driver).await?;
    // Item 10: managed-sandbox-only hides the local row on list.
    let sandbox_only = managed_sandbox_only(&state.store.get_instance_settings().await?);
    let items: Vec<Value> = rows
        .iter()
        .filter(|row| !(sandbox_only && row.driver == LOCAL_DRIVER))
        .map(|row| present_for_read(&actor, row, state.config.cloud_managed))
        .collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn create_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let company_id = match Uuid::parse_str(&cid) {
        Ok(id) => id,
        Err(_) => return Ok(bad_company_id()),
    };
    require_board_company(&actor, company_id)?;
    require_instance_admin(&actor)?;
    object(&body)?;
    reject_unknown_keys(&body)?;
    let name = required_name(&body)?;
    let description = opt_description(&body)?;
    // Item 4: driver is REQUIRED on create and enum-checked.
    let driver = opt_token(&body, "driver")?
        .ok_or_else(|| ApiError::validation("field driver is required"))?;
    validate_driver(&driver)?;
    let status = opt_token(&body, "status")?;
    if let Some(status) = &status {
        validate_status(status)?;
    }
    let config = opt_json_object(&body, "config")?.unwrap_or_else(|| json!({}));
    let env_vars = opt_json_object(&body, "envVars")?.unwrap_or_else(|| json!({}));
    let metadata = opt_json_object(&body, "metadata")?.unwrap_or_else(|| json!({}));
    // Item 8: probe key always 422; platform markers 422 on cloud.
    reject_probe_key(&metadata)?;
    reject_client_markers(&metadata, state.config.cloud_managed)?;
    // Duplicate-name and second-`local` conflicts come from the
    // store (409 with the pinned messages; 0017 index backstops).
    let created = state
        .store
        .create_environment(
            &name,
            description.as_deref(),
            &driver,
            status.as_deref(),
            &config,
            &env_vars,
            &metadata,
        )
        .await?;
    json_response(
        StatusCode::CREATED,
        present_for_read(&actor, &created, state.config.cloud_managed),
    )
}

async fn get_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    require_read_access(&actor)?;
    let env = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    // Item 10: managed-sandbox-only answers 404 for the local row.
    if env.driver == LOCAL_DRIVER
        && managed_sandbox_only(&state.store.get_instance_settings().await?)
    {
        return Err(ApiError::not_found("environment not found"));
    }
    json_response(
        StatusCode::OK,
        present_for_read(&actor, &env, state.config.cloud_managed),
    )
}

async fn patch_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    require_instance_admin(&actor)?;
    object(&body)?;
    reject_unknown_keys(&body)?;
    // Load first: absent rows keep this route's 404, and the
    // item-8 platform guard binds to the stored row's markers.
    let existing = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    if state.config.cloud_managed
        && is_platform_provisioned(&existing.metadata)
        && !is_marker_clear_only_patch(&body)
    {
        return Err(ApiError::forbidden(
            "Platform-provisioned environments are platform-managed on cloud-managed instances",
        ));
    }
    // Item 5 rename: absent/null name keeps; a string renames
    // under the same rules as create.
    let name = match body.get("name") {
        None | Some(Value::Null) => None,
        Some(_) => Some(required_name(&body)?),
    };
    let description = patch_description(&body)?;
    let driver = opt_token(&body, "driver")?;
    if let Some(driver) = &driver {
        validate_driver(driver)?;
    }
    let status = opt_token(&body, "status")?;
    if let Some(status) = &status {
        validate_status(status)?;
    }
    let config = opt_json_object(&body, "config")?;
    let env_vars = opt_json_object(&body, "envVars")?;
    let metadata = patch_metadata(&body, state.config.cloud_managed)?;
    let env = state
        .store
        .update_environment(
            id,
            name.as_deref(),
            description.as_ref().map(|value| value.as_deref()),
            driver.as_deref(),
            status.as_deref(),
            config.as_ref(),
            env_vars.as_ref(),
            metadata.as_ref().map(|value| value.as_ref()),
        )
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("environment not found"),
            other => ApiError::from(other),
        })?;
    json_response(
        StatusCode::OK,
        present_for_read(&actor, &env, state.config.cloud_managed),
    )
}

async fn delete_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    require_instance_admin(&actor)?;
    let env = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    // Item 6a/6b: blast-radius guard. The 409 body is
    // handler-local (`ApiError` emits `{error}` only).
    let reasons = delete_blocked_reasons(&state, &env).await?;
    if !reasons.is_empty() {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": delete_blocked_message(&reasons),
                "deleteBlockedReasons": reasons,
            })),
        )
            .into_response());
    }
    if !state.store.delete_environment(id).await? {
        return Err(ApiError::not_found("environment not found"));
    }
    json_response(StatusCode::OK, json!({ "ok": true }))
}

/// Item 6 read side: same reasons DELETE enforces. Instance-admin
/// gated (upstream `assertCanAccessInstanceEnvironments` parity).
async fn get_environment_blast_radius(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    require_instance_admin(&actor)?;
    let env = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    let reasons = delete_blocked_reasons(&state, &env).await?;
    json_response(
        StatusCode::OK,
        json!({
            "environmentId": env.id.to_string(),
            "canDelete": reasons.is_empty(),
            "deleteBlockedReasons": reasons,
        }),
    )
}

// -- instance settings (Phase 9 contract section 6.1) --------------------------
//
// Reads sit behind the item-3 read gate; writes behind the item-2
// instance-admin gate. The settings body is
// `{defaultEnvironmentId, general, experimental}` verbatim from
// the store (no fabricated id/timestamps). PATCH settings
// accepts ONLY `defaultEnvironmentId` (GUID string | null |
// absent); PATCH experimental accepts only
// `{enableManagedSandboxOnly?, enableResponsibilities?,
// enableCases?}` bools (Phase 9 single key, Phase 10 widening
// to three keys, at least one present; the ~50-key upstream
// partial and the agents-ready 409 stay deferred).

fn reject_only_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    if let Some(object) = body.as_object() {
        for key in object.keys() {
            if !allowed.contains(&key.as_str()) {
                return Err(ApiError::validation(format!("unknown field: {key}")));
            }
        }
    }
    Ok(())
}

async fn get_instance_settings(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_board()?;
    require_read_access(&actor)?;
    json_response(StatusCode::OK, state.store.get_instance_settings().await?)
}

/// Pre-validation for a new default (upstream
/// `environment-selection.ts` messages, pinned by contract
/// section 6.1): missing/archived/fake-sandbox-provider -> 422
/// before anything is written.
async fn validate_default_environment(state: &AppState, id: Uuid) -> Result<(), ApiError> {
    let env = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::validation("Environment not found."))?;
    if env.status == "archived" {
        return Err(ApiError::validation("Environment is archived."));
    }
    if env.driver == "sandbox" && env.config.get("provider").and_then(Value::as_str) == Some("fake")
    {
        return Err(ApiError::validation(
            "Environment sandbox provider \"fake\" is not allowed here. \
             The built-in fake provider is probe-only and cannot execute runs.",
        ));
    }
    Ok(())
}

async fn patch_instance_settings(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> HandlerResult {
    require_instance_admin(&actor)?;
    object(&body)?;
    reject_only_keys(&body, &["defaultEnvironmentId"])?;
    match body.get("defaultEnvironmentId") {
        None => {}
        Some(Value::Null) => {
            state.store.set_instance_default_environment(None).await?;
        }
        Some(Value::String(raw)) => {
            let id = Uuid::parse_str(raw).map_err(|_| {
                ApiError::validation("field defaultEnvironmentId must be a UUID string or null")
            })?;
            validate_default_environment(&state, id).await?;
            state
                .store
                .set_instance_default_environment(Some(id))
                .await?;
        }
        Some(_) => {
            return Err(ApiError::validation(
                "field defaultEnvironmentId must be a UUID string or null",
            ));
        }
    }
    json_response(StatusCode::OK, state.store.get_instance_settings().await?)
}

async fn get_instance_experimental(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    actor.require_board()?;
    require_read_access(&actor)?;
    let settings = state.store.get_instance_settings().await?;
    let experimental = settings
        .get("experimental")
        .cloned()
        .unwrap_or_else(|| json!({}));
    json_response(StatusCode::OK, experimental)
}

async fn patch_instance_experimental(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> HandlerResult {
    require_instance_admin(&actor)?;
    object(&body)?;
    // Phase 10 contract section 2.3 (S1 lane): the bounded
    // multi-key widening. Each key is a bool when present, at
    // least one key must be present, unknown keys stay 422.
    // `set_instance_experimental` merges supplied keys only.
    const ALLOWED: [&str; 3] = [
        "enableManagedSandboxOnly",
        "enableResponsibilities",
        "enableCases",
    ];
    reject_only_keys(&body, &ALLOWED)?;
    let mut patch = serde_json::Map::new();
    for key in ALLOWED {
        match body.get(key) {
            None => {}
            Some(Value::Bool(value)) => {
                patch.insert(key.to_owned(), Value::Bool(*value));
            }
            Some(_) => {
                return Err(ApiError::validation(format!(
                    "field {key} must be a boolean"
                )));
            }
        }
    }
    if patch.is_empty() {
        return Err(ApiError::validation(
            "at least one field is required: enableManagedSandboxOnly, enableResponsibilities or enableCases",
        ));
    }
    let merged = state
        .store
        .set_instance_experimental(&Value::Object(patch))
        .await?;
    json_response(StatusCode::OK, merged)
}
