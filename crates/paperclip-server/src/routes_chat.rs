//! Chat channel endpoints + signed provider ingress — Phase 12
//! lane R1 bounded core (inventory slice
//! `chat-channels-management-core`, 58 routes upstream).
//!
//! Bounded core shipped here:
//! - Endpoint CRUD subset: list/create/get/PATCH under the
//!   upstream paths, plus setup actions (configure/verify/
//!   pause/resume/reconnect/remove), setup-secret generation,
//!   conversation list, and issue chat-binding. All other
//!   management routes (Slack/GitHub registration wizards, OAuth
//!   callbacks, resources, principals, identity links, activity,
//!   replays/resolves) stay ABSENT (authenticated 404, never a
//!   fake success) — see the lane doc inventory.
//! - Signed ingress `POST /api/chat-webhooks/{publicId}/{provider}`
//!   for Slack + GitHub only: raw-body HMAC verification pinned to
//!   upstream (`x-slack-signature` v0 scheme with 300s skew;
//!   GitHub `x-hub-signature-256`), Slack `url_verification` and
//!   GitHub `ping` challenge stamps, durable dedupe +
//!   conversation/thread mapping to issue + comment creation.
//!   Verified with fixture secrets against loopback oneshot only;
//!   no live provider call is ever made by this module.
//! - Discord/Microsoft Teams/Telegram/iMessage-Photon ingress is
//!   DEFERRED LOUD (422, nothing admitted): upstream verifies
//!   those inside the Chat SDK adapters, which the bounded core
//!   does not port. Outbound publications are likewise DEFERRED
//!   LOUD (422, nothing sent, no publication row).
//!
//! Recorded divergences from upstream:
//! - No `tool_connections` row: `connectionId` is a generated
//!   value carried on the endpoint (no FK table in the Rust
//!   store); connection-management permission
//!   (`tools:manage_connections`) is replaced by board-or-
//!   assigned-agent, matching the routines precedent.
//! - Provider secrets bind as company-secret ids
//!   (`signingSecretId` / `webhookSecretId`, PATCH/create) or via
//!   setup-secret generation, instead of upstream connection
//!   credential refs. Secret plaintext never appears in any
//!   response (configured booleans only).
//! - Admission gates beyond signature + Slack mention are
//!   deferred loud in docs: DM/group/unlinked policies, file
//!   intake, reactions/edits/deletes, action/modal/slash
//!   payloads, inbound wakeup notices, and execution-default
//!   application at issue creation. Ingress comments are always
//!   stamped low-trust quarantined (`build_low_trust_source_trust`
//!   against the assigned agent): the bounded core has no
//!   identity-linking substrate, so every external message is an
//!   unlinked guest and must never read as trusted-equivalent in
//!   the assigned agent's context. (Security review rejected the
//!   earlier `null` stamp; the contract D12-2 pin is superseded
//!   and recorded for amendment — issues carry no `source_trust`
//!   column yet, migrations 0022/0029 deferred loud.)
//! - Rate limiting mirrors upstream bounds (600/min per
//!   publicId + TCP peer, 1 MiB body) with the house `{error}`
//!   body plus upstream `code`/`details` on 413/429 only.
//! - Phase 13 (contract ADJ-3/ADJ-4 pins): `botExternalId`
//!   and `providerAccountId` are server-written identity
//!   (upstream create/update schemas exclude them, so
//!   create/PATCH answer 422 unknown-field), and the mention
//!   gate fails closed when no verified bot id is known. The
//!   paused fence keeps the upstream pre-verification 200
//!   parity: paused traffic is acknowledged irrespective of
//!   signature. The rate-limiter map sweeps expired buckets
//!   on consume.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use paperclip_db::{ChatEndpointRow, ChatEndpointUpdate, NewIssue};
use paperclip_domain::{AgentStatus, IssuePriority};
use serde_json::{Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::auth::Actor;
use crate::error::ApiError;
use crate::services::secrets::global_provider;
use crate::services::trust_preset::build_low_trust_source_trust;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/companies/{cid}/chat-endpoints",
            get(list_chat_endpoints).post(create_chat_endpoint),
        )
        .route(
            "/api/chat-endpoints/{id}",
            get(get_chat_endpoint).patch(patch_chat_endpoint),
        )
        .route("/api/chat-endpoints/{id}/setup", post(setup_chat_endpoint))
        .route(
            "/api/chat-endpoints/{id}/setup-secret",
            post(generate_setup_secret),
        )
        .route(
            "/api/chat-endpoints/{id}/conversations",
            get(list_chat_conversations),
        )
        .route(
            "/api/chat-endpoints/{id}/conversations/{conversationId}/publications",
            post(create_chat_publication_deferred),
        )
        .route("/api/issues/{id}/chat-binding", get(get_issue_chat_binding))
        // Public provider ingress (no Actor): the handler itself
        // is the auth boundary (provider HMAC over raw bytes).
        .route(
            "/api/chat-webhooks/{publicId}/{provider}",
            post(chat_webhook_ingress),
        )
}

const CHAT_PROVIDERS: [&str; 8] = [
    "slack",
    "github",
    "discord",
    "microsoft-teams",
    "telegram",
    "speko",
    "agentmail",
    "imessage-photon",
];

/// 1 MiB raw-body cap (`CHAT_WEBHOOK_BODY_LIMIT_BYTES` upstream).
const CHAT_WEBHOOK_BODY_LIMIT_BYTES: usize = 1024 * 1024;
/// Per-publicId+peer request budget (`180` upstream file: 600/min).
const CHAT_WEBHOOK_RATE_LIMIT_MAX: u32 = 600;
const CHAT_WEBHOOK_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
/// Slack replay skew (`callback-verification.ts`: >300s refuses).
const SLACK_TIMESTAMP_SKEW_SEC: i64 = 300;

fn validation(message: impl Into<String>) -> ApiError {
    ApiError::validation(message)
}

/// Malformed path UUIDs answer 404, never axum's default 400
/// (routines precedent).
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn obj(body: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| validation("request body must be a JSON object"))
}

fn reject_unknown_keys(
    map: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), ApiError> {
    for key in map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(validation(format!("unknown field {key:?}")));
        }
    }
    Ok(())
}

fn required_string(map: &serde_json::Map<String, Value>, key: &str) -> Result<String, ApiError> {
    map.get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| validation(format!("{key} is required")))
}

fn optional_uuid_field(
    map: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<Uuid>, ApiError> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Uuid::parse_str(text)
            .map(Some)
            .map_err(|_| validation(format!("{key} must be a UUID"))),
        Some(_) => Err(validation(format!("{key} must be a UUID"))),
    }
}

/// Tri-state secret-id patch field: absent / null-clear / set.
fn secret_id_patch(
    map: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<Option<Uuid>>, ApiError> {
    match map.get(key) {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(text)) => Uuid::parse_str(text)
            .map(|id| Some(Some(id)))
            .map_err(|_| validation(format!("{key} must be a UUID"))),
        Some(_) => Err(validation(format!("{key} must be a UUID"))),
    }
}

async fn validate_company_secret(
    state: &AppState,
    company_id: Uuid,
    secret_id: Uuid,
    field: &str,
) -> Result<(), ApiError> {
    let row = state.store.get_secret(secret_id).await?;
    match row {
        Some(row) if row.company_id == company_id => Ok(()),
        _ => Err(validation(format!(
            "{field} must reference a secret in this company"
        ))),
    }
}

