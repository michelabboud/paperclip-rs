//! Company secrets routes (Phase 1.5 + Phase 12 S3 widening):
//! board-managed encrypted values, agent resolution by name.
//!
//! Auth matrix: board creates, reads (metadata; `?reveal=true` for the
//! value, audit-logged), rotates (value changes go through
//! `POST .../{id}/rotate`; PATCH is metadata-only), and deletes.
//! Agents never list metadata beyond `{name, scope}` for
//! company-scope secrets only (and nothing at all in strict
//! mode), never reveal, but may resolve a company-scope secret by
//! name — the resolve is audit-logged. User-scope secrets are
//! owner-only for board actors (reveal, resolve, metadata, patch,
//! delete 404 for any other board actor; ownerless legacy rows
//! fail closed) and resolve 404 for agents. Cross-company access
//! is 404 throughout. Rotate and usage are company-scope only
//! (upstream fence); the agent-readable catalog exposes
//! id/name/key/status for company-scope secrets only.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::{NewSecret, SecretRow, StoreError};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::services::secrets::{SecretProvider, global_provider};

const MAX_VALUE_BYTES: usize = 16 * 1024;
const MAX_NAME_CHARS: usize = 128;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route(
            "/api/companies/{cid}/secrets",
            get(list_secrets).post(create_secret),
        )
        .route("/api/companies/{cid}/secrets/resolve", post(resolve_secret))
        .route("/api/companies/{cid}/secrets/catalog", get(list_catalog))
        .route(
            "/api/companies/{cid}/secrets/{id}",
            get(get_secret).patch(patch_secret).delete(delete_secret),
        )
        .route(
            "/api/companies/{cid}/secrets/{id}/rotate",
            post(rotate_secret_value),
        )
        .route("/api/companies/{cid}/secrets/{id}/usage", get(secret_usage))
}

// -- helpers ---------------------------------------------------------------

type HandlerResult = Result<Response, ApiError>;

fn json_response(status: StatusCode, value: Value) -> HandlerResult {
    Ok((status, Json(value)).into_response())
}

fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

/// In strict mode agents get nothing secret-adjacent. Callers run
/// this before any store fetch so the 403 cannot oracle existence.
fn forbid_strict_agent(actor: &Actor, strict: bool) -> Result<(), ApiError> {
    if matches!(actor, Actor::Agent { .. }) && strict {
        return Err(ApiError::forbidden(
            "secrets are not accessible to agents in strict mode",
        ));
    }
    Ok(())
}

fn provider(state: &AppState) -> Result<Arc<dyn SecretProvider>, ApiError> {
    global_provider(&state.config).map_err(|err| ApiError::internal(err.to_string()))
}

fn fmt_time(value: OffsetDateTime) -> String {
    value.format(&Rfc3339).unwrap_or_default()
}

/// Board view: full metadata (0036 columns included), never
/// ciphertext or value.
fn metadata(secret: &SecretRow) -> Value {
    json!({
        "id": secret.id.to_string(),
        "name": secret.name,
        "key": secret.key,
        "scope": secret.scope,
        "provider": secret.provider,
        "status": secret.status,
        "managedMode": secret.managed_mode,
        "description": secret.description,
        "externalRef": secret.external_ref,
        "providerConfigId": secret.provider_config_id,
        "ownerUserId": secret.owner_user_id,
        "userSecretDefinitionId": secret.user_secret_definition_id,
        "ownerAgentId": secret.owner_agent_id,
        "ownerProjectId": secret.owner_project_id,
        "ownerPluginId": secret.owner_plugin_id,
        "createdByUserId": secret.created_by_user_id,
        "lastResolvedAt": secret.last_resolved_at.map(fmt_time),
        "lastRotatedAt": secret.last_rotated_at.map(fmt_time),
        "version": secret.version,
        "createdAt": fmt_time(secret.created_at),
        "updatedAt": fmt_time(secret.updated_at),
    })
}

/// True when the board actor owns this secret. Company-scope
/// secrets have no owner and never match; the caller decides
/// whether that is an allow (company) or handled elsewhere.
fn is_secret_owner(secret: &SecretRow, actor: &Actor) -> bool {
    secret.owner_user_id.as_deref() == Some(board_user_id(actor).as_str())
}

/// User-scope visibility gate: non-owners (including every actor
/// facing an ownerless legacy row) get the same 404 as absence,
/// so metadata/reveal/resolve cannot oracle another user's
/// secret. Company-scope rows pass for any company board actor;
/// agent callers keep their stricter scope rules elsewhere.
fn require_user_scope_visible(secret: &SecretRow, actor: &Actor) -> Result<(), ApiError> {
    if secret.scope != "company" && !is_secret_owner(secret, actor) {
        return Err(ApiError::not_found("secret not found"));
    }
    Ok(())
}

