//! Chat channel endpoints + signed provider ingress — Phase 12
//! lane R1 bounded core (inventory slice
//! `chat-channels-management-core`, 58 routes upstream).
//!
//! Bounded core shipped here:
//! - Endpoint CRUD subset: list/create/get/PATCH under the
//!   upstream paths, plus setup actions (configure/verify/
//!   pause/resume/reconnect/remove), setup-secret generation,
//!   conversation list, and issue chat-binding.
//! - Chat foundation (Phase 23 E1, migration 0047): endpoint
//!   resources GET/PUT, external-principals list, and the
//!   identity-link lifecycle (link-intent/link/confirm/preview/
//!   request-access) over `chat_endpoint_resources`,
//!   `chat_external_principals`, and `chat_identity_links`.
//! - Setup-test lifecycle (Phase 26 C1, contract E26-5/E26-6,
//!   migration 0049): `POST {id}/finish` (bounded
//!   optional-conversation-test branch) and
//!   `GET {id}/test-status`; the configure setup action stamps
//!   `test_started_at`. `POST {id}/test`
//!   and `GET {id}/activity` are in `routes_chat_activity.rs`.
//!   Resource rows arrive only via the seeding store op (no
//!   provider reconciliation); Slack `chat_actions` effects are
//!   absent (`lastConnectAt` always null, `selfService` always
//!   false, request-access always 403 loud). All other
//!   management routes (Slack/GitHub registration wizards, OAuth
//!   callbacks, resolving provider actions) stay ABSENT
//!   (authenticated 404, never a fake success) — see the lane
//!   doc inventory.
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
//!   does not port.
//! - Outbound publications (Phase 22 D1): create/replay/resolve/
//!   status stage `pending` rows in `chat_publications` (0046)
//!   with upstream keys, batch-head, and counter rules. Those for
//!   Slack are sent by `services/chat_sending.rs` (P115) once its
//!   bot token is there (setup `configure`/`reconnect` with
//!   `credentials`). For the others dispatch is DEFERRED LOUD:
//!   `redactedError` carries the dispatch-deferred string.
//!
//! Recorded divergences from upstream:
//! - No `tool_connections` row: `connectionId` is a generated
//!   value carried on the endpoint (no FK table in the Rust
//!   store); connection-management permission
//!   (`tools:manage_connections`) is asked for with secrets and
//!   where something is sent or worked on again. Elsewhere it is
//!   replaced by board-or-assigned-agent, matching the routines
//!   precedent.
//! - Provider secrets bind as company-secret ids
//!   (`signingSecretId` / `webhookSecretId`, PATCH/create) or via
//!   setup-secret generation, instead of upstream connection
//!   credential refs. Secret plaintext never appears in any
//!   response (configured booleans only).
//! - Slack messages are taken in by `Store::take_slack_message`
//!   (P116): direct chats and channels that are on, people who are
//!   linked, guests where the connection allows them. A linked
//!   person writes as themself and has the agent woken by
//!   `services/chat_listening.rs`. What guests write, and all that
//!   comes from GitHub, is stamped low-trust quarantined and starts
//!   nothing. Files, reactions, edits, deletes, slash commands,
//!   cards and execution defaults are not taken in yet.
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

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use base64::Engine;
use hmac::{Hmac, KeyInit, Mac};
use paperclip_db::chat_listening::{NewChat, SlackMessage, Taken};
use paperclip_db::chat_sending::{KeptSecret, Settled, SlackBot};
use paperclip_db::{
    ChatEndpointResourceRow, ChatEndpointResourceUpdate, ChatEndpointRow, ChatEndpointUpdate,
    ChatExternalPrincipalRow, ChatPublicationRow,
};
use paperclip_domain::AgentStatus;
use serde_json::{Map, Value, json};
use sha2::Sha256;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, sha256_hex};
use crate::error::ApiError;
use crate::routes_chat_activity::require_connection_manager;
use crate::routes_issues::outdate_questions;
use crate::routes_privacy::note_change;
use crate::routes_secrets::require_sign_in_manager;
use crate::services::authorization::{require_read_scope, stored_http_actor};
use crate::services::chat_listening::plain_words;
use crate::services::chat_sending::message_waits;
use crate::services::secrets::global_provider;
use crate::services::slack_api::Slack;
use crate::services::slack_app::{names_after, read_wishes, shown};
use crate::services::trust_preset::build_low_trust_source_trust;

const LONGEST_CREDENTIAL: usize = 4_096;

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
            "/api/chat-endpoints/{id}/finish",
            post(finish_chat_endpoint),
        )
        .route(
            "/api/chat-endpoints/{id}/test-status",
            get(get_chat_endpoint_test_status),
        )
        .route(
            "/api/chat-endpoints/{id}/setup-secret",
            post(generate_setup_secret),
        )
        .route(
            "/api/chat-endpoints/{id}/conversations",
            get(list_chat_conversations),
        )
        .route(
            "/api/chat-endpoints/{id}/resources",
            get(list_endpoint_resources).put(replace_endpoint_resources),
        )
        .route(
            "/api/chat-endpoints/{id}/principals",
            get(list_endpoint_principals),
        )
        .route(
            "/api/chat-endpoints/{id}/principals/{principalId}/link-intent",
            post(create_link_intent),
        )
        .route(
            "/api/chat-endpoints/{id}/principals/{principalId}/link",
            delete(delete_identity_link),
        )
        .route(
            "/api/chat-identity-links/confirm",
            post(confirm_identity_link_route),
        )
        .route(
            "/api/chat-identity-links/request-access",
            post(request_identity_link_access),
        )
        .route(
            "/api/chat-identity-links/preview",
            get(preview_identity_link),
        )
        .route(
            "/api/chat-endpoints/{id}/conversations/{conversationId}/publications",
            post(create_chat_publication),
        )
        .route(
            "/api/chat-endpoints/{id}/publications/{publicationId}/replay",
            post(replay_chat_publication),
        )
        .route(
            "/api/chat-endpoints/{id}/publications/{publicationId}/resolve",
            post(resolve_chat_publication),
        )
        .route(
            "/api/chat-endpoints/{id}/conversations/{conversationId}/publications/{publicationId}/status",
            get(get_chat_publication_status),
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
pub(crate) fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

pub(crate) fn obj(body: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| validation("request body must be a JSON object"))
}

pub(crate) fn reject_unknown_keys(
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
pub(crate) fn require_board_or_assigned(
    actor: &Actor,
    endpoint: &ChatEndpointRow,
) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id, .. } if *agent_id == endpoint.assigned_agent_id => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden(
            "only the board or the assigned agent may do this",
        )),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// Setting up a connection and changing it is for people who manage
/// connections (TS `assertConnectionManager`), and for its own agent.
async fn require_manager_or_assigned(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
) -> Result<(), ApiError> {
    require_board_or_assigned(actor, endpoint)?;
    match actor {
        Actor::Board { .. } => require_connection_manager(state, actor, endpoint.company_id).await,
        _ => Ok(()),
    }
}

/// The secrets of a channel are for those who manage connections (TS
/// `assertConnectionManager`), also to take them off it.
async fn require_right_to_secrets(
    state: &AppState,
    actor: &Actor,
    company: Uuid,
    body: &Map<String, Value>,
) -> Result<(), ApiError> {
    let secrets = ["signingSecretId", "webhookSecretId", "credentials"];
    if secrets.iter().any(|field| body.contains_key(*field)) {
        require_sign_in_manager(state, actor, company).await?;
    }
    Ok(())
}

pub(crate) async fn load_endpoint(
    state: &AppState,
    actor: &Actor,
    id: Uuid,
) -> Result<ChatEndpointRow, ApiError> {
    let endpoint = state.store.get_chat_endpoint(id).await?;
    actor.require_company(endpoint.company_id)?;
    Ok(endpoint)
}

/// Whether the caller may read the task an outside conversation is on.
pub(crate) async fn task_readable(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    issue_id: Uuid,
) -> Result<bool, ApiError> {
    Ok(!state
        .store
        .readable_issue_ids(
            endpoint.company_id,
            &require_read_scope(actor)?,
            &BTreeSet::from([issue_id]),
        )
        .await?
        .is_empty())
}

pub(crate) fn endpoint_json(state: &AppState, endpoint: &ChatEndpointRow) -> Value {
    let setup_step = match endpoint.status.as_str() {
        "active" => "complete",
        // Nobody can test before Slack's messages get here.
        "verifying" if endpoint.provider != "slack" || endpoint.webhook_verified_at.is_some() => {
            "test"
        }
        _ => "provider_setup",
    };
    let webhook_url = state.config.public_mcp_origin.as_ref().map(|origin| {
        let (origin, provider) = (origin.trim_end_matches('/'), &endpoint.provider);
        format!(
            "{origin}/api/chat-webhooks/{}/{provider}",
            endpoint.public_id
        )
    });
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
            "webhookUrl": webhook_url,
            "webhookVerifiedAt": endpoint.webhook_verified_at,
            "testStartedAt": endpoint.test_started_at,
            "signingSecretConfigured": endpoint.signing_secret_id.is_some(),
            "webhookSecretConfigured": endpoint.webhook_secret_id.is_some(),
            "botTokenConfigured": endpoint.bot_token_secret_id.is_some(),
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
    let mut all = Vec::with_capacity(endpoints.len());
    for endpoint in &endpoints {
        all.push(shown(&state, endpoint).await?);
    }
    Ok(Json(Value::Array(all)))
}

pub(crate) async fn create_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let company_id = path_uuid(&cid)?;
    actor.require_company(company_id)?;
    let map = obj(&body)?;
    // Deferred-loud field first: application binding has no
    // bounded substrate (never silently ignored).
    if map.contains_key("applicationId") {
        return Err(validation(
            "applicationId is deferred loud in the bounded chat core; create the endpoint, then bind secrets via signingSecretId/webhookSecretId",
        ));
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
            "slackApp",
            "slackSetupMethod",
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
        Actor::Board { .. } => require_connection_manager(&state, &actor, company_id).await?,
        Actor::Agent { agent_id, .. } if *agent_id == assigned_agent_id => {}
        Actor::Agent { .. } => {
            return Err(ApiError::forbidden(
                "only the board or the assigned agent may do this",
            ));
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    require_right_to_secrets(&state, &actor, company_id, map).await?;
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
    let (method, names) = read_wishes(&provider, map)?;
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
    if provider == "slack" {
        let method = method.as_deref().unwrap_or("automatic");
        let names = names.unwrap_or_else(|| names_after(&agent.name));
        let whose = (company_id, endpoint.id);
        state.store.plan_slack_app(whose, method, &names).await?;
    }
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
            actor.run_id(),
            &json!({
                "endpointId": endpoint.id.to_string(),
                "provider": provider,
                "assignedAgentId": assigned_agent_id.to_string(),
            }),
        )
        .await;
    Ok((StatusCode::CREATED, Json(shown(&state, &endpoint).await?)))
}

async fn get_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    Ok(Json(shown(&state, &endpoint).await?))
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

pub(crate) async fn patch_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_manager_or_assigned(&state, &actor, &endpoint).await?;
    let map = obj(&body)?;
    require_right_to_secrets(&state, &actor, endpoint.company_id, map).await?;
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
            "slackApp",
            "slackSetupMethod",
        ],
    )?;
    if map.is_empty() {
        return Err(validation("At least one chat endpoint field is required"));
    }
    let (method, names) = read_wishes(&endpoint.provider, map)?;
    let is_about_app = method.is_some() || names.is_some();
    if is_about_app {
        require_connection_manager(&state, &actor, endpoint.company_id).await?;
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
    if is_about_app {
        let agent = state.store.get_agent(endpoint.assigned_agent_id).await?;
        let (whose, usual) = ((endpoint.company_id, endpoint_id), names_after(&agent.name));
        let store = &state.store;
        // One from before Paperclip could make an app has none of this yet.
        store.plan_slack_app(whose, "manual", &usual).await?;
        store
            .replan_slack_app(endpoint_id, method.as_deref(), names.as_ref())
            .await?;
    }
    let updated = state
        .store
        .update_chat_endpoint(endpoint_id, &patch)
        .await?;
    Ok(Json(shown(&state, &updated).await?))
}