fn board_user_id(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Some(user_id.to_string()),
        Actor::Agent {
            responsible_user_id,
            ..
        } if !responsible_user_id.is_empty() => Some(responsible_user_id.clone()),
        _ => None,
    }
}

/// Board, or the endpoint's assigned agent, may mutate it
/// (routines `require_board_or_assignee` precedent). Call only
/// after the company check has passed.
fn require_board_or_assigned(actor: &Actor, endpoint: &ChatEndpointRow) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } if *agent_id == endpoint.assigned_agent_id => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "only the board or the assigned agent may do this",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

async fn load_endpoint(
    state: &AppState,
    actor: &Actor,
    id: Uuid,
) -> Result<ChatEndpointRow, ApiError> {
    let endpoint = state.store.get_chat_endpoint(id).await?;
    actor.require_company(endpoint.company_id)?;
    Ok(endpoint)
}

fn endpoint_json(endpoint: &ChatEndpointRow) -> Value {
    let setup_step = match endpoint.status.as_str() {
        "active" => "complete",
        "verifying" => "test",
        _ => "provider_setup",
    };
    json!({
        "id": endpoint.id.to_string(),
        "companyId": endpoint.company_id.to_string(),
        "connectionId": endpoint.connection_id,
        "provider": endpoint.provider,
        "publicId": endpoint.public_id,
        "name": endpoint.name,
        "status": endpoint.status,
        "deploymentMode": endpoint.deployment_mode,
        "publicationMode": endpoint.publication_mode,
        "externalExecutionPolicy": endpoint.external_execution_policy,
        "assignedAgentId": endpoint.assigned_agent_id.to_string(),
        "sponsorUserId": endpoint.sponsor_user_id,
        "providerAccountId": endpoint.provider_account_id,
        "botExternalId": endpoint.bot_external_id,
        "botUsername": endpoint.bot_username,
        "botLabel": endpoint.bot_display_name,
        "botDisplayName": endpoint.bot_display_name,
        "installationConfigured": endpoint.installation_id.is_some(),
        "allowDirectMessages": endpoint.allow_direct_messages,
        "requireAtMention": endpoint.require_at_mention,
        "allowGroupChats": endpoint.allow_group_chats,
        "allowUnlinkedPeople": endpoint.allow_unlinked_people,
        "replyMode": "subscribed",
        "concurrencyPolicy": endpoint.concurrency_policy,
        "communicationInstructions": endpoint.communication_instructions,
        "executionDefaults": endpoint.execution_defaults.clone().unwrap_or(Value::Null),
        "capabilities": endpoint.capabilities,
        "setup": {
            "step": setup_step,
            "webhookVerifiedAt": endpoint.webhook_verified_at,
            "signingSecretConfigured": endpoint.signing_secret_id.is_some(),
            "webhookSecretConfigured": endpoint.webhook_secret_id.is_some(),
        },
        "healthMessage": endpoint.health_message,
        "lastError": endpoint.last_error,
        "lastActivityAt": endpoint.last_event_at,
        "lastPublicationAt": endpoint.last_publication_at,
        "activatedAt": endpoint.activated_at,
        "createdAt": endpoint.created_at,
        "updatedAt": endpoint.updated_at,
    })
}

// -- endpoint CRUD ----------------------------------------------------

async fn list_chat_endpoints(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let company_id = path_uuid(&cid)?;
    actor.require_company(company_id)?;
    let endpoints = state.store.list_chat_endpoints(company_id).await?;
    Ok(Json(Value::Array(
        endpoints.iter().map(endpoint_json).collect(),
    )))
}

async fn create_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company_id = path_uuid(&cid)?;
    actor.require_company(company_id)?;
    let map = obj(&body)?;
    // Deferred-loud fields first: setup wizards and application
    // binding have no bounded substrate (never silently ignored).
    for deferred in ["applicationId", "slackApp", "slackSetupMethod"] {
        if map.contains_key(deferred) {
            return Err(validation(format!(
                "{deferred} is deferred loud in the bounded chat core; create the endpoint, then bind secrets via signingSecretId/webhookSecretId"
            )));
        }
    }
    reject_unknown_keys(
        map,
        &[
            "provider",
            "assignedAgentId",
            "name",
            "signingSecretId",
            "webhookSecretId",
            "installationId",
        ],
    )?;
    let provider = required_string(map, "provider")?;
    if !CHAT_PROVIDERS.contains(&provider.as_str()) {
        return Err(validation(format!(
            "invalid provider {provider:?}; expected one of {CHAT_PROVIDERS:?}"
        )));
    }
    // Validators parity: create excludes agentmail (email API owns it).
    if provider == "agentmail" {
        return Err(validation("Use the email inbox setup API for AgentMail"));
    }
    let assigned_agent_id = optional_uuid_field(map, "assignedAgentId")?
        .ok_or_else(|| validation("assignedAgentId is required"))?;
    let agent = state
        .store
        .get_agent(assigned_agent_id)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                validation("The selected agent does not belong to this company")
            }
            other => ApiError::from(other),
        })?;
    if agent.company_id != company_id {
        return Err(validation(
            "The selected agent does not belong to this company",
        ));
    }
    if matches!(
        agent.status,
        AgentStatus::Terminated | AgentStatus::PendingApproval
    ) {
        return Err(validation(
            "The selected agent must be active before it can be connected to chat",
        ));
    }
    // Board, or the assigned agent connecting itself.
    match &actor {
        Actor::Board { .. } => {}
        Actor::Agent { agent_id, .. } if *agent_id == assigned_agent_id => {}
        Actor::Agent { .. } => {
            return Err(ApiError::forbidden(
                "only the board or the assigned agent may do this",
            ));
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    let signing_secret_id = optional_uuid_field(map, "signingSecretId")?;
    if let Some(secret_id) = signing_secret_id {
        validate_company_secret(&state, company_id, secret_id, "signingSecretId").await?;
    }
    let webhook_secret_id = optional_uuid_field(map, "webhookSecretId")?;
    if let Some(secret_id) = webhook_secret_id {
        validate_company_secret(&state, company_id, secret_id, "webhookSecretId").await?;
    }
    let installation_id = match map.get("installationId") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() => {
            if provider != "github" {
                return Err(validation(
                    "installationId only applies to GitHub connections",
                ));
            }
            Some(text.clone())
        }
        Some(_) => return Err(validation("installationId must be a string")),
    };
    let name = match map.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 {
                return Err(validation("name must be 1..=160 characters"));
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return Err(validation("name must be a string")),
    };
    let sponsor = board_user_id(&actor);
    let endpoint = state
        .store
        .create_chat_endpoint(
            company_id,
            &provider,
            assigned_agent_id,
            sponsor.as_deref(),
            name.as_deref(),
            signing_secret_id,
            webhook_secret_id,
            installation_id.as_deref(),
        )
        .await?;
    let (actor_type, actor_id) = match &actor {
        Actor::Board { user_id, .. } => ("user", user_id.to_string()),
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::None => ("user", "board".to_owned()),
    };
    let _ = state
        .store
        .log_activity(
            company_id,
            actor_type,
            &actor_id,
            "chat_endpoint.created",
            "chat_endpoint",
            &endpoint.id.to_string(),
            Some(assigned_agent_id),
            None,
            &json!({
                "endpointId": endpoint.id.to_string(),
                "provider": provider,
                "assignedAgentId": assigned_agent_id.to_string(),
            }),
        )
        .await;
    Ok((StatusCode::CREATED, Json(endpoint_json(&endpoint))))
}

async fn get_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    Ok(Json(endpoint_json(&endpoint)))
}

