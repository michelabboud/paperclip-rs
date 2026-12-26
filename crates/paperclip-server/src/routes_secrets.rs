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
//! Phase 16 X2 adds the board-only access-events list,
//! best-effort access-event recording at the resolve/reveal
//! decrypt sites (no values in events), and the reduced
//! run-bound agent-me core: no `secrets:read` decide substrate
//! and no redaction registry exist in Rust (contract section 6
//! deferred rows, loud divergences). Phase 17 Y2 adds the
//! secret-proposals reduced core (six routes; contract
//! section 5.2): run-bound agent create/list/withdraw plus
//! board list/approve/reject over migration 0043, with lazy
//! expiry sweep, definition-admin gating for secret-kind
//! resolution, and user-scope / non-local-provider parts
//! deferred loud 422 (never fake success).

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use paperclip_db::secret_removal::{SecretRemovalError, SecretUse};
use paperclip_db::{
    NewProviderConfig, NewSecret, NewSecretAccessEvent, NewSecretProposal, NewUserSecretDefinition,
    ProviderConfigRow, SecretProposalRow, SecretRow, StoreError, UserSecretDefinitionRow,
    secret_proposal_from,
};
use serde_json::{Value, json};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, BoardSource, sha256_hex};
use crate::error::ApiError;
use crate::routes_access::assert_company_permission;
use crate::services::run_secrets;
use crate::services::secrets::{SecretProvider, global_provider, record_secret_access_event};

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
        // Phase 16 X2: board access-events list (non-company-
        // prefixed upstream path) and the reduced agent-me core
        // (run-bound agent only; no `secrets:read` decide, no
        // redaction registry — contract section 6 deferred rows).
        .route("/api/secrets/{id}/access-events", get(list_access_events))
        .route("/api/agents/me/secrets", get(list_agent_me_secrets))
        .route(
            "/api/agents/me/secrets/{key}/value",
            post(agent_me_secret_value),
        )
        // Phase 17 Y2: secret proposals reduced core (agent
        // create/list/withdraw + board list/approve/reject; no
        // get-by-id — withdraw is the cancel).
        .route(
            "/api/agents/me/secret-proposals",
            get(list_agent_proposals).post(create_agent_proposal),
        )
        .route(
            "/api/agents/me/secret-proposals/{id}",
            axum::routing::delete(withdraw_agent_proposal),
        )
        .route(
            "/api/companies/{cid}/secret-proposals",
            get(list_board_proposals),
        )
        .route(
            "/api/companies/{cid}/secret-proposals/{id}/approve",
            post(approve_proposal),
        )
        .route(
            "/api/companies/{cid}/secret-proposals/{id}/reject",
            post(reject_proposal),
        )
        // Phase 13 T1: providers + configs (company-prefixed
        // single-id routes; literal discovery/remote-import
        // segments registered before the `{id}` routes).
        .route(
            "/api/companies/{cid}/secret-providers",
            get(list_secret_providers),
        )
        .route(
            "/api/companies/{cid}/secret-providers/health",
            get(global_provider_health),
        )
        .route(
            "/api/companies/{cid}/secret-provider-configs",
            get(list_provider_configs).post(create_provider_config),
        )
        .route(
            "/api/companies/{cid}/secret-provider-configs/discovery/preview",
            post(discovery_preview),
        )
        .route(
            "/api/companies/{cid}/secret-provider-configs/{id}",
            get(get_provider_config)
                .patch(patch_provider_config)
                .delete(delete_provider_config),
        )
        .route(
            "/api/companies/{cid}/secret-provider-configs/{id}/default",
            post(set_default_provider_config),
        )
        .route(
            "/api/companies/{cid}/secret-provider-configs/{id}/health",
            post(provider_config_health_check),
        )
        .route(
            "/api/companies/{cid}/secrets/remote-import/preview",
            post(remote_import_preview),
        )
        .route(
            "/api/companies/{cid}/secrets/remote-import",
            post(remote_import),
        )
        // Phase 13 T2: user-secret definitions + me/user-secrets.
        .route(
            "/api/companies/{cid}/user-secret-definitions",
            get(list_definitions).post(create_definition),
        )
        .route(
            "/api/companies/{cid}/user-secret-definitions/{definitionId}",
            axum::routing::patch(patch_definition).delete(delete_definition),
        )
        .route(
            "/api/companies/{cid}/user-secret-definitions/{definitionId}/coverage",
            get(definition_coverage),
        )
        .route(
            "/api/companies/{cid}/me/user-secrets",
            get(list_my_secrets).post(create_my_secret),
        )
        .route(
            "/api/companies/{cid}/me/user-secrets/{secretId}",
            axum::routing::patch(patch_my_secret).delete(delete_my_secret),
        )
        .route(
            "/api/companies/{cid}/me/user-secrets/{secretId}/rotate",
            post(rotate_my_secret),
        )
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

/// Read-only keys get no values, and viewers none of the company's: their
/// own personal ones stay theirs.
pub(crate) async fn require_value_reader(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    secret: &SecretRow,
) -> Result<(), ApiError> {
    let read_only = matches!(
        actor,
        Actor::Board {
            read_only: true,
            ..
        }
    );
    let role = crate::routes_access::resolve_actor_role(state, actor, company_id).await?;
    let viewer = role.as_deref() == Some("viewer") && secret.scope == "company";
    if read_only || viewer {
        return Err(ApiError::forbidden("Viewer access is read-only"));
    }
    check_sign_in(state, actor, secret).await
}

/// Whether this is somebody who manages connections. Agents never are here.
pub(crate) async fn manages_sign_ins(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<bool, ApiError> {
    match actor {
        Actor::Board {
            instance_admin: true,
            ..
        } => Ok(true),
        Actor::Board { .. } => {
            let found = crate::routes_ai_connections::ai_guard(&state.store, actor, company, true);
            Ok(found.await?.manager)
        }
        _ => Ok(false),
    }
}

/// Choosing among the saved secrets what a connection or a channel signs in
/// with is for them. It can not be read by others from then on.
pub(crate) async fn require_sign_in_manager(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
) -> Result<(), ApiError> {
    if manages_sign_ins(state, actor, company).await? {
        return Ok(());
    }
    Err(ApiError::forbidden(
        "Only people who manage connections can choose or change what they sign in with",
    ))
}

/// What others share to sign in with is for those who manage connections. It
/// was given to use, and not to be known or changed.
pub(crate) async fn check_sign_in(
    state: &AppState,
    actor: &Actor,
    secret: &SecretRow,
) -> Result<(), ApiError> {
    let company = secret.company_id;
    if secret.scope != "company" {
        return Ok(());
    }
    let used = state.store.secret_ever_signed_in(company, secret.id);
    let Some(name) = used.await? else {
        return Ok(());
    };
    if manages_sign_ins(state, actor, company).await? {
        return Ok(());
    }
    Err(ApiError::detailed(
        StatusCode::FORBIDDEN,
        format!(
            "This secret is the saved sign-in for \"{name}\". Only people who manage connections \
             can read, change or use it elsewhere."
        ),
        "secret_used_by_connection",
        json!({}),
    ))
}

/// See that this actor may read these secrets of the company. Saving them
/// refuses the ones that are not there or not the company's.
pub(crate) async fn check_readable(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    secrets: impl IntoIterator<Item = Uuid>,
) -> Result<(), ApiError> {
    let secrets: std::collections::BTreeSet<Uuid> = secrets.into_iter().collect();
    for id in secrets {
        let secret = state.store.get_secret(id).await?;
        let ours = secret.filter(|found| found.company_id == company && found.scope == "company");
        if let Some(secret) = ours {
            require_value_reader(state, actor, company, &secret).await?;
        }
    }
    Ok(())
}

/// Whoever has something new use these secrets must be able to read them.
pub(crate) async fn check_new_uses(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    secrets: impl IntoIterator<Item = Uuid>,
) -> Result<(), ApiError> {
    let secrets: std::collections::BTreeSet<Uuid> = secrets.into_iter().collect();
    for id in secrets {
        let secret = state.store.get_active_company_secret(company, id).await?;
        let secret = secret.ok_or_else(|| ApiError::not_found("Secret not found"))?;
        require_value_reader(state, actor, company, &secret).await?;
    }
    Ok(())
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
        "providerMetadata": secret.provider_metadata,
        "createdByUserId": secret.created_by_user_id,
        "lastResolvedAt": secret.last_resolved_at.map(fmt_time),
        "lastRotatedAt": secret.last_rotated_at.map(fmt_time),
        "version": secret.version,
        "latestVersion": secret.version,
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

/// The longest note of what a secret is for.
const LONGEST_PURPOSE: usize = 4096;

/// What a secret is for, as a key for reading the bills of a provider.
fn purpose(body: &Value) -> Result<Option<&Value>, ApiError> {
    match body.get("providerMetadata") {
        None | Some(Value::Null) => Ok(None),
        Some(said) if said.is_object() && said.to_string().len() <= LONGEST_PURPOSE => {
            Ok(Some(said))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field providerMetadata must be an object of at most {LONGEST_PURPOSE} characters"
        ))),
    }
}

/// The value of a secret for something that the server does itself. That it was
/// read, by whom and for what is kept.
pub(crate) async fn open_for(
    state: &AppState,
    actor: &Actor,
    secret: &SecretRow,
    consumer: &str,
) -> Result<String, ApiError> {
    let (kind, id, responsible) = event_actor(actor);
    let mut event = access_event(secret, kind, id, responsible, "system", consumer);
    let company = secret.company_id.to_string();
    let value = provider(state)?.decrypt(&company, &secret.ciphertext);
    if value.is_err() {
        event_failure(&mut event, "provider_error");
    }
    record_secret_access_event(&state.store, event).await;
    let value = value.map_err(|err| ApiError::internal(err.to_string()))?;
    // As when somebody resolves it: that this fails takes nothing away.
    let _ = state.store.touch_secret_resolved(secret.id).await;
    Ok(value)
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
            actor.run_id(),
            &details,
        )
        .await
        .map_err(ApiError::from)
}

// -- Phase 16 X2: access-event attribution helpers -------------------------

/// Event actor attribution for the resolve/reveal decrypt sites:
/// `(actor_type, actor_id, responsible_user_id)`. Board actors
/// are `user` with their board user id and no responsible user;
/// agents carry their id and responsible user (empty responsible
/// normalizes to `None`). `None` is unreachable at the decrypt
/// sites (guards precede them) and maps to `system`.
fn event_actor(actor: &Actor) -> (&'static str, Option<String>, Option<String>) {
    match actor {
        Actor::Board { .. } => ("user", Some(board_user_id(actor)), None),
        Actor::Agent {
            agent_id,
            responsible_user_id,
            ..
        } => (
            "agent",
            Some(agent_id.to_string()),
            (!responsible_user_id.is_empty()).then(|| responsible_user_id.clone()),
        ),
        Actor::None => ("system", None, None),
    }
}

/// Seed one access event from a secret row plus actor/consumer
/// attribution (Phase 16 X2 pins 3–5). Secret-derived columns
/// mirror the row; callers fill outcome, error code, config
/// path, and run/issue attribution. No value, ciphertext,
/// fingerprint, or raw error text ever enters an event.
fn access_event(
    secret: &SecretRow,
    actor_type: &str,
    actor_id: Option<String>,
    responsible_user_id: Option<String>,
    consumer_type: &str,
    consumer_id: &str,
) -> NewSecretAccessEvent {
    NewSecretAccessEvent {
        company_id: secret.company_id,
        secret_id: Some(secret.id),
        user_secret_definition_id: secret.user_secret_definition_id.clone(),
        secret_scope: secret.scope.clone(),
        version: Some(secret.version),
        provider: secret.provider.clone(),
        responsible_user_id,
        credential_owner_user_id: secret.owner_user_id.clone(),
        credential_subject_type: (secret.scope == "user").then(|| "user".to_owned()),
        credential_subject_id: None,
        actor_type: actor_type.to_owned(),
        actor_id,
        consumer_type: consumer_type.to_owned(),
        consumer_id: consumer_id.to_owned(),
        config_path: None,
        issue_id: None,
        heartbeat_run_id: None,
        plugin_id: None,
        outcome: "success".to_owned(),
        error_code: None,
    }
}