// -- setup lifecycle ----------------------------------------------------
//
// Bounded action semantics (upstream `configure` actions; the
// credential-provisioning substrate itself stays deferred loud):
// - configure: binds company-secret ids / installation id only,
//   and stamps `test_started_at` (Phase 26 E26-5: upstream's
//   writer site is configure; `finish` clears the stamp).
// - verify: requires a webhook_verified_at stamp from a real
//   signed challenge (Slack url_verification / GitHub ping);
//   without one it answers 422 — never a fake-verified success.
// - pause/resume/reconnect/remove: status transitions only;
//   reconnect clears the verified stamp (a fresh signed ping is
//   required again). No live provider call is made here.

pub(crate) async fn setup_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_manager_or_assigned(&state, &actor, &endpoint).await?;
    let map = obj(&body)?;
    require_right_to_secrets(&state, &actor, endpoint.company_id, map).await?;
    let is_slack = endpoint.provider == "slack";
    for (field, is_deferred) in [("credentials", !is_slack), ("photon", true)] {
        if is_deferred && map.contains_key(field) {
            return Err(validation(format!(
                "{field} provisioning is deferred loud in the bounded chat core; bind a company secret via signingSecretId/webhookSecretId (PATCH) or setup-secret"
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
            "credentials",
        ],
    )?;
    let action = required_string(map, "action")?;
    if let Some(credentials) = map.get("credentials") {
        let is_alone = map.len() == 2 && matches!(action.as_str(), "configure" | "reconnect");
        if !is_alone {
            return Err(validation(
                "credentials are only sent with configure or reconnect, and with nothing else",
            ));
        }
        let slack = Slack::default();
        let updated = connect_slack(&state, &actor, &endpoint, credentials, &slack).await?;
        return Ok(Json(shown(&state, &updated).await?));
    }
    let mut patch = ChatEndpointUpdate::default();
    match action.as_str() {
        "configure" => {
            patch.stamp_test_started_at = true;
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
    if updated.status == "archived" {
        state.store.forget_slack_app(endpoint_id).await?;
    }
    Ok(Json(shown(&state, &updated).await?))
}

/// Has Slack tell whose token this is, and keeps it for sending (P115). The
/// address for Slack's messages stays as it is, so that those go on coming.
pub(crate) async fn connect_slack(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    credentials: &Value,
    slack: &Slack,
) -> Result<ChatEndpointRow, ApiError> {
    let sent = obj(credentials)?;
    reject_unknown_keys(sent, &["botToken", "signingSecret"])?;
    let secret = |field: &str| match sent.get(field) {
        None => Ok(None),
        // Left blank to keep what there is.
        Some(Value::String(secret)) if secret.trim().is_empty() => Ok(None),
        Some(Value::String(secret)) if (1..=LONGEST_CREDENTIAL).contains(&secret.trim().len()) => {
            Ok(Some(secret.trim().to_owned()))
        }
        Some(_) => Err(validation(format!("credentials.{field} is not valid"))),
    };
    let token = secret("botToken")?;
    if token.is_none() && endpoint.bot_token_secret_id.is_none() {
        return Err(validation("credentials.botToken is required for Slack"));
    }
    let signing_secret = secret("signingSecret")?;
    if signing_secret.is_none() && endpoint.signing_secret_id.is_none() {
        return Err(validation(
            "credentials.signingSecret is required for Slack",
        ));
    }
    if matches!(endpoint.status.as_str(), "archived" | "revoked") {
        return Err(ApiError::conflict("chat endpoint is archived"));
    }
    let known = match &token {
        Some(token) => token.clone(),
        None => {
            let (store, company) = (&state.store, endpoint.company_id);
            let saved = match endpoint.bot_token_secret_id {
                Some(saved) => store.get_active_company_secret(company, saved).await?,
                None => None,
            };
            ingress_plaintext(state, endpoint, saved.map(|saved| saved.id))
                .await
                .ok_or_else(|| validation("credentials.botToken is required for Slack"))?
        }
    };
    let who = slack.identity(&known).await?;
    let keep = |what: &str, secret: Option<String>| {
        let secret = secret.map(|secret| channel_secret(state, endpoint, what, &secret));
        secret.transpose()
    };
    let bot = SlackBot {
        token: keep("bot-token", token)?,
        signing_secret: keep("ingress", signing_secret)?,
        team: who.team,
        user: who.user,
        name: who.name,
    };
    let by = board_user_id(actor);
    let updated = state.store.connect_slack(endpoint.id, &bot, by.as_deref());
    let updated = updated.await?;
    let details = json!({ "provider": "slack", "status": updated.status });
    let entity = ("chat_endpoint", endpoint.id);
    let company = endpoint.company_id;
    note_change(
        state,
        actor,
        company,
        "chat_endpoint.connected",
        entity,
        &details,
    )
    .await;
    message_waits();
    Ok(updated)
}

/// A secret of a chat, encrypted, with the name of its own that it is kept by.
pub(crate) fn channel_secret(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    what: &str,
    plaintext: &str,
) -> Result<KeptSecret, ApiError> {
    let ciphertext = global_provider(&state.config)
        .map_err(|err| ApiError::internal(err.to_string()))?
        .encrypt(&endpoint.company_id.to_string(), plaintext)
        .map_err(|err| ApiError::internal(err.to_string()))?;
    let name = format!("chat-{}-{what}", endpoint.id);
    Ok(KeptSecret { name, ciphertext })
}

/// Keeps a secret of a chat in place of the last one.
async fn save_channel_secret(
    state: &AppState,
    actor: &Actor,
    endpoint: &ChatEndpointRow,
    what: &str,
    plaintext: &str,
) -> Result<Uuid, ApiError> {
    let company = endpoint.company_id;
    let KeptSecret { name, ciphertext } = channel_secret(state, endpoint, what, plaintext)?;
    let store = &state.store;
    let Some(existing) = store.get_secret_by_name(company, &name, "company").await? else {
        let by = board_user_id(actor);
        let made = store.create_secret(company, &name, "company", &ciphertext, by.as_deref());
        return Ok(made.await?);
    };
    // Somebody else's, which only has that name.
    let used = store.secret_ever_signed_in(company, existing.id).await?;
    if used.is_none() {
        return Err(ApiError::conflict(format!(
            "There is another secret with the name {name}. Rename it first."
        )));
    }
    store
        .update_secret_ciphertext(existing.id, &ciphertext)
        .await?;
    Ok(existing.id)
}

/// Signed-in board user id for the Phase 26 lifecycle routes
/// (contract E26-6): only a non-nil board user qualifies — a
/// nil-user board and any agent actor answer the upstream 400.
/// Distinct from [`signed_in_board_user_id`], whose 401/403
/// semantics belong to the identity-link routes.
fn finish_signed_in_user_id(actor: &Actor) -> Option<String> {
    match actor {
        Actor::Board { user_id, .. } if *user_id != Uuid::nil() => Some(user_id.to_string()),
        _ => None,
    }
}

/// Contract-pin 400 for a missing signed-in board user (upstream
/// `badRequest`); `ApiError` has no 400 variant, so the reply is
/// built directly (`routes_access` cli-auth precedent).
fn signed_in_required_response() -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "error": "A signed-in Paperclip user is required" })),
    )
        .into_response()
}

/// Linked principal ids for one signed-in user on one endpoint
/// (contract E26-5): `list_chat_identity_links_for_endpoint` +
/// in-handler filter on company, endpoint, user, and
/// `status = linked`.
async fn linked_principal_ids(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    user_id: &str,
) -> Result<Vec<Uuid>, ApiError> {
    let links = state
        .store
        .list_chat_identity_links_for_endpoint(endpoint.id)
        .await?;
    Ok(links
        .iter()
        .filter(|link| {
            link.company_id == endpoint.company_id
                && link.endpoint_id == endpoint.id
                && link.status == "linked"
                && link.paperclip_user_id.as_deref() == Some(user_id)
        })
        .map(|link| link.principal_id)
        .collect())
}

/// `POST /api/chat-endpoints/{id}/finish` (Phase 26 C1, contract
/// E26-6): upstream `finishSlackSetup` is `test()` with
/// `optionalSlackTestForUser`; only that branch is bounded here.
/// Order: load (404/company) → board-or-assigned → signed-in
/// board user (400 verbatim) → gates → write → 200
/// `endpoint_json`. Gates verbatim from `setup-probes.ts`,
/// bounded as recorded in the contract: the `setup.step ==
/// "test"` conjunct is dropped (no Rust writer sets it), and
/// `speko` always refuses (runtime-generation substrate
/// absent). Recorded dropped divergences: credential-mutation
/// lease, CAS, GitHub verified-checks gate, principal-
/// authorization re-lock, `tool_connections` activation,
/// work/health notifications, and the `chat.setup_completed`
/// activity log. No request body is read.
pub(crate) async fn finish_chat_endpoint(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_manager_or_assigned(&state, &actor, &endpoint).await?;
    let user_id = match finish_signed_in_user_id(&actor) {
        Some(user_id) => user_id,
        None => return Ok(signed_in_required_response()),
    };
    if endpoint.status != "verifying" {
        return Ok((
            StatusCode::CONFLICT,
            Json(json!({
                "error": "This connection is not waiting for a setup test",
                "code": "chat_endpoint_not_testing",
            })),
        )
            .into_response());
    }
    match endpoint.provider.as_str() {
        "speko" => {
            return Err(ApiError::conflict(
                "Verify the Speko connection before finishing setup",
            ));
        }
        "slack" | "github" => {
            if endpoint.provider_account_id.is_none() || endpoint.webhook_verified_at.is_none() {
                return Err(ApiError::conflict(
                    "Verify the connection before finishing setup",
                ));
            }
            if linked_principal_ids(&state, &endpoint, &user_id)
                .await?
                .is_empty()
            {
                return Err(ApiError::forbidden(
                    "Connect your account before finishing setup",
                ));
            }
        }
        _ => {
            return Err(ApiError::conflict(
                "Verify the connection before finishing setup",
            ));
        }
    }
    let patch = ChatEndpointUpdate {
        status: Some("active".to_owned()),
        setup_step: Some("complete".to_owned()),
        health_message: Some(Some("Connected; conversation test optional".to_owned())),
        stamp_activated_at: true,
        clear_test_started_at: true,
        ..ChatEndpointUpdate::default()
    };
    let updated = state
        .store
        .update_chat_endpoint(endpoint_id, &patch)
        .await?;
    Ok(Json(shown(&state, &updated).await?).into_response())
}