/// executionDefaults patch value: null clears; an object may carry
/// `projectId` (uuid|null) and `workspace` (opaque, stored only).
fn parse_execution_defaults(value: &Value) -> Result<Option<Value>, ApiError> {
    if value.is_null() {
        return Ok(None);
    }
    let map = value
        .as_object()
        .ok_or_else(|| validation("executionDefaults must be an object or null"))?;
    reject_unknown_keys(map, &["projectId", "workspace"])?;
    if let Some(project_id) = map.get("projectId")
        && !project_id.is_null()
    {
        let text = project_id
            .as_str()
            .ok_or_else(|| validation("executionDefaults.projectId must be a UUID"))?;
        Uuid::parse_str(text)
            .map_err(|_| validation("executionDefaults.projectId must be a UUID"))?;
    }
    Ok(Some(value.clone()))
}

async fn patch_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let map = obj(&body)?;
    for deferred in ["slackApp", "slackSetupMethod"] {
        if map.contains_key(deferred) {
            return Err(validation(format!(
                "{deferred} is deferred loud in the bounded chat core"
            )));
        }
    }
    reject_unknown_keys(
        map,
        &[
            "executionDefaults",
            "communicationInstructions",
            "allowDirectMessages",
            "requireAtMention",
            "allowGroupChats",
            "allowUnlinkedPeople",
            "signingSecretId",
            "webhookSecretId",
            "installationId",
        ],
    )?;
    if map.is_empty() {
        return Err(validation("At least one chat endpoint field is required"));
    }
    let mut patch = ChatEndpointUpdate::default();
    if let Some(value) = map.get("executionDefaults") {
        patch.execution_defaults = Some(parse_execution_defaults(value)?);
    }
    if let Some(value) = map.get("communicationInstructions") {
        if endpoint.provider != "slack" {
            return Err(validation(
                "Communication instructions are currently supported for Slack connections",
            ));
        }
        let text = value
            .as_str()
            .ok_or_else(|| validation("communicationInstructions must be a string"))?;
        let trimmed = text.trim();
        if trimmed.chars().count() > 4000 {
            return Err(validation(
                "communicationInstructions must be at most 4000 characters",
            ));
        }
        patch.communication_instructions = Some(trimmed.to_owned());
    }
    for (key, target) in [
        ("allowDirectMessages", &mut patch.allow_direct_messages),
        ("requireAtMention", &mut patch.require_at_mention),
        ("allowGroupChats", &mut patch.allow_group_chats),
        ("allowUnlinkedPeople", &mut patch.allow_unlinked_people),
    ] {
        if let Some(value) = map.get(key) {
            *target = Some(
                value
                    .as_bool()
                    .ok_or_else(|| validation(format!("{key} must be a boolean")))?,
            );
        }
    }
    patch.signing_secret_id = secret_id_patch(map, "signingSecretId")?;
    if let Some(Some(secret_id)) = patch.signing_secret_id {
        validate_company_secret(&state, endpoint.company_id, secret_id, "signingSecretId").await?;
    }
    patch.webhook_secret_id = secret_id_patch(map, "webhookSecretId")?;
    if let Some(Some(secret_id)) = patch.webhook_secret_id {
        validate_company_secret(&state, endpoint.company_id, secret_id, "webhookSecretId").await?;
    }
    if let Some(value) = map.get("installationId") {
        if endpoint.provider != "github" {
            return Err(validation(
                "installationId only applies to GitHub connections",
            ));
        }
        patch.installation_id = Some(match value {
            Value::Null => None,
            Value::String(text) if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) => {
                Some(text.clone())
            }
            _ => {
                return Err(validation(
                    "installationId must be a numeric string or null",
                ));
            }
        });
    }
    let updated = state
        .store
        .update_chat_endpoint(endpoint_id, &patch)
        .await?;
    Ok(Json(endpoint_json(&updated)))
}

// -- setup lifecycle ----------------------------------------------------
//
// Bounded action semantics (upstream `configure` actions; the
// credential-provisioning substrate itself stays deferred loud):
// - configure: binds company-secret ids / installation id only.
// - verify: requires a webhook_verified_at stamp from a real
//   signed challenge (Slack url_verification / GitHub ping);
//   without one it answers 422 — never a fake-verified success.
// - pause/resume/reconnect/remove: status transitions only;
//   reconnect clears the verified stamp (a fresh signed ping is
//   required again). No live provider call is made here.

async fn setup_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let map = obj(&body)?;
    for deferred in ["credentials", "photon"] {
        if map.contains_key(deferred) {
            return Err(validation(format!(
                "{deferred} provisioning is deferred loud in the bounded chat core; bind a company secret via signingSecretId/webhookSecretId (PATCH) or setup-secret"
            )));
        }
    }
    reject_unknown_keys(
        map,
        &[
            "action",
            "signingSecretId",
            "webhookSecretId",
            "installationId",
        ],
    )?;
    let action = required_string(map, "action")?;
    let mut patch = ChatEndpointUpdate::default();
    match action.as_str() {
        "configure" => {
            patch.signing_secret_id = secret_id_patch(map, "signingSecretId")?;
            if let Some(Some(secret_id)) = patch.signing_secret_id {
                validate_company_secret(&state, endpoint.company_id, secret_id, "signingSecretId")
                    .await?;
            }
            patch.webhook_secret_id = secret_id_patch(map, "webhookSecretId")?;
            if let Some(Some(secret_id)) = patch.webhook_secret_id {
                validate_company_secret(&state, endpoint.company_id, secret_id, "webhookSecretId")
                    .await?;
            }
            if let Some(value) = map.get("installationId") {
                if endpoint.provider != "github" {
                    return Err(validation(
                        "installationId only applies to GitHub connections",
                    ));
                }
                patch.installation_id = Some(match value {
                    Value::Null => None,
                    Value::String(text)
                        if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) =>
                    {
                        Some(text.clone())
                    }
                    _ => {
                        return Err(validation(
                            "installationId must be a numeric string or null",
                        ));
                    }
                });
            }
        }
        "verify" => {
            if matches!(endpoint.status.as_str(), "archived" | "revoked") {
                return Err(ApiError::conflict("chat endpoint is not verifiable"));
            }
            if endpoint.webhook_verified_at.is_none() {
                return Err(validation(
                    "webhook not verified: no signed provider challenge observed yet",
                ));
            }
            patch.status = Some("active".to_owned());
            patch.setup_step = Some("complete".to_owned());
            patch.stamp_activated_at = true;
            patch.health_message = Some(Some(match endpoint.provider.as_str() {
                "slack" => "Slack Events Request URL verified".to_owned(),
                "github" => "GitHub webhook verified".to_owned(),
                other => format!("{other} webhook verified"),
            }));
        }
        "pause" => {
            if endpoint.status == "archived" {
                return Err(ApiError::conflict("chat endpoint is archived"));
            }
            patch.status = Some("paused".to_owned());
        }
        "resume" => {
            if matches!(endpoint.status.as_str(), "archived" | "revoked") {
                return Err(ApiError::conflict("chat endpoint cannot be resumed"));
            }
            patch.status = Some(
                if endpoint.webhook_verified_at.is_some() {
                    "active"
                } else {
                    "verifying"
                }
                .to_owned(),
            );
            patch.stamp_activated_at = endpoint.webhook_verified_at.is_some();
        }
        "reconnect" => {
            if endpoint.status == "archived" {
                return Err(ApiError::conflict("chat endpoint is archived"));
            }
            patch.status = Some("verifying".to_owned());
            patch.clear_webhook_verified_at = true;
        }
        "remove" => {
            patch.status = Some("archived".to_owned());
        }
        other => {
            return Err(validation(format!(
                "invalid action {other:?}; expected configure, verify, pause, resume, reconnect or remove"
            )));
        }
    }
    let updated = state
        .store
        .update_chat_endpoint(endpoint_id, &patch)
        .await?;
    Ok(Json(endpoint_json(&updated)))
}

