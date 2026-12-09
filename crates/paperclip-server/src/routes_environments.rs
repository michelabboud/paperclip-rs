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
//! Data layer: handlers run SQL through `Store::pool()` against
//! the contract-pinned 0009 schema, mirroring the pinned store-op
//! semantics (single-`local` rule, duplicate-name 409,
//! `updated_at` bump on update, delete-absent = false/404). Wired
//! by INT in `lib.rs` over migration `0009_environments.sql`.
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
use paperclip_db::StoreError;
use serde_json::{Value, json};
use sqlx::Row;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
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

struct Environment {
    id: String,
    name: String,
    description: Option<String>,
    driver: String,
    status: String,
    config: Value,
    env_vars: Value,
    metadata: Value,
    created_at: String,
    updated_at: String,
}

impl Environment {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "description": self.description,
            "driver": self.driver,
            "status": self.status,
            "config": self.config,
            "envVars": self.env_vars,
            "metadata": self.metadata,
            "createdAt": self.created_at,
            "updatedAt": self.updated_at,
        })
    }
}

fn db_err(err: sqlx::Error) -> ApiError {
    ApiError::from(StoreError::Database(err))
}

fn text_col(row: &sqlx::any::AnyRow, column: &str) -> Result<String, ApiError> {
    row.try_get::<String, _>(column).map_err(db_err)
}

/// Stored JSON text parses to a value; unparseable text is a 500,
/// never a fabricated `{}` (contract 7.2).
fn json_col(row: &sqlx::any::AnyRow, column: &str) -> Result<Value, ApiError> {
    let raw = text_col(row, column)?;
    serde_json::from_str(&raw)
        .map_err(|err| ApiError::internal(format!("stored {column} is not valid JSON: {err}")))
}