/// `GET /api/chat-endpoints/{id}/test-status` (Phase 26 C1,
/// contract E26-6): read guard as `get_chat_endpoint` (no
/// board-or-assigned restriction) + signed-in board user (400
/// verbatim); `Cache-Control: no-store`. Answers
/// `{messageReceivedAt}` only: null when no setup test is in
/// flight, null when the user has no linked principal, else
/// the earliest qualifying delivery at or after
/// `test_started_at`. Recorded divergence: the upstream
/// `chatActions kind=slash_task_start` term is dropped (no
/// `chat_actions` table) — the deliveries-only earliest is
/// never fabricated.
async fn get_chat_endpoint_test_status(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    let user_id = match finish_signed_in_user_id(&actor) {
        Some(user_id) => user_id,
        None => return Ok(signed_in_required_response()),
    };
    let message_received_at = match &endpoint.test_started_at {
        None => None,
        Some(since) => {
            let principal_ids = linked_principal_ids(&state, &endpoint, &user_id).await?;
            if principal_ids.is_empty() {
                None
            } else {
                state
                    .store
                    .earliest_qualifying_chat_delivery_at(endpoint.id, &principal_ids, since)
                    .await?
            }
        }
    };
    let mut response = Json(json!({ "messageReceivedAt": message_received_at })).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// Generate the provider ingress secret once (upstream
/// `setup-secret`, GitHub-scoped; bounded core also serves Slack
/// signing secrets the same way). Board-only. The plaintext is
/// returned exactly once in the 201 body and stored only as an
/// encrypted company secret bound to the endpoint.
pub(crate) async fn generate_setup_secret(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    actor.require_board()?;
    require_sign_in_manager(&state, &actor, endpoint.company_id).await?;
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
    let secret_id = save_channel_secret(&state, &actor, &endpoint, "ingress", &plaintext).await?;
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
    let mut conversations = state.store.list_chat_conversations(endpoint.id).await?;
    let issue_of = |row: &Value| Uuid::parse_str(row.get("issueId")?.as_str()?).ok();
    let readable = state
        .store
        .readable_issue_ids(
            endpoint.company_id,
            &require_read_scope(&actor)?,
            &conversations.iter().filter_map(issue_of).collect(),
        )
        .await?;
    conversations.retain(|row| issue_of(row).is_some_and(|id| readable.contains(&id)));
    Ok(Json(Value::Array(conversations)))
}

/// `GET /api/issues/{id}/chat-binding`: return the newest
/// conversation summary, or null for a visible issue without a binding.
async fn get_issue_chat_binding(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let issue = crate::routes_issues::load_issue_by_ref(&state, &actor, &id).await?;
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
    if endpoint.company_id != issue.company_id {
        return Err(ApiError::resource_not_found());
    }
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

// -- chat foundation (Phase 23 E1, migration 0047) -------------------
//
// Resources/principals/identity-links bounded core. Links are
// NEVER consulted at ingress (module-header envelope): ingress
// upserts the principal row and stamps the delivery, then admits
// exactly as before. Slack `chat_actions` effects, provider
// resource reconciliation, execution-defaults normalization, and
// the provider-enabled rollout gate are deferred loud (contract
// pin 4); no success is faked for any of them.

/// Store-canonical timestamp (`fmt_time` shape in paperclip-db:
/// UTC, fixed millisecond width, trailing Z) so lexical order
/// equals chronological order for link expiry checks.
pub(crate) fn fmt_stamp(value: time::OffsetDateTime) -> String {
    let fmt = time::macros::format_description!(
        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
    );
    value
        .to_offset(time::UtcOffset::UTC)
        .format(&fmt)
        .expect("OffsetDateTime formats canonically")
}

fn now_stamp() -> String {
    fmt_stamp(time::OffsetDateTime::now_utc())
}

/// Identity links require a real browser session for the account being linked.
fn signed_in_board_user_id(actor: &Actor) -> Result<String, ApiError> {
    match actor {
        Actor::Board { .. } => actor
            .browser_user_id()
            .map(|user_id| user_id.to_string())
            .ok_or_else(|| ApiError::unauthorized("User identity required for identity links")),
        Actor::Agent { .. } => Err(ApiError::forbidden("board access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn resource_json(row: &ChatEndpointResourceRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "endpointId": row.endpoint_id.to_string(),
        "type": row.resource_type,
        "providerResourceId": row.provider_resource_id,
        "parentProviderResourceId": row.parent_provider_resource_id,
        "label": row.label,
        "detail": row.detail,
        "providerUrl": row.provider_url,
        "availability": row.availability,
        "enabled": row.enabled,
        "executionDefaults": row.execution_defaults.clone().unwrap_or(Value::Null),
        "metadata": row.metadata,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
    })
}

async fn list_endpoint_resources(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let rows = state
        .store
        .list_chat_endpoint_resources(endpoint.id)
        .await?;
    Ok(Json(Value::Array(rows.iter().map(resource_json).collect())))
}

async fn replace_endpoint_resources(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    actor.require_board()?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["resources"])?;
    let entries = map
        .get("resources")
        .and_then(Value::as_array)
        .ok_or_else(|| validation("resources is required and must be an array"))?;
    if entries.len() > 500 {
        return Err(validation("resources must contain at most 500 entries"));
    }
    let mut updates: Vec<ChatEndpointResourceUpdate> = Vec::with_capacity(entries.len());
    for entry in entries {
        let entry_map = entry
            .as_object()
            .ok_or_else(|| validation("each resource entry must be an object"))?;
        reject_unknown_keys(entry_map, &["id", "enabled", "executionDefaults"])?;
        let id_text = entry_map
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("id is required"))?;
        let id = Uuid::parse_str(id_text).map_err(|_| validation("id must be a UUID"))?;
        let enabled = match entry_map.get("enabled") {
            None => None,
            Some(Value::Bool(flag)) => Some(*flag),
            Some(_) => return Err(validation("enabled must be a boolean")),
        };
        let execution_defaults = match entry_map.get("executionDefaults") {
            None => None,
            Some(value) => Some(parse_execution_defaults(value)?),
        };
        updates.push(ChatEndpointResourceUpdate {
            id,
            enabled,
            execution_defaults,
        });
    }
    let rows = state
        .store
        .replace_chat_endpoint_resources(endpoint.company_id, endpoint.id, &updates)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                validation("Every resource must belong to this endpoint")
            }
            paperclip_db::StoreError::Conflict(message) => ApiError::conflict(message),
            other => ApiError::from(other),
        })?;
    Ok(Json(Value::Array(rows.iter().map(resource_json).collect())))
}

/// The principal row for `principal_id` in `(company, provider)`
/// via the endpoint-account list (no by-id principal getter is
/// landed; ingress upserts under the endpoint account).
async fn find_endpoint_principal(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    principal_id: Uuid,
) -> Result<Option<ChatExternalPrincipalRow>, ApiError> {
    let principals = state
        .store
        .list_chat_external_principals(
            endpoint.company_id,
            &endpoint.provider,
            endpoint.provider_account_id.as_deref(),
        )
        .await?;
    Ok(principals.into_iter().find(|row| row.id == principal_id))
}

fn external_detail(handle: &Option<String>, external_id: &str) -> String {
    match handle {
        Some(handle) => format!("@{}", handle.strip_prefix('@').unwrap_or(handle)),
        None => external_id.to_owned(),
    }
}

async fn list_endpoint_principals(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let principals = state
        .store
        .list_chat_external_principals(
            endpoint.company_id,
            &endpoint.provider,
            endpoint.provider_account_id.as_deref(),
        )
        .await?;
    let links = state
        .store
        .list_chat_identity_links_for_endpoint(endpoint.id)
        .await?;
    let mut rows: Vec<Value> = Vec::with_capacity(principals.len());
    for principal in &principals {
        let link = links.iter().find(|row| row.principal_id == principal.id);
        let (user_label, user_image) = match link.and_then(|row| row.paperclip_user_id.as_deref()) {
            Some(user_id) => match Uuid::parse_str(user_id) {
                Ok(uuid) => match state.store.get_user(uuid).await {
                    Ok(user) => (
                        Some(if user.name.is_empty() {
                            user.email.clone()
                        } else {
                            user.name.clone()
                        }),
                        user.image.clone(),
                    ),
                    Err(paperclip_db::StoreError::NotFound(_)) => (None, None),
                    Err(err) => return Err(ApiError::from(err)),
                },
                Err(_) => (None, None),
            },
            None => (None, None),
        };
        let mut row = json!({
            "id": link.map_or_else(|| principal.id.to_string(), |row| row.id.to_string()),
            "principalId": principal.id.to_string(),
            "externalLabel": principal.display_name.clone()
                .or_else(|| principal.handle.clone())
                .unwrap_or_else(|| principal.external_id.clone()),
            "externalDetail": external_detail(&principal.handle, &principal.external_id),
            "paperclipUserId": link.and_then(|row| row.paperclip_user_id.clone()),
            "paperclipUserLabel": user_label,
            "paperclipUserImage": user_image,
            "status": link.map_or_else(|| "pending".to_owned(), |row| row.status.clone()),
            "lastConnectAt": Value::Null,
        });
        if endpoint.provider == "github" {
            row["githubUserId"] = json!(principal.external_id);
            row["githubLogin"] = json!(principal.handle);
        }
        rows.push(row);
    }
    Ok(Json(Value::Array(rows)))
}

const LINK_INTENT_DEFAULT_TTL_SECS: i64 = 1800;
const LINK_INTENT_MIN_TTL_SECS: i64 = 300;
const LINK_INTENT_MAX_TTL_SECS: i64 = 86_400;
const LINK_TOKEN_MIN_CHARS: usize = 32;
const LINK_TOKEN_MAX_CHARS: usize = 4096;

fn parse_link_token(body: &Value) -> Result<String, ApiError> {
    let map = obj(body)?;
    reject_unknown_keys(map, &["token"])?;
    let token = map
        .get("token")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("token is required"))?;
    if !(LINK_TOKEN_MIN_CHARS..=LINK_TOKEN_MAX_CHARS).contains(&token.chars().count()) {
        return Err(validation("token must be between 32 and 4096 characters"));
    }
    Ok(token.to_owned())
}

pub(crate) async fn create_link_intent(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, principal_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let principal_uuid = path_uuid(&principal_id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["expiresInSeconds"])?;
    let ttl = match map.get("expiresInSeconds") {
        None | Some(Value::Null) => LINK_INTENT_DEFAULT_TTL_SECS,
        Some(value) => {
            let seconds = value.as_i64().ok_or_else(|| {
                validation("expiresInSeconds must be an integer between 300 and 86400")
            })?;
            if !(LINK_INTENT_MIN_TTL_SECS..=LINK_INTENT_MAX_TTL_SECS).contains(&seconds) {
                return Err(validation(
                    "expiresInSeconds must be an integer between 300 and 86400",
                ));
            }
            seconds
        }
    };
    let principal = find_endpoint_principal(&state, &endpoint, principal_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("External identity not found"))?;
    if principal.is_bot || principal.kind != "user" {
        return Err(validation("Only a human external identity can be linked"));
    }
    let mut raw = [0u8; 32];
    getrandom::fill(&mut raw).map_err(|err| ApiError::internal(err.to_string()))?;
    let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let token_hash = sha256_hex(&token);
    let expires_at = fmt_stamp(time::OffsetDateTime::now_utc() + time::Duration::seconds(ttl));
    state
        .store
        .create_link_intent(
            endpoint.company_id,
            endpoint.id,
            principal.id,
            &token_hash,
            &expires_at,
        )
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::NotFound(_) => {
                ApiError::not_found("External identity not found")
            }
            paperclip_db::StoreError::Conflict(message) => ApiError::conflict(message),
            other => ApiError::from(other),
        })?;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "confirmationUrl": format!("/chat-identity/confirm?token={token}"),
            "expiresAt": expires_at,
        })),
    ))
}