/// Generate the provider ingress secret once (upstream
/// `setup-secret`, GitHub-scoped; bounded core also serves Slack
/// signing secrets the same way). Board-only. The plaintext is
/// returned exactly once in the 201 body and stored only as an
/// encrypted company secret bound to the endpoint.
async fn generate_setup_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    actor.require_board()?;
    let secret_field = match endpoint.provider.as_str() {
        "slack" => "signingSecret",
        "github" => "webhookSecret",
        other => {
            return Err(validation(format!(
                "setup-secret generation is deferred loud for provider {other}; bind a company secret instead"
            )));
        }
    };
    if endpoint.status == "archived" {
        return Err(ApiError::conflict("chat endpoint is archived"));
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let plaintext = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let ciphertext = global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?
        .encrypt(&endpoint.company_id.to_string(), &plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let secret_name = format!("chat-{}-ingress", endpoint.id);
    let secret_id = match state
        .store
        .get_secret_by_name(endpoint.company_id, &secret_name, "company")
        .await?
    {
        Some(existing) => {
            state
                .store
                .update_secret_ciphertext(existing.id, &ciphertext)
                .await?;
            existing.id
        }
        None => {
            state
                .store
                .create_secret(
                    endpoint.company_id,
                    &secret_name,
                    "company",
                    &ciphertext,
                    board_user_id(&actor).as_deref(),
                )
                .await?
        }
    };
    let mut patch = ChatEndpointUpdate::default();
    if endpoint.provider == "slack" {
        patch.signing_secret_id = Some(Some(secret_id));
    } else {
        patch.webhook_secret_id = Some(Some(secret_id));
    }
    state
        .store
        .update_chat_endpoint(endpoint_id, &patch)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ secret_field: plaintext })),
    ))
}

async fn list_chat_conversations(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    let conversations = state.store.list_chat_conversations(endpoint.id).await?;
    Ok(Json(Value::Array(conversations)))
}

/// `GET /api/issues/{id}/chat-binding`: the newest conversation
/// summary for an issue, or JSON null. A missing issue answers
/// null (never 404), mirroring upstream `getIssueBinding`.
async fn get_issue_chat_binding(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    if matches!(actor, Actor::None) {
        return Err(ApiError::unauthorized("authentication required"));
    }
    let issue_id = Uuid::parse_str(&id).map_err(|_| validation("Task ID must be a UUID"))?;
    let issue = match state.store.get_issue(issue_id).await {
        Ok(issue) => issue,
        Err(paperclip_db::StoreError::NotFound(_)) => return Ok(Json(Value::Null)),
        Err(err) => return Err(ApiError::from(err)),
    };
    let Some(conversation) = state
        .store
        .get_chat_conversation_for_issue(issue.id)
        .await?
    else {
        return Ok(Json(Value::Null));
    };
    let endpoint_id_text = conversation
        .get("endpointId")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let endpoint_id = Uuid::parse_str(&endpoint_id_text)
        .map_err(|_| ApiError::internal("chat conversation row missing endpointId"))?;
    let endpoint = state.store.get_chat_endpoint(endpoint_id).await?;
    actor.require_company(endpoint.company_id)?;
    Ok(Json(json!({
        "endpointId": endpoint.id.to_string(),
        "provider": endpoint.provider,
        "botLabel": endpoint.bot_display_name,
        "externalLabel": conversation.get("externalLabel").cloned().unwrap_or(Value::Null),
        "externalUrl": conversation.get("externalUrl").cloned().unwrap_or(Value::Null),
        "conversationId": conversation.get("id").cloned().unwrap_or(Value::Null),
        "publicationState": Value::Null,
        "assignedAgentLocked": true,
    })))
}

/// Outbound publication creation is DEFERRED LOUD in the bounded
/// core: the endpoint/conversation must exist (404 otherwise),
/// then every well-formed request answers 422 and sends nothing.
async fn create_chat_publication_deferred(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, conversation_id)): Path<(String, String)>,
    Json(_body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    actor.require_board()?;
    let conversation_uuid = path_uuid(&conversation_id)?;
    let conversation = state
        .store
        .get_chat_conversation(conversation_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("chat conversation not found"))?;
    let owner = conversation
        .get("endpointId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok());
    if owner != Some(endpoint.id) {
        return Err(ApiError::not_found("chat conversation not found"));
    }
    Err(validation(
        "outbound chat delivery is deferred loud in the bounded core; no message was sent",
    ))
}

// -- signed provider ingress ---------------------------------------------
//
// Order mirrors upstream `chatWebhookRoutes` + `handleWebhook`:
// body cap (before routing) -> per-publicId rate limit -> provider
// gate -> endpoint resolve/fences -> provider signature verify ->
// normalize -> durable dedupe -> conversation admit. Signature
// schemes are pinned to upstream bodies:
// - Slack: `v0=` + hex(HMAC-SHA256(secret, "v0:{ts}:" + rawBody)),
//   `x-slack-request-timestamp` within 300s, timing-safe compare
//   (`slack/callback-verification.ts` `slackRequestSignatureIsValid`).
// - GitHub: `sha256=` + hex(HMAC-SHA256(secret, rawBody)) in
//   `x-hub-signature-256`, timing-safe compare
//   (`github/webhook-ingress.ts` `githubSignatureIsValid`).

/// Client IP for rate-limit buckets: the `ConnectInfo` peer when
/// wired, else `unknown` (routes_auth precedent; forwarded headers
/// are never trusted for this bucket).
struct ClientIp(String);

impl<S> axum::extract::FromRequestParts<S> for ClientIp
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(ClientIp(
            parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|ConnectInfo(peer)| peer.ip().to_string())
                .unwrap_or_else(|| "unknown".to_owned()),
        ))
    }
}

struct RateWindow {
    start: Instant,
    count: u32,
}

/// Bucket map plus sweep stamp (Phase 13 C3): without the
/// sweep, the `publicId:peer` key space grew without bound
/// (every distinct sprayed publicId left a permanent entry).
struct RateLimiter {
    last_sweep: Instant,
    buckets: HashMap<String, RateWindow>,
}

fn rate_limiter() -> &'static Mutex<RateLimiter> {
    static LIMITER: OnceLock<Mutex<RateLimiter>> = OnceLock::new();
    LIMITER.get_or_init(|| {
        Mutex::new(RateLimiter {
            last_sweep: Instant::now(),
            buckets: HashMap::new(),
        })
    })
}

fn elapsed_since(now: Instant, then: Instant) -> Duration {
    now.checked_duration_since(then).unwrap_or_default()
}