/// Mark a seeded event as a fixed-subset failure (pin 3: only
/// `provider_error` / `version_missing` ever reach `error_code`).
fn event_failure(event: &mut NewSecretAccessEvent, error_code: &str) {
    event.outcome = "failure".to_owned();
    event.error_code = Some(error_code.to_owned());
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
            "providerMetadata",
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
    let purpose = purpose(&body)?;
    let provider_name = opt_str(&body, "provider")?.unwrap_or("local_encrypted");
    if provider_name != "local_encrypted" {
        return Err(ApiError::validation(format!(
            "unsupported secret provider {provider_name:?}: only local_encrypted is available"
        )));
    }
    let provider_config_id = match opt_str(&body, "providerConfigId")? {
        Some(id) => Some(
            assert_selectable_provider_config(&state, cid, provider_name, id)
                .await?
                .id
                .to_string(),
        ),
        None => None,
    };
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
        .create_secret_for(
            NewSecret {
                company_id: cid,
                name: name.to_owned(),
                key,
                scope: scope.clone(),
                ciphertext: ciphertext.clone(),
                created_by_user_id: Some(created_by.clone()),
                provider: Some(provider_name.to_owned()),
                description: opt_str(&body, "description")?.map(str::to_owned),
                external_ref: opt_str(&body, "externalRef")?.map(str::to_owned),
                provider_config_id,
                owner_user_id: (scope == "user").then(|| created_by.clone()),
                user_secret_definition_id: None,
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: sha256_hex(value),
                fingerprint_sha256: sha256_hex(&ciphertext),
            },
            purpose,
        )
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
            // Reading a value takes the same rights as resolving one,
            // which is a write: a GET alone would let a viewer through.
            require_value_reader(&state, &actor, cid, &secret).await?;
            // Phase 16 X2 pin 4b: reveal is a value read already
            // audited as `secret.revealed`; record the matching
            // access event (success, or `provider_error` failure
            // with the response unchanged).
            let mut event = access_event(
                &secret,
                "user",
                Some(board_user_id(&actor)),
                None,
                "system",
                "system",
            );
            let value = match provider(&state)?.decrypt(&cid.to_string(), &secret.ciphertext) {
                Ok(value) => value,
                Err(err) => {
                    event_failure(&mut event, "provider_error");
                    record_secret_access_event(&state.store, event).await;
                    return Err(ApiError::internal(err.to_string()));
                }
            };
            record_secret_access_event(&state.store, event).await;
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
pub(crate) async fn patch_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(mut body): Json<Value>,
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
            "providerMetadata",
        ],
    )?;
    if let Some(name) = opt_str(&body, "name")? {
        validate_name(name)?;
    }
    if let Some(key) = opt_str(&body, "key")? {
        validate_name(key)?;
    }
    purpose(&body)?;
    let provider_name = opt_str(&body, "provider")?;
    if let Some(provider_name) = provider_name
        && provider_name != "local_encrypted"
    {
        return Err(ApiError::validation(format!(
            "unsupported secret provider {provider_name:?}: only local_encrypted is available"
        )));
    }
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    require_user_scope_visible(&secret, &actor)?;
    check_sign_in(&state, &actor, &secret).await?;
    if let Some(id) = opt_str(&body, "providerConfigId")? {
        let config = assert_selectable_provider_config(
            &state,
            cid,
            provider_name.unwrap_or(&secret.provider),
            id,
        )
        .await?;
        body["providerConfigId"] = json!(config.id);
    }
    // The secret of an OAuth client is found by its name.
    let renamed = opt_str(&body, "name")?.is_some_and(|name| name != secret.name);
    if renamed && secret.name.starts_with("tool_oauth:") {
        let used = state.store.secret_sign_in(cid, secret.id).await?;
        refuse_sign_in(used, "renaming")?;
    }
    if let Some(status) = opt_str(&body, "status")? {
        // Deleting has a route of its own, which looks after what uses it.
        if !["active", "disabled", "archived"].contains(&status) {
            return Err(ApiError::validation(
                "field status must be one of: active, disabled, archived",
            ));
        }
        if status != "active" && secret.status == "active" {
            let used = state.store.secret_sign_in(cid, secret.id).await?;
            refuse_sign_in(used, "disabling")?;
        }
    }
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
pub(crate) async fn rotate_secret_value(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "value",
            "providerConfigId",
            "externalRef",
            "providerVersionRef",
        ],
    )?;
    for field in ["externalRef", "providerVersionRef"] {
        if body.get(field).is_some_and(|value| !value.is_null()) {
            return Err(ApiError::validation(format!(
                "field {field} is not supported: only values kept here can be replaced"
            )));
        }
    }
    let value = required_str(&body, "value")?;
    validate_value(value)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    if secret.scope != "company" {
        return Err(ApiError::not_found("secret not found"));
    }
    if secret.status != "active" {
        return Err(ApiError::validation(
            "Only an active secret can get a new value",
        ));
    }
    check_sign_in(&state, &actor, &secret).await?;
    // Named, even as null, it is where the secret belongs from now on.
    let vault = match opt_str(&body, "providerConfigId")? {
        Some(raw) => {
            let vault =
                assert_selectable_provider_config(&state, cid, &secret.provider, raw).await?;
            Some(Some(vault.id.to_string()))
        }
        None => body.get("providerConfigId").map(|_| None),
    };
    let ciphertext = provider(&state)?
        .encrypt(&cid.to_string(), value)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let rotated = state
        .store
        .rotate_secret_into(
            secret.id,
            &ciphertext,
            &sha256_hex(value),
            &sha256_hex(&ciphertext),
            Some(&board_user_id(&actor)),
            None,
            vault.as_ref().map(Option::as_deref),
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
pub(crate) async fn secret_usage(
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
    let mut bindings = state
        .store
        .list_secret_bindings(cid, secret.id)
        .await
        .map_err(ApiError::from)?;
    // Environments name their secrets in their settings, without a binding.
    for used in state.store.secret_uses(cid, secret.id).await? {
        let known = bindings.iter().any(|row| {
            row["targetType"] == used.kind
                && row["targetId"] == json!(used.target)
                && row["configPath"] == used.config_path
        });
        if !known {
            bindings.push(json!({
                "id": format!("{}:{}:{}", used.kind, used.target, used.config_path),
                "companyId": cid,
                "secretId": secret.id,
                "targetType": used.kind,
                "targetId": used.target,
                "configPath": used.config_path,
                "versionSelector": "latest",
                "required": true,
                "label": null,
            }));
        }
    }
    let bindings = with_targets(&state, &actor, cid, bindings).await?;
    json_response(
        StatusCode::OK,
        json!({ "secretId": secret.id.to_string(), "bindings": bindings }),
    )
}

/// Each binding with what it is on, as people read it (TS
/// `listBindingReferences`). What has no name here, or belongs to a project
/// the caller may not open, goes by its id.
async fn with_targets(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    mut bindings: Vec<Value>,
) -> Result<Vec<Value>, ApiError> {
    let store = &state.store;
    let readable =
        crate::services::authorization::readable_projects(store, actor, company_id).await?;
    for binding in &mut bindings {
        let (kind, raw) = (binding["targetType"].clone(), binding["targetId"].clone());
        let id = raw.as_str().and_then(|raw| Uuid::parse_str(raw).ok());
        let named = match (kind.as_str(), id) {
            (Some("agent"), Some(id)) => found(store.get_agent(id).await)?
                .filter(|agent| agent.company_id == company_id)
                .map(|agent| {
                    let label = match &agent.title {
                        Some(title) if !title.is_empty() => format!("{} ({title})", agent.name),
                        _ => agent.name.clone(),
                    };
                    (label, format!("/agents/{id}"), json!(agent.status))
                }),
            (Some("environment"), Some(id)) => store.get_environment(id).await?.map(|row| {
                let href = "/company/settings/instance/environments".to_owned();
                (row.name, href, json!(row.status))
            }),
            // The list of routines names them all to everyone.
            (Some("routine"), Some(id)) => found(store.get_routine(id).await)?
                .filter(|row| row["companyId"] == json!(company_id))
                .and_then(|row| {
                    let title = row["title"].as_str()?.to_owned();
                    Some((title, format!("/routines/{id}"), row["status"].clone()))
                }),
            (Some("project"), Some(id)) if readable.contains(&id) => {
                found(store.get_project(id).await)?.map(|project| {
                    let href = format!("/projects/{id}");
                    (project.name, href, json!(project.status))
                })
            }
            _ => None,
        };
        binding["target"] = match named {
            Some((label, href, status)) => {
                json!({ "type": kind, "id": raw, "label": label, "href": href, "status": status })
            }
            None => json!({ "type": kind, "id": raw, "label": raw, "href": null, "status": null }),
        };
    }
    Ok(bindings)
}

fn found<T>(row: paperclip_db::StoreResult<T>) -> Result<Option<T>, ApiError> {
    match row {
        Ok(row) => Ok(Some(row)),
        Err(paperclip_db::StoreError::NotFound(_)) => Ok(None),
        Err(err) => Err(err.into()),
    }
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

pub(crate) async fn delete_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    let id = path_uuid(&id)?;
    require_company_board(&actor, cid)?;
    let secret = fetch_secret_in_company(&state, cid, id).await?;
    require_user_scope_visible(&secret, &actor)?;
    let mut cleared = 0;
    if secret.scope == "company" {
        let uses = state.store.secret_uses(cid, secret.id).await?;
        check_may_clear(&state, &actor, cid, &uses).await?;
        let by = crate::services::authorization::issue_creator(&actor);
        let removed = state
            .store
            .remove_company_secret(cid, secret.id, &uses, &by)
            .await;
        let (count, rejected) = removed.map_err(removal_error)?;
        cleared = count;
        for proposal in &rejected {
            let details = json!({
                "ciphertextScrubbed": true,
                "issueId": proposal.origin_issue_id,
                "reason": proposal.resolution_reason,
            });
            let (by, action) = (board_user_id(&actor), "secret.proposal.rejected");
            // The secret is gone by now, whatever happens to its entries.
            let filed = log_proposal_activity(&state, proposal, "user", &by, action, details).await;
            if let Err(err) = filed {
                tracing::error!(?err, id = %proposal.id, "rejected proposal not filed");
            }
        }
    } else {
        state
            .store
            .remove_personal_secret(cid, secret.id)
            .await
            .map_err(removal_error)?;
    }
    // Audit-then-return, mirroring reveal/resolve (see create_secret).
    audit(
        &state,
        cid,
        &actor,
        "secret.deleted",
        &secret,
        json!({
            "name": secret.name,
            "secretId": secret.id.to_string(),
            "removedRuntimeBindings": cleared,
        }),
    )
    .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Deleting a secret changes every setting that uses it, so it takes the
/// right to change each of them (TS `authorizeRuntimeRemoval`).
async fn check_may_clear(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    uses: &[SecretUse],
) -> Result<(), ApiError> {
    if uses.is_empty() || actor.require_instance_admin().is_ok() {
        return Ok(());
    }
    let denied = || {
        ApiError::forbidden(
            "You need permission to edit the settings that use this secret. Ask an administrator \
             to review its bindings and delete it.",
        )
    };
    let readable =
        crate::services::authorization::readable_projects(&state.store, actor, company_id).await?;
    let mut seen = std::collections::BTreeSet::new();
    for used in uses {
        if !seen.insert((&used.kind, used.target)) {
            continue;
        }
        let project = match used.kind.as_str() {
            "agent" => {
                let right = "agents:configure";
                match assert_company_permission(state, actor, company_id, right).await {
                    Err(ApiError::Forbidden(_)) => return Err(denied()),
                    checked => checked?,
                }
                let agent = found(state.store.get_agent(used.target).await)?;
                let external = agent.is_some_and(|agent| {
                    let owner = crate::routes_agent_instructions::owner_of(state, &agent);
                    crate::services::agent_instructions::reads_host(&owner, &agent.adapter_config)
                });
                if external {
                    return Err(denied());
                }
                None
            }
            "project" => Some(used.target),
            "routine" => {
                match assert_company_permission(state, actor, company_id, "tasks:assign").await {
                    Err(ApiError::Forbidden(_)) => return Err(denied()),
                    checked => checked?,
                }
                let routine = found(state.store.get_routine(used.target).await)?;
                let project = routine.as_ref().and_then(|row| row["projectId"].as_str());
                project.and_then(|id| Uuid::parse_str(id).ok())
            }
            // An environment is there for all companies.
            _ => return Err(denied()),
        };
        if project.is_some_and(|project| !readable.contains(&project)) {
            return Err(denied());
        }
    }
    Ok(())
}

/// What a connection signs in with is changed by disconnecting it.
fn refuse_sign_in(used_by: Option<String>, change: &str) -> Result<(), ApiError> {
    let Some(name) = used_by else {
        return Ok(());
    };
    Err(ApiError::detailed(
        StatusCode::CONFLICT,
        format!(
            "This secret is the saved sign-in for \"{name}\". Disconnect that account instead of \
             {change} its secret."
        ),
        "secret_used_by_connection",
        json!({}),
    ))
}

fn removal_error(err: SecretRemovalError) -> ApiError {
    let code = match err {
        SecretRemovalError::Store(err) => return err.into(),
        SecretRemovalError::SignIn(_) => "secret_used_by_connection",
        SecretRemovalError::ApiKey(_) => "secret_used_by_profile",
        SecretRemovalError::Changed => "secret_changed",
    };
    ApiError::detailed(StatusCode::CONFLICT, err.to_string(), code, json!({}))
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
    check_sign_in(&state, &actor, &secret).await?;
    // Phase 16 X2 pin 4a: record one access event beside the
    // touch stamp — success after decrypt, `provider_error`
    // failure with the 500 response unchanged. `touch_secret_
    // resolved` stays exactly as-is (pin 4a / X16-6).
    let (actor_type, actor_id, responsible_user_id) = event_actor(&actor);
    let (consumer_type, consumer_id) = match &actor {
        Actor::Agent { agent_id, .. } => ("agent_api", agent_id.to_string()),
        _ => ("system", "system".to_owned()),
    };
    let mut event = access_event(
        &secret,
        actor_type,
        actor_id.clone(),
        responsible_user_id.clone(),
        consumer_type,
        &consumer_id,
    );
    let value = match provider(&state)?.decrypt(&cid.to_string(), &secret.ciphertext) {
        Ok(value) => value,
        Err(err) => {
            event_failure(&mut event, "provider_error");
            record_secret_access_event(&state.store, event).await;
            return Err(ApiError::internal(err.to_string()));
        }
    };
    // Observability stamp (best-effort: a failed touch after a
    // successful decrypt must not withhold the resolved value).
    let _ = state.store.touch_secret_resolved(secret.id).await;
    record_secret_access_event(&state.store, event).await;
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

// -- Phase 16 X2: access-events list + agent-me reduced core ----------------

/// Board-only access-events list (pin 2). Gate order is pinned:
/// `require_board` first (agent 403, `None` 401 — no existence
/// oracle), then fetch: missing/soft-deleted or non-company
/// scope answers the same house 404 as absence, and the company
/// fence answers that identical 404 for cross-company board
/// actors. The store list op is unreachable on any fence
/// failure. Success is a bare array, `createdAt` DESC.
async fn list_access_events(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    actor.require_board()?;
    let id = path_uuid(&id)?;
    let secret = state
        .store
        .get_secret(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("secret not found"))?;
    if secret.deleted_at.is_some() || secret.scope != "company" {
        return Err(ApiError::not_found("secret not found"));
    }
    if actor.require_company(secret.company_id).is_err() {
        return Err(ApiError::not_found("secret not found"));
    }
    let events = state
        .store
        .list_secret_access_events(secret.company_id, secret.id)
        .await
        .map_err(ApiError::from)?;
    json_response(StatusCode::OK, Value::Array(events))
}

/// Verified run-bound agent identity for the agent-me routes
/// (pin 5): `Actor::Agent` with `run_id = Some(run)` only —
/// `Some` occurs solely via the verified run-token path, the
/// Rust analogue of upstream `agent_jwt`. API-key agents and
/// board actors answer 403; `None` answers 401.
struct AgentMeActor {
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    responsible_user_id: String,
}

fn agent_me_actor(actor: &Actor) -> Result<AgentMeActor, ApiError> {
    match actor {
        Actor::Agent {
            agent_id,
            company_id,
            responsible_user_id,
            run_id: Some(run_id),
            ..
        } => Ok(AgentMeActor {
            company_id: *company_id,
            agent_id: *agent_id,
            run_id: *run_id,
            responsible_user_id: responsible_user_id.clone(),
        }),
        Actor::Agent { .. } | Actor::Board { .. } => Err(ApiError::forbidden(
            "Run-bound agent authentication required",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Agent-me actor plus the re-checked run snapshot (pin 5):
/// strict-mode agents are refused before any store fetch, then
/// the run row must match company + agent with `status =
/// "running"` strictly (the extractor's permissive
/// queued/running/scheduled_retry acceptance is not enough).
/// The snapshot parses leniently to `Value::Null` when absent
/// or unparseable — manifest/issue readers then see nothing.
struct AgentMeContext {
    actor: AgentMeActor,
    snapshot: Value,
}

async fn agent_me_context(state: &AppState, actor: &Actor) -> Result<AgentMeContext, ApiError> {
    let me = agent_me_actor(actor)?;
    forbid_strict_agent(actor, state.config.secrets_strict_mode)?;
    let verified = || ApiError::forbidden("Agent secret access requires a verified heartbeat run");
    let (company_id, run_agent, status, snapshot_text) = state
        .store
        .get_heartbeat_run_secret_context(me.run_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(verified)?;
    if company_id != me.company_id || run_agent != me.agent_id || status != "running" {
        return Err(verified());
    }
    let snapshot = snapshot_text
        .as_deref()
        .and_then(|text| serde_json::from_str::<Value>(text).ok())
        .unwrap_or(Value::Null);
    Ok(AgentMeContext {
        actor: me,
        snapshot,
    })
}

/// Manifest `bindingId`s from the run snapshot
/// (`paperclipSecrets.manifest[].bindingId`); empty when the
/// snapshot carries no manifest array.
fn manifest_binding_ids(snapshot: &Value) -> Vec<String> {
    snapshot
        .pointer("/paperclipSecrets/manifest")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("bindingId").and_then(Value::as_str))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Run-context issue id for the value-read event/activity
/// attribution: snapshot `issueId`, else
/// `paperclipIssue.id`, when parseable as a `Uuid`.
fn snapshot_issue_id(snapshot: &Value) -> Option<Uuid> {
    let raw = snapshot
        .get("issueId")
        .and_then(Value::as_str)
        .or_else(|| {
            snapshot
                .pointer("/paperclipIssue/id")
                .and_then(Value::as_str)
        })?;
    Uuid::parse_str(raw).ok()
}

fn binding_text(binding: &Value, field: &str) -> String {
    binding
        .get(field)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One agent-me list entry before wire projection (pin 5):
/// the secret row plus its selected binding's attribution.
/// `bindingId`/`configPath` stay server-side only.
struct AgentSecretEntry {
    secret: SecretRow,
    binding_id: String,
    config_path: String,
    target_type: String,
    target_id: String,
    delivery: &'static str,
    projection_class: String,
    version_selector_text: String,
}

/// Direct + manifest bindings for this run's agent (pin 5):
/// direct agent bindings at `env.%`/`access.%` paths, UNION
/// manifest-listed binding ids from the run snapshot (reader
/// only — inert for Rust-created runs today). One entry per
/// secret (`access.*` binding preferred when present), secrets
/// filtered to company scope + active + not soft-deleted,
/// `delivery` derived from the binding path prefixes, sorted
/// by key.
async fn agent_secret_entries(
    state: &AppState,
    ctx: &AgentMeContext,
) -> Result<Vec<AgentSecretEntry>, ApiError> {
    let company_id = ctx.actor.company_id;
    let agent_id = ctx.actor.agent_id;
    let mut bindings: Vec<Value> = state
        .store
        .list_agent_secret_bindings(company_id, agent_id)
        .await
        .map_err(ApiError::from)?
        .into_iter()
        .filter(|binding| {
            let path = binding_text(binding, "configPath");
            path.starts_with("env.") || path.starts_with("access.")
        })
        .collect();
    let manifest_ids = manifest_binding_ids(&ctx.snapshot);
    if !manifest_ids.is_empty() {
        let seen: std::collections::HashSet<String> =
            bindings.iter().map(|b| binding_text(b, "id")).collect();
        for binding in state
            .store
            .list_secret_bindings_by_ids(company_id, &manifest_ids)
            .await
            .map_err(ApiError::from)?
        {
            if !seen.contains(&binding_text(&binding, "id")) {
                bindings.push(binding);
            }
        }
    }
    // Group by secret id, preserving first-seen order.
    let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    for binding in bindings {
        let secret_id = binding_text(&binding, "secretId");
        match group_index.get(&secret_id) {
            Some(&idx) => groups[idx].1.push(binding),
            None => {
                group_index.insert(secret_id.clone(), groups.len());
                groups.push((secret_id, vec![binding]));
            }
        }
    }
    let mut entries: Vec<AgentSecretEntry> = Vec::new();
    for (secret_id_text, secret_bindings) in groups {
        let Ok(secret_id) = Uuid::parse_str(&secret_id_text) else {
            continue;
        };
        let Some(secret) = state
            .store
            .get_secret(secret_id)
            .await
            .map_err(ApiError::from)?
        else {
            continue;
        };
        if secret.company_id != company_id
            || secret.scope != "company"
            || secret.status != "active"
            || secret.deleted_at.is_some()
        {
            continue;
        }
        let selected = secret_bindings
            .iter()
            .find(|b| binding_text(b, "configPath").starts_with("access."))
            .unwrap_or(&secret_bindings[0]);
        let has_env = secret_bindings
            .iter()
            .any(|b| binding_text(b, "configPath").starts_with("env."));
        let has_api = secret_bindings
            .iter()
            .any(|b| binding_text(b, "configPath").starts_with("access."));
        let delivery = match (has_env, has_api) {
            (true, true) => "both",
            (true, false) => "env",
            _ => "api",
        };
        let projection_class = {
            let raw = binding_text(selected, "projectionClass");
            if raw.is_empty() {
                "unclassified".to_owned()
            } else {
                raw
            }
        };
        entries.push(AgentSecretEntry {
            secret,
            binding_id: binding_text(selected, "id"),
            config_path: binding_text(selected, "configPath"),
            target_type: binding_text(selected, "targetType"),
            target_id: binding_text(selected, "targetId"),
            delivery,
            projection_class,
            version_selector_text: {
                let raw = binding_text(selected, "versionSelector");
                if raw.is_empty() {
                    "latest".to_owned()
                } else {
                    raw
                }
            },
        });
    }
    entries.sort_by(|a, b| a.secret.key.cmp(&b.secret.key));
    Ok(entries)
}

/// Wire `versionSelector` + `resolvedVersion` for one entry:
/// `latest` resolves to the secret's current version; a
/// numeric selector resolves to itself (the value handler
/// refuses a numeric pin that is not the current version —
/// Rust is latest-only, plugin precedent).
fn version_selector_value(text: &str, latest_version: i64) -> (Value, i64) {
    if text == "latest" {
        (json!("latest"), latest_version)
    } else if let Ok(version) = text.parse::<i64>() {
        (json!(version), version)
    } else {
        (json!(text), latest_version)
    }
}

/// Agent-me list (pin 5): run-bound agent only, direct +
/// manifest bindings, company/active secrets only. `secretId`
/// is renamed `secretRef`; `bindingId`/`configPath` are
/// stripped. Activity `secret.access.listed` records the
/// count; NO access event is written on list.
async fn list_agent_me_secrets(State(state): State<AppState>, actor: Actor) -> HandlerResult {
    let ctx = agent_me_context(&state, &actor).await?;
    let entries = agent_secret_entries(&state, &ctx).await?;
    let count = entries.len();
    let agent_id_text = ctx.actor.agent_id.to_string();
    state
        .store
        .log_activity(
            ctx.actor.company_id,
            "agent",
            &agent_id_text,
            "secret.access.listed",
            "agent",
            &agent_id_text,
            Some(ctx.actor.agent_id),
            Some(ctx.actor.run_id),
            &json!({ "count": count }),
        )
        .await
        .map_err(ApiError::from)?;
    let secrets: Vec<Value> = entries
        .iter()
        .map(|entry| {
            let (selector, resolved) =
                version_selector_value(&entry.version_selector_text, entry.secret.version);
            json!({
                "secretRef": entry.secret.id.to_string(),
                "key": entry.secret.key,
                "name": entry.secret.name,
                "description": entry.secret.description,
                "delivery": entry.delivery,
                "projectionClass": entry.projection_class,
                "latestVersion": entry.secret.version,
                "versionSelector": selector,
                "resolvedVersion": resolved,
            })
        })
        .collect();
    json_response(StatusCode::OK, json!({ "secrets": secrets }))
}

/// Agent-me value fetch (pin 5): exact stored-key lookup in
/// the list result (miss ⇒ 403 granted-set message, no event,
/// no activity), binding re-validation, pinned-version rule
/// (latest or `== secret.version` proceeds; otherwise a
/// `version_missing` failure event + 403), then decrypt.
/// Success records an `agent_api` event + `secret.value.read`
/// activity and answers `{key, value, version}` with
/// `Cache-Control: no-store`; decrypt failure records
/// `provider_error` + failure activity and answers the house
/// 500. The run is known to have the value before it gets it
/// (`run_secrets`). Reduced core: no `secrets:read` decide.
pub(crate) async fn agent_me_secret_value(
    State(state): State<AppState>,
    actor: Actor,
    Path(key): Path<String>,
) -> HandlerResult {
    let ctx = agent_me_context(&state, &actor).await?;
    let entries = agent_secret_entries(&state, &ctx).await?;
    let Some(entry) = entries.into_iter().find(|e| e.secret.key == key) else {
        return Err(ApiError::forbidden(
            "Secret access is not granted for this agent",
        ));
    };
    let granted = || ApiError::forbidden("Secret access is not granted for this agent");
    // Re-validate the selected binding row: id + company +
    // secret + config path. A non-direct binding must also be
    // manifest-listed in this run's snapshot.
    let rows = state
        .store
        .list_secret_bindings_by_ids(
            ctx.actor.company_id,
            std::slice::from_ref(&entry.binding_id),
        )
        .await
        .map_err(ApiError::from)?;
    let binding_ok = rows.iter().any(|row| {
        binding_text(row, "id") == entry.binding_id
            && binding_text(row, "secretId") == entry.secret.id.to_string()
            && binding_text(row, "configPath") == entry.config_path
    });
    if !binding_ok {
        return Err(granted());
    }
    let is_direct =
        entry.target_type == "agent" && entry.target_id == ctx.actor.agent_id.to_string();
    if !is_direct && !manifest_binding_ids(&ctx.snapshot).contains(&entry.binding_id) {
        return Err(ApiError::forbidden(
            "Secret access is not granted for this agent run",
        ));
    }
    if !entry.config_path.starts_with("env.") && !entry.config_path.starts_with("access.") {
        return Err(ApiError::forbidden(
            "Secret access is not granted for this binding path",
        ));
    }
    let agent_id_text = ctx.actor.agent_id.to_string();
    let mut event = access_event(
        &entry.secret,
        "agent",
        Some(agent_id_text.clone()),
        (!ctx.actor.responsible_user_id.is_empty()).then(|| ctx.actor.responsible_user_id.clone()),
        "agent_api",
        &agent_id_text,
    );
    event.config_path = Some(entry.config_path.clone());
    event.heartbeat_run_id = Some(ctx.actor.run_id);
    event.issue_id = snapshot_issue_id(&ctx.snapshot);
    let pinned_ok = entry.version_selector_text == "latest"
        || entry.version_selector_text.parse::<i64>() == Ok(entry.secret.version);
    if !pinned_ok {
        event_failure(&mut event, "version_missing");
        record_secret_access_event(&state.store, event).await;
        return Err(granted());
    }
    let value = match provider(&state)?
        .decrypt(&ctx.actor.company_id.to_string(), &entry.secret.ciphertext)
    {
        Ok(value) => value,
        Err(err) => {
            event_failure(&mut event, "provider_error");
            record_secret_access_event(&state.store, event).await;
            let _ = state
                .store
                .log_activity(
                    ctx.actor.company_id,
                    "agent",
                    &agent_id_text,
                    "secret.value.read",
                    "secret",
                    &entry.secret.id.to_string(),
                    Some(ctx.actor.agent_id),
                    Some(ctx.actor.run_id),
                    &json!({
                        "configPath": entry.config_path,
                        "outcome": "failure",
                        "errorCode": "provider_error",
                    }),
                )
                .await;
            return Err(ApiError::internal(err.to_string()));
        }
    };
    if let Err(err) = run_secrets::add(ctx.actor.run_id, &value) {
        event_failure(&mut event, "too_many_secrets");
        record_secret_access_event(&state.store, event).await;
        let details = json!({
            "configPath": entry.config_path,
            "outcome": "failure",
            "errorCode": "too_many_secrets",
        });
        let secret = entry.secret.id.to_string();
        let filed = state.store.log_activity(
            ctx.actor.company_id,
            "agent",
            &agent_id_text,
            "secret.value.read",
            "secret",
            &secret,
            Some(ctx.actor.agent_id),
            Some(ctx.actor.run_id),
            &details,
        );
        if let Err(err) = filed.await {
            tracing::error!(%err, "a refused look at a secret was not filed");
        }
        return Err(err);
    }
    record_secret_access_event(&state.store, event).await;
    state
        .store
        .log_activity(
            ctx.actor.company_id,
            "agent",
            &agent_id_text,
            "secret.value.read",
            "secret",
            &entry.secret.id.to_string(),
            Some(ctx.actor.agent_id),
            Some(ctx.actor.run_id),
            &json!({
                "configPath": entry.config_path,
                "outcome": "success",
                "version": entry.secret.version,
            }),
        )
        .await
        .map_err(ApiError::from)?;
    let mut response = (
        StatusCode::OK,
        Json(json!({
            "key": entry.secret.key,
            "value": value,
            "version": entry.secret.version,
        })),
    )
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

// -- Phase 13 T1/T2 helpers ------------------------------------------------

const SECRET_PROVIDERS: [&str; 4] = [
    "local_encrypted",
    "aws_secrets_manager",
    "gcp_secret_manager",
    "vault",
];
const COMING_SOON_PROVIDERS: [&str; 2] = ["gcp_secret_manager", "vault"];
const PROVIDER_CONFIG_STATUSES: [&str; 4] = ["ready", "warning", "coming_soon", "disabled"];
const SECRET_STATUSES: [&str; 4] = ["active", "disabled", "archived", "deleted"];

fn is_coming_soon_provider(provider: &str) -> bool {
    COMING_SOON_PROVIDERS.contains(&provider)
}

fn is_locked_config_status(status: &str) -> bool {
    matches!(status, "disabled" | "coming_soon")
}

fn parse_provider(raw: &str) -> Result<String, ApiError> {
    if SECRET_PROVIDERS.contains(&raw) {
        Ok(raw.to_owned())
    } else {
        Err(ApiError::validation(format!(
            "unsupported secret provider {raw:?}"
        )))
    }
}

/// Provider descriptors (upstream `types/secrets.ts` shape).
/// ADJ-5: aws pins `configured: false` (honest-for-Rust
/// divergence from upstream's conditional env loading).
fn provider_descriptor(provider: &str) -> Value {
    let (label, requires_external_ref, supports_managed, supports_external_refs, configured) =
        match provider {
            "local_encrypted" => ("Local encrypted (default)", false, true, false, true),
            "aws_secrets_manager" => ("AWS Secrets Manager", false, true, true, false),
            "gcp_secret_manager" => ("GCP Secret Manager", true, false, true, false),
            _ => ("HashiCorp Vault", true, false, true, false),
        };
    json!({
        "id": provider,
        "label": label,
        "requiresExternalRef": requires_external_ref,
        "supportsManagedValues": supports_managed,
        "supportsExternalReferences": supports_external_refs,
        "configured": configured,
    })
}

/// Sensitive config keys are refused by canonical form
/// (lowercased, `-`/`_` stripped) matching the upstream deny
/// pattern in `validators/secret.ts`.
fn is_sensitive_config_key(key: &str) -> bool {
    let canonical: String = key
        .chars()
        .filter(|c| *c != '-' && *c != '_')
        .collect::<String>()
        .to_ascii_lowercase();
    matches!(
        canonical.as_str(),
        "accesskey"
            | "accesskeyid"
            | "secretaccesskey"
            | "secretkey"
            | "token"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
            | "privatekey"
            | "pem"
            | "jwt"
            | "sessiontoken"
            | "serviceaccount"
            | "serviceaccountjson"
            | "clientsecret"
            | "secretid"
            | "unsealkey"
            | "recoverykey"
            | "keyfile"
            | "keyfilepath"
            | "tokenfile"
            | "tokenfilepath"
    )
}

fn check_config_object(config: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    config
        .as_object()
        .ok_or_else(|| ApiError::validation("field config must be a JSON object"))
}

fn reject_unknown_config_keys(
    map: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ApiError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(ApiError::validation(format!(
                "unknown provider config field {key:?} is not supported"
            )));
        }
    }
    Ok(())
}

fn opt_config_text(
    map: &serde_json::Map<String, Value>,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, ApiError> {
    match map.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > max_chars {
                return Err(ApiError::validation(format!(
                    "field config.{field} must be 1..={max_chars} characters"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field config.{field} must be a string"
        ))),
    }
}

fn valid_aws_region(region: &str) -> bool {
    // ^[a-z]{2}(?:-gov)?-[a-z]+-\d+$
    let Some((before_number, number)) = region.rsplit_once('-') else {
        return false;
    };
    if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let head = before_number.strip_suffix("-gov").unwrap_or(before_number);
    let Some((tld, zone)) = head.split_once('-') else {
        return false;
    };
    tld.len() == 2
        && tld.bytes().all(|b| b.is_ascii_lowercase())
        && !zone.is_empty()
        && !zone.contains('-')
        && zone.bytes().all(|b| b.is_ascii_lowercase())
}

fn valid_gcp_project(project: &str) -> bool {
    // ^[a-z][a-z0-9-]{4,127}$ (total 5..=128 chars)
    project.len() >= 5
        && project.len() <= 128
        && project
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_lowercase())
        && project
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn valid_vault_origin(address: &str) -> bool {
    // Origin-only http(s) URL: scheme + host (+ optional port), no
    // credentials, path (beyond "/"), query, or fragment.
    let Some((scheme, rest)) = address.split_once("://") else {
        return false;
    };
    if scheme != "http" && scheme != "https" || rest.is_empty() {
        return false;
    }
    if rest.contains('@') || rest.contains('?') || rest.contains('#') {
        return false;
    }
    let authority = match rest.find('/') {
        Some(idx) => {
            if &rest[idx..] != "/" {
                return false;
            }
            &rest[..idx]
        }
        None => rest,
    };
    if authority.is_empty() {
        return false;
    }
    let host = authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .map_or(authority, |(host, _)| host);
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '[' | ']'))
}

/// Strict per-provider config validation (upstream payload
/// schemas): sensitive keys denied first, then per-provider
/// key allowlists and value shapes.
fn validate_provider_config(provider: &str, config: &Value) -> Result<Value, ApiError> {
    let map = check_config_object(config)?;
    for key in map.keys() {
        if is_sensitive_config_key(key) {
            return Err(ApiError::validation(format!(
                "Provider vault config cannot persist sensitive field: {key}"
            )));
        }
    }
    match provider {
        "local_encrypted" => {
            reject_unknown_config_keys(map, &["backupReminderAcknowledged"])?;
            if let Some(value) = map.get("backupReminderAcknowledged")
                && !value.is_boolean()
            {
                return Err(ApiError::validation(
                    "field config.backupReminderAcknowledged must be a boolean",
                ));
            }
        }
        "aws_secrets_manager" => {
            reject_unknown_config_keys(
                map,
                &[
                    "region",
                    "namespace",
                    "secretNamePrefix",
                    "kmsKeyId",
                    "ownerTag",
                    "environmentTag",
                ],
            )?;
            let region = opt_config_text(map, "region", 64)?.ok_or_else(|| {
                ApiError::validation("field config.region is required for aws_secrets_manager")
            })?;
            if !valid_aws_region(&region) {
                return Err(ApiError::validation(format!(
                    "Invalid AWS region {region:?}"
                )));
            }
            for field in [
                "namespace",
                "secretNamePrefix",
                "ownerTag",
                "environmentTag",
            ] {
                opt_config_text(map, field, 160)?;
            }
            opt_config_text(map, "kmsKeyId", 512)?;
        }
        "gcp_secret_manager" => {
            reject_unknown_config_keys(
                map,
                &["projectId", "location", "namespace", "secretNamePrefix"],
            )?;
            if let Some(project) = opt_config_text(map, "projectId", 128)?
                && !valid_gcp_project(&project)
            {
                return Err(ApiError::validation(format!(
                    "Invalid GCP project id {project:?}"
                )));
            }
            for field in ["location", "namespace", "secretNamePrefix"] {
                opt_config_text(map, field, 160)?;
            }
        }
        "vault" => {
            reject_unknown_config_keys(
                map,
                &["address", "namespace", "mountPath", "secretPathPrefix"],
            )?;
            if let Some(address) = opt_config_text(map, "address", 2048)?
                && !valid_vault_origin(&address)
            {
                return Err(ApiError::validation(
                    "Vault address must be an origin-only HTTP(S) URL without credentials, path, query, or fragment",
                ));
            }
            for field in ["namespace", "mountPath", "secretPathPrefix"] {
                opt_config_text(map, field, 160)?;
            }
        }
        _ => {
            return Err(ApiError::validation(format!(
                "unsupported secret provider {provider:?}"
            )));
        }
    }
    Ok(config.clone())
}

fn provider_config_json(config: &ProviderConfigRow) -> Value {
    json!({
        "id": config.id.to_string(),
        "companyId": config.company_id.to_string(),
        "provider": config.provider,
        "displayName": config.display_name,
        "status": config.status,
        "isDefault": config.is_default,
        "config": config.config,
        "healthStatus": config.health_status,
        "healthCheckedAt": config.health_checked_at.map(fmt_time),
        "healthMessage": config.health_message,
        "healthDetails": config.health_details,
        "disabledAt": config.disabled_at.map(fmt_time),
        "createdByAgentId": config.created_by_agent_id,
        "createdByUserId": config.created_by_user_id,
        "createdAt": fmt_time(config.created_at),
        "updatedAt": fmt_time(config.updated_at),
    })
}

fn definition_json(definition: &UserSecretDefinitionRow) -> Value {
    json!({
        "id": definition.id.to_string(),
        "companyId": definition.company_id.to_string(),
        "key": definition.key,
        "name": definition.name,
        "description": definition.description,
        "status": definition.status,
        "provider": definition.provider,
        "managedMode": definition.managed_mode,
        "providerConfigId": definition.provider_config_id,
        "providerMetadata": definition.provider_metadata,
        "usageGuidance": definition.usage_guidance,
        "createdByAgentId": definition.created_by_agent_id,
        "createdByUserId": definition.created_by_user_id,
        "updatedByAgentId": definition.updated_by_agent_id,
        "updatedByUserId": definition.updated_by_user_id,
        "deletedAt": definition.deleted_at.map(fmt_time),
        "createdAt": fmt_time(definition.created_at),
        "updatedAt": fmt_time(definition.updated_at),
    })
}

async fn entity_audit(
    state: &AppState,
    company_id: Uuid,
    actor: &Actor,
    action: &str,
    entity_type: &str,
    entity_id: &str,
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
            entity_type,
            entity_id,
            agent_id,
            actor.run_id(),
            &details,
        )
        .await
        .map_err(ApiError::from)
}

pub(crate) fn not_found_provider_config() -> ApiError {
    ApiError::not_found("Provider vault not found")
}

async fn fetch_provider_config(
    state: &AppState,
    company_id: Uuid,
    raw_id: &str,
) -> Result<ProviderConfigRow, ApiError> {
    let id = Uuid::parse_str(raw_id).map_err(|_| not_found_provider_config())?;
    fetch_provider_config_in_company(state, company_id, id).await
}

async fn fetch_provider_config_in_company(
    state: &AppState,
    company_id: Uuid,
    id: Uuid,
) -> Result<ProviderConfigRow, ApiError> {
    state
        .store
        .get_provider_config(id)
        .await
        .map_err(ApiError::from)?
        .filter(|config| config.company_id == company_id)
        .ok_or_else(not_found_provider_config)
}

/// Selectable check (upstream `assertSelectableProviderConfig`):
/// Missing and foreign vaults return 404. Provider mismatches
/// and locks return 422.
async fn assert_selectable_provider_config(
    state: &AppState,
    company_id: Uuid,
    provider: &str,
    config_id: &str,
) -> Result<ProviderConfigRow, ApiError> {
    let id = Uuid::parse_str(config_id)
        .map_err(|_| ApiError::validation("field providerConfigId must be a UUID"))?;
    let config = fetch_provider_config_in_company(state, company_id, id).await?;
    if config.provider != provider {
        return Err(ApiError::validation(
            "Provider vault must match the secret provider",
        ));
    }
    if config.status == "coming_soon" {
        return Err(ApiError::validation(
            "Provider vault is locked while coming soon",
        ));
    }
    if config.status == "disabled" {
        return Err(ApiError::validation("Provider vault is disabled"));
    }
    Ok(config)
}

fn stub_health(provider: &str) -> Value {
    json!({
        "provider": provider,
        "status": "warn",
        "message": format!("{provider} provider is available for external references but not configured for runtime resolution"),
        "warnings": ["Linked external references can be stored as metadata, but runtime resolution will fail until this provider is configured."],
    })
}

fn local_module_health(state: &AppState) -> (bool, String) {
    // `ok` exactly when the global local provider loads; the
    // load failure detail never reaches the wire.
    match global_provider(&state.config) {
        Ok(_) => (true, "Local encrypted provider is ready".to_owned()),
        Err(_) => (
            false,
            "Local encrypted provider could not load its master key material".to_owned(),
        ),
    }
}

fn parse_config_status(raw: &str) -> Result<String, ApiError> {
    if PROVIDER_CONFIG_STATUSES.contains(&raw) {
        Ok(raw.to_owned())
    } else {
        Err(ApiError::validation(format!(
            "unsupported provider config status {raw:?}"
        )))
    }
}

fn parse_page_size(body: &Value) -> Result<(), ApiError> {
    match body.get("pageSize") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if (1..=100).contains(&value) && number.is_i64() => Ok(()),
            _ => Err(ApiError::validation(
                "field pageSize must be an integer between 1 and 100",
            )),
        },
        Some(_) => Err(ApiError::validation(
            "field pageSize must be an integer between 1 and 100",
        )),
    }
}

fn opt_bounded_text(
    body: &Value,
    field: &str,
    max_chars: usize,
) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.chars().count() > max_chars {
                return Err(ApiError::validation(format!(
                    "field {field} must be at most {max_chars} characters"
                )));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a string"
        ))),
    }
}