pub(crate) async fn delete_identity_link(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, principal_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let principal_uuid = path_uuid(&principal_id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let revoked = state
        .store
        .revoke_identity_link(endpoint.company_id, endpoint.id, principal_uuid)
        .await?;
    revoked.ok_or_else(|| ApiError::not_found("Identity link not found"))?;
    Ok(StatusCode::NO_CONTENT)
}

/// Active company membership for a user principal (`None` row or
/// any non-`active` status reads as not a member).
async fn identity_link_membership(
    state: &AppState,
    actor: &Actor,
    company_id: Uuid,
    user_id: &str,
) -> Result<Option<Value>, ApiError> {
    actor.require_company(company_id)?;
    Ok(state
        .store
        .find_membership(company_id, "user", user_id)
        .await?
        .filter(|row| row.get("status").and_then(Value::as_str) == Some("active")))
}

fn link_expired(link_expires_at: Option<&str>, now: &str) -> bool {
    match link_expires_at {
        Some(expires_at) => expires_at <= now,
        None => true,
    }
}

async fn confirm_identity_link_route(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let user_id = signed_in_board_user_id(&actor)?;
    let token = parse_link_token(&body)?;
    let token_hash = sha256_hex(&token);
    let now = now_stamp();
    let link = state
        .store
        .get_pending_identity_link_by_token_hash(&token_hash)
        .await?
        .filter(|row| !link_expired(row.expires_at.as_deref(), &now))
        .ok_or_else(|| validation("This identity-link request is invalid or expired"))?;
    let invalid_link = || validation("This identity-link request is invalid or expired");
    let membership = identity_link_membership(&state, &actor, link.company_id, &user_id)
        .await
        .map_err(|err| match err {
            ApiError::NotFound(_) => invalid_link(),
            other => other,
        })?
        .ok_or_else(invalid_link)?;
    if membership.get("membershipRole").and_then(Value::as_str) == Some("viewer") {
        return Err(ApiError::forbidden("Viewer access is read-only"));
    }
    let endpoint = state.store.get_chat_endpoint(link.endpoint_id).await?;
    if endpoint.company_id != link.company_id
        || !matches!(endpoint.status.as_str(), "active" | "verifying")
    {
        return Err(validation("This connection is not available"));
    }
    // Different-account pre-check (upstream tx read): any
    // linked row for (company, principal) under another user
    // conflicts — across endpoints, not only this pending
    // row's own endpoint (that row is pending by construction,
    // so a same-endpoint read could never fire). The store
    // re-checks inside its transaction as the race-safe guard.
    let linked_rows = state
        .store
        .list_linked_identity_links_for_principal(link.company_id, link.principal_id)
        .await?;
    if linked_rows
        .iter()
        .any(|row| row.paperclip_user_id.as_deref() != Some(user_id.as_str()))
    {
        return Err(ApiError::conflict(
            "This provider identity is linked to a different Paperclip account",
        ));
    }
    let confirmed = state
        .store
        .confirm_identity_link(link.id, &token_hash, &user_id, &now)
        .await
        .map_err(|err| match err {
            paperclip_db::StoreError::Conflict(message) => ApiError::conflict(message),
            other => ApiError::from(other),
        })?
        .ok_or_else(|| {
            ApiError::conflict("This identity-link request was already used or expired")
        })?;
    Ok(Json(json!({
        "ok": true,
        "endpointId": confirmed.endpoint_id.to_string(),
    })))
}

async fn preview_identity_link(
    State(state): State<AppState>,
    actor: Actor,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    let user_id = signed_in_board_user_id(&actor)?;
    let token = query.get("token").cloned().unwrap_or_default();
    if !(LINK_TOKEN_MIN_CHARS..=LINK_TOKEN_MAX_CHARS).contains(&token.chars().count()) {
        return Err(validation("A valid identity-link token is required"));
    }
    let not_found = || ApiError::not_found("Identity-link request not found");
    let token_hash = sha256_hex(&token);
    let now = now_stamp();
    let link = state
        .store
        .get_pending_identity_link_by_token_hash(&token_hash)
        .await?
        .filter(|row| !link_expired(row.expires_at.as_deref(), &now))
        .ok_or_else(not_found)?;
    let membership = identity_link_membership(&state, &actor, link.company_id, &user_id)
        .await
        .map_err(|err| match err {
            ApiError::NotFound(_) => not_found(),
            other => other,
        })?
        .ok_or_else(not_found)?;
    let endpoint = state.store.get_chat_endpoint(link.endpoint_id).await?;
    if endpoint.company_id != link.company_id
        || !matches!(endpoint.status.as_str(), "active" | "verifying")
    {
        return Err(not_found());
    }
    let can_confirm = membership.get("membershipRole").and_then(Value::as_str) != Some("viewer");
    let principal = find_endpoint_principal(&state, &endpoint, link.principal_id)
        .await?
        .ok_or_else(not_found)?;
    let company = state.store.get_company(link.company_id).await?;
    let mut response = Json(json!({
        "selfService": false,
        "canConfirm": can_confirm,
        "endpointId": endpoint.id.to_string(),
        "companyId": link.company_id.to_string(),
        "companyName": company.name,
        "companyPrefix": company.issue_prefix,
        "provider": endpoint.provider,
        "providerAccountLabel": endpoint.provider_account_id,
        "botLabel": endpoint.bot_display_name,
        "externalLabel": principal.display_name.clone()
            .or_else(|| principal.handle.clone())
            .unwrap_or_else(|| principal.external_id.clone()),
        "externalDetail": external_detail(&principal.handle, &principal.external_id),
        "expiresAt": link.expires_at,
    }))
    .into_response();
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    Ok(response)
}

async fn request_identity_link_access(
    State(_state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    let _ = signed_in_board_user_id(&actor)?;
    let _token = parse_link_token(&body)?;
    // Slack self-service join (upstream `chat_actions`) has no
    // substrate in the bounded core: registered route, always
    // 403 loud, never an invite/join-request write.
    Err(ApiError::forbidden(
        "This identity link cannot request access",
    ))
}

/// Attachment-bearing board sends are refused pre-write this
/// phase (D22-3): no comment, no publication, no receipt row.
const CHAT_ATTACHMENTS_DEFERRED: &str =
    "chat board message attachments are deferred loud in the bounded core; no message was sent";

/// Teams file-transfer resolution is absent this phase (D22-4).
const CHAT_FILE_TRANSFER_DEFERRED: &str =
    "Teams file transfer resolution is deferred loud in the bounded core; no transfer was resolved";

fn publication_json(row: &ChatPublicationRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "companyId": row.company_id.to_string(),
        "endpointId": row.endpoint_id.to_string(),
        "conversationId": row.conversation_id.to_string(),
        "issueId": row.issue_id.to_string(),
        "commentId": row.comment_id.map(|id| id.to_string()),
        "idempotencyKey": row.idempotency_key,
        "state": row.state,
        "providerMessageId": row.provider_message_id,
        "providerUrl": row.provider_url,
        "attempts": row.attempts,
        "redactedError": row.redacted_error,
        "createdAt": row.created_at,
        "updatedAt": row.updated_at,
        "publishedAt": row.published_at,
    })
}

fn publication_summary_json(row: &ChatPublicationRow) -> Value {
    json!({
        "id": row.id.to_string(),
        "state": row.state,
        "providerUrl": row.provider_url,
        "attempts": row.attempts,
        "redactedError": row.redacted_error,
        "nextAttemptAt": row.next_attempt_at,
        "publishedAt": row.published_at,
    })
}

/// Create-return head (upstream requests.ts): first part whose
/// state is not `published`, else the last part.
fn create_batch_head(parts: &[ChatPublicationRow]) -> Option<&ChatPublicationRow> {
    parts
        .iter()
        .find(|part| part.state != "published")
        .or_else(|| parts.last())
}

/// Status head (`projectChatPublicationBatch`): first part neither
/// published nor cancelled, else first cancelled, else last.
fn status_batch_head(parts: &[ChatPublicationRow]) -> Option<&ChatPublicationRow> {
    parts
        .iter()
        .find(|part| part.state != "published" && part.state != "cancelled")
        .or_else(|| parts.iter().find(|part| part.state == "cancelled"))
        .or_else(|| parts.last())
}

async fn publication_batch_head(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    conversation_id: Uuid,
    anchor: &ChatPublicationRow,
) -> Result<ChatPublicationRow, ApiError> {
    let parts = state
        .store
        .list_chat_publications_for_batch(
            endpoint.company_id,
            endpoint.id,
            conversation_id,
            anchor.comment_id,
            anchor.id,
        )
        .await?;
    match create_batch_head(&parts) {
        Some(head) => Ok(head.clone()),
        None => Ok(anchor.clone()),
    }
}

/// Board comment author: the acting board user's id, with the
/// house local-implicit fallback (`routes_core`/`routes_issues`
/// `board_user_id` precedent for a nil local board actor).
fn board_comment_author(actor: &Actor) -> String {
    board_user_id(actor).unwrap_or_else(|| "local-board".to_owned())
}

// -- publication text projection (gap-fix F2) ------------------------------
//
// Hand-scanned analogue of upstream `projectSafeChatPublicationText`
// (`chat-publication-projection.ts`), applied to both staging arms
// before the payload is stored: strips hidden blocks/sections,
// sanitizes URLs to public HTTPS only, redacts credentials, and
// neutralizes provider broadcasts. Scanners mirror the upstream
// patterns and pass order (no regex dependency — zero-new-deps
// rule; `redaction.rs` in paperclip-domain is the hand-scan
// precedent). Only the outbound payload is projected: the issue
// comment itself always stores the verbatim body (upstream parity:
// `addComment` stores `body`, the publication stores the projected
// `comment.body`). Credential passes reuse the domain redactor
// first (its `***REDACTED***` marker survives for Bearer/Basic/JWT
// spans); the projection-owned passes use upstream's `[REDACTED]`.

fn proj_lower(input: &str) -> String {
    input.to_ascii_lowercase()
}

fn proj_is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn proj_strip_pipe_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i..].starts_with("<|")
            && let Some(rel) = input[i + 2..].find("|>")
        {
            let inner = &input[i + 2..i + 2 + rel];
            if (1..=80).contains(&rel)
                && !inner.contains('|')
                && !inner.contains('\n')
                && !inner.contains('\r')
            {
                i += 2 + rel + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Hidden tag names, longest first so `tool_trace` wins over `tool`.
const PROJ_HIDDEN_TAGS: &[&str] = &[
    "chain_of_thought",
    "tool_result",
    "tool_trace",
    "tool_call",
    "analysis",
    "thinking",
    "reasoning",
    "internal",
    "debug",
    "logs",
    "log",
    "tool",
];

fn proj_same_tag_family(open: &str, close: &str) -> bool {
    if open == close {
        return true;
    }
    let tool = ["tool", "tool_trace", "tool_call", "tool_result"];
    let logs = ["internal", "debug", "log", "logs"];
    (tool.contains(&open) && tool.contains(&close))
        || (logs.contains(&open) && logs.contains(&close))
}

/// Parse `<tag...>` at `lt` in the lowercased text; returns
/// (name length, index just past `>`).
fn proj_parse_open_tag(lower: &str, lt: usize) -> Option<(usize, usize)> {
    let rest = &lower[lt + 1..];
    for name in PROJ_HIDDEN_TAGS {
        if let Some(stripped) = rest.strip_prefix(name) {
            match stripped.as_bytes().first() {
                Some(b'>') => return Some((name.len(), lt + 1 + name.len() + 1)),
                Some(byte) if byte.is_ascii_whitespace() => {
                    let gt = rest[name.len()..].find('>')?;
                    return Some((name.len(), lt + 1 + name.len() + gt + 1));
                }
                _ => continue,
            }
        }
    }
    None
}

/// Find `</name>` (same family as `open`) at or after `from`;
/// returns the index just past the closing `>`.
fn proj_find_close_tag(lower: &str, open: &str, from: usize) -> Option<usize> {
    let mut scan = from;
    while let Some(rel) = lower[scan..].find("</") {
        let lt = scan + rel;
        let rest = &lower[lt + 2..];
        for candidate in PROJ_HIDDEN_TAGS {
            if let Some(stripped) = rest.strip_prefix(candidate)
                && stripped.starts_with('>')
                && proj_same_tag_family(open, candidate)
            {
                return Some(lt + 2 + candidate.len() + 1);
            }
        }
        scan = lt + 2;
    }
    None
}

fn proj_strip_hidden_tags(input: &str) -> String {
    let lower = proj_lower(input);
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    loop {
        let mut scan = cursor;
        let mut pair: Option<(usize, usize)> = None;
        while let Some(rel) = lower[scan..].find('<') {
            let lt = scan + rel;
            if lower[lt..].starts_with("</") {
                scan = lt + 2;
                continue;
            }
            let Some((name_len, after_open)) = proj_parse_open_tag(&lower, lt) else {
                scan = lt + 1;
                continue;
            };
            let open_name = &lower[lt + 1..lt + 1 + name_len];
            match proj_find_close_tag(&lower, open_name, after_open) {
                Some(end) => {
                    pair = Some((lt, end));
                    break;
                }
                None => {
                    // No closing tag for this family remains; the
                    // unclosed pass removes from here to EOF.
                    break;
                }
            }
        }
        match pair {
            Some((lt, end)) => {
                out.push_str(&input[cursor..lt]);
                cursor = end;
            }
            None => {
                out.push_str(&input[cursor..]);
                break;
            }
        }
    }
    out
}

fn proj_strip_unclosed_tags(input: &str) -> String {
    let lower = proj_lower(input);
    let mut scan = 0usize;
    while let Some(rel) = lower[scan..].find('<') {
        let lt = scan + rel;
        if lower[lt..].starts_with("</") {
            scan = lt + 2;
            continue;
        }
        if proj_parse_open_tag(&lower, lt).is_some() {
            return input[..lt].to_owned();
        }
        scan = lt + 1;
    }
    input.to_owned()
}

/// Fence info words (upstream: analysis|thinking|reasoning|
/// chain[-_ ]?of[-_ ]?thought|tool([-_ ]?(trace|call|result))?|
/// trace|internal|debug|logs?|console|stdout|stderr).
const PROJ_FENCE_WORDS: &[&str] = &[
    "chain_of_thought",
    "chain-of-thought",
    "chain of thought",
    "chain_of-thought",
    "chain-of_thought",
    "chain of-thought",
    "chain-of thought",
    "chain_of thought",
    "chainofthought",
    "chain-ofthought",
    "chainof-thought",
    "chain ofthought",
    "chainof thought",
    "tool_result",
    "tool-result",
    "tool result",
    "toolresult",
    "tool_trace",
    "tool-trace",
    "tool trace",
    "tooltrace",
    "tool_call",
    "tool-call",
    "tool call",
    "toolcall",
    "analysis",
    "thinking",
    "reasoning",
    "internal",
    "console",
    "stdout",
    "stderr",
    "trace",
    "debug",
    "tool",
    "logs",
    "log",
];

/// Hidden fence info word at `at` (lowercased text) with a word
/// boundary after it; returns the word length.
fn proj_fence_info_at(lower: &str, at: usize) -> Option<usize> {
    for word in PROJ_FENCE_WORDS {
        if lower[at..].starts_with(word) {
            let boundary = match lower[at + word.len()..].chars().next() {
                None => true,
                Some(ch) => !ch.is_ascii_alphanumeric() && ch != '_',
            };
            if boundary {
                return Some(word.len());
            }
        }
    }
    None
}

fn proj_strip_hidden_fences(input: &str) -> String {
    let lower = proj_lower(input);
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    loop {
        let mut scan = cursor;
        let mut pair: Option<(usize, usize)> = None;
        while let Some(rel) = lower[scan..].find("```") {
            let at = scan + rel;
            let Some(word_len) = proj_fence_info_at(&lower, at + 3) else {
                scan = at + 3;
                continue;
            };
            // Rest of the info line up to a required newline.
            let Some(nl_rel) = lower[at + 3 + word_len..].find('\n') else {
                scan = at + 3;
                continue;
            };
            let content_start = at + 3 + word_len + nl_rel + 1;
            match lower[content_start..].find("```") {
                Some(crel) => {
                    pair = Some((at, content_start + crel + 3));
                    break;
                }
                None => break,
            }
        }
        match pair {
            Some((at, end)) => {
                out.push_str(&input[cursor..at]);
                cursor = end;
            }
            None => {
                out.push_str(&input[cursor..]);
                break;
            }
        }
    }
    out
}

fn proj_strip_unclosed_fences(input: &str) -> String {
    let lower = proj_lower(input);
    let mut scan = 0usize;
    while let Some(rel) = lower[scan..].find("```") {
        let at = scan + rel;
        if let Some(word_len) = proj_fence_info_at(&lower, at + 3)
            && lower[at + 3 + word_len..].contains('\n')
        {
            return input[..at].to_owned();
        }
        scan = at + 3;
    }
    input.to_owned()
}

fn proj_strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(open_rel) = input[cursor..].find("<!--") {
        let open = cursor + open_rel;
        let Some(close_rel) = input[open + 4..].find("-->") else {
            break;
        };
        out.push_str(&input[cursor..open]);
        cursor = open + 4 + close_rel + 3;
    }
    out.push_str(&input[cursor..]);
    out
}

const PROJ_HIDDEN_HEADING_WORDS: &[&str] = &[
    "analysis",
    "thinking",
    "reasoning",
    "chain of thought",
    "chain-of-thought",
    "chainofthought",
    "chain-ofthought",
    "chain ofthought",
    "chainof-thought",
    "chain of-thought",
    "chain-of thought",
    "chainof thought",
    "chain_of thought",
    "internal",
    "internal note",
    "internal notes",
    "tool trace",
    "tool call",
    "tool calls",
    "tool result",
    "tool results",
    "debug",
    "debug log",
    "debug logs",
    "raw log",
    "raw logs",
];

fn proj_leading_hashes(line: &str) -> Option<usize> {
    let count = line.bytes().take_while(|byte| *byte == b'#').count();
    if count == 0 || count > 6 {
        None
    } else {
        Some(count)
    }
}

fn proj_is_hidden_heading(line: &str) -> Option<usize> {
    let level = proj_leading_hashes(line)?;
    let rest = line[level..].trim_start_matches([' ', '\t']);
    let mut rest = rest.trim_end_matches([' ', '\t']);
    if let Some(stripped) = rest.strip_suffix(':') {
        rest = stripped.trim_end_matches([' ', '\t']);
    }
    let normalized = rest
        .split_ascii_whitespace()
        .map(|part| part.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    if PROJ_HIDDEN_HEADING_WORDS.contains(&normalized.as_str()) {
        Some(level)
    } else {
        None
    }
}

fn proj_any_heading_level(line: &str) -> Option<usize> {
    let level = proj_leading_hashes(line)?;
    match line[level..].chars().next() {
        Some(' ' | '\t') => Some(level),
        _ => None,
    }
}

fn proj_starts_with_word<'a>(lower_rest: &'a str, word: &str) -> Option<&'a str> {
    lower_rest.strip_prefix(word)
}