/// Fixed-window consume. Returns (allowed, remaining,
/// retry_after_secs). When the sweep window has elapsed,
/// buckets whose current window expired are evicted before
/// consuming, bounding the map under key spray.
fn consume_rate_limit(
    limiter: &mut RateLimiter,
    key: &str,
    now: Instant,
    max: u32,
    window: Duration,
) -> (bool, u32, u64) {
    if elapsed_since(now, limiter.last_sweep) >= window {
        limiter
            .buckets
            .retain(|_, entry| elapsed_since(now, entry.start) < window);
        limiter.last_sweep = now;
    }
    let entry = limiter.buckets.entry(key.to_owned()).or_insert(RateWindow {
        start: now,
        count: 0,
    });
    if elapsed_since(now, entry.start) >= window {
        entry.start = now;
        entry.count = 0;
    }
    entry.count = entry.count.saturating_add(1);
    let allowed = entry.count <= max;
    let remaining = max.saturating_sub(entry.count);
    let elapsed = elapsed_since(now, entry.start).as_secs();
    let retry_after = window.as_secs().saturating_sub(elapsed).max(1);
    (allowed, remaining, retry_after)
}

fn hmac_sha256_hex(secret: &[u8], parts: &[&[u8]]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).expect("HMAC accepts keys of any length");
    for part in parts {
        mac.update(part);
    }
    let digest = mac.finalize().into_bytes();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