// -- Phase 13 T1 handlers --------------------------------------------------

async fn list_secret_providers(actor: Actor, Path(cid): Path<String>) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let items: Vec<Value> = SECRET_PROVIDERS
        .iter()
        .map(|provider| provider_descriptor(provider))
        .collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn global_provider_health(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let (local_ok, local_message) = local_module_health(&state);
    let mut providers = vec![json!({
        "provider": "local_encrypted",
        "status": if local_ok { "ok" } else { "error" },
        "message": local_message,
    })];
    for provider in ["aws_secrets_manager", "gcp_secret_manager", "vault"] {
        providers.push(stub_health(provider));
    }
    json_response(StatusCode::OK, json!({ "providers": providers }))
}

async fn list_provider_configs(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let mut rows = state
        .store
        .list_provider_configs(cid)
        .await
        .map_err(ApiError::from)?;
    // Upstream lists newest first; the store op is oldest first.
    rows.reverse();
    let items: Vec<Value> = rows.iter().map(provider_config_json).collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn create_provider_config(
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
        &["provider", "displayName", "status", "isDefault", "config"],
    )?;
    let provider = parse_provider(required_str(&body, "provider")?)?;
    let display_name_raw = required_str(&body, "displayName")?;
    let display_name = display_name_raw.trim();
    if display_name.is_empty() || display_name.chars().count() > 120 {
        return Err(ApiError::validation(
            "field displayName must be 1..=120 characters",
        ));
    }
    let status = match opt_str(&body, "status")? {
        Some(raw) => parse_config_status(raw)?,
        None => {
            if is_coming_soon_provider(&provider) {
                "coming_soon".to_owned()
            } else {
                "ready".to_owned()
            }
        }
    };
    let is_default = match body.get("isDefault") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(ApiError::validation("field isDefault must be a boolean"));
        }
    };
    let config_input = match body.get("config") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    let config = validate_provider_config(&provider, &config_input)?;
    if is_coming_soon_provider(&provider) && !matches!(status.as_str(), "coming_soon" | "disabled")
    {
        return Err(ApiError::validation(format!(
            "{provider} provider vaults are locked while coming soon"
        )));
    }
    if is_locked_config_status(&status) && is_default {
        return Err(ApiError::validation(
            "Only ready or warning provider vaults can be default",
        ));
    }
    let created = state
        .store
        .create_provider_config(NewProviderConfig {
            company_id: cid,
            provider: provider.clone(),
            display_name: display_name.to_owned(),
            status: Some(status),
            is_default,
            config,
            created_by_agent_id: None,
            created_by_user_id: Some(board_user_id(&actor)),
        })
        .await
        .map_err(store_validation)?;
    let entity_id = created.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "secret_provider_config.created",
        "secret_provider_config",
        &entity_id,
        json!({
            "provider": created.provider,
            "displayName": created.display_name,
            "status": created.status,
            "isDefault": created.is_default,
        }),
    )
    .await?;
    json_response(StatusCode::CREATED, provider_config_json(&created))
}