fn proj_is_hidden_line(line: &str) -> bool {
    let trimmed = line.trim_start_matches([' ', '\t']);
    let lower = proj_lower(trimmed);
    for bracket in ["[trace]", "[debug]", "[internal]", "[tool]"] {
        if lower.starts_with(bracket) {
            return true;
        }
    }
    for word in ["trace", "debug", "internal"] {
        if let Some(rest) = proj_starts_with_word(&lower, word) {
            let rest_trimmed = rest.trim_start_matches([' ', '\t']);
            if rest_trimmed.len() < rest.len() && rest_trimmed.starts_with('|') {
                return true;
            }
        }
    }
    for word in [
        "chain of thought",
        "chain-of-thought",
        "chainofthought",
        "chain-ofthought",
        "chain ofthought",
        "chainof-thought",
        "chain of-thought",
        "chain-of thought",
        "chainof thought",
        "chain_of thought",
        "internal note",
        "internal",
        "tool call",
        "tool result",
        "tool trace",
        "tool",
        "thinking",
        "thought",
        "reasoning",
        "stdout",
        "stderr",
    ] {
        if let Some(rest) = proj_starts_with_word(&lower, word) {
            let rest_trimmed = rest.trim_start_matches([' ', '\t']);
            if rest_trimmed.starts_with(':') {
                return true;
            }
        }
    }
    false
}

fn proj_is_structured_log_line(line: &str) -> bool {
    let mut rest = line.trim_start_matches([' ', '\t']);
    // Optional `YYYY-MM-DD[T ]<time-ish>\s+` prefix (upstream
    // `[0-9:.+-]+` run — deliberately loose, mirrored).
    let bytes = rest.as_bytes();
    let stamp_ok = bytes.len() > 20
        && bytes[0..4].iter().all(|b| b.is_ascii_digit())
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(|b| b.is_ascii_digit())
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(|b| b.is_ascii_digit())
        && (bytes[10] == b'T' || bytes[10] == b' ');
    if stamp_ok {
        let mut idx = 11;
        while idx < bytes.len()
            && (bytes[idx].is_ascii_digit() || matches!(bytes[idx], b':' | b'.' | b'+' | b'-'))
        {
            idx += 1;
        }
        if idx > 11 {
            let mut after = idx;
            while after < bytes.len() && (bytes[after] == b' ' || bytes[after] == b'\t') {
                after += 1;
            }
            if after > idx {
                rest = &rest[after..];
            }
        }
    }
    let lower = proj_lower(rest);
    if lower.starts_with("[trace]") || lower.starts_with("[debug]") {
        return true;
    }
    for word in ["stdout", "stderr"] {
        if let Some(tail) = lower.strip_prefix(word) {
            let tail_trimmed = tail.trim_start_matches([' ', '\t']);
            if tail_trimmed.starts_with(':') {
                return true;
            }
        }
    }
    for word in ["trace", "debug"] {
        if let Some(tail) = lower.strip_prefix(word)
            && matches!(tail.chars().next(), Some(':' | ' '))
        {
            return true;
        }
    }
    false
}