fn reject_unknown_keys(body: &Value, allowed: &[&str]) -> Result<(), ApiError> {
    let map = body
        .as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))?;
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unknown field {key:?} is not supported"
            )));
        }
    }
    Ok(())
}

/// Store `InvalidData` (scope-shape/provider refusals from the
/// widened ops) is a client validation failure here, not a 500.
fn store_validation(err: StoreError) -> ApiError {
    match err {
        StoreError::InvalidData(field, message) => {
            ApiError::validation(format!("{field}: {message}"))
        }
        other => ApiError::from(other),
    }
}

/// Agent (non-strict) view: names and scopes only.
fn minimal(secret: &SecretRow) -> Value {
    json!({ "name": secret.name, "scope": secret.scope })
}

fn object(body: &Value) -> Result<(), ApiError> {
    if body.is_object() {
        Ok(())
    } else {
        Err(ApiError::validation("request body must be a JSON object"))
    }
}

fn required_str<'a>(body: &'a Value, field: &str) -> Result<&'a str, ApiError> {
    body.get(field)
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::validation(format!("field {field} is required")))
}

fn opt_str<'a>(body: &'a Value, field: &str) -> Result<Option<&'a str>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a string"
        ))),
    }
}

/// Name grammar: `^[A-Za-z0-9_.-]{1,128}$`, checked by hand (no regex dep).
fn validate_name(name: &str) -> Result<(), ApiError> {
    let valid = !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(())
    } else {
        Err(ApiError::validation(
            "field name must match ^[A-Za-z0-9_.-]{1,128}$",
        ))
    }
}

fn validate_value(value: &str) -> Result<(), ApiError> {
    if value.is_empty() {
        return Err(ApiError::validation("field value must not be empty"));
    }
    if value.len() > MAX_VALUE_BYTES {
        return Err(ApiError::validation("field value exceeds 16 KiB"));
    }
    Ok(())
}

fn parse_scope(body: &Value) -> Result<String, ApiError> {
    match opt_str(body, "scope")? {
        None => Ok("company".to_owned()),
        Some(scope @ ("company" | "user")) => Ok(scope.to_owned()),
        Some(_) => Err(ApiError::validation("field scope must be company or user")),
    }
}

async fn fetch_secret_in_company(
    state: &AppState,
    company_id: Uuid,
    secret_id: Uuid,
) -> Result<SecretRow, ApiError> {
    let secret = state
        .store
        .get_secret(secret_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("secret not found"))?;
    if secret.company_id != company_id || secret.deleted_at.is_some() {
        return Err(ApiError::not_found("secret not found"));
    }
    Ok(secret)
}

async fn audit(
    state: &AppState,
    company_id: Uuid,
    actor: &Actor,
    action: &str,
    secret: &SecretRow,
    details: Value,
) -> Result<(), ApiError> {
    let (actor_type, actor_id, agent_id) = match actor {
        Actor::Board { .. } => ("board", board_user_id(actor), None),
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string(), Some(*agent_id)),
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    };
    state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            action,
            "secret",
            &secret.id.to_string(),
            agent_id,
            None,
            &details,
        )
        .await
        .map_err(ApiError::from)
}

// -- handlers ---------------------------------------------------------------

async fn list_secrets(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    if matches!(actor, Actor::Agent { .. }) && state.config.secrets_strict_mode {
        return Err(ApiError::forbidden(
            "secrets are not accessible to agents in strict mode",
        ));
    }
    let rows = state
        .store
        .list_secrets(cid)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = match &actor {
        // Board lists hide other users' user-scope secrets
        // entirely; ownerless legacy rows fail closed (hidden).
        Actor::Board { .. } => rows
            .iter()
            .filter(|secret| secret.scope == "company" || is_secret_owner(secret, &actor))
            .map(metadata)
            .collect(),
        // Agents see company-scope names only; user-scope names
        // are never enumerated to agents.
        _ => rows
            .iter()
            .filter(|secret| secret.scope == "company")
            .map(minimal)
            .collect(),
    };
    json_response(StatusCode::OK, Value::Array(items))
}