pub(crate) async fn get_provider_config(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let config = fetch_provider_config(&state, cid, &id).await?;
    json_response(StatusCode::OK, provider_config_json(&config))
}

pub(crate) async fn patch_provider_config(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(&body, &["displayName", "status", "isDefault", "config"])?;
    let existing = fetch_provider_config(&state, cid, &id).await?;
    if let Some(raw) = opt_str(&body, "displayName")? {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 120 {
            return Err(ApiError::validation(
                "field displayName must be 1..=120 characters",
            ));
        }
    } else if body.get("displayName").is_some() {
        return Err(ApiError::validation("field displayName must be a string"));
    }
    let effective_status = match opt_str(&body, "status")? {
        Some(raw) => parse_config_status(raw)?,
        None => {
            if body.get("status").is_some() {
                return Err(ApiError::validation("field status must be a string"));
            }
            existing.status.clone()
        }
    };
    let is_default_patch = match body.get("isDefault") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(flag)) => Some(*flag),
        Some(_) => {
            return Err(ApiError::validation("field isDefault must be a boolean"));
        }
    };
    if let Some(config_input) = body.get("config")
        && !config_input.is_null()
    {
        validate_provider_config(&existing.provider, config_input)?;
    }
    if is_coming_soon_provider(&existing.provider)
        && !matches!(effective_status.as_str(), "coming_soon" | "disabled")
    {
        return Err(ApiError::validation(format!(
            "{} provider vaults are locked while coming soon",
            existing.provider
        )));
    }
    if is_locked_config_status(&effective_status) && is_default_patch == Some(true) {
        return Err(ApiError::validation(
            "Only ready or warning provider vaults can be default",
        ));
    }
    let mut patch = body.clone();
    if let Some(Value::String(text)) = patch.get("displayName").cloned() {
        patch["displayName"] = json!(text.trim());
    }
    let updated = state
        .store
        .update_provider_config(existing.id, &patch)
        .await
        .map_err(store_validation)?
        .ok_or_else(not_found_provider_config)?;
    let entity_id = updated.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "secret_provider_config.updated",
        "secret_provider_config",
        &entity_id,
        json!({
            "provider": updated.provider,
            "displayName": updated.display_name,
            "status": updated.status,
            "isDefault": updated.is_default,
        }),
    )
    .await?;
    json_response(StatusCode::OK, provider_config_json(&updated))
}

pub(crate) async fn delete_provider_config(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let existing = fetch_provider_config(&state, cid, &id).await?;
    let removed = state
        .store
        .delete_provider_config(existing.id)
        .await
        .map_err(store_validation)?
        .ok_or_else(not_found_provider_config)?;
    let entity_id = removed.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "secret_provider_config.removed",
        "secret_provider_config",
        &entity_id,
        json!({
            "provider": removed.provider,
            "displayName": removed.display_name,
            "remoteDeleted": false,
        }),
    )
    .await?;
    json_response(StatusCode::OK, provider_config_json(&removed))
}

pub(crate) async fn set_default_provider_config(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let existing = fetch_provider_config(&state, cid, &id).await?;
    let updated = state
        .store
        .set_default_provider_config(existing.id)
        .await
        .map_err(store_validation)?
        .ok_or_else(not_found_provider_config)?;
    let entity_id = updated.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "secret_provider_config.default_set",
        "secret_provider_config",
        &entity_id,
        json!({
            "provider": updated.provider,
            "displayName": updated.display_name,
            "isDefault": updated.is_default,
        }),
    )
    .await?;
    json_response(StatusCode::OK, provider_config_json(&updated))
}

pub(crate) async fn provider_config_health_check(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let existing = fetch_provider_config(&state, cid, &id).await?;
    let checked_at = fmt_time(time::OffsetDateTime::now_utc());
    let (health_status, message, details): (&str, String, Value) = if existing.status == "disabled"
    {
        (
            "disabled",
            "Provider vault is disabled.".to_owned(),
            json!({ "code": "disabled", "message": "Provider vault is disabled." }),
        )
    } else if existing.status == "coming_soon" || is_coming_soon_provider(&existing.provider) {
        (
            "coming_soon",
            "Provider vault runtime is locked while coming soon.".to_owned(),
            json!({
                "code": "runtime_locked",
                "message": "Provider vault runtime is locked while coming soon.",
                "guidance": ["Draft metadata may be saved, but create, rotate, and resolve stay unavailable."],
            }),
        )
    } else if existing.provider == "local_encrypted" {
        let (ok, module_message) = local_module_health(&state);
        let status = if !ok {
            "error"
        } else if existing.status == "warning" {
            "warning"
        } else {
            "ready"
        };
        let code = if ok {
            "provider_ready"
        } else {
            "provider_needs_attention"
        };
        (
            status,
            module_message.clone(),
            json!({ "code": code, "message": module_message }),
        )
    } else if existing.provider == "aws_secrets_manager" {
        let stub = stub_health(&existing.provider);
        let stub_message = stub["message"].as_str().unwrap_or_default().to_owned();
        (
            "warning",
            stub_message.clone(),
            json!({
                "code": "provider_needs_attention",
                "message": stub_message,
                "guidance": stub["warnings"],
            }),
        )
    } else {
        (
            "warning",
            format!(
                "{} provider is not configured in this deployment",
                existing.provider
            ),
            json!({
                "code": "provider_needs_attention",
                "message": format!("{} provider is not configured in this deployment", existing.provider),
            }),
        )
    };
    state
        .store
        .update_provider_config_health(
            existing.id,
            health_status,
            Some(&message),
            Some(&details),
            &checked_at,
        )
        .await
        .map_err(store_validation)?;
    let entity_id = existing.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "secret_provider_config.health_checked",
        "secret_provider_config",
        &entity_id,
        json!({
            "provider": existing.provider,
            "status": health_status,
            "code": details.get("code").cloned().unwrap_or(Value::Null),
        }),
    )
    .await?;
    json_response(
        StatusCode::OK,
        json!({
            "configId": existing.id.to_string(),
            "provider": existing.provider,
            "status": health_status,
            "message": message,
            "details": details,
            "checkedAt": checked_at,
        }),
    )
}

/// Discovery preview is registered loud-422 for every provider
/// (contract T1 pin): shape validation runs first (422 on shape
/// errors), then the deferred refusal. No candidates, no
/// network, no activity row, no created rows.
async fn discovery_preview(
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &["provider", "config", "query", "nextToken", "pageSize"],
    )?;
    let provider = parse_provider(required_str(&body, "provider")?)?;
    let config_input = match body.get("config") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    validate_provider_config(&provider, &config_input)?;
    opt_bounded_text(&body, "query", 200)?;
    if let Some(token) = opt_bounded_text(&body, "nextToken", 4096)?
        && token.is_empty()
    {
        return Err(ApiError::validation(
            "field nextToken must be 1..=4096 characters",
        ));
    }
    parse_page_size(&body)?;
    let suffix = if provider == "aws_secrets_manager" {
        "-deferred: no AWS SDK runtime"
    } else {
        ""
    };
    Err(ApiError::validation(format!(
        "{provider} provider does not support provider vault discovery{suffix}"
    )))
}

async fn remote_import_config(
    state: &AppState,
    company_id: Uuid,
    body: &Value,
) -> Result<ProviderConfigRow, ApiError> {
    let raw_id = required_str(body, "providerConfigId")?;
    let id = Uuid::parse_str(raw_id)
        .map_err(|_| ApiError::validation("field providerConfigId must be a UUID"))?;
    let config = fetch_provider_config_in_company(state, company_id, id).await?;
    if config.status == "coming_soon" {
        return Err(ApiError::validation(
            "Provider vault is locked while coming soon",
        ));
    }
    if config.status == "disabled" {
        return Err(ApiError::validation("Provider vault is disabled"));
    }
    Ok(config)
}

async fn remote_import_preview(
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
        &["providerConfigId", "query", "nextToken", "pageSize"],
    )?;
    opt_bounded_text(&body, "query", 200)?;
    if let Some(token) = opt_bounded_text(&body, "nextToken", 4096)?
        && token.is_empty()
    {
        return Err(ApiError::validation(
            "field nextToken must be 1..=4096 characters",
        ));
    }
    parse_page_size(&body)?;
    let config = remote_import_config(&state, cid, &body).await?;
    Err(ApiError::validation(format!(
        "{} remote secret import is deferred: provider runtime not available",
        config.provider
    )))
}

async fn remote_import(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    object(&body)?;
    reject_unknown_keys(&body, &["providerConfigId", "secrets"])?;
    let selections = body
        .get("secrets")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::validation("field secrets must be an array"))?;
    if selections.is_empty() || selections.len() > 100 {
        return Err(ApiError::validation(
            "field secrets must contain between 1 and 100 entries",
        ));
    }
    for selection in selections {
        object(selection)?;
        reject_unknown_keys(
            selection,
            &[
                "externalRef",
                "name",
                "key",
                "description",
                "providerVersionRef",
                "providerMetadata",
            ],
        )?;
        let external_ref = required_str(selection, "externalRef")?.trim();
        if external_ref.is_empty() || external_ref.chars().count() > 2048 {
            return Err(ApiError::validation(
                "field externalRef must be 1..=2048 characters",
            ));
        }
        opt_bounded_text(selection, "name", 160)?;
        if let Some(key) = opt_bounded_text(selection, "key", 120)?
            && !key.is_empty()
            && !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        {
            return Err(ApiError::validation(
                "field key must match ^[A-Za-z0-9_.-]+$",
            ));
        }
        opt_bounded_text(selection, "description", 500)?;
        opt_bounded_text(selection, "providerVersionRef", 512)?;
        if let Some(metadata) = selection.get("providerMetadata")
            && !metadata.is_null()
            && !metadata.is_object()
        {
            return Err(ApiError::validation(
                "field providerMetadata must be a JSON object",
            ));
        }
    }
    let config = remote_import_config(&state, cid, &body).await?;
    Err(ApiError::validation(format!(
        "{} remote secret import is deferred: provider runtime not available",
        config.provider
    )))
}

// -- Phase 13 T2 helpers ---------------------------------------------------

/// Definition-admin gate (contract T2 pin): board + (local
/// implicit | instance admin | active owner/admin membership).
/// The implicit board passes before any store lookup (it has
/// no DB user). Company-scoped board keys for another company
/// keep the house 404; every other denial is the upstream
/// 403 `Company admin access required`.
pub(crate) async fn require_definition_admin(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<(), ApiError> {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => Ok(()),
        Actor::Board {
            instance_admin: true,
            ..
        } => {
            actor.require_company(company_id)?;
            Ok(())
        }
        Actor::Board {
            company_scope: Some(scope),
            ..
        } if *scope != company_id => actor.require_company(company_id),
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => {
            let membership = state
                .store
                .find_membership(company_id, "user", &user_id.to_string())
                .await
                .map_err(ApiError::from)?;
            let allowed = membership.is_some_and(|row| {
                row.get("status").and_then(Value::as_str) == Some("active")
                    && matches!(
                        row.get("membershipRole").and_then(Value::as_str),
                        Some("owner" | "admin")
                    )
            });
            if allowed {
                Ok(())
            } else {
                Err(ApiError::forbidden("Company admin access required"))
            }
        }
        Actor::Board { .. } => Err(ApiError::forbidden("Company admin access required")),
        Actor::Agent { .. } => Err(ApiError::forbidden("Company admin access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn definition_not_found() -> ApiError {
    ApiError::not_found("User secret definition not found")
}

async fn fetch_definition(
    state: &AppState,
    company_id: Uuid,
    raw_id: &str,
) -> Result<UserSecretDefinitionRow, ApiError> {
    let id = Uuid::parse_str(raw_id).map_err(|_| definition_not_found())?;
    state
        .store
        .get_user_secret_definition(company_id, id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(definition_not_found)
}

fn validate_secret_key(raw: &str, field: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    let valid = !trimmed.is_empty()
        && trimmed.chars().count() <= 120
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'));
    if valid {
        Ok(trimmed.to_owned())
    } else {
        Err(ApiError::validation(format!(
            "field {field} must match ^[A-Za-z0-9_.-]{{1,120}}$"
        )))
    }
}

fn opt_trimmed_bounded(
    body: &Value,
    field: &str,
    max_chars: usize,
    allow_empty: bool,
) -> Result<Option<Option<String>>, ApiError> {
    // Outer `None` = field absent; inner `None` = explicit null.
    match body.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if (!allow_empty && trimmed.is_empty()) || trimmed.chars().count() > max_chars {
                return Err(ApiError::validation(format!(
                    "field {field} must be at most {max_chars} characters"
                )));
            }
            Ok(Some(Some(trimmed.to_owned())))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a string"
        ))),
    }
}

fn parse_guid_field(body: &Value, field: &str) -> Result<Option<Option<Uuid>>, ApiError> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => {
            let parsed = Uuid::parse_str(text.trim())
                .map_err(|_| ApiError::validation(format!("field {field} must be a UUID")))?;
            Ok(Some(Some(parsed)))
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a UUID string"
        ))),
    }
}

fn parse_managed_mode(raw: &str) -> Result<String, ApiError> {
    match raw {
        "paperclip_managed" | "external_reference" => Ok(raw.to_owned()),
        _ => Err(ApiError::validation(format!(
            "unsupported managedMode {raw:?}"
        ))),
    }
}

fn parse_secret_status(raw: &str) -> Result<String, ApiError> {
    if SECRET_STATUSES.contains(&raw) {
        Ok(raw.to_owned())
    } else {
        Err(ApiError::validation(format!(
            "unsupported secret status {raw:?}"
        )))
    }
}

// -- Phase 13 T2 definition handlers ---------------------------------------

async fn list_definitions(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_definition_admin(&state, &actor, cid).await?;
    let rows = state
        .store
        .list_user_secret_definitions(cid)
        .await
        .map_err(ApiError::from)?;
    let items: Vec<Value> = rows.iter().map(definition_json).collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn create_definition(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_definition_admin(&state, &actor, cid).await?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "key",
            "name",
            "description",
            "status",
            "provider",
            "providerConfigId",
            "managedMode",
            "providerMetadata",
            "usageGuidance",
        ],
    )?;
    let key = validate_secret_key(required_str(&body, "key")?, "key")?;
    let name = match opt_trimmed_bounded(&body, "name", 160, false)? {
        Some(Some(text)) => text,
        _ => {
            return Err(ApiError::validation(
                "field name must be 1..=160 characters",
            ));
        }
    };
    let description = opt_trimmed_bounded(&body, "description", 500, true)?.unwrap_or_default();
    let status = match body.get("status") {
        None | Some(Value::Null) => None,
        Some(Value::String(raw)) => {
            if !matches!(raw.as_str(), "active" | "disabled" | "archived") {
                return Err(ApiError::validation(format!(
                    "unsupported creatable secret status {raw:?}"
                )));
            }
            Some(raw.clone())
        }
        Some(_) => {
            return Err(ApiError::validation("field status must be a string"));
        }
    };
    let provider = match opt_str(&body, "provider")? {
        Some(raw) => parse_provider(raw)?,
        None => "local_encrypted".to_owned(),
    };
    let managed_mode = match opt_str(&body, "managedMode")? {
        Some(raw) => Some(parse_managed_mode(raw)?),
        None => None,
    };
    let provider_config_id = match parse_guid_field(&body, "providerConfigId")? {
        Some(Some(id)) => {
            assert_selectable_provider_config(&state, cid, &provider, &id.to_string()).await?;
            Some(id.to_string())
        }
        _ => None,
    };
    let provider_metadata = match body.get("providerMetadata") {
        None | Some(Value::Null) => None,
        Some(value @ Value::Object(_)) => Some(value.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "field providerMetadata must be a JSON object",
            ));
        }
    };
    let usage_guidance =
        opt_trimmed_bounded(&body, "usageGuidance", 1000, true)?.unwrap_or_default();
    let created = state
        .store
        .create_user_secret_definition(NewUserSecretDefinition {
            company_id: cid,
            key,
            name,
            description,
            status,
            provider: Some(provider),
            managed_mode,
            provider_config_id,
            provider_metadata,
            usage_guidance,
            created_by_agent_id: None,
            created_by_user_id: Some(board_user_id(&actor)),
        })
        .await
        .map_err(store_validation)?;
    let entity_id = created.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "user_secret_definition.created",
        "user_secret_definition",
        &entity_id,
        json!({ "key": created.key, "provider": created.provider }),
    )
    .await?;
    json_response(StatusCode::CREATED, definition_json(&created))
}

async fn patch_definition(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, definition_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_definition_admin(&state, &actor, cid).await?;
    object(&body)?;
    // `key`/`provider`/`managedMode` are absent from the
    // upstream update schema: present fields refuse loud.
    reject_unknown_keys(
        &body,
        &[
            "name",
            "description",
            "status",
            "providerConfigId",
            "providerMetadata",
            "usageGuidance",
        ],
    )?;
    let existing = fetch_definition(&state, cid, &definition_id).await?;
    let mut patch = json!({});
    if let Some(Some(text)) = opt_trimmed_bounded(&body, "name", 160, false)? {
        patch["name"] = Value::String(text);
    } else if body.get("name").is_some() {
        return Err(ApiError::validation(
            "field name must be 1..=160 characters",
        ));
    }
    if let Some(inner) = opt_trimmed_bounded(&body, "description", 500, true)? {
        patch["description"] = inner.map_or(Value::Null, Value::String);
    }
    let status_patch = match body.get("status") {
        None => None,
        Some(Value::String(raw)) => Some(parse_secret_status(raw)?),
        Some(_) => {
            return Err(ApiError::validation("field status must be a string"));
        }
    };
    let switched_off = !matches!(status_patch.as_deref(), None | Some("active" | "deleted"));
    if switched_off && existing.status == "active" {
        let used = state.store.definition_sign_in(cid, existing.id).await?;
        refuse_sign_in(used, "disabling")?;
    }
    if let Some(status) = &status_patch {
        patch["status"] = Value::String(status.clone());
    }
    if let Some(config_ref) = parse_guid_field(&body, "providerConfigId")? {
        match config_ref {
            Some(id) => {
                assert_selectable_provider_config(&state, cid, &existing.provider, &id.to_string())
                    .await?;
                patch["providerConfigId"] = json!(id.to_string());
            }
            None => {
                patch["providerConfigId"] = Value::Null;
            }
        }
    }
    match body.get("providerMetadata") {
        None => {}
        Some(Value::Null) => {
            patch["providerMetadata"] = Value::Null;
        }
        Some(value @ Value::Object(_)) => {
            patch["providerMetadata"] = value.clone();
        }
        Some(_) => {
            return Err(ApiError::validation(
                "field providerMetadata must be a JSON object",
            ));
        }
    }
    if let Some(inner) = opt_trimmed_bounded(&body, "usageGuidance", 1000, true)? {
        patch["usageGuidance"] = inner.map_or(Value::Null, Value::String);
    }
    patch["updatedByUserId"] = json!(board_user_id(&actor));
    patch["updatedByAgentId"] = Value::Null;
    let (updated, action) = if status_patch.as_deref() == Some("deleted") {
        let deleted = state
            .store
            .soft_delete_user_secret_definition(
                cid,
                existing.id,
                Some(&board_user_id(&actor)),
                None,
            )
            .await
            .map_err(removal_error)?
            .ok_or_else(definition_not_found)?;
        (deleted, "user_secret_definition.deleted")
    } else {
        let updated = state
            .store
            .update_user_secret_definition(cid, existing.id, &patch)
            .await
            .map_err(store_validation)?
            .ok_or_else(definition_not_found)?;
        (updated, "user_secret_definition.updated")
    };
    let entity_id = updated.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        action,
        "user_secret_definition",
        &entity_id,
        json!({ "key": updated.key, "status": updated.status }),
    )
    .await?;
    json_response(StatusCode::OK, definition_json(&updated))
}