fn row_to_environment(row: &sqlx::any::AnyRow) -> Result<Environment, ApiError> {
    Ok(Environment {
        id: text_col(row, "id")?,
        name: text_col(row, "name")?,
        description: row
            .try_get::<Option<String>, _>("description")
            .map_err(db_err)?,
        driver: text_col(row, "driver")?,
        status: text_col(row, "status")?,
        config: json_col(row, "config_json")?,
        env_vars: json_col(row, "env_vars_json")?,
        metadata: json_col(row, "metadata_json")?,
        created_at: text_col(row, "created_at")?,
        updated_at: text_col(row, "updated_at")?,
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

fn stamp() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn conflict_name() -> ApiError {
    ApiError::conflict("an environment with this name already exists")
}

fn conflict_local() -> ApiError {
    ApiError::conflict("A local environment already exists for this instance.")
}

// -- data helpers ------------------------------------------------------------
// INT swap point: replace each helper with the pinned Lane D store
// op of the same semantics (contract 7.1) once it lands.

async fn fetch_environment(state: &AppState, id: &str) -> Result<Option<Environment>, ApiError> {
    let row = sqlx::query(
        "SELECT id, name, description, driver, status, config_json, \
         env_vars_json, metadata_json, created_at, updated_at \
         FROM environments WHERE id = ?",
    )
    .bind(id)
    .fetch_optional(state.store.pool())
    .await
    .map_err(db_err)?;
    row.as_ref().map(row_to_environment).transpose()
}

async fn list_environment_rows(
    state: &AppState,
    status: Option<&str>,
    driver: Option<&str>,
) -> Result<Vec<Environment>, ApiError> {
    let rows = sqlx::query(
        "SELECT id, name, description, driver, status, config_json, \
         env_vars_json, metadata_json, created_at, updated_at \
         FROM environments \
         WHERE (? IS NULL OR status = ?) AND (? IS NULL OR driver = ?) \
         ORDER BY created_at ASC, name ASC",
    )
    .bind(status)
    .bind(status)
    .bind(driver)
    .bind(driver)
    .fetch_all(state.store.pool())
    .await
    .map_err(db_err)?;
    rows.iter().map(row_to_environment).collect()
}

async fn name_exists(state: &AppState, name: &str) -> Result<bool, ApiError> {
    let row = sqlx::query("SELECT id FROM environments WHERE name = ?")
        .bind(name)
        .fetch_optional(state.store.pool())
        .await
        .map_err(db_err)?;
    Ok(row.is_some())
}

/// Single-`local` rule (contract 7.1, upstream conflict): when
/// `except_id` is set, the row being updated does not count.
async fn local_exists(state: &AppState, except_id: Option<&str>) -> Result<bool, ApiError> {
    let row = sqlx::query(
        "SELECT id FROM environments WHERE driver = ? AND (? IS NULL OR id != ?) LIMIT 1",
    )
    .bind(LOCAL_DRIVER)
    .bind(except_id)
    .bind(except_id)
    .fetch_optional(state.store.pool())
    .await
    .map_err(db_err)?;
    Ok(row.is_some())
}

/// Insert one row: duplicate-name and second-`local` conflicts are
/// pre-checked by the caller; the UNIQUE constraint race maps here.
async fn insert_environment(state: &AppState, env: &Environment) -> Result<(), ApiError> {
    let config =
        serde_json::to_string(&env.config).map_err(|err| ApiError::internal(err.to_string()))?;
    let env_vars =
        serde_json::to_string(&env.env_vars).map_err(|err| ApiError::internal(err.to_string()))?;
    let metadata =
        serde_json::to_string(&env.metadata).map_err(|err| ApiError::internal(err.to_string()))?;
    sqlx::query(
        "INSERT INTO environments \
         (id, name, description, driver, status, config_json, env_vars_json, \
          metadata_json, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&env.id)
    .bind(&env.name)
    .bind(&env.description)
    .bind(&env.driver)
    .bind(&env.status)
    .bind(&config)
    .bind(&env_vars)
    .bind(&metadata)
    .bind(&env.created_at)
    .bind(&env.updated_at)
    .execute(state.store.pool())
    .await
    .map_err(|err| match err {
        sqlx::Error::Database(ref db) if db.is_unique_violation() => conflict_name(),
        other => db_err(other),
    })?;
    Ok(())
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
    let rows = list_environment_rows(&state, status, driver).await?;
    let items: Vec<Value> = rows.iter().map(Environment::to_json).collect();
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
    if name_exists(&state, &name).await? {
        return Err(conflict_name());
    }
    if driver == LOCAL_DRIVER && local_exists(&state, None).await? {
        return Err(conflict_local());
    }
    let now = stamp();
    let env = Environment {
        id: Uuid::new_v4().to_string(),
        name,
        description,
        driver,
        status: DEFAULT_STATUS.to_owned(),
        config,
        env_vars,
        metadata,
        created_at: now.clone(),
        updated_at: now,
    };
    insert_environment(&state, &env).await?;
    let created = fetch_environment(&state, &env.id)
        .await?
        .ok_or_else(|| ApiError::internal("created environment not found"))?;
    json_response(StatusCode::CREATED, created.to_json())
}

async fn get_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    let env = fetch_environment(&state, &id.to_string())
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    json_response(StatusCode::OK, env.to_json())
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
    let id_text = id.to_string();
    let existing = fetch_environment(&state, &id_text)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    let next_driver = driver.clone().unwrap_or_else(|| existing.driver.clone());
    if next_driver == LOCAL_DRIVER && local_exists(&state, Some(&id_text)).await? {
        return Err(conflict_local());
    }
    let config_json = config
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let env_vars_json = env_vars
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let metadata_json = metadata
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|err| ApiError::internal(err.to_string()))?;
    // Absent/null patch fields bind NULL; COALESCE keeps the stored
    // value, so every field is "leave unchanged" unless provided.
    let updated = sqlx::query(
        "UPDATE environments SET \
         description = COALESCE(?, description), \
         driver = COALESCE(?, driver), \
         status = COALESCE(?, status), \
         config_json = COALESCE(?, config_json), \
         env_vars_json = COALESCE(?, env_vars_json), \
         metadata_json = COALESCE(?, metadata_json), \
         updated_at = ? \
         WHERE id = ?",
    )
    .bind(&description)
    .bind(&driver)
    .bind(&status)
    .bind(&config_json)
    .bind(&env_vars_json)
    .bind(&metadata_json)
    .bind(stamp())
    .bind(&id_text)
    .execute(state.store.pool())
    .await
    .map_err(db_err)?;
    if updated.rows_affected() == 0 {
        return Err(ApiError::not_found("environment not found"));
    }
    let env = fetch_environment(&state, &id_text)
        .await?
        .ok_or_else(|| ApiError::not_found("environment not found"))?;
    json_response(StatusCode::OK, env.to_json())
}

async fn delete_environment(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let id = path_uuid(&id)?;
    actor.require_board()?;
    let deleted = sqlx::query("DELETE FROM environments WHERE id = ?")
        .bind(id.to_string())
        .execute(state.store.pool())
        .await
        .map_err(db_err)?;
    if deleted.rows_affected() == 0 {
        return Err(ApiError::not_found("environment not found"));
    }
    json_response(StatusCode::OK, json!({ "ok": true }))
}