async fn create_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "name",
            "value",
            "scope",
            "key",
            "description",
            "externalRef",
            "providerConfigId",
            "provider",
        ],
    )?;
    let name = required_str(&body, "name")?;
    validate_name(name)?;
    let value = required_str(&body, "value")?;
    validate_value(value)?;
    let scope = parse_scope(&body)?;
    let key = match opt_str(&body, "key")? {
        Some(key) => {
            validate_name(key)?;
            Some(key.to_owned())
        }
        None => None,
    };
    if let Some(provider_name) = opt_str(&body, "provider")?
        && provider_name != "local_encrypted"
    {
        return Err(ApiError::validation(format!(
            "unsupported secret provider {provider_name:?}: only local_encrypted is available"
        )));
    }
    let ciphertext = provider(&state)?
        .encrypt(&cid.to_string(), value)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let created_by = board_user_id(&actor);
    // User-scope rows are stamped with the creating board user
    // as owner (the store refuses an ownerless user-scope row);
    // company-scope rows carry no owner. Hashes are over the
    // plaintext / ciphertext respectively; the store never sees
    // plaintext.
    let secret = state
        .store
        .create_secret_wide(NewSecret {
            company_id: cid,
            name: name.to_owned(),
            key,
            scope: scope.clone(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some(created_by.clone()),
            provider: Some("local_encrypted".to_owned()),
            description: opt_str(&body, "description")?.map(str::to_owned),
            external_ref: opt_str(&body, "externalRef")?.map(str::to_owned),
            provider_config_id: opt_str(&body, "providerConfigId")?.map(str::to_owned),
            owner_user_id: (scope == "user").then(|| created_by.clone()),
            user_secret_definition_id: None,
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(value),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .map_err(store_validation)?;
    let id = secret.id;
    // Audit-then-return, mirroring reveal/resolve: the mutation has
    // happened, but an audit failure withholds the success response
    // (500) instead of reporting an unaudited change as success.
    audit(
        &state,
        cid,
        &actor,
        "secret.created",
        &secret,
        json!({ "name": secret.name, "secretId": secret.id.to_string() }),
    )
    .await?;
    json_response(
        StatusCode::CREATED,
        json!({ "id": id.to_string(), "name": name, "scope": scope, "version": secret.version, "key": secret.key, "status": secret.status }),
    )
}

async fn get_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    actor.require_company(cid)?;
    // Strict-mode agents are refused before the fetch, so 403 does
    // not depend on whether the id exists or belongs to this company.
    forbid_strict_agent(&actor, state.config.secrets_strict_mode)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    let reveal = query.get("reveal").is_some_and(|v| v == "true" || v == "1");
    match &actor {
        Actor::Board { .. } => {
            // Owner-only for user scope, metadata and reveal alike.
            require_user_scope_visible(&secret, &actor)?;
            if !reveal {
                return json_response(StatusCode::OK, metadata(&secret));
            }
            let value = provider(&state)?
                .decrypt(&cid.to_string(), &secret.ciphertext)
                .map_err(|err| ApiError::internal(err.to_string()))?;
            audit(
                &state,
                cid,
                &actor,
                "secret.revealed",
                &secret,
                json!({ "name": secret.name }),
            )
            .await?;
            let mut body = metadata(&secret);
            body["value"] = Value::String(value);
            json_response(StatusCode::OK, body)
        }
        Actor::Agent { .. } => {
            // Strict mode already refused above, before the fetch.
            if reveal {
                return Err(ApiError::forbidden("board access required"));
            }
            // Agents never see user-scope rows, not even names.
            if secret.scope != "company" {
                return Err(ApiError::not_found("secret not found"));
            }
            json_response(StatusCode::OK, minimal(&secret))
        }
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Metadata-only patch (Phase 12 S3 flip): never rotates the
/// value. Value changes go through `POST .../{id}/rotate`.
/// Owner references are immutable here (unknown-field 422);
/// user-scope rows are patchable by their owner only.
async fn patch_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    if body.get("value").is_some() {
        return Err(ApiError::validation(
            "field value is not patchable: rotate the secret value via POST /api/companies/{cid}/secrets/{id}/rotate",
        ));
    }
    reject_unknown_keys(
        &body,
        &[
            "name",
            "key",
            "status",
            "providerConfigId",
            "description",
            "externalRef",
            "provider",
            "managedMode",
        ],
    )?;
    if let Some(name) = opt_str(&body, "name")? {
        validate_name(name)?;
    }
    if let Some(key) = opt_str(&body, "key")? {
        validate_name(key)?;
    }
    if let Some(provider_name) = opt_str(&body, "provider")?
        && provider_name != "local_encrypted"
    {
        return Err(ApiError::validation(format!(
            "unsupported secret provider {provider_name:?}: only local_encrypted is available"
        )));
    }
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    require_user_scope_visible(&secret, &actor)?;
    let updated = state
        .store
        .update_secret_metadata(secret.id, &body)
        .await
        .map_err(store_validation)?;
    // Audit-then-return, mirroring reveal/resolve (see create_secret).
    audit(
        &state,
        cid,
        &actor,
        "secret.updated",
        &updated,
        json!({ "name": updated.name, "secretId": updated.id.to_string() }),
    )
    .await?;
    json_response(StatusCode::OK, metadata(&updated))
}

/// Value rotation (Phase 12 S3): company-scope only (upstream
/// fence — user-scope rows answer 404 here), board only. Bumps
/// the version, supersedes the prior version row, and stamps
/// `lastRotatedAt` in the store transaction.
async fn rotate_secret_value(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(&body, &["value"])?;
    let value = required_str(&body, "value")?;
    validate_value(value)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    if secret.scope != "company" {
        return Err(ApiError::not_found("secret not found"));
    }
    let ciphertext = provider(&state)?
        .encrypt(&cid.to_string(), value)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let rotated = state
        .store
        .rotate_secret(
            secret.id,
            &ciphertext,
            &sha256_hex(value),
            &sha256_hex(&ciphertext),
            Some(&board_user_id(&actor)),
            None,
        )
        .await
        .map_err(store_validation)?;
    // Audit-then-return, mirroring reveal/resolve (see create_secret).
    audit(
        &state,
        cid,
        &actor,
        "secret.rotated",
        &rotated,
        json!({ "name": rotated.name, "secretId": rotated.id.to_string(), "version": rotated.version }),
    )
    .await?;
    json_response(StatusCode::OK, metadata(&rotated))
}

/// Binding usage read (Phase 12 S3): company-scope only, board
/// only. Bindings are the raw `company_secret_bindings` rows for
/// this secret in this company.
async fn secret_usage(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    if secret.scope != "company" {
        return Err(ApiError::not_found("secret not found"));
    }
    let bindings = state
        .store
        .list_secret_bindings(cid, secret.id)
        .await
        .map_err(ApiError::from)?;
    json_response(
        StatusCode::OK,
        json!({ "secretId": secret.id.to_string(), "bindings": bindings }),
    )
}

/// Agent-readable catalog (Phase 12 S3): board or agent with
/// company access (strict-mode agents refused), company-scope
/// secrets only, non-sensitive fields only.
async fn list_catalog(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    forbid_strict_agent(&actor, state.config.secrets_strict_mode)?;
    let rows = state
        .store
        .list_secrets(cid)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = rows
        .iter()
        .filter(|secret| secret.scope == "company")
        .map(|secret| {
            json!({
                "id": secret.id.to_string(),
                "name": secret.name,
                "key": secret.key,
                "status": secret.status,
            })
        })
        .collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn delete_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    require_user_scope_visible(&secret, &actor)?;
    state
        .store
        .delete_secret(secret.id)
        .await
        .map_err(ApiError::from)?;
    // Audit-then-return, mirroring reveal/resolve (see create_secret).
    audit(
        &state,
        cid,
        &actor,
        "secret.deleted",
        &secret,
        json!({ "name": secret.name, "secretId": secret.id.to_string() }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn resolve_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    // Strict-mode agents resolve nothing; refuse before any fetch.
    forbid_strict_agent(&actor, state.config.secrets_strict_mode)?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    validate_name(name)?;
    let scope = parse_scope(&body)?;
    let secret = state
        .store
        .get_secret_by_name(cid, name, &scope)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("secret not found"))?;
    // Agents resolve company-scope secrets only; a user-scope hit is
    // indistinguishable from absence.
    if matches!(actor, Actor::Agent { .. }) && secret.scope != "company" {
        return Err(ApiError::not_found("secret not found"));
    }
    // Board actors resolve user-scope secrets only when they own
    // them; other board actors get the same 404 as absence.
    if matches!(actor, Actor::Board { .. }) {
        require_user_scope_visible(&secret, &actor)?;
    }
    let value = provider(&state)?
        .decrypt(&cid.to_string(), &secret.ciphertext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    // Observability stamp (best-effort: a failed touch after a
    // successful decrypt must not withhold the resolved value).
    let _ = state.store.touch_secret_resolved(secret.id).await;
    audit(
        &state,
        cid,
        &actor,
        "secret.resolved",
        &secret,
        json!({ "name": secret.name, "secretId": secret.id.to_string() }),
    )
    .await?;
    json_response(
        StatusCode::OK,
        json!({
            "name": secret.name,
            "scope": secret.scope,
            "value": value,
            "version": secret.version,
        }),
    )
}