async fn delete_definition(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, definition_id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_definition_admin(&state, &actor, cid).await?;
    let id = Uuid::parse_str(&definition_id).map_err(|_| definition_not_found())?;
    let removed = state
        .store
        .soft_delete_user_secret_definition(cid, id, Some(&board_user_id(&actor)), None)
        .await
        .map_err(removal_error)?
        .ok_or_else(definition_not_found)?;
    let entity_id = removed.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "user_secret_definition.deleted",
        "user_secret_definition",
        &entity_id,
        json!({ "key": removed.key }),
    )
    .await?;
    json_response(StatusCode::OK, json!({ "ok": true }))
}

async fn definition_coverage(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, definition_id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_definition_admin(&state, &actor, cid).await?;
    let id = Uuid::parse_str(&definition_id).map_err(|_| definition_not_found())?;
    let coverage = state
        .store
        .get_user_secret_coverage(cid, id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(definition_not_found)?;
    json_response(StatusCode::OK, coverage)
}

// -- Phase 13 T2 me/user-secret handlers -----------------------------------

/// Owner identity for me routes: the board user id, with the
/// SECRETS-A `local-board` fallback only for the implicit
/// local board. Identity-less non-local board keys answer
/// the upstream 401 instead of cloning a fallback principal.
fn me_owner(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board {
            source: BoardSource::LocalImplicit,
            ..
        } => Ok("local-board".to_owned()),
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Ok(user_id.to_string()),
        Actor::Board { .. } => Err(ApiError::unauthorized(
            "User identity required for user-specific secrets",
        )),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn user_secret_not_found() -> ApiError {
    ApiError::not_found("User secret value not found")
}

async fn fetch_own_user_secret(
    state: &AppState,
    company_id: Uuid,
    owner: &str,
    raw_id: &str,
) -> Result<SecretRow, ApiError> {
    let id = Uuid::parse_str(raw_id).map_err(|_| user_secret_not_found())?;
    let secret = state
        .store
        .get_secret(id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(user_secret_not_found)?;
    if secret.company_id != company_id
        || secret.scope != "user"
        || secret.deleted_at.is_some()
        || secret.owner_user_id.as_deref() != Some(owner)
    {
        return Err(user_secret_not_found());
    }
    Ok(secret)
}

fn nonblank_opt(body: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            if text.trim().is_empty() {
                Ok(None)
            } else {
                Ok(Some(text.clone()))
            }
        }
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a string"
        ))),
    }
}

/// Binding pin gate: values may be created/rotated only for a
/// `local_encrypted` + `paperclip_managed` definition. Every
/// other provider/mode answers loud 422 deferred.
fn require_local_managed_definition(definition: &UserSecretDefinitionRow) -> Result<(), ApiError> {
    if definition.provider == "local_encrypted" && definition.managed_mode == "paperclip_managed" {
        Ok(())
    } else {
        Err(ApiError::validation(format!(
            "user secret values for provider {:?} in mode {:?} are deferred: only local_encrypted paperclip-managed values are available",
            definition.provider, definition.managed_mode
        )))
    }
}

async fn list_my_secrets(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let owner = me_owner(&actor)?;
    let definitions = state
        .store
        .list_user_secret_definitions(cid)
        .await
        .map_err(ApiError::from)?;
    let values = state
        .store
        .list_user_secret_values(cid, &owner)
        .await
        .map_err(ApiError::from)?;
    let mut by_definition: HashMap<String, &SecretRow> = HashMap::new();
    for value in &values {
        if let Some(definition_id) = &value.user_secret_definition_id {
            by_definition.insert(definition_id.clone(), value);
        }
    }
    let items: Vec<Value> = definitions
        .iter()
        .map(|definition| {
            let secret = by_definition
                .get(&definition.id.to_string())
                .map_or(Value::Null, |value| metadata(value));
            json!({ "definition": definition_json(definition), "secret": secret })
        })
        .collect();
    json_response(StatusCode::OK, Value::Array(items))
}

async fn create_my_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let owner = me_owner(&actor)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "definitionKey",
            "definitionId",
            "value",
            "externalRef",
            "providerVersionRef",
            "providerConfigId",
        ],
    )?;
    let definition_id = match parse_guid_field(&body, "definitionId")? {
        Some(Some(id)) => Some(id),
        _ => None,
    };
    let definition_key = match body.get("definitionKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(validate_secret_key(text, "definitionKey")?),
        Some(_) => {
            return Err(ApiError::validation("field definitionKey must be a string"));
        }
    };
    if definition_id.is_none() && definition_key.is_none() {
        return Err(ApiError::validation(
            "User secret value requires definitionId or definitionKey",
        ));
    }
    let value = nonblank_opt(&body, "value")?;
    let external_ref = nonblank_opt(&body, "externalRef")?;
    // Raw present-but-blank strings still go through the
    // non-blank checks below; a blank value is absent there.
    if let Some(raw) = body.get("value")
        && !raw.is_null()
        && !raw.is_string()
    {
        return Err(ApiError::validation("field value must be a string"));
    }
    if value.is_none() && external_ref.is_none() {
        // `providerVersionRef` alone does not satisfy create.
        let has_version_ref = nonblank_opt(&body, "providerVersionRef")?.is_some();
        if !has_version_ref {
            return Err(ApiError::validation(
                "User secret value requires value or externalRef",
            ));
        }
    }
    let definition = match (definition_id, &definition_key) {
        (Some(id), _) => state
            .store
            .get_user_secret_definition(cid, id)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(definition_not_found)?,
        (None, Some(key)) => state
            .store
            .get_user_secret_definition_by_key(cid, key)
            .await
            .map_err(ApiError::from)?
            .ok_or_else(definition_not_found)?,
        (None, None) => return Err(definition_not_found()),
    };
    if definition.status != "active" {
        return Err(ApiError::validation("User secret definition is not active"));
    }
    let existing = state
        .store
        .get_user_secret_value(cid, &owner, definition.id)
        .await
        .map_err(ApiError::from)?;
    if existing.is_some() {
        return Err(ApiError::conflict("User secret value already exists"));
    }
    if definition.managed_mode == "external_reference" && external_ref.is_none() {
        return Err(ApiError::validation(
            "External reference user secrets require externalRef",
        ));
    }
    if definition.managed_mode == "paperclip_managed" && external_ref.is_some() {
        return Err(ApiError::validation(
            "Managed user secrets cannot override externalRef",
        ));
    }
    if definition.managed_mode == "paperclip_managed" && value.is_none() {
        return Err(ApiError::validation("Managed user secrets require value"));
    }
    require_local_managed_definition(&definition)?;
    let effective_config_id = match parse_guid_field(&body, "providerConfigId")? {
        Some(inner) => inner.map(|id| id.to_string()),
        None => definition.provider_config_id.clone(),
    };
    if let Some(config_id) = &effective_config_id {
        let config =
            assert_selectable_provider_config(&state, cid, &definition.provider, config_id).await?;
        if !matches!(config.status.as_str(), "ready" | "warning") {
            return Err(ApiError::validation(
                "Provider vault must be ready or warning for user secret values",
            ));
        }
    }
    let plaintext =
        value.ok_or_else(|| ApiError::validation("Managed user secrets require value"))?;
    validate_value(&plaintext)?;
    let ciphertext = provider(&state)?
        .encrypt(&cid.to_string(), &plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let secret = state
        .store
        .create_secret_wide(NewSecret {
            company_id: cid,
            name: format!("{} ({owner})", definition.name),
            key: Some(format!("user.{}.{}", definition.key, Uuid::new_v4())),
            scope: "user".to_owned(),
            ciphertext: ciphertext.clone(),
            created_by_user_id: Some(owner.clone()),
            provider: Some("local_encrypted".to_owned()),
            description: definition.description.clone(),
            external_ref: None,
            provider_config_id: effective_config_id,
            owner_user_id: Some(owner.clone()),
            user_secret_definition_id: Some(definition.id.to_string()),
            owner_agent_id: None,
            owner_project_id: None,
            owner_plugin_id: None,
            value_sha256: sha256_hex(&plaintext),
            fingerprint_sha256: sha256_hex(&ciphertext),
        })
        .await
        .map_err(store_validation)?;
    let entity_id = secret.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "user_secret_value.created",
        "secret",
        &entity_id,
        json!({
            "userSecretDefinitionId": definition.id.to_string(),
            "ownerUserId": owner,
            "provider": secret.provider,
        }),
    )
    .await?;
    json_response(StatusCode::CREATED, metadata(&secret))
}

struct RotateInput {
    value: Option<String>,
    external_ref: Option<String>,
    provider_config_id: Option<Uuid>,
    has_provider_config: bool,
}

fn parse_rotate_input(body: &Value) -> Result<RotateInput, ApiError> {
    // Upstream `rotateUserSecretValueSchema` (impl-time copy):
    // each field optional/null, strings min 1, plus the
    // `requireSecretRotationInput` refine — at least one of
    // value/externalRef (non-blank) or a present
    // providerVersionRef/providerConfigId.
    for field in ["value", "externalRef", "providerVersionRef"] {
        if let Some(raw) = body.get(field)
            && !raw.is_null()
            && !raw.is_string()
        {
            return Err(ApiError::validation(format!(
                "field {field} must be a string"
            )));
        }
        if let Some(Value::String(text)) = body.get(field)
            && text.is_empty()
        {
            return Err(ApiError::validation(format!(
                "field {field} must not be empty"
            )));
        }
    }
    let provider_config_id = match parse_guid_field(body, "providerConfigId")? {
        Some(inner) => {
            let present = inner.is_some();
            (inner, present)
        }
        None => (None, false),
    };
    let value = nonblank_opt(body, "value")?;
    let external_ref = nonblank_opt(body, "externalRef")?;
    // Validated for shape above; the version ref itself only
    // feeds the refine (version-only rotation is deferred loud
    // in `rotate_my_secret_value`).
    let _ = nonblank_opt(body, "providerVersionRef")?;
    // Presence for the refine counts a non-null version ref
    // even when blank-trimmed text would collapse to None
    // above; empty strings already refused by min-1 checks.
    let has_version_ref = matches!(
        body.get("providerVersionRef"),
        Some(Value::String(text)) if !text.is_empty()
    );
    if value.is_none()
        && external_ref.is_none()
        && !has_version_ref
        && provider_config_id.0.is_none()
    {
        return Err(ApiError::validation(
            "Secret rotation requires value, externalRef, providerVersionRef, or providerConfigId",
        ));
    }
    Ok(RotateInput {
        value,
        external_ref,
        provider_config_id: provider_config_id.0,
        has_provider_config: provider_config_id.1,
    })
}

async fn rotate_my_secret_value(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    owner: &str,
    secret: &SecretRow,
    input: &RotateInput,
) -> Result<SecretRow, ApiError> {
    let definition_id = secret
        .user_secret_definition_id
        .as_deref()
        .and_then(|raw| Uuid::parse_str(raw).ok())
        .ok_or_else(user_secret_not_found)?;
    let definition = state
        .store
        .get_user_secret_definition(company_id, definition_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(definition_not_found)?;
    if definition.managed_mode == "paperclip_managed" && input.external_ref.is_some() {
        return Err(ApiError::validation(
            "Managed user secrets cannot override externalRef",
        ));
    }
    require_local_managed_definition(&definition)?;
    if input.has_provider_config
        && let Some(config_id) = input.provider_config_id
    {
        assert_selectable_provider_config(
            state,
            company_id,
            &definition.provider,
            &config_id.to_string(),
        )
        .await?;
    }
    let plaintext = input.value.clone().ok_or_else(|| {
        ApiError::validation(
            "Managed user secret rotation requires value: provider version/config-only rotation is deferred",
        )
    })?;
    validate_value(&plaintext)?;
    let ciphertext = provider(state)?
        .encrypt(&company_id.to_string(), &plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let rotated = state
        .store
        .rotate_secret(
            secret.id,
            &ciphertext,
            &sha256_hex(&plaintext),
            &sha256_hex(&ciphertext),
            Some(owner),
            None,
        )
        .await
        .map_err(store_validation)?;
    let rotated = if let Some(config_id) = input.provider_config_id {
        state
            .store
            .update_secret_metadata(
                rotated.id,
                &json!({ "providerConfigId": config_id.to_string() }),
            )
            .await
            .map_err(store_validation)?
    } else {
        rotated
    };
    let entity_id = rotated.id.to_string();
    entity_audit(
        state,
        company_id,
        actor,
        "user_secret_value.rotated",
        "secret",
        &entity_id,
        json!({
            "userSecretDefinitionId": definition.id.to_string(),
            "ownerUserId": owner,
            "version": rotated.version,
        }),
    )
    .await?;
    Ok(rotated)
}

async fn rotate_my_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, secret_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let owner = me_owner(&actor)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "value",
            "externalRef",
            "providerVersionRef",
            "providerConfigId",
        ],
    )?;
    let input = parse_rotate_input(&body)?;
    let secret = fetch_own_user_secret(&state, cid, &owner, &secret_id).await?;
    let rotated = rotate_my_secret_value(&state, &actor, cid, &owner, &secret, &input).await?;
    json_response(StatusCode::OK, metadata(&rotated))
}

async fn patch_my_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, secret_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let owner = me_owner(&actor)?;
    object(&body)?;
    reject_unknown_keys(
        &body,
        &[
            "status",
            "value",
            "externalRef",
            "providerVersionRef",
            "providerConfigId",
        ],
    )?;
    let status_patch = match body.get("status") {
        None => None,
        Some(Value::String(raw)) => Some(parse_secret_status(raw)?),
        Some(_) => {
            return Err(ApiError::validation("field status must be a string"));
        }
    };
    let secret = fetch_own_user_secret(&state, cid, &owner, &secret_id).await?;
    // Value-ish fields (non-null) take the rotate path, exactly
    // as upstream `updateCurrentUserSecretValue`.
    let has_valueish = [
        "value",
        "externalRef",
        "providerVersionRef",
        "providerConfigId",
    ]
    .iter()
    .any(|field| matches!(body.get(*field), Some(value) if !value.is_null()));
    if has_valueish {
        let input = parse_rotate_input(&body)?;
        let rotated = rotate_my_secret_value(&state, &actor, cid, &owner, &secret, &input).await?;
        return json_response(StatusCode::OK, metadata(&rotated));
    }
    let switched_off = !matches!(status_patch.as_deref(), None | Some("active" | "deleted"));
    if switched_off && secret.status == "active" {
        let used = state.store.secret_sign_in(cid, secret.id).await?;
        refuse_sign_in(used, "disabling")?;
    }
    if status_patch.as_deref() == Some("deleted") {
        state
            .store
            .remove_personal_secret(cid, secret.id)
            .await
            .map_err(removal_error)?;
        let entity_id = secret.id.to_string();
        entity_audit(
            &state,
            cid,
            &actor,
            "user_secret_value.deleted",
            "secret",
            &entity_id,
            json!({
                "userSecretDefinitionId": secret.user_secret_definition_id,
                "ownerUserId": owner,
            }),
        )
        .await?;
        return json_response(StatusCode::OK, metadata(&secret));
    }
    if let Some(status) = status_patch {
        let updated = state
            .store
            .update_secret_metadata(secret.id, &json!({ "status": status }))
            .await
            .map_err(store_validation)?;
        let entity_id = updated.id.to_string();
        entity_audit(
            &state,
            cid,
            &actor,
            "user_secret_value.updated",
            "secret",
            &entity_id,
            json!({
                "userSecretDefinitionId": updated.user_secret_definition_id,
                "ownerUserId": updated.owner_user_id,
                "status": updated.status,
            }),
        )
        .await?;
        return json_response(StatusCode::OK, metadata(&updated));
    }
    json_response(StatusCode::OK, metadata(&secret))
}

async fn delete_my_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, secret_id)): Path<(String, String)>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let owner = me_owner(&actor)?;
    let secret = fetch_own_user_secret(&state, cid, &owner, &secret_id).await?;
    state
        .store
        .remove_personal_secret(cid, secret.id)
        .await
        .map_err(removal_error)?;
    let entity_id = secret.id.to_string();
    entity_audit(
        &state,
        cid,
        &actor,
        "user_secret_value.deleted",
        "secret",
        &entity_id,
        json!({
            "userSecretDefinitionId": secret.user_secret_definition_id,
            "ownerUserId": owner,
        }),
    )
    .await?;
    json_response(StatusCode::OK, json!({ "ok": true }))
}

// -- Phase 17 Y2: secret proposals (reduced core) -------------------------
//
// Reduced-core divergences (contract sections 5.2 pin 2/5 and 6,
// all loud): no `secrets:propose` decide gate (D1); binding
// resolve requires definition-admin (GAP-FIX tightening of the
// pinned D2 board-only reduction — upstream
// `agent_config:update` + change-grant decide still deferred,
// no decide substrate); expiry is a lazy sweep on
// handler entry instead of delivery work (Y17-3 — untouched
// rows sit `pending` past expiry in the DB); secret approval
// is one store transaction (GAP-FIX closing the pinned Y17-4
// two-step orphan-secret race); quota is
// count-then-insert with no advisory lock (Y17-7); the issue
// interaction card, resolution notifications, and
// non-`local_encrypted` provider vaults on approve are
// deferred loud 422 (user-scope bindings are declaration-
// mediated since Phase 21: proposer-keyed declaration
// fallback at create, store definition-active gate at
// approve); and
// `proposedBy`/`target` project the id, the name and the look
// (Y17-6).

const PROPOSAL_MAX_PENDING: i64 = 20;
const PROPOSAL_MAX_PER_MINUTE: i64 = 20;
const PROPOSAL_MAX_VALUE_BYTES: usize = 64 * 1024;
const PROPOSAL_EXPIRY_DAYS: i64 = 14;
const PROPOSAL_PAGE_DEFAULT: i64 = 100;
const PROPOSAL_PAGE_MAX: i64 = 200;
const PROPOSAL_SWEEP_LIMIT: i64 = 100;

fn proposal_now() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// Upstream `SECRET_NAME_RE` (`^[^/\s]+(?:/[^/\s]+)*$`), checked
/// by hand: non-empty slash-separated segments, no whitespace.
fn valid_proposal_secret_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.contains("//")
        && name.chars().all(|c| !c.is_whitespace())
}