fn proj_strip_hidden_sections(input: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut hidden_level: Option<usize> = None;
    for raw_line in input.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if let Some(level) = proj_is_hidden_heading(line) {
            hidden_level = Some(level);
            continue;
        }
        if let Some(level) = hidden_level {
            match proj_any_heading_level(line) {
                Some(next) if next <= level => hidden_level = None,
                _ => continue,
            }
        }
        if proj_is_hidden_line(line) || proj_is_structured_log_line(line) {
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

/// Upstream `sanitizeExternalChatUrl`: public HTTPS only, no
/// userinfo, no private/loopback hosts; query and fragment are
/// discarded (signed URLs carry tokens there). Hand-parsed (no
/// URL crate); interior whitespace rejects (stricter than the JS
/// URL parser for bare text — token-bearing links are removed
/// either way, which is the safe direction).
fn proj_sanitize_external_url(candidate: &str) -> Option<String> {
    let c = candidate.trim();
    if c.is_empty() || c.len() > 2048 {
        return None;
    }
    if c.bytes().any(|byte| byte <= 0x1f || byte == 0x7f) || c.chars().any(char::is_whitespace) {
        return None;
    }
    let bytes = c.as_bytes();
    if bytes.len() < 8 || !bytes[..8].eq_ignore_ascii_case(b"https://") {
        return None;
    }
    let rest = &c[8..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let after = &rest[auth_end..];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let is_ipv6 = authority.starts_with('[');
    let (host_raw, port_raw): (&str, Option<&str>) = if is_ipv6 {
        let stripped = &authority[1..];
        let close = stripped.find(']')?;
        let host = &stripped[..close];
        let tail = &stripped[close + 1..];
        if tail.is_empty() {
            (host, None)
        } else {
            let port = tail.strip_prefix(':')?;
            (host, Some(port))
        }
    } else {
        match authority.find(':') {
            Some(idx) => (&authority[..idx], Some(&authority[idx + 1..])),
            None => (authority, None),
        }
    };
    if host_raw.is_empty() {
        return None;
    }
    let mut port_part = String::new();
    if let Some(port) = port_raw
        && !port.is_empty()
    {
        if !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let value: u32 = port.parse().ok()?;
        if value > 65535 {
            return None;
        }
        if value != 443 {
            port_part = format!(":{value}");
        }
    }
    let host = host_raw.to_ascii_lowercase();
    let h = host.as_str();
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
        || h == "::1"
    {
        return None;
    }
    if is_ipv6 {
        for prefix in ["fc", "fd", "fe8", "fe9", "fea", "feb"] {
            if let Some(tail) = h.strip_prefix(prefix)
                && tail
                    .bytes()
                    .all(|byte| byte.is_ascii_hexdigit() || byte == b':')
            {
                return None;
            }
        }
    }
    if h.starts_with("127.")
        || h.starts_with("10.")
        || h.starts_with("0.")
        || h.starts_with("169.254.")
        || h.starts_with("192.168.")
    {
        return None;
    }
    if let Some(mid) = h.strip_prefix("172.")
        && let Some((second, _)) = mid.split_once('.')
        && let Ok(second) = second.parse::<u32>()
        && (16..=31).contains(&second)
    {
        return None;
    }
    if !is_ipv6
        && h.bytes().any(|byte| {
            matches!(
                byte,
                b'<' | b'>'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'/'
                    | b'?'
                    | b'#'
                    | b'@'
                    | b':'
                    | b'['
                    | b']'
                    | b'\\'
            )
        })
    {
        return None;
    }
    let path_end = after.find(['?', '#']).unwrap_or(after.len());
    let path = &after[..path_end];
    let display_host = if is_ipv6 {
        format!("[{h}]")
    } else {
        host.clone()
    };
    if path.is_empty() {
        Some(format!("https://{display_host}{port_part}/"))
    } else {
        Some(format!("https://{display_host}{port_part}{path}"))
    }
}

fn proj_sanitize_markdown_links(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input.as_bytes()[i] == b'['
            && let Some(rel) = input[i + 1..].find("](")
        {
            let label = &input[i + 1..i + 1 + rel];
            let label_ok = !label.is_empty()
                && label.chars().count() <= 500
                && !label.contains(']')
                && !label.contains('\n')
                && !label.contains('\r');
            let href_start = i + 1 + rel + 2;
            if label_ok
                && href_start < input.len()
                && let Some(crel) = input[href_start..].find(')')
            {
                let href = &input[href_start..href_start + crel];
                if !href.is_empty() && !href.contains('\n') && !href.contains('\r') {
                    match proj_sanitize_external_url(href) {
                        Some(safe) => {
                            out.push('[');
                            out.push_str(label);
                            out.push_str("](");
                            out.push_str(&safe);
                            out.push(')');
                        }
                        None => out.push_str(label),
                    }
                    i = href_start + crel + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn proj_sanitize_autolinks(input: &str) -> String {
    let lower = proj_lower(input);
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input.as_bytes()[i] == b'<' {
            let rest_lower = &lower[i + 1..];
            let scheme_len = if rest_lower.starts_with("https://") {
                Some(8)
            } else if rest_lower.starts_with("http://") {
                Some(7)
            } else {
                None
            };
            if let Some(scheme_len) = scheme_len
                && let Some(rel) = input[i + 1..].find('>')
            {
                let inner = &input[i + 1..i + 1 + rel];
                let inner_ok = inner.len() > scheme_len
                    && !inner.chars().any(|ch| ch.is_whitespace() || ch == '<');
                if inner_ok {
                    match proj_sanitize_external_url(inner) {
                        Some(safe) => {
                            out.push('<');
                            out.push_str(&safe);
                            out.push('>');
                        }
                        None => out.push_str("[link removed]"),
                    }
                    i += 1 + rel + 1;
                    continue;
                }
            }
        }
        let ch = input[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn proj_sanitize_plain_urls(input: &str) -> String {
    let lower = proj_lower(input);
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let mut found: Option<usize> = None;
        let mut scan = i;
        while let Some(rel) = lower[scan..].find("http") {
            let at = scan + rel;
            if lower[at..].starts_with("https://") || lower[at..].starts_with("http://") {
                found = Some(at);
                break;
            }
            scan = at + 4;
        }
        let Some(at) = found else {
            out.push_str(&input[i..]);
            break;
        };
        out.push_str(&input[i..at]);
        let mut end = at;
        while end < input.len() {
            let ch = input[end..].chars().next().expect("char boundary");
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'' | '`') {
                break;
            }
            end += ch.len_utf8();
        }
        let run = &input[at..end];
        let trailing_len = run
            .bytes()
            .rev()
            .take_while(|byte| matches!(byte, b'.' | b',' | b';' | b':' | b'!' | b'?'))
            .count();
        let candidate = &run[..run.len() - trailing_len];
        let trailing = &run[run.len() - trailing_len..];
        match proj_sanitize_external_url(candidate) {
            Some(safe) => out.push_str(&safe),
            None => out.push_str("[link removed]"),
        }
        out.push_str(trailing);
        i = end;
    }
    out
}

fn proj_strip_unsafe_schemes(input: &str) -> String {
    let lower = proj_lower(input);
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        let boundary = i == 0 || !proj_is_word_byte(bytes[i - 1]);
        let mut replaced = false;
        if boundary {
            for scheme in ["javascript", "vbscript", "data", "file", "ssh"] {
                if lower[i..].starts_with(scheme) && lower[i + scheme.len()..].starts_with(':') {
                    let mut end = i + scheme.len() + 1;
                    let mut count = 0usize;
                    while end < input.len() {
                        let ch = input[end..].chars().next().expect("char boundary");
                        if ch.is_whitespace()
                            || matches!(ch, '<' | '>' | '"' | '\'' | '`' | ')' | ']')
                        {
                            break;
                        }
                        end += ch.len_utf8();
                        count += 1;
                    }
                    if count > 0 {
                        out.push_str("[link removed]");
                        i = end;
                        replaced = true;
                    }
                    break;
                }
            }
        }
        if replaced {
            continue;
        }
        let ch = input[i..].chars().next().expect("char boundary");
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn proj_sanitize_urls(input: &str) -> String {
    let after_markdown = proj_sanitize_markdown_links(input);
    let after_autolink = proj_sanitize_autolinks(&after_markdown);
    let after_plain = proj_sanitize_plain_urls(&after_autolink);
    proj_strip_unsafe_schemes(&after_plain)
}

fn proj_redact_private_keys(input: &str) -> String {
    fn between_ok(between: &str) -> bool {
        between.is_empty()
            || (between.len() > 1
                && between.starts_with(' ')
                && between[1..]
                    .bytes()
                    .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit()))
    }
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = input[search..].find("-----BEGIN") {
        let begin = search + rel;
        // The space before PRIVATE KEY is part of the marker (the
        // optional ` [A-Z0-9]+` group sits between BEGIN and it).
        let Some(priv_rel) = input[begin + 10..].find(" PRIVATE KEY-----") else {
            break;
        };
        let priv_start = begin + 10 + priv_rel;
        if !between_ok(&input[begin + 10..priv_start]) {
            search = begin + 10;
            continue;
        }
        let after_begin = priv_start + " PRIVATE KEY-----".len();
        let Some(end_rel) = input[after_begin..].find("-----END") else {
            break;
        };
        let end_begin = after_begin + end_rel;
        let Some(end_priv_rel) = input[end_begin + 8..].find(" PRIVATE KEY-----") else {
            break;
        };
        let end_priv = end_begin + 8 + end_priv_rel;
        if !between_ok(&input[end_begin + 8..end_priv]) {
            search = begin + 10;
            continue;
        }
        let end = end_priv + " PRIVATE KEY-----".len();
        out.push_str(&input[cursor..begin]);
        out.push_str("[REDACTED]");
        cursor = end;
        search = end;
    }
    out.push_str(&input[cursor..]);
    out
}

fn proj_known_credential_len(rest: &str) -> Option<usize> {
    fn run(bytes: &[u8], mut idx: usize, pred: fn(u8) -> bool) -> usize {
        let start = idx;
        while idx < bytes.len() && pred(bytes[idx]) {
            idx += 1;
        }
        idx - start
    }
    let bytes = rest.as_bytes();
    let next_is_word = |at: usize| at < bytes.len() && proj_is_word_byte(bytes[at]);
    if let Some(stripped) = rest.strip_prefix("sk-") {
        let len = run(stripped.as_bytes(), 0, |b| {
            b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
        });
        if len >= 16 {
            return Some(3 + len);
        }
    }
    if rest.starts_with("xox")
        && bytes.len() > 4
        && matches!(bytes[3], b'b' | b'a' | b'p' | b'r' | b's')
        && bytes[4] == b'-'
    {
        let len = run(bytes, 5, |b| b.is_ascii_alphanumeric() || b == b'-');
        if len >= 10 && !next_is_word(5 + len) {
            return Some(5 + len);
        }
    }
    if rest.starts_with("gh")
        && bytes.len() > 4
        && matches!(bytes[2], b'p' | b'o' | b'u' | b's' | b'r')
        && bytes[3] == b'_'
    {
        let len = run(bytes, 4, |b| b.is_ascii_alphanumeric());
        if len >= 20 && !next_is_word(4 + len) {
            return Some(4 + len);
        }
    }
    if let Some(stripped) = rest.strip_prefix("github_pat_") {
        let len = run(stripped.as_bytes(), 0, |b| {
            b.is_ascii_alphanumeric() || b == b'_'
        });
        if len >= 20 {
            return Some("github_pat_".len() + len);
        }
    }
    if let Some(stripped) = rest.strip_prefix("npm_") {
        let len = run(stripped.as_bytes(), 0, |b| b.is_ascii_alphanumeric());
        if len >= 20 && !next_is_word(4 + len) {
            return Some(4 + len);
        }
    }
    if let Some(stripped) = rest.strip_prefix("AIza") {
        let len = run(stripped.as_bytes(), 0, |b| {
            b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
        });
        if len >= 20 {
            return Some(4 + len);
        }
    }
    if let Some(stripped) = rest.strip_prefix("AKIA") {
        let len = run(stripped.as_bytes(), 0, |b| {
            b.is_ascii_digit() || b.is_ascii_uppercase()
        });
        if len == 16 && !next_is_word(4 + len) {
            return Some(4 + len);
        }
    }
    None
}

fn proj_redact_known_credentials(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < input.len() {
        let boundary = i == 0 || !proj_is_word_byte(bytes[i - 1]);
        if boundary && let Some(len) = proj_known_credential_len(&input[i..]) {
            out.push_str(&input[cursor..i]);
            out.push_str("[REDACTED]");
            i += len;
            cursor = i;
            continue;
        }
        let ch = input[i..].chars().next().expect("char boundary");
        i += ch.len_utf8();
    }
    out.push_str(&input[cursor..]);
    out
}

const PROJ_CREDENTIAL_LABELS: &[&str] = &[
    "webhook secret",
    "webhook-secret",
    "webhook_secret",
    "access token",
    "access-token",
    "access_token",
    "refresh token",
    "refresh-token",
    "refresh_token",
    "client secret",
    "client-secret",
    "client_secret",
    "auth token",
    "auth-token",
    "auth_token",
    "credential",
    "password",
    "api-key",
    "api_key",
    "api key",
    "apikey",
    "passwd",
    "secret",
    "token",
];

fn proj_redact_labeled_credentials(input: &str) -> String {
    let lower = proj_lower(input);
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut i = 0usize;
    while i < input.len() {
        let boundary = i == 0 || !proj_is_word_byte(bytes[i - 1]);
        let mut matched: Option<(usize, usize)> = None;
        if boundary {
            for label in PROJ_CREDENTIAL_LABELS {
                if !lower[i..].starts_with(label) {
                    continue;
                }
                let mut pos = i + label.len();
                while pos < input.len()
                    && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
                {
                    pos += 1;
                }
                if pos >= input.len() || (bytes[pos] != b'=' && bytes[pos] != b':') {
                    continue;
                }
                pos += 1;
                while pos < input.len()
                    && matches!(bytes[pos], b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
                {
                    pos += 1;
                }
                if input[pos..].starts_with("[REDACTED]") {
                    continue;
                }
                let value_end = if pos < input.len() && matches!(bytes[pos], b'"' | b'\'' | b'`') {
                    let quote = bytes[pos];
                    match input[pos + 1..].find(quote as char) {
                        Some(rel) => pos + 1 + rel + 1,
                        None => {
                            let mut end = pos;
                            while end < input.len() {
                                let ch = input[end..].chars().next().expect("char boundary");
                                if ch.is_whitespace() || matches!(ch, ',' | ';' | '}' | ']') {
                                    break;
                                }
                                end += ch.len_utf8();
                            }
                            end
                        }
                    }
                } else {
                    let mut end = pos;
                    while end < input.len() {
                        let ch = input[end..].chars().next().expect("char boundary");
                        if ch.is_whitespace() || matches!(ch, ',' | ';' | '}' | ']') {
                            break;
                        }
                        end += ch.len_utf8();
                    }
                    end
                };
                if value_end > pos {
                    matched = Some((pos, value_end));
                    break;
                }
            }
        }
        match matched {
            Some((value_start, value_end)) => {
                out.push_str(&input[cursor..value_start]);
                out.push_str("[REDACTED]");
                cursor = value_end;
                i = value_end;
            }
            None => {
                let ch = input[i..].chars().next().expect("char boundary");
                i += ch.len_utf8();
            }
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn proj_redact_connection_strings(input: &str) -> String {
    const SCHEMES: &[&str] = &[
        "mongodb+srv",
        "postgresql",
        "postgres",
        "mongodb",
        "mysql",
        "redis",
        "amqps",
        "amqp",
        "sftp",
        "ftp",
    ];
    let lower = proj_lower(input);
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find("://") {
        let at = search + rel;
        let mut scheme_start: Option<usize> = None;
        for scheme in SCHEMES {
            if at >= scheme.len() && lower[..at].ends_with(scheme) {
                let start = at - scheme.len();
                let boundary = start == 0 || !proj_is_word_byte(lower.as_bytes()[start - 1]);
                if boundary {
                    scheme_start = Some(start);
                }
                break;
            }
        }
        let Some(start) = scheme_start else {
            search = at + 3;
            continue;
        };
        let mut end = at + 3;
        while end < input.len() {
            let ch = input[end..].chars().next().expect("char boundary");
            if ch.is_whitespace() || matches!(ch, '<' | '>' | '(' | ')') {
                break;
            }
            end += ch.len_utf8();
        }
        if end > at + 3 {
            out.push_str(&input[cursor..start]);
            out.push_str("[REDACTED]");
            cursor = end;
            search = end;
        } else {
            search = at + 3;
        }
    }
    out.push_str(&input[cursor..]);
    out
}

fn proj_sanitize_credentials(input: &str) -> String {
    let after_domain = paperclip_domain::redaction::redact_text(input);
    let after_keys = proj_redact_private_keys(&after_domain);
    let after_known = proj_redact_known_credentials(&after_keys);
    let after_labeled = proj_redact_labeled_credentials(&after_known);
    proj_redact_connection_strings(&after_labeled)
}

fn proj_neutralize_broadcasts(input: &str) -> String {
    // Slack form first (upstream order): `<!channel>` etc.
    let lower = proj_lower(input);
    let mut slack_done = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let mut search = 0usize;
    while let Some(rel) = lower[search..].find("<!") {
        let at = search + rel;
        let mut hit: Option<usize> = None;
        for name in ["everyone", "channel", "group", "here"] {
            if lower[at + 2..].starts_with(name) && lower[at + 2 + name.len()..].starts_with('>') {
                hit = Some(at + 2 + name.len() + 1);
                slack_done.push_str(&input[cursor..at]);
                slack_done.push('@');
                slack_done.push('\u{200b}');
                slack_done.push_str(&input[at + 2..at + 2 + name.len()]);
                cursor = hit.expect("hit");
                search = cursor;
                break;
            }
        }
        if hit.is_none() {
            search = at + 2;
        }
    }
    slack_done.push_str(&input[cursor..]);
    // Provider form: `@channel` / `@here` / `@everyone` / `@all`.
    let lower2 = proj_lower(&slack_done);
    let bytes2 = slack_done.as_bytes();
    let mut out = String::with_capacity(slack_done.len());
    let mut cursor2 = 0usize;
    let mut i = 0usize;
    while i < slack_done.len() {
        if bytes2[i] == b'@' {
            let mut hit_len: Option<usize> = None;
            for name in ["channel", "everyone", "here", "all"] {
                if lower2[i + 1..].starts_with(name) {
                    let after = i + 1 + name.len();
                    let boundary = after >= slack_done.len() || !proj_is_word_byte(bytes2[after]);
                    if boundary {
                        hit_len = Some(name.len());
                        break;
                    }
                }
            }
            if let Some(name_len) = hit_len {
                out.push_str(&slack_done[cursor2..i]);
                out.push('@');
                out.push('\u{200b}');
                out.push_str(&slack_done[i + 1..i + 1 + name_len]);
                i += 1 + name_len;
                cursor2 = i;
                continue;
            }
        }
        let ch = slack_done[i..].chars().next().expect("char boundary");
        i += ch.len_utf8();
    }
    out.push_str(&slack_done[cursor2..]);
    out
}

/// Project outbound publication text (gap-fix F2): the only text
/// allowed to cross into a provider payload. Mirrors upstream
/// `projectSafeChatPublicationText` pass order for the single-part
/// text payloads staged this phase (cards/attachments/progress
/// are dispatch-slice shapes, pin 4). Upstream processing-limit
/// throws are not ported: board text is already bounded to
/// 100k characters by the route validator and the scanners are
/// linear; every input yields a safe projected string.
pub(crate) fn project_publication_text(input: &str) -> String {
    let mut output = proj_strip_pipe_tokens(input);
    output = proj_strip_hidden_tags(&output);
    output = proj_strip_unclosed_tags(&output);
    output = proj_strip_hidden_fences(&output);
    output = proj_strip_unclosed_fences(&output);
    output = proj_strip_html_comments(&output);
    output = proj_strip_hidden_sections(&output);
    output = proj_sanitize_urls(&output);
    output = proj_sanitize_credentials(&output);
    output = proj_neutralize_broadcasts(&output);
    // Trailing inline whitespace before newlines, then 3+ newlines
    // collapse to 2 (upstream cleanup), then trim.
    let trimmed_lines: Vec<&str> = output
        .split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect();
    output = trimmed_lines.join("\n");
    let mut collapsed = String::with_capacity(output.len());
    let mut run = 0usize;
    for ch in output.chars() {
        if ch == '\n' {
            run += 1;
            if run <= 2 {
                collapsed.push(ch);
            }
        } else {
            run = 0;
            collapsed.push(ch);
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() {
        "Update available in Paperclip.".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Stage a publication (Phase 22 D1): strict union body —
/// `{commentId}` XOR `{body, idempotencyKey, attachmentIds?}` —
/// inserts one `pending` row and answers 201 with the batch
/// head. No provider call happens on this path: a job sends what
/// waits for Slack (P115), and nothing goes to other providers yet.
async fn create_chat_publication(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, conversation_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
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
    let issue_id = conversation
        .get("issueId")
        .and_then(Value::as_str)
        .and_then(|text| Uuid::parse_str(text).ok())
        .ok_or_else(|| ApiError::internal("chat conversation row missing issueId"))?;

    if !task_readable(&state, &actor, &endpoint, issue_id).await? {
        return Err(ApiError::not_found("chat conversation not found"));
    }

    let map = obj(&body)?;
    reject_unknown_keys(
        map,
        &["commentId", "body", "idempotencyKey", "attachmentIds"],
    )?;
    let comment_arm = map.contains_key("commentId");
    let comment_id = if comment_arm {
        if map.len() != 1 {
            return Err(validation(
                "commentId cannot be combined with body, idempotencyKey or attachmentIds",
            ));
        }
        let text = map
            .get("commentId")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("commentId must be a UUID"))?;
        Some(Uuid::parse_str(text).map_err(|_| validation("commentId must be a UUID"))?)
    } else {
        None
    };
    let board_text = if comment_arm {
        None
    } else {
        let raw = map
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("body is required"))?;
        let trimmed = raw.trim();
        let chars = trimmed.chars().count();
        if chars == 0 || chars > 100_000 {
            return Err(validation("body must be 1..=100000 characters"));
        }
        Some(trimmed.to_owned())
    };
    let client_key = if comment_arm {
        None
    } else {
        let raw = map
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .ok_or_else(|| validation("idempotencyKey is required"))?;
        let trimmed = raw.trim();
        let chars = trimmed.chars().count();
        if !(16..=200).contains(&chars) {
            return Err(validation("idempotencyKey must be 16..=200 characters"));
        }
        Some(trimmed.to_owned())
    };
    let attachment_count = match map.get("attachmentIds") {
        None | Some(Value::Null) => 0,
        Some(Value::Array(items)) => {
            if items.len() > 20 {
                return Err(validation("attachmentIds must be at most 20 entries"));
            }
            let mut seen = std::collections::HashSet::new();
            for item in items {
                let text = item
                    .as_str()
                    .ok_or_else(|| validation("attachmentIds must be UUIDs"))?;
                let parsed =
                    Uuid::parse_str(text).map_err(|_| validation("attachmentIds must be UUIDs"))?;
                if !seen.insert(parsed) {
                    return Err(validation("attachmentIds must be unique"));
                }
            }
            items.len()
        }
        Some(_) => return Err(validation("attachmentIds must be an array")),
    };

    if endpoint.publication_mode == "explicit" {
        return Err(validation("Use an explicit email send action"));
    }
    if attachment_count > 0 {
        return Err(validation(CHAT_ATTACHMENTS_DEFERRED));
    }

    if let Some(comment_id) = comment_id {
        let issue_text = issue_id.to_string();
        let comment = state
            .store
            .get_issue_comment(comment_id)
            .await?
            .filter(|row| row.get("issueId").and_then(Value::as_str) == Some(issue_text.as_str()))
            .ok_or_else(|| ApiError::not_found("Task comment not found"))?;
        let text = comment
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // Projected before staging (gap-fix F2); the stored
        // comment itself is never rewritten.
        let text = project_publication_text(&text);
        let key = format!("explicit:{comment_id}:{endpoint_id}");
        let (row, _) = state
            .store
            .create_chat_publication(
                endpoint.company_id,
                endpoint.id,
                conversation_uuid,
                issue_id,
                Some(comment_id),
                &key,
                &json!({ "text": text }),
            )
            .await?;
        let head = publication_batch_head(&state, &endpoint, conversation_uuid, &row).await?;
        message_waits();
        return Ok((StatusCode::CREATED, Json(publication_json(&head))));
    }

    let text = board_text.expect("board arm carries body");
    let client_key = client_key.expect("board arm carries idempotencyKey");
    let key = format!("explicit-board:{endpoint_id}:{conversation_uuid}:{client_key}");
    let author = board_comment_author(&actor);
    // Atomic staging (gap-fix F1): existing-key check, comment,
    // publication, and activity log commit together in one store
    // transaction, so a duplicate or failed insert writes NO new
    // comment. The payload text is projected first (gap-fix F2);
    // the comment body itself stores verbatim.
    let projected = project_publication_text(&text);
    let (row, _, comment) = state
        .store
        .create_board_chat_publication(
            endpoint.company_id,
            endpoint.id,
            conversation_uuid,
            issue_id,
            &author,
            &text,
            &key,
            &json!({ "text": projected }),
        )
        .await?;
    message_waits();
    // None when it was sent before.
    if let Some(comment) = comment {
        match state.store.get_issue(issue_id).await {
            Ok(task) => outdate_questions(&state, &actor, &task, comment).await,
            Err(err) => tracing::warn!(%err, %issue_id, "questions stay open after a comment"),
        }
    }
    let head = publication_batch_head(&state, &endpoint, conversation_uuid, &row).await?;
    Ok((StatusCode::CREATED, Json(publication_json(&head))))
}

/// Batch status for one staged publication (Phase 22 D1):
/// counters and head follow `projectChatPublicationBatch`
/// verbatim; with staged rows this honestly yields zero settled.
async fn get_chat_publication_status(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, conversation_id, publication_id)): Path<(String, String, String)>,
) -> Result<Json<Value>, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let conversation_uuid = path_uuid(&conversation_id)?;
    let publication_uuid = path_uuid(&publication_id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_board_or_assigned(&actor, &endpoint)?;
    let anchor = state
        .store
        .get_chat_publication(
            endpoint.company_id,
            endpoint.id,
            Some(conversation_uuid),
            publication_uuid,
        )
        .await?
        .ok_or_else(|| ApiError::not_found("Chat publication not found"))?;
    if !task_readable(&state, &actor, &endpoint, anchor.issue_id).await? {
        return Err(ApiError::not_found("Chat publication not found"));
    }
    let parts = state
        .store
        .list_chat_publications_for_batch(
            endpoint.company_id,
            endpoint.id,
            conversation_uuid,
            anchor.comment_id,
            anchor.id,
        )
        .await?;
    let head = status_batch_head(&parts)
        .cloned()
        .unwrap_or_else(|| anchor.clone());
    let published = parts.iter().filter(|p| p.state == "published").count();
    let awaiting_consent = parts
        .iter()
        .filter(|p| p.state == "awaiting_consent")
        .count();
    let cancelled = parts.iter().filter(|p| p.state == "cancelled").count();
    // Declined/expired are Teams file-transfer phases; no
    // fileTransfer is ever projected this phase (D22-4).
    let consistent = {
        let mut seen = std::collections::HashSet::new();
        parts.iter().all(|p| seen.insert(p.id))
    };
    let settled = published + cancelled;
    let can_dismiss = consistent && settled == parts.len();
    Ok(Json(json!({
        "publication": publication_summary_json(&head),
        "parts": parts.iter().map(publication_summary_json).collect::<Vec<_>>(),
        "total": parts.len(),
        "published": published,
        "awaitingConsent": awaiting_consent,
        "declined": 0,
        "expired": 0,
        "cancelled": cancelled,
        "settled": settled,
        "canDismiss": can_dismiss,
    })))
}

/// Replay: only a `failed` publication may replay (409 guard). It is
/// tried once more, when its chat is one that can be written to (P115).
pub(crate) async fn replay_chat_publication(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, publication_id)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let publication_uuid = path_uuid(&publication_id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let row = state
        .store
        .get_chat_publication(endpoint.company_id, endpoint.id, None, publication_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Publication not found"))?;
    if !task_readable(&state, &actor, &endpoint, row.issue_id).await? {
        return Err(ApiError::not_found("Publication not found"));
    }
    if row.state != "failed" {
        return Err(ApiError::conflict(
            "Only a failed publication can be replayed",
        ));
    }
    let store = &state.store;
    store.replay_message(endpoint.company_id, row.id).await?;
    message_waits();
    Ok(StatusCode::NO_CONTENT)
}

/// Resolve: only a `delivery_unknown` publication needs an
/// operator resolution (409 guard), which says that it is there, to
/// send it again or to give it up; `fileTransfer` is refused loud
/// (D22-4).
pub(crate) async fn resolve_chat_publication(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, publication_id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Result<StatusCode, ApiError> {
    let endpoint_id = path_uuid(&id)?;
    let publication_uuid = path_uuid(&publication_id)?;
    let endpoint = load_endpoint(&state, &actor, endpoint_id).await?;
    require_connection_manager(&state, &actor, endpoint.company_id).await?;
    let map = obj(&body)?;
    reject_unknown_keys(map, &["action", "fileTransfer"])?;
    let action = map
        .get("action")
        .and_then(Value::as_str)
        .ok_or_else(|| validation("action is required"))?;
    if !matches!(action, "mark_delivered" | "retry_anyway" | "cancel") {
        return Err(validation(
            "action must be one of mark_delivered, retry_anyway, cancel",
        ));
    }
    if let Some(transfer) = map.get("fileTransfer") {
        let transfer_map = transfer
            .as_object()
            .ok_or_else(|| validation("fileTransfer must be an object"))?;
        reject_unknown_keys(transfer_map, &["phase", "version"])?;
        let phase = transfer_map
            .get("phase")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .ok_or_else(|| validation("fileTransfer.phase is required"))?;
        let _ = phase;
        let version = transfer_map
            .get("version")
            .and_then(Value::as_i64)
            .filter(|value| *value > 0)
            .ok_or_else(|| validation("fileTransfer.version must be a positive integer"))?;
        let _ = version;
        return Err(validation(CHAT_FILE_TRANSFER_DEFERRED));
    }
    let row = state
        .store
        .get_chat_publication(endpoint.company_id, endpoint.id, None, publication_uuid)
        .await?
        .ok_or_else(|| ApiError::not_found("Publication not found"))?;
    if !task_readable(&state, &actor, &endpoint, row.issue_id).await? {
        return Err(ApiError::not_found("Publication not found"));
    }
    if row.state != "delivery_unknown" {
        return Err(ApiError::conflict(
            "Only an unconfirmed publication needs an operator resolution",
        ));
    }
    let settled = match action {
        "mark_delivered" => Settled::IsThere,
        "retry_anyway" => Settled::SendAgain,
        _ => Settled::GiveUp,
    };
    let by = board_comment_author(&actor);
    let store = &state.store;
    store
        .settle_message(endpoint.company_id, row.id, settled, &by)
        .await?;
    message_waits();
    Ok(StatusCode::NO_CONTENT)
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
pub(crate) async fn ingress_plaintext(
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
pub(crate) fn admission_open(status: &str) -> bool {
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
    let sponsor = endpoint.sponsor_user_id.as_deref();
    let new = NewChat {
        company: endpoint.company_id,
        endpoint: endpoint.id,
        agent: endpoint.assigned_agent_id,
        provider: "GitHub",
        title: &message.issue_title,
        channel: &message.external_conversation_id,
        thread: &message.external_thread_id,
        generation,
        url: message.provider_url.as_deref(),
        is_direct: message.is_direct_message,
        person: sponsor,
    };
    let begun = state.store.begin_chat(&new).await;
    let (conversation_id, issue_id) = begun.map_err(store_failure)?;
    finish_admission(
        state,
        endpoint,
        delivery_id,
        message,
        conversation_id,
        issue_id,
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
    // Phase 23 E1 ingress principal upsert (contract pin 3):
    // upsert the author principal and stamp the delivery BEFORE
    // the comment lands; a store failure here fails admission
    // loud (no comment admitted). Identity links are NOT
    // consulted at ingress in the bounded core; external
    // messages are always unlinked guests — no link row is read
    // on this path, and the guest author/low-trust stamp below
    // stay byte-identical whether or not a link exists.
    let principal = state
        .store
        .upsert_chat_external_principal(
            endpoint.company_id,
            &endpoint.provider,
            endpoint.provider_account_id.as_deref(),
            &message.external_user_id,
            "user",
            None,
            (endpoint.provider == "github").then_some(message.external_user_id.as_str()),
            false,
        )
        .await
        .map_err(store_failure)?;
    state
        .store
        .set_chat_delivery_principal(delivery_id, principal.id)
        .await
        .map_err(store_failure)?;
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
    let event = &message.provider_event_id;
    note_message(state, endpoint, (issue_id, comment_id), event).await;
    Ok((conversation_id, issue_id, comment_id))
}

async fn note_message(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    (issue_id, comment_id): (Uuid, Uuid),
    event: &str,
) {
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
                "providerEventId": event,
            }),
        )
        .await;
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

/// Takes in what somebody wrote in Slack. Its agent is woken by the job that
/// also sends the answers.
async fn take_in(
    state: &AppState,
    endpoint: &ChatEndpointRow,
    said: &SlackMessage,
) -> WebhookReply {
    let company = endpoint.company_id;
    let taken = state.store.take_slack_message(company, endpoint.id, said);
    let taken = match taken.await {
        Ok(Taken::Before(delivery)) => {
            return WebhookReply::Json(
                StatusCode::OK,
                json!({ "deliveryId": delivery, "deduplicated": true }),
            );
        }
        Ok(Taken::LeftOut(why)) => {
            tracing::info!(endpoint = %endpoint.id, why, "a message from Slack was left out");
            return ignored_reply();
        }
        Ok(Taken::In(taken)) => taken,
        Err(err) => return store_failure(err),
    };
    message_waits();
    let event = format!("slack:{}:{}", said.channel, said.ts);
    note_message(state, endpoint, (taken.task, taken.comment), &event).await;
    if let Some(person) = &taken.person {
        let person = stored_http_actor(Some(person), false);
        match state.store.get_issue(taken.task).await {
            Ok(task) => {
                if let Some(from) = taken.taken_up_from {
                    let details = json!({
                        "status": task.status,
                        "source": "chat:slack",
                        "reopened": true,
                        "reopenedFrom": from,
                        "_previous": { "status": from },
                    });
                    let entity = ("issue", task.id);
                    note_change(state, &person, company, "issue.updated", entity, &details).await;
                }
                outdate_questions(state, &person, &task, taken.comment).await;
            }
            Err(err) => {
                tracing::warn!(%err, issue = %taken.task, "questions stay open after a message");
            }
        }
    }
    WebhookReply::Json(
        StatusCode::ACCEPTED,
        json!({
            "deliveryId": taken.delivery,
            "conversationId": taken.conversation,
            "issueId": taken.task,
            "commentId": taken.comment,
            "deduplicated": false,
        }),
    )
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
            // Edits/deletes/joins and bot echoes never admit. A reply that is
            // also shown in the channel is one like the others.
            if event
                .get("subtype")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty() && s != "thread_broadcast")
            {
                return ignored_reply();
            }
            if event.get("bot_id").is_some() {
                return ignored_reply();
            }
            let (Some(text), Some(writer)) = (value_str(event, "text"), value_str(event, "user"))
            else {
                return ignored_reply();
            };
            let bot = endpoint.bot_external_id.as_deref();
            if text.trim().is_empty() || Some(writer) == bot {
                return ignored_reply();
            }
            let (Some(channel), Some(ts)) = (value_str(event, "channel"), value_str(event, "ts"))
            else {
                return ignored_reply();
            };
            if !admission_open(&endpoint.status) {
                return ignored_reply();
            }
            // Without a known bot only Slack itself can say that it is named.
            let names_bot = event_type == "app_mention"
                || bot.is_some_and(|bot| {
                    text.contains(&format!("<@{bot}>")) || text.contains(&format!("<@{bot}|"))
                });
            let mut words = plain_words(text, bot);
            if words.is_empty() {
                words = "Started a conversation by mentioning the agent.".to_owned();
            }
            let thread = value_str(event, "thread_ts").filter(|s| !s.is_empty());
            let said = SlackMessage {
                channel: channel.to_owned(),
                thread: thread.unwrap_or(ts).to_owned(),
                ts: ts.to_owned(),
                writer: writer.to_owned(),
                title: format!("Chat {channel}: {}", title_excerpt(&words, 80)),
                text: words,
                names_bot,
            };
            take_in(state, endpoint, &said).await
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
            let message = NormalizedMessage {
                provider_event_id: provider_event_id.clone(),
                external_user_id: user,
                text: text.to_owned(),
                external_conversation_id: repo.to_owned(),
                external_thread_id: number.clone(),
                provider_url: value_str(comment, "html_url").map(str::to_owned),
                is_direct_message: false,
                provider_message_id: comment_id_text,
                // Its title there is by anybody, and would tell the agent what to do.
                issue_title: format!("{repo} #{number}"),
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
    fn identity_link_account_requires_browser_session_provenance() {
        use crate::auth::BoardSource;

        let user_id = Uuid::new_v4();
        let company_id = Uuid::new_v4();
        for (source, accepted) in [(BoardSource::Session, true), (BoardSource::BoardKey, false)] {
            let actor = Actor::Board {
                user_id,
                source,
                company_scope: (source == BoardSource::BoardKey).then_some(company_id),
                instance_admin: false,
                memberships: vec![company_id],
                read_only_companies: vec![],
                read_only: false,
                restricted_key: false,
            };
            let identity = signed_in_board_user_id(&actor);
            assert_eq!(identity.is_ok(), accepted, "{source:?}");
            if let Ok(identity) = identity {
                assert_eq!(identity, user_id.to_string());
            }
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

    #[test]
    fn projection_plain_text_passthrough_and_cleanup() {
        assert_eq!(project_publication_text("hello staged"), "hello staged");
        assert_eq!(
            project_publication_text("  hello staged  \n\n\n\nworld  \n"),
            "hello staged\n\nworld"
        );
        assert_eq!(
            project_publication_text(""),
            "Update available in Paperclip."
        );
        assert_eq!(
            project_publication_text("<thinking>only hidden</thinking>"),
            "Update available in Paperclip."
        );
    }

    #[test]
    fn projection_strips_hidden_blocks_and_sections() {
        let input = "visible <thinking>secret-thought</thinking> tail\n\
                     <analysis>hidden analysis</analysis>\n\
                     ```reasoning\nfenced reasoning\n```\n\
                     <!-- hidden comment -->\n\
                     <|tool_call|>shown\n\
                     ## Internal notes:\n\
                     hidden section body\n\
                     # Results\n\
                     kept line\n\
                     thought: hidden line";
        let out = project_publication_text(input);
        assert!(out.contains("visible"), "{out}");
        assert!(out.contains("tail"), "{out}");
        assert!(out.contains("shown"), "{out}");
        assert!(out.contains("# Results"), "{out}");
        assert!(out.contains("kept line"), "{out}");
        for hidden in [
            "secret-thought",
            "hidden analysis",
            "fenced reasoning",
            "hidden comment",
            "hidden section body",
            "hidden line",
            "tool_call",
        ] {
            assert!(!out.contains(hidden), "{hidden} leaked into {out:?}");
        }
        // Unclosed hidden tag drops the tail (upstream `$` patterns).
        assert_eq!(project_publication_text("keep <thinking>drop"), "keep");
    }

    #[test]
    fn projection_sanitizes_urls_to_public_https() {
        let input = "see https://example.com/path?token=abc123 and \
                     http://example.com/plain and \
                     [docs](https://example.com/a?sig=xyz) and \
                     [local](http://127.0.0.1:8080/x) and \
                     javascript:alert(1) end";
        let out = project_publication_text(input);
        assert!(out.contains("https://example.com/path"), "{out}");
        assert!(!out.contains("token=abc123"), "{out}");
        assert!(!out.contains("http://example.com/plain"), "{out}");
        assert!(out.contains("[link removed]"), "{out}");
        assert!(out.contains("[docs](https://example.com/a)"), "{out}");
        assert!(!out.contains("sig=xyz"), "{out}");
        assert!(out.contains("local"), "{out}");
        assert!(!out.contains("127.0.0.1"), "{out}");
        assert!(!out.contains("javascript:"), "{out}");
        // Userinfo-bearing URLs are removed, query stripped.
        let out = project_publication_text("go https://user:pass@example.com/x?q=1 now");
        assert!(!out.contains("user:pass"), "{out}");
        assert!(out.contains("[link removed]"), "{out}");
        // Trailing sentence punctuation survives outside the URL.
        assert_eq!(
            project_publication_text("see https://example.com/a."),
            "see https://example.com/a."
        );
    }

    #[test]
    fn projection_redacts_credentials() {
        let sk = format!("sk-{}", "a".repeat(24));
        let gh = format!("ghp_{}", "b".repeat(24));
        let input = format!(
            "key {sk} other {gh} password: \"my secret phrase\" \
             postgres://user:pw@db.internal:5432/app done"
        );
        let out = project_publication_text(&input);
        assert!(!out.contains(&sk), "{out}");
        assert!(!out.contains(&gh), "{out}");
        assert!(!out.contains("my secret phrase"), "{out}");
        assert!(!out.contains("postgres://"), "{out}");
        assert!(!out.contains("user:pw"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
        // Private key blocks collapse to the marker.
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nabc123\n-----END RSA PRIVATE KEY-----";
        let out = project_publication_text(&format!("before {pem} after"));
        assert!(!out.contains("abc123"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");
        assert!(out.contains("before"), "{out}");
        assert!(out.contains("after"), "{out}");
        // Domain bearer redaction still applies.
        let out = project_publication_text("Authorization: Bearer abcdefghij0123456789 end");
        assert!(!out.contains("abcdefghij0123456789"), "{out}");
        assert!(out.contains("***REDACTED***"), "{out}");
    }

    #[test]
    fn projection_neutralizes_broadcasts() {
        let out = project_publication_text("hi @channel and <!here> folks @all");
        assert!(out.contains("@\u{200b}channel"), "{out:?}");
        assert!(out.contains("@\u{200b}here"), "{out:?}");
        assert!(out.contains("@\u{200b}all"), "{out:?}");
        assert!(!out.contains("@channel"), "{out:?}");
        // Ordinary mentions and words containing broadcast names stay.
        let out = project_publication_text("hi @alice, see @allergy notes");
        assert!(out.contains("@alice"), "{out}");
        assert!(out.contains("@allergy"), "{out}");
    }
}