fn slack_signature_valid(
    secret: &str,
    timestamp: &str,
    signature: &str,
    body: &[u8],
    now_unix_sec: i64,
) -> bool {
    let Ok(ts) = timestamp.trim().parse::<i64>() else {
        return false;
    };
    if (now_unix_sec - ts).abs() > SLACK_TIMESTAMP_SKEW_SEC {
        return false;
    }
    let expected = format!(
        "v0={}",
        hmac_sha256_hex(
            secret.as_bytes(),
            &[b"v0:", ts.to_string().as_bytes(), b":", body],
        )
    );
    signature.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn github_signature_valid(secret: &str, body: &[u8], provided: &str) -> bool {
    let expected = format!("sha256={}", hmac_sha256_hex(secret.as_bytes(), &[body]));
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

fn header_str(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// Decrypt the endpoint's bound ingress secret. Any missing row,
/// cross-company row, or decrypt failure resolves to `None` (the
/// caller answers the provider's uniform refusal; no oracle).
async fn ingress_plaintext(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    secret_id: Option<Uuid>,
) -> Option<String> {
    let secret_id = secret_id?;
    let row = state.store.get_secret(secret_id).await.ok()??;
    if row.company_id != endpoint.company_id {
        return None;
    }
    let provider = global_provider(&state.config).ok()?;
    provider
        .decrypt(&endpoint.company_id.to_string(), &row.ciphertext)
        .ok()
}

fn error_reply(status: StatusCode, message: &str) -> WebhookReply {
    WebhookReply::Json(status, json!({ "error": message }))
}

fn store_failure(err: paperclip_db::StoreError) -> WebhookReply {
    tracing::error!(error = %err, "chat webhook store error");
    error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
}

enum WebhookReply {
    Json(StatusCode, Value),
    Text(StatusCode, String),
}

impl WebhookReply {
    fn into_response(self) -> Response {
        match self {
            Self::Json(status, value) => (status, Json(value)).into_response(),
            Self::Text(status, text) => (status, text).into_response(),
        }
    }
}

fn ignored_reply() -> WebhookReply {
    WebhookReply::Text(StatusCode::OK, "ignored".to_owned())
}

/// Message admission is open only in active/verifying statuses
/// (bounded fence; challenge events are exempt upstream too).
fn admission_open(status: &str) -> bool {
    matches!(status, "active" | "verifying")
}

fn value_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn value_id_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

/// First line, trimmed, capped at `max_chars` Unicode chars.
fn title_excerpt(text: &str, max_chars: usize) -> String {
    let first = text.lines().next().unwrap_or_default().trim();
    first.chars().take(max_chars).collect()
}

struct NormalizedMessage {
    provider_event_id: String,
    external_user_id: String,
    text: String,
    external_conversation_id: String,
    external_thread_id: String,
    external_label: String,
    provider_url: Option<String>,
    is_direct_message: bool,
    provider_message_id: String,
    issue_title: String,
}

/// Thread mapping + admit: reuse the active conversation for
/// (endpoint, external conversation, external thread), else open
/// the next session generation with a fresh issue assigned to the
/// endpoint agent. Every admitted message also lands as a comment
/// authored `chat:{provider}:{external_user}`, stamped low-trust
/// quarantined (unlinked external guest; see module header).
async fn admit_message(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    delivery_id: Uuid,
    message: &NormalizedMessage,
) -> Result<(Uuid, Uuid, Uuid), WebhookReply> {
    let max_generation = state
        .store
        .max_chat_session_generation(
            endpoint.id,
            &message.external_conversation_id,
            &message.external_thread_id,
        )
        .await
        .map_err(store_failure)?;
    let mut generation = if max_generation == 0 {
        1
    } else {
        max_generation
    };
    let existing = if max_generation == 0 {
        None
    } else {
        state
            .store
            .get_chat_conversation_by_thread(
                endpoint.id,
                &message.external_conversation_id,
                &message.external_thread_id,
                generation,
            )
            .await
            .map_err(store_failure)?
    };
    if let Some(conversation) = &existing {
        let state_text = conversation
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("active");
        if matches!(state_text, "active" | "waiting") {
            // Reuse: fall through with the existing rows.
            let conversation_id = conversation
                .get("id")
                .and_then(Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok())
                .ok_or_else(|| {
                    error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                })?;
            let issue_id = conversation
                .get("issueId")
                .and_then(Value::as_str)
                .and_then(|text| Uuid::parse_str(text).ok())
                .ok_or_else(|| {
                    error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                })?;
            return finish_admission(
                state,
                endpoint,
                delivery_id,
                message,
                conversation_id,
                issue_id,
            )
            .await;
        }
        generation = max_generation + 1;
    }
    let issue = state
        .store
        .create_issue(
            endpoint.company_id,
            NewIssue {
                project_id: None,
                goal_id: None,
                parent_id: None,
                title: message.issue_title.clone(),
                description: Some(message.text.clone()),
                priority: IssuePriority::Medium,
                assignee_agent_id: Some(endpoint.assigned_agent_id),
                assignee_user_id: None,
                blocked_by_issue_ids: vec![],
            },
        )
        .await
        .map_err(store_failure)?;
    let conversation = state
        .store
        .create_chat_conversation(
            endpoint.company_id,
            endpoint.id,
            issue.id,
            &message.external_conversation_id,
            &message.external_thread_id,
            generation,
            &message.external_label,
            message.provider_url.as_deref(),
            message.is_direct_message,
        )
        .await
        .map_err(store_failure)?;
    let conversation_id = conversation
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error"))?;
    finish_admission(
        state,
        endpoint,
        delivery_id,
        message,
        conversation_id,
        issue.id,
    )
    .await
}

async fn finish_admission(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    delivery_id: Uuid,
    message: &NormalizedMessage,
    conversation_id: Uuid,
    issue_id: Uuid,
) -> Result<(Uuid, Uuid, Uuid), WebhookReply> {
    let author_user = format!("chat:{}:{}", endpoint.provider, message.external_user_id);
    // All bounded-core ingress is unlinked external guests: stamp
    // quarantined low-trust so readers/funnels never treat the
    // body as trusted-equivalent (null read as trusted before).
    let source_trust =
        build_low_trust_source_trust(issue_id, None, Some(endpoint.assigned_agent_id));
    let comment_id = state
        .store
        .create_comment(
            endpoint.company_id,
            issue_id,
            None,
            Some(&author_user),
            None,
            &message.text,
            Some(&message.provider_event_id),
            Some(&source_trust),
        )
        .await
        .map_err(store_failure)?;
    state
        .store
        .create_chat_message_link(
            endpoint.company_id,
            endpoint.id,
            conversation_id,
            Some(delivery_id),
            Some(comment_id),
            &message.provider_message_id,
            "inbound",
        )
        .await
        .map_err(store_failure)?;
    state
        .store
        .complete_chat_delivery(delivery_id, Some(conversation_id), "processed", None)
        .await
        .map_err(store_failure)?;
    let touch = ChatEndpointUpdate {
        touch_last_event_at: true,
        ..ChatEndpointUpdate::default()
    };
    let _ = state.store.update_chat_endpoint(endpoint.id, &touch).await;
    let _ = state
        .store
        .log_activity(
            endpoint.company_id,
            "system",
            &format!("{}-webhook", endpoint.provider),
            "chat_endpoint.message_received",
            "chat_endpoint",
            &endpoint.id.to_string(),
            Some(endpoint.assigned_agent_id),
            None,
            &json!({
                "endpointId": endpoint.id.to_string(),
                "provider": endpoint.provider,
                "issueId": issue_id.to_string(),
                "commentId": comment_id.to_string(),
                "providerEventId": message.provider_event_id,
            }),
        )
        .await;
    Ok((conversation_id, issue_id, comment_id))
}

fn slack_workspace_id(body: &Value) -> Option<String> {
    if let Some(team_id) = value_str(body, "team_id") {
        return Some(team_id.to_owned());
    }
    if let Some(team) = body.get("team")
        && let Some(id) = value_str(team, "id")
    {
        return Some(id.to_owned());
    }
    value_str(body, "enterprise_id").map(str::to_owned)
}

fn slack_workspace_fenced(endpoint: &ChatEndpointRow, body: &Value) -> bool {
    match (&endpoint.provider_account_id, slack_workspace_id(body)) {
        (Some(bound), Some(seen)) => bound != &seen,
        _ => false,
    }
}

async fn insert_delivery(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    provider_event_id: &str,
    event_kind: &str,
    normalized_event: Value,
) -> Result<(Value, bool), WebhookReply> {
    state
        .store
        .insert_chat_delivery(
            endpoint.company_id,
            endpoint.id,
            provider_event_id,
            provider_event_id,
            event_kind,
            &normalized_event,
        )
        .await
        .map_err(store_failure)
}

fn delivery_id_of(delivery: &Value) -> Option<Uuid> {
    delivery
        .get("id")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
}

async fn handle_slack(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    headers: &HeaderMap,
    body: &[u8],
) -> WebhookReply {
    let Some(secret) = ingress_plaintext(state, endpoint, endpoint.signing_secret_id).await else {
        return error_reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "Slack signing secret is not ready yet",
        );
    };
    let timestamp = header_str(headers, "x-slack-request-timestamp").unwrap_or_default();
    let signature = header_str(headers, "x-slack-signature").unwrap_or_default();
    let now_unix = paperclip_domain::now().unix_timestamp();
    if !slack_signature_valid(&secret, &timestamp, &signature, body, now_unix) {
        return error_reply(StatusCode::UNAUTHORIZED, "Invalid signature");
    }
    let content_type = header_str(headers, "content-type").unwrap_or_default();
    if !content_type.to_ascii_lowercase().contains("json") {
        // Form-encoded interactive/slash payloads: signature held,
        // payload admission deferred loud in docs (no row).
        return ignored_reply();
    }
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return error_reply(StatusCode::BAD_REQUEST, "Invalid JSON"),
    };
    match value_str(&parsed, "type") {
        Some("url_verification") => {
            let Some(challenge) = value_str(&parsed, "challenge") else {
                return error_reply(StatusCode::BAD_REQUEST, "Invalid url_verification");
            };
            if slack_workspace_fenced(endpoint, &parsed) {
                return ignored_reply();
            }
            let patch = ChatEndpointUpdate {
                stamp_webhook_verified_at: true,
                health_message: Some(Some("Slack Events Request URL verified".to_owned())),
                ..ChatEndpointUpdate::default()
            };
            if let Err(err) = state.store.update_chat_endpoint(endpoint.id, &patch).await {
                return store_failure(err);
            }
            WebhookReply::Json(StatusCode::OK, json!({ "challenge": challenge }))
        }
        Some("event_callback") => {
            if slack_workspace_fenced(endpoint, &parsed) {
                return ignored_reply();
            }
            let Some(event) = parsed.get("event") else {
                return ignored_reply();
            };
            let event_type = value_str(event, "type").unwrap_or_default();
            if !matches!(event_type, "message" | "app_mention") {
                return ignored_reply();
            }
            // Edits/deletes/joins and bot echoes never admit.
            if event
                .get("subtype")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                return ignored_reply();
            }
            if event.get("bot_id").is_some() {
                return ignored_reply();
            }
            let Some(text) = value_str(event, "text") else {
                return ignored_reply();
            };
            if text.trim().is_empty() {
                return ignored_reply();
            }
            let (Some(channel), Some(ts)) = (value_str(event, "channel"), value_str(event, "ts"))
            else {
                return ignored_reply();
            };
            if !admission_open(&endpoint.status) {
                return ignored_reply();
            }
            let user = value_str(event, "user").unwrap_or("unknown").to_owned();
            let provider_event_id = value_str(event, "event_id")
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| ts.to_owned());
            let thread = value_str(event, "thread_ts")
                .filter(|s| !s.is_empty())
                .unwrap_or(ts)
                .to_owned();
            let is_dm = channel.starts_with('D');
            let message = NormalizedMessage {
                provider_event_id: provider_event_id.clone(),
                external_user_id: user,
                text: text.to_owned(),
                external_conversation_id: channel.to_owned(),
                external_thread_id: thread,
                external_label: channel.to_owned(),
                provider_url: None,
                is_direct_message: is_dm,
                provider_message_id: ts.to_owned(),
                issue_title: format!("Chat {channel}: {}", title_excerpt(text, 80)),
            };
            let normalized = json!({
                "providerEventId": message.provider_event_id,
                "externalUserId": message.external_user_id,
                "text": message.text,
                "externalConversationId": message.external_conversation_id,
                "externalThreadId": message.external_thread_id,
                "providerMessageId": message.provider_message_id,
            });
            let (delivery, inserted) =
                match insert_delivery(state, endpoint, &provider_event_id, "message", normalized)
                    .await
                {
                    Ok(pair) => pair,
                    Err(reply) => return reply,
                };
            let Some(delivery_id) = delivery_id_of(&delivery) else {
                return error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            if !inserted {
                return WebhookReply::Json(
                    StatusCode::OK,
                    json!({ "deliveryId": delivery_id.to_string(), "deduplicated": true }),
                );
            }
            // Bounded mention gate (only knob enforced at admission):
            // when required, non-DM text must mention the bot.
            // Fail-closed (contract ADJ-3): an unknown bot id
            // filters exactly like a known bot that was not
            // mentioned -- the id is server-written identity
            // with no HTTP writer, so admitting on `None` would
            // silently disable the knob. DM/group/unlinked
            // gates are deferred.
            let mention_satisfied = endpoint
                .bot_external_id
                .as_ref()
                .is_some_and(|bot| text.contains(&format!("<@{bot}>")));
            if endpoint.require_at_mention && !is_dm && !mention_satisfied {
                let _ = state
                    .store
                    .complete_chat_delivery(delivery_id, None, "filtered", None)
                    .await;
                return ignored_reply();
            }
            match admit_message(state, endpoint, delivery_id, &message).await {
                Ok((conversation_id, issue_id, comment_id)) => WebhookReply::Json(
                    StatusCode::ACCEPTED,
                    json!({
                        "deliveryId": delivery_id.to_string(),
                        "conversationId": conversation_id.to_string(),
                        "issueId": issue_id.to_string(),
                        "commentId": comment_id.to_string(),
                        "deduplicated": false,
                    }),
                ),
                Err(reply) => reply,
            }
        }
        _ => ignored_reply(),
    }
}