/// Upstream `CONFIG_PATH_RE`
/// (`^(?:env\.[A-Za-z_][A-Za-z0-9_]*|access\.[A-Za-z_][A-Za-z0-9_]*)$`),
/// checked by hand.
fn valid_proposal_config_path(path: &str) -> bool {
    let Some((namespace, key)) = path.split_once('.') else {
        return false;
    };
    if namespace != "env" && namespace != "access" {
        return false;
    }
    let mut chars = key.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Upstream `normalizeSecretKey` (`services/secrets.ts`): trim,
/// lowercase, collapse each run of characters outside
/// `[a-z0-9_.-]` to one `-`, trim `-` at both ends, slice to
/// 120 characters.
fn normalize_proposal_secret_key(input: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for ch in input.trim().to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-') {
            out.push(ch);
            in_run = false;
        } else if !in_run {
            out.push('-');
            in_run = true;
        }
    }
    out.trim_matches('-').chars().take(120).collect()
}

/// Upstream `proposalListPage`: digits-only limit/offset,
/// limit defaults to 100 and clamps to 200, limit below 1 is a
/// 422, offset defaults to 0.
fn proposal_page(query: &HashMap<String, String>) -> Result<(i64, i64), ApiError> {
    let digits_only = |raw: &str| !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit());
    let limit = match query.get("limit") {
        None => PROPOSAL_PAGE_DEFAULT,
        Some(raw) => {
            if !digits_only(raw) {
                return Err(ApiError::validation("limit must be a positive integer"));
            }
            let parsed: i64 = raw.parse().unwrap_or(i64::MAX);
            if parsed < 1 {
                return Err(ApiError::validation("limit must be a positive integer"));
            }
            parsed.min(PROPOSAL_PAGE_MAX)
        }
    };
    let offset = match query.get("offset") {
        None => 0,
        Some(raw) => {
            if !digits_only(raw) {
                return Err(ApiError::validation(
                    "offset must be a non-negative integer",
                ));
            }
            raw.parse().unwrap_or(i64::MAX)
        }
    };
    Ok((limit, offset))
}

/// One page response with the upstream pagination headers:
/// `X-Page-Limit`/`X-Page-Offset` always, `X-Next-Offset` only
/// when another page exists.
fn proposal_page_response(
    status: StatusCode,
    value: Value,
    limit: i64,
    offset: i64,
    has_more: bool,
) -> HandlerResult {
    let mut response = (status, Json(value)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        "X-Page-Limit",
        HeaderValue::from_str(&limit.to_string()).expect("numeric header value"),
    );
    headers.insert(
        "X-Page-Offset",
        HeaderValue::from_str(&offset.to_string()).expect("numeric header value"),
    );
    if has_more {
        headers.insert(
            "X-Next-Offset",
            HeaderValue::from_str(&offset.saturating_add(limit).to_string())
                .expect("numeric header value"),
        );
    }
    Ok(response)
}

async fn log_proposal_activity(
    state: &AppState,
    row: &SecretProposalRow,
    actor_type: &str,
    actor_id: &str,
    action: &str,
    details: Value,
) -> Result<(), ApiError> {
    state
        .store
        .log_activity(
            row.company_id,
            actor_type,
            actor_id,
            action,
            "company_secret_proposal",
            &row.id.to_string(),
            Some(row.proposed_by_agent_id),
            Some(row.origin_run_id),
            &details,
        )
        .await
        .map_err(ApiError::from)
}

