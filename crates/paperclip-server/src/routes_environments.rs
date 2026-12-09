//! Environment registry routes (Phase 6 S4, contract section 7.2):
//! board-only CRUD over the instance-scoped `environments` table
//! (migration 0009, contract section 7.1). Five routes: list and
//! create under a company path, get/patch/delete by environment id.
//!
//! The company path segment is a gate, not ownership: environments
//! carry no `company_id`. List/create validate `{cid}` and run
//! `require_company` for audit parity with upstream's company-
//! prefixed shape (recorded divergence, contract 7.2).
//!
//! Auth: `require_board` on every route (agents 403, anonymous
//! 401), then `require_company(cid)` on the two company-prefixed
//! routes, so a company-scoped board key or non-member session
//! answers 404 for other companies — never a cross-tenant oracle.
//! A non-UUID `{cid}` answers 400 (contract 7.4); a non-UUID `{id}`
//! answers 404 like every other path id in this crate.
//!
//! Data layer: handlers run only through the pinned Lane D store
//! ops (Phase 7 section 6.1 swap) over migration
//! `0009_environments.sql`: single-`local` rule, duplicate-name
//! 409, `updated_at` bump on update, delete-absent = false/404.
//! Wired by INT in `lib.rs`.
//!
//! Pinned-signature limits surfaced honestly instead of faked:
//! create has no `status` input (always `active`; any other value
//! is a validation error), patch has no `name` input (rename is a
//! validation error, not a silent no-op), and patch treats absent
//! or null fields as "leave unchanged" for every field.
//!
//! Out of scope (contract 7.3, never stubbed): capabilities,
//! probe/probe-config, secret-refs and envVars secret-binding sync
//! (values are stored verbatim as JSON text), leases,
//! delete-blast-radius, custom-image and setup-session routes.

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
use crate::auth::Actor;
use crate::error::ApiError;

const MAX_NAME_CHARS: usize = 256;
const MAX_TOKEN_CHARS: usize = 128;
const MAX_DESCRIPTION_CHARS: usize = 4096;
const LOCAL_DRIVER: &str = "local";
const DEFAULT_STATUS: &str = "active";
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
}

// -- row shape ---------------------------------------------------------------

fn environment_to_json(env: &EnvironmentRow) -> Value {
    json!({
        "id": env.id.to_string(),
        "name": env.name,
        "description": env.description,
        "driver": env.driver,
        "status": env.status,
        "config": env.config,
        "envVars": env.env_vars,
        "metadata": env.metadata,
        "createdAt": env.created_at,
        "updatedAt": env.updated_at,
    })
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

/// Board gate first (agent 403 / anonymous 401), then the company
/// gate (cross-company 404). Board-first keeps the agent answer
/// independent of any company or row existence.
fn require_board_company(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_board()?;
    actor.require_company(company_id)
}

fn object(body: &Value) -> Result<(), ApiError> {
    if body.is_object() {
        Ok(())
    } else {
        Err(ApiError::validation("request body must be a JSON object"))
    }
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

/// Optional description: absent or null is `None`; any string
/// (including empty) up to the length cap is accepted verbatim.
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
    let status = query
        .get("status")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let driver = query
        .get("driver")
        .map(String::as_str)
        .filter(|v| !v.is_empty());
    let rows = state.store.list_environments(status, driver).await?;
    let items: Vec<Value> = rows.iter().map(environment_to_json).collect();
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
    object(&body)?;
    let name = required_name(&body)?;
    let description = opt_description(&body)?;
    let driver = opt_token(&body, "driver")?.unwrap_or_else(|| LOCAL_DRIVER.to_owned());
    // The pinned create op has no status input: always `active`.
    match opt_token(&body, "status")? {
        None => {}
        Some(status) if status == DEFAULT_STATUS => {}
        Some(_) => {
            return Err(ApiError::validation(
                "field status is always 'active' on create; use PATCH to change it",
            ));
        }
    }
    let config = opt_json_object(&body, "config")?.unwrap_or_else(|| json!({}));
    let env_vars = opt_json_object(&body, "envVars")?.unwrap_or_else(|| json!({}));
    let metadata = opt_json_object(&body, "metadata")?.unwrap_or_else(|| json!({}));
    // Duplicate-name and second-`local` conflicts come from the
    // store (409 with the pinned messages).
    let created = state
        .store
        .create_environment(
            &name,
            description.as_deref(),
            &driver,
            &config,
            &env_vars,
            &metadata,
        )
        .await?;
    json_response(StatusCode::CREATED, environment_to_json(&created))
}

async fn get_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    let env = state
        .store
        .get_environment(id)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    json_response(StatusCode::OK, environment_to_json(&env))
}

async fn patch_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    object(&body)?;
    // The pinned update op has no name input: rename is rejected,
    // not silently dropped (see module docs).
    if !matches!(body.get("name"), None | Some(Value::Null)) {
        return Err(ApiError::validation(
            "field name cannot be changed in this slice",
        ));
    }
    let description = opt_description(&body)?;
    let driver = opt_token(&body, "driver")?;
    let status = opt_token(&body, "status")?;
    let config = opt_json_object(&body, "config")?;
    let env_vars = opt_json_object(&body, "envVars")?;
    let metadata = opt_json_object(&body, "metadata")?;
    // Absent/null patch fields are None here; the store's COALESCE
    // keeps the stored value, so every field is "leave unchanged"
    // unless provided. Second-`local` conflicts come from the store;
    // absent rows keep this route's 404 message byte-identical.
    let env = state
        .store
        .update_environment(
            id,
            description.as_deref(),
            driver.as_deref(),
            status.as_deref(),
            config.as_ref(),
            env_vars.as_ref(),
            metadata.as_ref(),
        )
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("environment not found"),
            other => ApiError::from(other),
        })?;
    json_response(StatusCode::OK, environment_to_json(&env))
}

async fn delete_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    if !state.store.delete_environment(id).await? {
        return Err(ApiError::not_found("environment not found"));
    }
    json_response(StatusCode::OK, json!({ "ok": true }))
}