async fn handle_github(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    headers: &HeaderMap,
    body: &[u8],
) -> WebhookReply {
    let Some(secret) = ingress_plaintext(state, endpoint, endpoint.webhook_secret_id).await else {
        return error_reply(StatusCode::UNAUTHORIZED, "Invalid signature");
    };
    let signature = header_str(headers, "x-hub-signature-256").unwrap_or_default();
    if !github_signature_valid(&secret, body, &signature) {
        return error_reply(StatusCode::UNAUTHORIZED, "Invalid signature");
    }
    let event_type = header_str(headers, "x-github-event")
        .unwrap_or_default()
        .trim()
        .to_owned();
    let delivery_header = header_str(headers, "x-github-delivery").unwrap_or_default();
    if event_type == "ping" {
        let patch = ChatEndpointUpdate {
            stamp_webhook_verified_at: true,
            health_message: Some(Some("GitHub webhook verified".to_owned())),
            ..ChatEndpointUpdate::default()
        };
        if let Err(err) = state.store.update_chat_endpoint(endpoint.id, &patch).await {
            return store_failure(err);
        }
        return WebhookReply::Text(StatusCode::OK, "pong".to_owned());
    }
    let parsed: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return error_reply(StatusCode::BAD_REQUEST, "Invalid JSON"),
    };
    // Bound-installation fence: foreign signed traffic for another
    // installation is acknowledged without admission.
    if let Some(bound) = &endpoint.installation_id
        && event_type != "installation"
        && let Some(installation) = parsed.get("installation")
        && let Some(seen) = installation.get("id").and_then(value_id_string)
        && seen != *bound
    {
        return ignored_reply();
    }
    match event_type.as_str() {
        "installation" | "installation_repositories" => {
            if !admission_open(&endpoint.status) {
                return ignored_reply();
            }
            let installation_id = parsed
                .get("installation")
                .and_then(|v| v.get("id"))
                .and_then(value_id_string);
            let provider_event_id = if !delivery_header.trim().is_empty() {
                delivery_header.trim().to_owned()
            } else {
                format!(
                    "github:{event_type}:{}",
                    installation_id.clone().unwrap_or_default()
                )
            };
            let normalized = json!({
                "providerEventId": provider_event_id,
                "installationId": installation_id,
                "eventType": event_type,
            });
            let (delivery, inserted) = match insert_delivery(
                state,
                endpoint,
                &provider_event_id,
                "installation",
                normalized,
            )
            .await
            {
                Ok(pair) => pair,
                Err(reply) => return reply,
            };
            let Some(delivery_id) = delivery_id_of(&delivery) else {
                return error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            if !inserted {
                return WebhookReply::Json(
                    StatusCode::OK,
                    json!({ "deliveryId": delivery_id.to_string(), "deduplicated": true }),
                );
            }
            if let Err(err) = state
                .store
                .complete_chat_delivery(delivery_id, None, "processed", None)
                .await
            {
                return store_failure(err);
            }
            WebhookReply::Json(
                StatusCode::ACCEPTED,
                json!({
                    "deliveryId": delivery_id.to_string(),
                    "deduplicated": false,
                    "lifecycle": true,
                }),
            )
        }
        "issue_comment" => {
            if value_str(&parsed, "action") != Some("created") {
                return ignored_reply();
            }
            let Some(comment) = parsed.get("comment") else {
                return ignored_reply();
            };
            let Some(text) = value_str(comment, "body") else {
                return ignored_reply();
            };
            if text.trim().is_empty() {
                return ignored_reply();
            }
            let (Some(issue), Some(repository)) = (parsed.get("issue"), parsed.get("repository"))
            else {
                return ignored_reply();
            };
            let (Some(number), Some(repo)) = (
                issue.get("number").and_then(value_id_string),
                value_str(repository, "full_name"),
            ) else {
                return ignored_reply();
            };
            if !admission_open(&endpoint.status) {
                return ignored_reply();
            }
            let comment_id_text = comment
                .get("id")
                .and_then(value_id_string)
                .unwrap_or_else(|| number.clone());
            let provider_event_id = if !delivery_header.trim().is_empty() {
                delivery_header.trim().to_owned()
            } else {
                format!("comment:{comment_id_text}")
            };
            let user = comment
                .get("user")
                .and_then(|v| value_str(v, "login"))
                .unwrap_or("unknown")
                .to_owned();
            let issue_title = value_str(issue, "title").unwrap_or("").to_owned();
            let message = NormalizedMessage {
                provider_event_id: provider_event_id.clone(),
                external_user_id: user,
                text: text.to_owned(),
                external_conversation_id: repo.to_owned(),
                external_thread_id: number.clone(),
                external_label: repo.to_owned(),
                provider_url: value_str(comment, "html_url").map(str::to_owned),
                is_direct_message: false,
                provider_message_id: comment_id_text,
                issue_title: format!("{repo} #{number}: {}", title_excerpt(&issue_title, 80)),
            };
            let normalized = json!({
                "providerEventId": message.provider_event_id,
                "externalUserId": message.external_user_id,
                "text": message.text,
                "externalConversationId": message.external_conversation_id,
                "externalThreadId": message.external_thread_id,
                "providerMessageId": message.provider_message_id,
            });
            let (delivery, inserted) =
                match insert_delivery(state, endpoint, &provider_event_id, "message", normalized)
                    .await
                {
                    Ok(pair) => pair,
                    Err(reply) => return reply,
                };
            let Some(delivery_id) = delivery_id_of(&delivery) else {
                return error_reply(StatusCode::INTERNAL_SERVER_ERROR, "internal server error");
            };
            if !inserted {
                return WebhookReply::Json(
                    StatusCode::OK,
                    json!({ "deliveryId": delivery_id.to_string(), "deduplicated": true }),
                );
            }
            match admit_message(state, endpoint, delivery_id, &message).await {
                Ok((conversation_id, issue_id, comment_id)) => WebhookReply::Json(
                    StatusCode::ACCEPTED,
                    json!({
                        "deliveryId": delivery_id.to_string(),
                        "conversationId": conversation_id.to_string(),
                        "issueId": issue_id.to_string(),
                        "commentId": comment_id.to_string(),
                        "deduplicated": false,
                    }),
                ),
                Err(reply) => reply,
            }
        }
        // Other signed GitHub event kinds (issues, pull requests,
        // reviews) are deferred loud in docs: acknowledged here,
        // admitted nowhere (no row, no issue).
        _ => ignored_reply(),
    }
}