/// Lazy expiry sweep (Y17-3): expire this company's due
/// pendings before list/approve/reject/withdraw run (upstream
/// `sweepExpiredForCompany`; the dependent cascade-reject
/// lives inside the store transition). A row raced to a
/// terminal state between selection and transition is skipped
/// (upstream 409-skip), never an error.
async fn sweep_expired_proposals(state: &AppState, company_id: Uuid) -> Result<(), ApiError> {
    let due = state
        .store
        .sweep_expired_secret_proposals(
            Some(company_id),
            &fmt_time(proposal_now()),
            PROPOSAL_SWEEP_LIMIT,
        )
        .await
        .map_err(ApiError::from)?;
    for (proposal_id, cid) in due {
        let row = state
            .store
            .get_secret_proposal(cid, proposal_id)
            .await
            .map_err(ApiError::from)?;
        match state
            .store
            .transition_secret_proposal(
                cid,
                proposal_id,
                "expired",
                None,
                Some("Pending proposal expired"),
            )
            .await
        {
            Ok(_) => {
                if let Some(row) = row {
                    log_proposal_activity(
                        state,
                        &row,
                        "system",
                        "system",
                        "secret.proposal.expired",
                        json!({
                            "ciphertextScrubbed": true,
                            "issueId": row.origin_issue_id,
                            "reason": "Pending proposal expired",
                        }),
                    )
                    .await?;
                }
            }
            Err(StoreError::Conflict(_)) => continue,
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    Ok(())
}

/// Of an agent only what all of the company may see.
fn shown_agent(agent: &paperclip_domain::Agent) -> Value {
    json!({
        "id": agent.id.to_string(),
        "name": agent.name,
        "appearance": agent.appearance,
        "avatarUrl": agent.avatar_url,
    })
}

/// Enriched proposal view (upstream `enrich`): the store
/// projection (ciphertext and snapshots already excluded)
/// plus `secretName`, `secretProposalName`, `proposedBy`,
/// `target`, and `originIssue` (`{id, key, title}`).
/// `proposedBy`/`target` say a name and how it looks (Y17-6). A
/// missing proposer is the upstream enrich 404; a missing
/// target/issue reads as null.
/// The task it came from is named only to its readers (D75).
async fn enrich_proposal(
    state: &AppState,
    actor: &Actor,
    row: &SecretProposalRow,
) -> Result<Value, ApiError> {
    let proposer = state
        .store
        .get_agent(row.proposed_by_agent_id)
        .await
        .map_err(|err| match err {
            StoreError::NotFound(_) => ApiError::not_found("Proposal agent not found"),
            other => ApiError::from(other),
        })?;
    let secret_name = match row.secret_id {
        Some(secret_id) => state
            .store
            .get_secret(secret_id)
            .await
            .map_err(ApiError::from)?
            .map(|secret| secret.name),
        None => None,
    };
    let secret_proposal_name = match row.secret_proposal_id {
        Some(dep_id) => state
            .store
            .get_secret_proposal(row.company_id, dep_id)
            .await
            .map_err(ApiError::from)?
            .and_then(|dep| dep.proposed_name),
        None => None,
    };
    let target = match row.target_id {
        Some(target_id) => match state.store.get_agent(target_id).await {
            Ok(agent) => Some(shown_agent(&agent)),
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(ApiError::from(err)),
        },
        None => None,
    };
    let names_task = row.origin_issue_id.is_some();
    let origin_issue = match row.origin_issue_id {
        Some(issue_id) => match state.store.get_issue(issue_id).await {
            Ok(issue)
                if !crate::services::authorization::issue_readable(&state.store, actor, &issue)
                    .await? =>
            {
                None
            }
            Ok(issue) => Some(json!({
                "id": issue.id.to_string(),
                "key": issue.identifier,
                "title": issue.title,
            })),
            Err(StoreError::NotFound(_)) => None,
            Err(err) => return Err(ApiError::from(err)),
        },
        None => None,
    };
    let mut view = secret_proposal_from(row).map_err(ApiError::from)?;
    let Some(obj) = view.as_object_mut() else {
        return Ok(view);
    };
    obj.insert("secretName".to_owned(), json!(secret_name));
    obj.insert("secretProposalName".to_owned(), json!(secret_proposal_name));
    obj.insert("proposedBy".to_owned(), shown_agent(&proposer));
    obj.insert("target".to_owned(), target.unwrap_or(Value::Null));
    if origin_issue.is_none() {
        obj.insert("originIssueId".to_owned(), Value::Null);
        if names_task {
            for key in ["originRunId", "interactionId"] {
                obj.insert(key.to_owned(), Value::Null);
            }
        }
    }
    obj.insert(
        "originIssue".to_owned(),
        origin_issue.unwrap_or(Value::Null),
    );
    Ok(view)
}

/// Agent view (upstream `agentProposalView`): the enriched
/// view minus the value fingerprint and length.
fn agent_proposal_view(mut view: Value) -> Value {
    if let Some(obj) = view.as_object_mut() {
        obj.remove("valueFingerprintSha256");
        obj.remove("valueLength");
    }
    view
}

/// Definition-admin probe for the board view (never errors on
/// a plain non-admin board actor; company-scope errors still
/// surface).
async fn is_definition_admin(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
) -> Result<bool, ApiError> {
    match require_definition_admin(state, actor, company_id).await {
        Ok(()) => Ok(true),
        Err(ApiError::Forbidden(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

/// Board view (upstream `boardProposalView`, reduced per D2):
/// non-pending rows and non-definition-admin rows (either
/// kind) cannot be approved. Binding-kind upstream asks
/// `agent_config:update` + change grant; with no decide
/// substrate the fail-closed proxy is definition-admin, so a
/// pending binding row projects `viewerCanApprove=false` for
/// a plain board member (GAP-FIX).
async fn board_proposal_view(
    state: &AppState,
    actor: &Actor,
    row: &SecretProposalRow,
) -> Result<Value, ApiError> {
    let mut view = enrich_proposal(state, actor, row).await?;
    let (viewer_can_approve, block_reason) = if row.status != "pending" {
        (false, Some("Proposal is no longer pending".to_owned()))
    } else if !is_definition_admin(state, actor, row.company_id).await? {
        (false, Some("Company admin access required".to_owned()))
    } else {
        (true, None)
    };
    if let Some(obj) = view.as_object_mut() {
        obj.insert("viewerCanApprove".to_owned(), json!(viewer_can_approve));
        obj.insert("approveBlockReason".to_owned(), json!(block_reason));
    }
    Ok(view)
}

async fn fetch_proposal(
    state: &AppState,
    company_id: Uuid,
    proposal_id: Uuid,
) -> Result<SecretProposalRow, ApiError> {
    state
        .store
        .get_secret_proposal(company_id, proposal_id)
        .await
        .map_err(ApiError::from)?
        .ok_or_else(|| ApiError::not_found("Secret proposal not found"))
}

/// Board resolver gate shared by approve/reject (upstream
/// `assertCanResolveProposal`, reduced per D2): both kinds
/// require definition-admin. Upstream binding-kind instead
/// requires `agent_config:update` with a change grant on the
/// target agent; no decide substrate exists in Rust, so the
/// fail-closed proxy is definition-admin (GAP-FIX: a plain
/// board member must not mint agent secret access). A
/// binding row without a target is the upstream 422 and is
/// checked before the admin gate, mirroring upstream order.
async fn require_proposal_resolver(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &SecretProposalRow,
) -> Result<(), ApiError> {
    if row.kind != "secret" && row.target_id.is_none() {
        return Err(ApiError::validation("Binding proposal target is missing"));
    }
    require_definition_admin(state, actor, company_id).await
}

/// Creation quota (both kinds, before insert; Y17-7 — server
/// counts then inserts, no advisory lock). A denial logs
/// `secret.proposal.denied` before the 422 answers (upstream
/// `createWithinQuota`).
async fn check_proposal_quota(
    state: &AppState,
    company_id: Uuid,
    agent_id: Uuid,
    run_id: Uuid,
    issue_id: Option<Uuid>,
) -> Result<(), ApiError> {
    let pending = state
        .store
        .count_pending_secret_proposals(company_id, agent_id)
        .await
        .map_err(ApiError::from)?;
    let recent = state
        .store
        .count_recent_secret_proposals(
            company_id,
            agent_id,
            &fmt_time(proposal_now() - time::Duration::minutes(1)),
        )
        .await
        .map_err(ApiError::from)?;
    let denial = if pending >= PROPOSAL_MAX_PENDING {
        Some((
            "pending_cap",
            format!("Agents may have at most {PROPOSAL_MAX_PENDING} pending secret proposals"),
        ))
    } else if recent >= PROPOSAL_MAX_PER_MINUTE {
        Some((
            "rate_limit",
            format!(
                "Agents may create at most {PROPOSAL_MAX_PER_MINUTE} secret proposals per minute"
            ),
        ))
    } else {
        None
    };
    if let Some((code, message)) = denial {
        state
            .store
            .log_activity(
                company_id,
                "agent",
                &agent_id.to_string(),
                "secret.proposal.denied",
                "agent",
                &agent_id.to_string(),
                Some(agent_id),
                Some(run_id),
                &json!({
                    "code": code,
                    "issueId": issue_id,
                    "pending": pending,
                    "recent": recent,
                }),
            )
            .await
            .map_err(ApiError::from)?;
        return Err(ApiError::validation(message));
    }
    Ok(())
}

/// Agent create dispatch on `kind` (upstream route): secret
/// and binding bodies, anything else the pinned 422. The
/// run-bound agent gate (D1: no `secrets:propose` decide in
/// Rust) runs before any body validation.
pub(crate) async fn create_agent_proposal(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> HandlerResult {
    let ctx = agent_me_context(&state, &actor).await?;
    object(&body)?;
    match body.get("kind").and_then(Value::as_str) {
        Some("secret") => create_secret_proposal_handler(&state, &actor, &ctx, &body).await,
        Some("binding") => create_binding_proposal_handler(&state, &actor, &ctx, &body).await,
        _ => Err(ApiError::validation("kind must be secret or binding")),
    }
}

/// Secret-kind create (upstream `createSecret`): name path,
/// justification, value (non-empty, at most 64 KiB bytes),
/// derived key, run origin, provider encryption, quota.
async fn create_secret_proposal_handler(
    state: &AppState,
    actor: &Actor,
    ctx: &AgentMeContext,
    body: &Value,
) -> HandlerResult {
    let Some(raw_name) = body.get("name").and_then(Value::as_str) else {
        return Err(ApiError::validation("Secret name is required"));
    };
    let Some(raw_justification) = body.get("justification").and_then(Value::as_str) else {
        return Err(ApiError::validation("Justification is required"));
    };
    let name = raw_name.trim();
    let justification = raw_justification.trim();
    if !valid_proposal_secret_name(name) {
        return Err(ApiError::validation(
            "Secret name must be a slash-separated path without empty segments",
        ));
    }
    if justification.is_empty() {
        return Err(ApiError::validation("Justification is required"));
    }
    let value = body
        .get("value")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::validation("Secret value is required"))?;
    if value.len() > PROPOSAL_MAX_VALUE_BYTES {
        return Err(ApiError::validation(format!(
            "Secret value must be at most {PROPOSAL_MAX_VALUE_BYTES} bytes"
        )));
    }
    run_secrets::add(ctx.actor.run_id, value)?;
    let key_source = body
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| name.rsplit('/').next().unwrap_or(name).to_owned());
    let proposed_key = normalize_proposal_secret_key(&key_source);
    if proposed_key.is_empty() {
        return Err(ApiError::validation("Secret key is required"));
    }
    let description = body
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_owned);
    let company_id = ctx.actor.company_id;
    let agent_id = ctx.actor.agent_id;
    let origin_issue_id = state
        .store
        .get_issue_id_for_run(company_id, ctx.actor.run_id)
        .await
        .map_err(ApiError::from)?;
    let ciphertext = provider(state)?
        .encrypt(&company_id.to_string(), value)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    check_proposal_quota(
        state,
        company_id,
        agent_id,
        ctx.actor.run_id,
        origin_issue_id,
    )
    .await?;
    let now = proposal_now();
    let row = state
        .store
        .create_secret_proposal(&NewSecretProposal {
            company_id,
            kind: "secret".to_owned(),
            status: "pending".to_owned(),
            proposed_name: Some(name.to_owned()),
            proposed_key: Some(proposed_key),
            proposed_description: description,
            justification: justification.to_owned(),
            value_ciphertext: Some(ciphertext),
            value_fingerprint_sha256: Some(sha256_hex(value)),
            value_length: Some(value.len() as i64),
            secret_id: None,
            secret_proposal_id: None,
            target_type: None,
            target_id: None,
            config_path: None,
            projection_class: "unclassified".to_owned(),
            binding_target_policy_snapshot: None,
            proposer_ancestor_ids_snapshot: None,
            target_ancestor_ids_snapshot: None,
            proposed_by_agent_id: agent_id,
            origin_issue_id,
            origin_run_id: ctx.actor.run_id,
            interaction_id: None,
            resolved_by_user_id: None,
            resolved_at: None,
            resolution_reason: None,
            created_secret_id: None,
            applied_binding_config_path: None,
            ciphertext_scrubbed_at: None,
            expires_at: now + time::Duration::days(PROPOSAL_EXPIRY_DAYS),
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(ApiError::from)?;
    log_proposal_activity(
        state,
        &row,
        "agent",
        &agent_id.to_string(),
        "secret.proposal.created",
        json!({
            "kind": row.kind,
            "issueId": row.origin_issue_id,
            "targetAgentId": row.target_id,
            "configPath": row.config_path,
            "valueFingerprintSha256": row.value_fingerprint_sha256,
        }),
    )
    .await?;
    json_response(
        StatusCode::CREATED,
        agent_proposal_view(enrich_proposal(state, actor, &row).await?),
    )
}

/// Binding-kind create (upstream `createBinding`): exactly one
/// reference (inline 400 — no 400 `ApiError` variant exists,
/// Y17-2), config-path grammar, justification bounds,
/// `self_and_reports` target walk, reference resolution
/// (direct secret / own source binding / pending prerequisite
/// proposal), quota. A source binding resolving to a
/// user-scope secret is the deferred loud 422 (no Rust
/// declarations table).
async fn create_binding_proposal_handler(
    state: &AppState,
    actor: &Actor,
    ctx: &AgentMeContext,
    body: &Value,
) -> HandlerResult {
    let company_id = ctx.actor.company_id;
    let proposer_id = ctx.actor.agent_id;
    let ref_present = |field: &str| {
        body.get(field)
            .and_then(Value::as_str)
            .is_some_and(|v| !v.is_empty())
    };
    let reference_count = ["secretId", "sourceConfigPath", "secretProposalId"]
        .iter()
        .filter(|field| ref_present(field))
        .count();
    if reference_count != 1 {
        return json_response(
            StatusCode::BAD_REQUEST,
            json!({
                "error": "Binding proposals require exactly one of secretId, sourceConfigPath, or secretProposalId"
            }),
        );
    }
    let config_path = body.get("configPath").and_then(Value::as_str).unwrap_or("");
    if !valid_proposal_config_path(config_path) {
        return Err(ApiError::validation(
            "configPath must use env.<KEY> or access.<ALIAS>",
        ));
    }
    let source_config_path = body
        .get("sourceConfigPath")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    if let Some(source) = source_config_path
        && !valid_proposal_config_path(source)
    {
        return Err(ApiError::validation(
            "sourceConfigPath must use env.<KEY> or access.<ALIAS>",
        ));
    }
    let justification = body
        .get("justification")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if justification.is_empty() {
        return Err(ApiError::validation("Justification is required"));
    }
    if justification.chars().count() > 20_000 {
        return Err(ApiError::validation(
            "Justification must be at most 20000 characters",
        ));
    }
    let origin_issue_id = state
        .store
        .get_issue_id_for_run(company_id, ctx.actor.run_id)
        .await
        .map_err(ApiError::from)?;
    let target_id = match body.get("targetAgentId").and_then(Value::as_str) {
        Some(raw) => Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Agent not found"))?,
        None => proposer_id,
    };
    let proposer_ancestors = state
        .store
        .list_agent_ancestors(company_id, proposer_id)
        .await
        .map_err(ApiError::from)?;
    let target_ancestors = state
        .store
        .list_agent_ancestors(company_id, target_id)
        .await
        .map_err(ApiError::from)?;
    if proposer_id != target_id && !target_ancestors.contains(&proposer_id) {
        return Err(ApiError::forbidden(
            "Binding proposals may target only the proposing agent or its reports",
        ));
    }
    let mut resolved_secret_id: Option<Uuid> = None;
    if let Some(source) = source_config_path {
        let bindings = state
            .store
            .list_agent_secret_bindings(company_id, proposer_id)
            .await
            .map_err(ApiError::from)?;
        let found = bindings
            .iter()
            .find(|binding| binding_text(binding, "configPath") == source);
        match found {
            Some(binding) => {
                resolved_secret_id = Uuid::parse_str(&binding_text(binding, "secretId")).ok();
                if resolved_secret_id.is_none() {
                    return Err(ApiError::not_found("Secret not found"));
                }
            }
            // Declaration fallback (Phase 21 amendment B21-2/
            // B21-3, proposer keys): no company binding row
            // for the source path — join declarations on the
            // proposing run's agent + responsible user. A
            // miss (undeclared, wrong owner, unlinked)
            // answers the same 404 as a company-binding
            // miss, never an oracle.
            None => {
                // Run-identity D8: the fallback person must hold
                // an active membership at use time; any miss
                // answers the same 404 as an undeclared binding.
                let fallback_active = match Uuid::parse_str(&ctx.actor.responsible_user_id) {
                    Ok(user_id) => state
                        .store
                        .get_active_user_company_role(company_id, user_id)
                        .await
                        .map_err(ApiError::from)?
                        .is_some(),
                    Err(_) => false,
                };
                if !fallback_active {
                    return Err(ApiError::not_found("Source secret binding not found"));
                }
                let declaration_secret_id = state
                    .store
                    .find_user_secret_declaration_source_secret_id(
                        company_id,
                        proposer_id,
                        &ctx.actor.responsible_user_id,
                        source,
                    )
                    .await
                    .map_err(ApiError::from)?;
                match declaration_secret_id {
                    Some(secret_id) => resolved_secret_id = Some(secret_id),
                    None => return Err(ApiError::not_found("Source secret binding not found")),
                }
            }
        }
    }
    if ref_present("secretId") {
        let raw = body.get("secretId").and_then(Value::as_str).unwrap_or("");
        resolved_secret_id =
            Some(Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Secret not found"))?);
    }
    if let Some(secret_id) = resolved_secret_id {
        let secret = state
            .store
            .get_secret(secret_id)
            .await
            .map_err(ApiError::from)?
            .filter(|secret| secret.company_id == company_id)
            .ok_or_else(|| ApiError::not_found("Secret not found"))?;
        // Declaration-mediated arm (Phase 21): a user-scope
        // secret reached through `sourceConfigPath` (company
        // binding row or proposer-keyed declaration fallback
        // above) proceeds when live and definition-linked;
        // an unlinked user secret fails closed with the
        // miss 404 (no oracle), and the definition-active
        // gate re-checks at approve in the store (B21-4).
        // The direct-`secretId` arm is NOT widened (B21-5):
        // non-company scopes keep the 404 fallthrough.
        let declaration_mediated = secret.scope == "user" && source_config_path.is_some();
        if declaration_mediated
            && secret
                .user_secret_definition_id
                .as_deref()
                .is_none_or(|raw| Uuid::parse_str(raw).is_err())
        {
            return Err(ApiError::not_found("Source secret binding not found"));
        }
        if secret.deleted_at.is_some()
            || secret.status == "deleted"
            || (!declaration_mediated && secret.scope != "company")
        {
            return Err(ApiError::not_found("Secret not found"));
        }
    }
    check_proposal_quota(
        state,
        company_id,
        proposer_id,
        ctx.actor.run_id,
        origin_issue_id,
    )
    .await?;
    let mut secret_proposal_id: Option<Uuid> = None;
    if ref_present("secretProposalId") {
        let raw = body
            .get("secretProposalId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let dep_id =
            Uuid::parse_str(raw).map_err(|_| ApiError::not_found("Secret proposal not found"))?;
        let dep = state
            .store
            .get_secret_proposal(company_id, dep_id)
            .await
            .map_err(ApiError::from)?;
        match dep {
            Some(dep) if dep.kind == "secret" => {
                if dep.status != "pending" {
                    return Err(ApiError::validation(
                        "Prerequisite secret proposal is no longer pending; use secretId to reference an approved secret",
                    ));
                }
                secret_proposal_id = Some(dep_id);
            }
            _ => return Err(ApiError::not_found("Secret proposal not found")),
        }
    }
    let snapshot = |ids: &[Uuid]| {
        serde_json::to_string(&ids.iter().map(|id| id.to_string()).collect::<Vec<_>>())
            .unwrap_or_else(|_| "[]".to_owned())
    };
    let now = proposal_now();
    let row = state
        .store
        .create_secret_proposal(&NewSecretProposal {
            company_id,
            kind: "binding".to_owned(),
            status: "pending".to_owned(),
            proposed_name: None,
            proposed_key: None,
            proposed_description: None,
            justification: justification.to_owned(),
            value_ciphertext: None,
            value_fingerprint_sha256: None,
            value_length: None,
            secret_id: resolved_secret_id,
            secret_proposal_id,
            target_type: Some("agent".to_owned()),
            target_id: Some(target_id),
            config_path: Some(config_path.to_owned()),
            projection_class: "unclassified".to_owned(),
            binding_target_policy_snapshot: Some("self_and_reports".to_owned()),
            proposer_ancestor_ids_snapshot: Some(snapshot(&proposer_ancestors)),
            target_ancestor_ids_snapshot: Some(snapshot(&target_ancestors)),
            proposed_by_agent_id: proposer_id,
            origin_issue_id,
            origin_run_id: ctx.actor.run_id,
            interaction_id: None,
            resolved_by_user_id: None,
            resolved_at: None,
            resolution_reason: None,
            created_secret_id: None,
            applied_binding_config_path: None,
            ciphertext_scrubbed_at: None,
            expires_at: now + time::Duration::days(PROPOSAL_EXPIRY_DAYS),
            created_at: now,
            updated_at: now,
        })
        .await
        .map_err(ApiError::from)?;
    log_proposal_activity(
        state,
        &row,
        "agent",
        &proposer_id.to_string(),
        "secret.proposal.created",
        json!({
            "kind": row.kind,
            "issueId": row.origin_issue_id,
            "targetAgentId": row.target_id,
            "configPath": row.config_path,
            "valueFingerprintSha256": row.value_fingerprint_sha256,
        }),
    )
    .await?;
    json_response(
        StatusCode::CREATED,
        agent_proposal_view(enrich_proposal(state, actor, &row).await?),
    )
}

/// Agent list (upstream `listForAgent`): own proposals plus
/// binding proposals targeting this agent, enveloped as
/// `{proposals, nextOffset}` with pagination headers.
async fn list_agent_proposals(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let ctx = agent_me_context(&state, &actor).await?;
    sweep_expired_proposals(&state, ctx.actor.company_id).await?;
    let (limit, offset) = proposal_page(&query)?;
    let rows = state
        .store
        .list_secret_proposals_for_agent(
            ctx.actor.company_id,
            ctx.actor.agent_id,
            limit + 1,
            offset,
        )
        .await
        .map_err(ApiError::from)?;
    let has_more = rows.len() as i64 > limit;
    let mut views = Vec::new();
    for row in rows.iter().take(limit.max(0) as usize) {
        views.push(agent_proposal_view(
            enrich_proposal(&state, &actor, row).await?,
        ));
    }
    proposal_page_response(
        StatusCode::OK,
        json!({
            "proposals": views,
            "nextOffset": has_more.then_some(offset.saturating_add(limit)),
        }),
        limit,
        offset,
        has_more,
    )
}

/// Agent withdraw (upstream `transition(.., "withdrawn", {
/// proposerAgentId })`): the pending check precedes the
/// proposer check, mirroring `requirePending` order.
async fn withdraw_agent_proposal(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> HandlerResult {
    let ctx = agent_me_context(&state, &actor).await?;
    sweep_expired_proposals(&state, ctx.actor.company_id).await?;
    let id = path_uuid(&id)?;
    let row = fetch_proposal(&state, ctx.actor.company_id, id).await?;
    if row.status != "pending" {
        return Err(ApiError::conflict("Only pending proposals can be resolved"));
    }
    if row.proposed_by_agent_id != ctx.actor.agent_id {
        return Err(ApiError::forbidden(
            "Only the proposer can withdraw this proposal",
        ));
    }
    let updated = state
        .store
        .transition_secret_proposal(ctx.actor.company_id, id, "withdrawn", None, None)
        .await
        .map_err(ApiError::from)?;
    log_proposal_activity(
        &state,
        &updated,
        "agent",
        &ctx.actor.agent_id.to_string(),
        "secret.proposal.withdrawn",
        json!({
            "ciphertextScrubbed": true,
            "issueId": updated.origin_issue_id,
            "reason": null,
        }),
    )
    .await?;
    json_response(
        StatusCode::OK,
        agent_proposal_view(enrich_proposal(&state, &actor, &updated).await?),
    )
}

/// Board list (upstream `listForBoard`): bare array of board
/// views, free-string `status` filter (unknown matches
/// nothing), `order=created|resolved`, same pagination.
async fn list_board_proposals(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    sweep_expired_proposals(&state, cid).await?;
    let (limit, offset) = proposal_page(&query)?;
    let order_resolved = match query.get("order").map(String::as_str) {
        None | Some("created") => false,
        Some("resolved") => true,
        Some(_) => {
            return Err(ApiError::validation("order must be created or resolved"));
        }
    };
    let status = query
        .get("status")
        .filter(|s| !s.is_empty())
        .map(String::as_str);
    let rows = state
        .store
        .list_secret_proposals_for_board(cid, status, order_resolved, limit + 1, offset)
        .await
        .map_err(ApiError::from)?;
    let has_more = rows.len() as i64 > limit;
    let mut views = Vec::new();
    for row in rows.iter().take(limit.max(0) as usize) {
        views.push(board_proposal_view(&state, &actor, row).await?);
    }
    proposal_page_response(StatusCode::OK, Value::Array(views), limit, offset, has_more)
}

/// Approve overrides (`{name?, description?, providerConfigId?}`),
/// parsed once and applied only by secret-kind approval
/// (direct or cascade prerequisite). `description` keeps the
/// upstream absent-vs-null distinction.
struct ProposalOverrides {
    name: Option<String>,
    description: Option<Option<String>>,
    provider_config_id: Option<String>,
}

fn parse_proposal_overrides(body: &Value) -> Result<ProposalOverrides, ApiError> {
    let empty = ProposalOverrides {
        name: None,
        description: None,
        provider_config_id: None,
    };
    let Some(overrides) = body.get("overrides") else {
        return Ok(empty);
    };
    if !overrides.is_object() {
        return Ok(empty);
    }
    let name = overrides
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned);
    let description = match overrides.get("description") {
        None => None,
        Some(Value::Null) => Some(None),
        Some(Value::String(text)) => Some(Some(text.clone())),
        Some(_) => {
            return Err(ApiError::validation(
                "field overrides.description must be a string",
            ));
        }
    };
    let provider_config_id = match overrides.get("providerConfigId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if text.is_empty() => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(ApiError::validation(
                "field overrides.providerConfigId must be a string",
            ));
        }
    };
    Ok(ProposalOverrides {
        name,
        description,
        provider_config_id,
    })
}

/// Approve one secret-kind proposal (direct, or as a cascade
/// prerequisite): ciphertext presence, override name grammar,
/// decrypt, provider-vault check (unknown 404; non-local
/// deferred loud 422), then ONE store transaction creates
/// the company secret and marks the proposal approved
/// (GAP-FIX closing the Y17-4 two-step orphan race — a lost
/// resolve race rolls back with no secret minted), then
/// audit and log.
async fn approve_secret_proposal_kind(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &SecretProposalRow,
    resolved_by: &str,
    overrides: &ProposalOverrides,
) -> Result<(SecretRow, SecretProposalRow), ApiError> {
    let ciphertext = row
        .value_ciphertext
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::conflict("Proposed secret value is no longer available"))?;
    let name = overrides
        .name
        .clone()
        .unwrap_or_else(|| row.proposed_name.clone().unwrap_or_default());
    if !valid_proposal_secret_name(&name) {
        return Err(ApiError::validation(
            "Secret name must be a slash-separated path without empty segments",
        ));
    }
    let value = provider(state)?
        .decrypt(&company_id.to_string(), ciphertext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let mut provider_config_id: Option<String> = None;
    if let Some(raw_config) = &overrides.provider_config_id {
        let config = fetch_provider_config(state, company_id, raw_config).await?;
        if config.provider != "local_encrypted" {
            return Err(ApiError::validation(format!(
                "secret provider {:?} is deferred: only local_encrypted provider vaults are available on approval",
                config.provider
            )));
        }
        provider_config_id = Some(raw_config.clone());
    }
    let description = match &overrides.description {
        None => row.proposed_description.clone(),
        Some(inner) => inner.clone(),
    };
    let key = row
        .proposed_key
        .clone()
        .filter(|k| !k.is_empty())
        .unwrap_or_else(|| normalize_proposal_secret_key(name.rsplit('/').next().unwrap_or(&name)));
    let (secret, approved) = state
        .store
        .apply_secret_proposal_approval(
            company_id,
            row.id,
            resolved_by,
            NewSecret {
                company_id,
                name: name.clone(),
                key: Some(key),
                scope: "company".to_owned(),
                ciphertext: ciphertext.to_owned(),
                created_by_user_id: Some(resolved_by.to_owned()),
                provider: Some("local_encrypted".to_owned()),
                description,
                external_ref: None,
                provider_config_id,
                owner_user_id: None,
                user_secret_definition_id: None,
                owner_agent_id: None,
                owner_project_id: None,
                owner_plugin_id: None,
                value_sha256: sha256_hex(&value),
                fingerprint_sha256: sha256_hex(ciphertext),
            },
        )
        .await
        .map_err(store_validation)?;
    audit(
        state,
        company_id,
        actor,
        "secret.created",
        &secret,
        json!({
            "name": secret.name,
            "provider": "local_encrypted",
            "proposalId": row.id.to_string(),
        }),
    )
    .await?;
    log_proposal_activity(
        state,
        &approved,
        "user",
        resolved_by,
        "secret.proposal.approved",
        json!({
            "issueId": approved.origin_issue_id,
            "createdSecretId": approved.created_secret_id,
            "appliedBindingConfigPath": approved.applied_binding_config_path,
            "ciphertextScrubbed": true,
        }),
    )
    .await?;
    Ok((secret, approved))
}

/// Resolve the secret id for a binding approval (upstream
/// `approve` binding arm): direct ref, approved prerequisite,
/// or pending prerequisite approved first under `cascade=true`
/// (re-gated to definition-admin). User-scope secrets resolve
/// through the widened store apply (Phase 21 amendment
/// B21-1/B21-4: definition-active gate, `user_secret_ref`
/// write, in-tx declaration upsert, no binding row).
async fn resolve_binding_secret(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    row: &SecretProposalRow,
    resolved_by: &str,
    overrides: &ProposalOverrides,
    cascade: bool,
) -> Result<Uuid, ApiError> {
    let secret_id = if let Some(dep_id) = row.secret_proposal_id {
        let dep = state
            .store
            .get_secret_proposal(company_id, dep_id)
            .await
            .map_err(ApiError::from)?;
        let dep = match dep {
            Some(dep) if dep.kind == "secret" => dep,
            _ => {
                return Err(ApiError::not_found(
                    "Prerequisite secret proposal not found",
                ));
            }
        };
        if dep.status == "pending" {
            if !cascade {
                return Err(ApiError::conflict(format!(
                    "Binding proposal requires pending secret proposal {}; retry with cascade=true",
                    dep.id
                )));
            }
            if dep.expires_at <= proposal_now() {
                return Err(ApiError::conflict("Expired proposals cannot be approved"));
            }
            require_definition_admin(state, actor, company_id).await?;
            let (secret, _) = approve_secret_proposal_kind(
                state,
                actor,
                company_id,
                &dep,
                resolved_by,
                overrides,
            )
            .await?;
            secret.id
        } else if dep.status == "approved" {
            dep.created_secret_id.ok_or_else(|| {
                ApiError::conflict(format!(
                    "Prerequisite secret proposal {} is not approvable",
                    dep.id
                ))
            })?
        } else {
            return Err(ApiError::conflict(format!(
                "Prerequisite secret proposal {} is not approvable",
                dep.id
            )));
        }
    } else if let Some(secret_id) = row.secret_id {
        secret_id
    } else {
        return Err(ApiError::conflict(
            "Binding proposal has no approved secret",
        ));
    };
    Ok(secret_id)
}

/// Board approve (upstream route): board + company gate, lazy
/// sweep, fetch 404, resolver gate, pending then expiry 409s
/// (the expiry assert also covers the sweep race), then the
/// secret-kind create or the one-transaction binding apply.
async fn approve_proposal(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    sweep_expired_proposals(&state, cid).await?;
    let id = path_uuid(&id)?;
    let row = fetch_proposal(&state, cid, id).await?;
    require_proposal_resolver(&state, &actor, cid, &row).await?;
    if row.status != "pending" {
        return Err(ApiError::conflict("Only pending proposals can be resolved"));
    }
    if row.expires_at <= proposal_now() {
        return Err(ApiError::conflict("Expired proposals cannot be approved"));
    }
    let resolved_by = board_user_id(&actor);
    let overrides = parse_proposal_overrides(&body)?;
    let cascade = body.get("cascade") == Some(&Value::Bool(true));
    if row.kind == "secret" {
        let (_, approved) =
            approve_secret_proposal_kind(&state, &actor, cid, &row, &resolved_by, &overrides)
                .await?;
        return json_response(
            StatusCode::OK,
            board_proposal_view(&state, &actor, &approved).await?,
        );
    }
    let secret_id =
        resolve_binding_secret(&state, &actor, cid, &row, &resolved_by, &overrides, cascade)
            .await?;
    check_readable(&state, &actor, cid, [secret_id]).await?;
    let approved = state
        .store
        .apply_secret_binding_approval(cid, row.id, secret_id, &resolved_by)
        .await
        .map_err(ApiError::from)?;
    if let Some(target_id) = row.target_id {
        state
            .store
            .log_activity(
                cid,
                "user",
                &resolved_by,
                "agent.updated",
                "agent",
                &target_id.to_string(),
                None,
                None,
                &json!({
                    "adapterConfig": true,
                    "proposalId": row.id.to_string(),
                    "configPath": row.config_path,
                }),
            )
            .await
            .map_err(ApiError::from)?;
    }
    log_proposal_activity(
        &state,
        &approved,
        "user",
        &resolved_by,
        "secret.proposal.approved",
        json!({
            "issueId": approved.origin_issue_id,
            "createdSecretId": approved.created_secret_id,
            "appliedBindingConfigPath": approved.applied_binding_config_path,
            "ciphertextScrubbed": true,
        }),
    )
    .await?;
    json_response(
        StatusCode::OK,
        board_proposal_view(&state, &actor, &approved).await?,
    )
}

/// Board reject (upstream route): board + company gate, then
/// the reason check BEFORE the fetch (422-not-404 order),
/// resolver gate, and the terminal transition. The trimmed
/// reason is stored as `resolutionReason`.
async fn reject_proposal(
    State(state): State<AppState>,
    actor: Actor,
    Path((cid, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> HandlerResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let reason = body
        .get("reason")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|r| !r.is_empty())
        .ok_or_else(|| ApiError::validation("Rejection reason is required"))?;
    sweep_expired_proposals(&state, cid).await?;
    let id = path_uuid(&id)?;
    let row = fetch_proposal(&state, cid, id).await?;
    require_proposal_resolver(&state, &actor, cid, &row).await?;
    let resolved_by = board_user_id(&actor);
    let updated = state
        .store
        .transition_secret_proposal(cid, id, "rejected", Some(&resolved_by), Some(reason))
        .await
        .map_err(ApiError::from)?;
    log_proposal_activity(
        &state,
        &updated,
        "user",
        &resolved_by,
        "secret.proposal.rejected",
        json!({
            "ciphertextScrubbed": true,
            "issueId": updated.origin_issue_id,
            "reason": reason,
        }),
    )
    .await?;
    json_response(
        StatusCode::OK,
        board_proposal_view(&state, &actor, &updated).await?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes_ai_connections::tests::{
        accept_all, post as save_account, shared, stored_key,
    };
    use crate::routes_core::{create_agent, patch_agent};
    use crate::routes_summary_slots::tests::{World, id_in, status_of};
    use crate::routes_tool_connections::{create_tool_connection, update_tool_connection};

    /// What a refusal is called, or that there is none.
    fn refusal<T>(answer: Result<T, ApiError>) -> Option<String> {
        let err = answer.err()?;
        Some(err.code().map_or_else(|| format!("{err:?}"), str::to_owned))
    }

    const REFUSED: &str = "secret_used_by_connection";

    impl World {
        /// Ann runs the company, and Ben may only hire.
        async fn with_a_shared_account() -> (Self, Uuid) {
            let mut w = Self::new().await;
            accept_all(&mut w.state);
            let ann = board_user_id(&w.ann);
            w.run(
                "UPDATE company_memberships SET membership_role = 'owner' WHERE principal_id = ?",
                &[&ann],
            )
            .await;
            w.run(
                "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
                 principal_id, permission_key, created_at, updated_at) \
                 VALUES ('g', ?, 'user', ?, 'agents:create', 'x', 'x')",
                &[&w.company.to_string(), &board_user_id(&w.ben)],
            )
            .await;
            let saved = save_account(&w.state, w.ann.clone(), w.company, shared("key-one"));
            saved.await.unwrap();
            let grant: String = sqlx::query_scalar("SELECT id FROM connection_grants")
                .fetch_one(w.state.store.pool())
                .await
                .unwrap();
            let (secret, _) = stored_key(&w.state, w.company, &grant).await;
            (w, id_in(&json!(secret)))
        }

        async fn reveals(&self, actor: &Actor, secret: Uuid) -> Option<String> {
            let at = Path((self.company.to_string(), secret.to_string()));
            let asked = Query(HashMap::from([("reveal".to_owned(), "true".to_owned())]));
            refusal(get_secret(State(self.state.clone()), actor.clone(), at, asked).await)
        }

        async fn resolves_by_name(&self, actor: &Actor, secret: Uuid) -> Option<String> {
            let name = self.state.store.get_secret(secret).await.unwrap();
            let body = Json(json!({ "name": name.unwrap().name, "scope": "company" }));
            let at = Path(self.company.to_string());
            refusal(resolve_secret(State(self.state.clone()), actor.clone(), at, body).await)
        }

        async fn replaces_value(&self, actor: &Actor, secret: Uuid) -> Option<String> {
            let at = Path((self.company.to_string(), secret.to_string()));
            let body = Json(json!({ "value": "key-two" }));
            refusal(rotate_secret_value(State(self.state.clone()), actor.clone(), at, body).await)
        }

        async fn hires_with(&self, actor: &Actor, name: &str, secret: Uuid) -> Option<String> {
            let body = json!({ "name": name, "adapterConfig": env_with(secret) });
            let at = Path(self.company.to_string());
            refusal(create_agent(State(self.state.clone()), actor.clone(), at, Json(body)).await)
        }

        async fn gives_writer(&self, actor: &Actor, settings: Value) -> Option<String> {
            let at = Path(self.writer.to_string());
            let body = Json(json!({ "adapterConfig": settings }));
            refusal(patch_agent(State(self.state.clone()), actor.clone(), at, body).await)
        }

        async fn renames(&self, actor: &Actor, secret: Uuid) -> Option<String> {
            let at = Path((self.company.to_string(), secret.to_string()));
            let body = Json(json!({ "name": "OTHER" }));
            refusal(patch_secret(State(self.state.clone()), actor.clone(), at, body).await)
        }

        async fn connects_tools(&self, actor: &Actor, refs: Value) -> Result<Uuid, u16> {
            let body = json!({
                "name": format!("Tools {}", Uuid::new_v4()), "transport": "mcp_remote",
                "config": { "url": "https://one.example.test/mcp" }, "credentialRefs": refs,
            });
            let at = Path(self.company.to_string());
            let made =
                create_tool_connection(State(self.state.clone()), actor.clone(), at, Json(body));
            let made = made.await.map_err(|err| err.status().as_u16())?;
            Ok(id_in(&made.1.0["id"]))
        }

        async fn changes(&self, actor: &Actor, connection: Uuid, body: Value) -> u16 {
            let at = Path(connection.to_string());
            let state = State(self.state.clone());
            status_of(update_tool_connection(state, actor.clone(), at, Json(body)).await)
        }

        /// A secret that nothing signs in with.
        async fn plain_secret(&self) -> Uuid {
            let sealed = provider(&self.state).unwrap();
            let sealed = sealed.encrypt(&self.company.to_string(), "plain").unwrap();
            let store = &self.state.store;
            let made = store.create_secret(self.company, "PLAIN", "company", &sealed, None);
            made.await.unwrap()
        }
    }

    fn refs(secret: Uuid) -> Value {
        json!([{ "name": "Key", "secretId": secret, "placement": "header", "key": "X-Key" }])
    }

    /// Where a connection would send what it signs in with.
    fn elsewhere() -> Value {
        json!({ "config": { "url": "https://two.example.test/mcp" } })
    }

    fn env_with(secret: Uuid) -> Value {
        json!({ "env": { "KEY": { "type": "secret_ref", "secretId": secret } } })
    }

    #[tokio::test]
    async fn a_shared_sign_in_is_for_those_who_manage_connections() {
        let (w, secret) = World::with_a_shared_account().await;
        let refused = Some(REFUSED.to_owned());
        assert_eq!(w.reveals(&w.ben, secret).await, refused);
        assert_eq!(w.resolves_by_name(&w.ben, secret).await, refused);
        assert_eq!(w.replaces_value(&w.ben, secret).await, refused);
        assert_eq!(w.hires_with(&w.ben, "Reader", secret).await, refused);
        assert_eq!(w.gives_writer(&w.ben, env_with(secret)).await, refused);

        assert_eq!(w.reveals(&w.ann, secret).await, None);
        assert_eq!(w.resolves_by_name(&w.ann, secret).await, None);
        assert_eq!(w.hires_with(&w.ann, "Reader", secret).await, None);
        assert_eq!(w.replaces_value(&w.ann, secret).await, None);
    }

    #[tokio::test]
    async fn other_secrets_stay_as_they_were() {
        let (w, _) = World::with_a_shared_account().await;
        let plain = w.plain_secret().await;
        assert_eq!(w.reveals(&w.ben, plain).await, None);
        assert_eq!(w.resolves_by_name(&w.ben, plain).await, None);
        assert_eq!(w.hires_with(&w.ben, "Reader", plain).await, None);
        assert_eq!(w.gives_writer(&w.ben, env_with(plain)).await, None);
        assert_eq!(w.replaces_value(&w.ben, plain).await, None);
    }

    #[tokio::test]
    async fn what_an_agent_has_stays_when_others_change_the_agent() {
        let (w, secret) = World::with_a_shared_account().await;
        assert_eq!(w.gives_writer(&w.ann, env_with(secret)).await, None);
        let mut next = env_with(secret);
        next["model"] = json!("large");
        assert_eq!(w.gives_writer(&w.ben, next).await, None);
    }

    #[tokio::test]
    async fn a_sign_in_that_ended_is_still_not_for_all() {
        let (w, secret) = World::with_a_shared_account().await;
        // As ending one does: it lets go of its secrets.
        w.run(
            "UPDATE connection_grants SET status = 'revoked', credential_secret_refs = '[]'",
            &[],
        )
        .await;
        w.run(
            "UPDATE tool_connections SET status = 'archived', credential_refs = '[]', \
             credential_secret_refs = '[]'",
            &[],
        )
        .await;
        let refused = Some(REFUSED.to_owned());
        assert_eq!(w.reveals(&w.ben, secret).await, refused);
        assert_eq!(w.renames(&w.ben, secret).await, refused);
        assert_eq!(w.reveals(&w.ann, secret).await, None);
    }

    #[tokio::test]
    async fn a_connection_signs_in_with_what_a_manager_chose() {
        let (w, secret) = World::with_a_shared_account().await;
        let plain = w.plain_secret().await;
        for id in [secret, plain] {
            assert_eq!(w.connects_tools(&w.ben, refs(id)).await.unwrap_err(), 403);
        }
        // Ben's own one has no secret of others, and Ben can change it.
        let own = w.connects_tools(&w.ben, json!([])).await.unwrap();
        assert_eq!(w.changes(&w.ben, own, elsewhere()).await, 200);
        let named = json!({ "credentialRefs": refs(secret) });
        assert_eq!(w.changes(&w.ben, own, named.clone()).await, 403);
        // With one that a manager gave it, it stays where it is.
        assert_eq!(w.changes(&w.ann, own, named).await, 200);
        assert_eq!(w.changes(&w.ben, own, elsewhere()).await, 200);
        let back = json!({ "config": { "url": "https://one.example.test/mcp" } });
        assert_eq!(w.changes(&w.ben, own, back.clone()).await, 403);
        assert_eq!(w.changes(&w.ben, own, json!({ "name": "New" })).await, 200);

        // Neither does it move with what others signed in with on it.
        let shared = w.connects_tools(&w.ben, json!([])).await.unwrap();
        let steps = [(&w.ben, elsewhere(), 200), (&w.ann, back.clone(), 403)];
        for (person, to, may) in steps {
            let (id, of) = (Uuid::new_v4().to_string(), board_user_id(person));
            w.run(
                "INSERT INTO connection_grants (id, company_id, connection_id, kind, \
                   subject_user_id, created_at, updated_at) VALUES (?, ?, ?, 'user', ?, 'x', 'x')",
                &[&id, &w.company.to_string(), &shared.to_string(), &of],
            )
            .await;
            assert_eq!(w.changes(&w.ben, shared, to).await, may);
        }
        assert_eq!(w.changes(&w.ann, shared, back.clone()).await, 200);
        // Also when Ben only filed what Ann signed the company in with.
        let of_all = w.connects_tools(&w.ben, json!([])).await.unwrap();
        let saved = json!([{ "secretId": secret, "configPath": "oauth.access_token" }]);
        w.run(
            "INSERT INTO connection_grants (id, company_id, connection_id, kind, is_default, \
               credential_secret_refs, created_by_user_id, created_at, updated_at) \
             VALUES ('all', ?, ?, 'organization', 1, ?, ?, 'x', 'x')",
            &[
                &w.company.to_string(),
                &of_all.to_string(),
                &saved.to_string(),
                &board_user_id(&w.ben),
            ],
        )
        .await;
        assert_eq!(w.changes(&w.ben, of_all, elsewhere()).await, 403);
        // What is saved in one field is new in the other.
        let there = elsewhere()["config"].to_string();
        w.run(
            "UPDATE tool_connections SET transport_config = ? WHERE id = ?",
            &[&there, &of_all.to_string()],
        )
        .await;
        let same = json!({ "transportConfig": elsewhere()["config"] });
        assert_eq!(w.changes(&w.ben, of_all, same).await, 403);

        // A key of Ben's is not theirs any more once Ann put another one in its place.
        let sealed = provider(&w.state).unwrap();
        let sealed = sealed.encrypt(&w.company.to_string(), "of-ben").unwrap();
        let ben = board_user_id(&w.ben);
        let made = (w.state.store).create_secret(w.company, "BEN", "company", &sealed, Some(&ben));
        let key = made.await.unwrap();
        let with_key = w.connects_tools(&w.ben, json!([])).await.unwrap();
        w.run(
            "UPDATE tool_connections SET credential_refs = ? WHERE id = ?",
            &[&refs(key).to_string(), &with_key.to_string()],
        )
        .await;
        assert_eq!(w.changes(&w.ben, with_key, elsewhere()).await, 200);
        assert_eq!(w.replaces_value(&w.ann, key).await, None);
        assert_eq!(w.changes(&w.ben, with_key, back).await, 403);

        let of_ann = w.connects_tools(&w.ann, refs(plain)).await.unwrap();
        for change in [
            elsewhere(),
            json!({ "credentialRefs": [] }),
            json!({ "name": "Mine" }),
        ] {
            assert_eq!(w.changes(&w.ben, of_ann, change).await, 403);
        }
        // From then on it is not for everybody any more.
        assert_eq!(w.reveals(&w.ben, plain).await, Some(REFUSED.to_owned()));
    }

    #[tokio::test]
    async fn what_a_connection_keeps_is_known_by_its_name() {
        let (w, _) = World::with_a_shared_account().await;
        let ann = board_user_id(&w.ann);
        let connection = Uuid::new_v4();
        let path = "aggregatorDiscovery.apiKey";
        let kept = crate::routes_tool_machine_signin::vault_write(
            &w.state, w.company, connection, path, "key", &ann,
        );
        let kept = kept.await.unwrap();
        // No connection names it where they usually do.
        assert_eq!(w.reveals(&w.ben, kept).await, Some(REFUSED.to_owned()));
        assert_eq!(w.reveals(&w.ann, kept).await, None);
    }

    #[tokio::test]
    async fn every_place_that_names_a_sign_in_marks_it() {
        let (w, _) = World::with_a_shared_account().await;
        // A table that is made anew loses its triggers.
        let marking: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'trigger' \
             AND sql LIKE '%SET signs_in = 1%'",
        )
        .fetch_one(w.state.store.pool())
        .await
        .unwrap();
        // The last one is for the token of a bot (P115).
        assert_eq!(marking, 8);
    }

    #[tokio::test]
    async fn the_right_to_connections_can_be_taken_away() {
        let (w, _) = World::with_a_shared_account().await;
        let (store, ben) = (&w.state.store, board_user_id(&w.ben));
        let manages = |role: &'static str| {
            crate::routes_access::manages_connections(store, w.company, &ben, Some(role))
        };
        // Other rights were saved for Ben, and not this one.
        assert!(!manages("operator").await.unwrap());
        assert!(manages("admin").await.unwrap());
        w.run("DELETE FROM principal_permission_grants", &[]).await;
        assert!(manages("operator").await.unwrap());
        assert!(!manages("viewer").await.unwrap());
        w.run(
            "INSERT INTO principal_permission_grants (id, company_id, principal_type, \
             principal_id, permission_key, created_at, updated_at) \
             VALUES ('m', ?, 'user', ?, 'tools:manage_connections', 'x', 'x')",
            &[&w.company.to_string(), &ben],
        )
        .await;
        assert!(manages("operator").await.unwrap());
    }

    #[tokio::test]
    async fn personal_secrets_are_not_asked_about() {
        let (w, _) = World::with_a_shared_account().await;
        let ben = board_user_id(&w.ben);
        let store = &w.state.store;
        let own = store.create_secret(w.company, "OWN", "user", "sealed", Some(&ben));
        let own = own.await.unwrap();
        for actor in [&w.ann, &w.ben] {
            let checked = check_readable(&w.state, actor, w.company, [own]).await;
            assert_eq!(refusal(checked), None);
        }
    }

    #[tokio::test]
    async fn the_secrets_of_a_channel_are_for_managers() {
        let (w, secret) = World::with_a_shared_account().await;
        let endpoint = w.state.store.create_chat_endpoint(
            w.company,
            "slack",
            w.writer,
            None,
            None,
            Some(secret),
            None,
            None,
        );
        let endpoint = endpoint.await.unwrap();
        let ask = |by: &Actor, body: Value| {
            let at = Path(endpoint.id.to_string());
            crate::routes_chat::patch_chat_endpoint(
                State(w.state.clone()),
                by.clone(),
                at,
                Json(body),
            )
        };
        let none = json!({ "signingSecretId": null });
        for by in [&w.ben, &w.agent_in(None)] {
            assert_eq!(status_of(ask(by, none.clone()).await), 403);
        }
        // All else about it is theirs too.
        let quiet = json!({ "allowGroupChats": false });
        assert_eq!(status_of(ask(&w.ben, quiet.clone()).await), 403);
        assert_eq!(status_of(ask(&w.ann, quiet).await), 200);
        assert_eq!(status_of(ask(&w.ann, none).await), 200);
        let makes = |by: &Actor| {
            let at = Path(endpoint.id.to_string());
            crate::routes_chat::generate_setup_secret(State(w.state.clone()), by.clone(), at)
        };
        assert_eq!(status_of(makes(&w.ben).await), 403);
        // Another secret has the name that its own one gets.
        let name = format!("chat-{}-ingress", endpoint.id);
        let other = w
            .state
            .store
            .create_secret(w.company, &name, "company", "sealed", None);
        let other = other.await.unwrap();
        assert_eq!(status_of(makes(&w.ann).await), 409);
        assert_eq!(w.renames(&w.ann, other).await, None);
        assert_eq!(status_of(makes(&w.ann).await), 200);
        assert_eq!(status_of(makes(&w.ann).await), 200);
    }

    #[tokio::test]
    async fn agents_do_not_read_a_shared_sign_in_by_its_name() {
        let (w, secret) = World::with_a_shared_account().await;
        let agent = Actor::Agent {
            agent_id: w.writer,
            company_id: w.company,
            run_id: None,
            responsible_user_id: board_user_id(&w.ann),
            relayed_human_user_id: None,
        };
        let refused = Some(REFUSED.to_owned());
        assert_eq!(w.resolves_by_name(&agent, secret).await, refused);
        let plain = w.plain_secret().await;
        assert_eq!(w.resolves_by_name(&agent, plain).await, None);
    }

    #[tokio::test]
    async fn new_uses_elsewhere_ask_the_same() {
        let (w, secret) = World::with_a_shared_account().await;
        let asks = |actor: Actor| {
            let state = w.state.clone();
            async move { refusal(check_new_uses(&state, &actor, w.company, [secret]).await) }
        };
        assert_eq!(asks(w.ben.clone()).await, Some(REFUSED.to_owned()));
        assert_eq!(asks(w.ann.clone()).await, None);
    }
}