/// `POST /api/chat-webhooks/{publicId}/{provider}` — provider-
/// authenticated ingress mounted outside the actor guard (the
/// handler is the auth boundary). Raw bytes are verified before
/// any parse; <=1 MiB; 600 req/min per publicId+peer.
async fn chat_webhook_ingress(
    State(state): State<AppState>,
    Path((public_id, provider)): Path<(String, String)>,
    peer: ClientIp,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.len() > CHAT_WEBHOOK_BODY_LIMIT_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({
                "error": "Chat webhook request body is too large",
                "code": "chat_webhook_body_too_large",
                "details": { "maxBytes": CHAT_WEBHOOK_BODY_LIMIT_BYTES },
            })),
        )
            .into_response();
    }
    let peer_key = peer.0;
    let (allowed, remaining, retry_after) = {
        let mut limiter = rate_limiter().lock().expect("rate limiter mutex");
        consume_rate_limit(
            &mut limiter,
            &format!("{public_id}:{peer_key}"),
            Instant::now(),
            CHAT_WEBHOOK_RATE_LIMIT_MAX,
            CHAT_WEBHOOK_RATE_LIMIT_WINDOW,
        )
    };
    let mut rate_headers: Vec<(axum::http::HeaderName, String)> = vec![
        (
            axum::http::header::HeaderName::from_static("x-ratelimit-limit"),
            CHAT_WEBHOOK_RATE_LIMIT_MAX.to_string(),
        ),
        (
            axum::http::header::HeaderName::from_static("x-ratelimit-remaining"),
            remaining.to_string(),
        ),
    ];
    if !allowed {
        rate_headers.push((axum::http::header::RETRY_AFTER, retry_after.to_string()));
        let mut response = (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "Too many chat webhook requests",
                "details": { "retryAfterSeconds": retry_after },
            })),
        )
            .into_response();
        for (name, value) in rate_headers {
            response
                .headers_mut()
                .insert(name, value.parse().expect("header value"));
        }
        return response;
    }
    let reply = ingress_dispatch(&state, &public_id, &provider, &headers, &body).await;
    let mut response = reply.into_response();
    for (name, value) in rate_headers {
        response
            .headers_mut()
            .insert(name, value.parse().expect("header value"));
    }
    response
}

async fn ingress_dispatch(
    state: &AppState,
    public_id: &str,
    provider: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> WebhookReply {
    if !CHAT_PROVIDERS.contains(&provider) || matches!(provider, "agentmail" | "speko") {
        return error_reply(StatusCode::BAD_REQUEST, "Unsupported chat provider");
    }
    let endpoint = match state
        .store
        .get_chat_endpoint_by_public(provider, public_id)
        .await
    {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => {
            return error_reply(StatusCode::NOT_FOUND, "Chat endpoint not found");
        }
        Err(err) => return store_failure(err),
    };
    // Archived/revoked fences answer the same 404 as unknown ids
    // (bounded: GitHub revoked-installation recovery deferred).
    if matches!(endpoint.status.as_str(), "archived" | "revoked") {
        return error_reply(StatusCode::NOT_FOUND, "Chat endpoint not found");
    }
    // Paused fence (contract ADJ-4 parity): upstream answers
    // paused endpoints pre-verification with 200 ignored (a
    // durable fence against provider retry storms,
    // `services/chat-channels.ts:3011-3017`), regardless of
    // signature or provider. The verify-first variant is
    // decision D13-6 only, not landed here.
    if endpoint.status == "paused" {
        return ignored_reply();
    }
    match provider {
        "slack" => handle_slack(state, &endpoint, headers, body).await,
        "github" => handle_github(state, &endpoint, headers, body).await,
        other => error_reply(
            StatusCode::UNPROCESSABLE_ENTITY,
            &format!("chat ingress for provider {other} is deferred loud; no message admitted"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_limiter(start: Instant) -> RateLimiter {
        RateLimiter {
            last_sweep: start,
            buckets: HashMap::new(),
        }
    }

    #[test]
    fn rate_limit_window_and_retry() {
        let start = Instant::now();
        let window = Duration::from_secs(60);
        let mut limiter = test_limiter(start);
        let (allowed, remaining, retry) = consume_rate_limit(&mut limiter, "k", start, 1, window);
        assert!(allowed);
        assert_eq!(remaining, 0);
        assert_eq!(retry, 60);
        let (allowed, _, retry) =
            consume_rate_limit(&mut limiter, "k", start + Duration::from_secs(1), 1, window);
        assert!(!allowed);
        assert_eq!(retry, 59);
        let (allowed, _, _) = consume_rate_limit(
            &mut limiter,
            "other",
            start + Duration::from_secs(1),
            1,
            window,
        );
        assert!(allowed);
        let (allowed, _, _) = consume_rate_limit(
            &mut limiter,
            "k",
            start + Duration::from_secs(60),
            1,
            window,
        );
        assert!(allowed);
    }

    #[test]
    fn rate_limit_evicts_aged_buckets_on_sweep() {
        let start = Instant::now();
        let window = Duration::from_secs(60);
        let mut limiter = test_limiter(start);
        // Aged key at t0, hot key at t0+50s.
        let _ = consume_rate_limit(&mut limiter, "old", start, 10, window);
        let _ = consume_rate_limit(
            &mut limiter,
            "hot",
            start + Duration::from_secs(50),
            10,
            window,
        );
        assert_eq!(limiter.buckets.len(), 2);
        // First consume at/after the sweep window evicts the
        // expired `old` bucket but retains the still-live `hot`
        // one (its count continues instead of resetting).
        let (allowed, remaining, _) = consume_rate_limit(
            &mut limiter,
            "hot",
            start + Duration::from_secs(61),
            10,
            window,
        );
        assert!(allowed);
        assert_eq!(remaining, 8);
        assert!(!limiter.buckets.contains_key("old"));
        assert_eq!(limiter.buckets.len(), 1);
        // Sprayed one-window keys stay bounded: a burst of fresh
        // keys, then a consume past the next window, leaves only
        // live buckets behind.
        for index in 0..50 {
            let _ = consume_rate_limit(
                &mut limiter,
                &format!("spray{index}"),
                start + Duration::from_secs(61),
                10,
                window,
            );
        }
        assert_eq!(limiter.buckets.len(), 51);
        let _ = consume_rate_limit(
            &mut limiter,
            "fresh",
            start + Duration::from_secs(122),
            10,
            window,
        );
        assert_eq!(limiter.buckets.len(), 1);
        assert!(limiter.buckets.contains_key("fresh"));
    }

    #[test]
    fn slack_signature_scheme() {
        let body = br#"{"type":"url_verification"}"#;
        let ts = "1700000000";
        let sig = format!(
            "v0={}",
            hmac_sha256_hex(b"s3cret", &[b"v0:", ts.as_bytes(), b":", body])
        );
        assert!(slack_signature_valid(
            "s3cret",
            ts,
            &sig,
            body,
            1_700_000_100
        ));
        assert!(!slack_signature_valid(
            "s3cret",
            ts,
            &sig,
            b"tampered",
            1_700_000_100
        ));
        assert!(!slack_signature_valid(
            "wrong",
            ts,
            &sig,
            body,
            1_700_000_100
        ));
        // Skew boundary: exactly 300s passes, 301s refuses.
        assert!(slack_signature_valid(
            "s3cret",
            ts,
            &sig,
            body,
            1_700_000_300
        ));
        assert!(!slack_signature_valid(
            "s3cret",
            ts,
            &sig,
            body,
            1_700_000_301
        ));
        assert!(!slack_signature_valid(
            "s3cret",
            "bogus",
            &sig,
            body,
            1_700_000_100
        ));
    }

    #[test]
    fn github_signature_scheme() {
        let body = br#"{"zen":"hi"}"#;
        let sig = format!("sha256={}", hmac_sha256_hex(b"whsec", &[body]));
        assert!(github_signature_valid("whsec", body, &sig));
        assert!(!github_signature_valid("whsec", b"other", &sig));
        assert!(!github_signature_valid(
            "whsec",
            body,
            sig.trim_start_matches("sha256=")
        ));
        assert!(!github_signature_valid("whsec", body, ""));
    }
}
