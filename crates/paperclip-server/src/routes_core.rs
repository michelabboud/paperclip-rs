//! Core control-plane routes: companies, agents (+keys, wakeups),
//! goals, projects, approvals, and heartbeat-run reads.
//!
//! Auth matrix (Phase 1): board reaches everything; an agent reaches
//! only its own company (cross-tenant answers 404, never 403), its own
//! record (restricted PATCH), its own wakeup, and — when the agent is
//! the company CEO — company PATCH. Board-only surfaces: company
//! create/delete, company list, agent hire/keys/lifecycle, approval
//! decisions. All bodies are `serde_json::Value`; missing required
//! fields are validation errors, bad path UUIDs are 404.

use std::collections::HashMap;
use std::str::FromStr;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, patch, post};
use paperclip_db::{
    AgentUpdate, SecretRef, Store, UserSecretDeclarationRef, UserSecretDeclarationRow,
};
use paperclip_domain::{
    AdapterType, AgentRole, AgentStatus, ApprovalStatus, ApprovalType, CompanyStatus,
    DEFAULT_ISSUE_PREFIX, GoalLevel, GoalStatus, ProjectStatus,
};
use serde::Serialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::AppState;
use crate::auth::{Actor, hash_agent_key};
use crate::error::ApiError;

type JsonResult = Result<(StatusCode, Json<Value>), ApiError>;

pub fn routes() -> axum::Router<AppState> {
    axum::Router::new()
        .route("/api/companies", get(list_companies).post(create_company))
        .route(
            "/api/companies/{cid}",
            get(get_company).patch(patch_company).delete(delete_company),
        )
        .route(
            "/api/companies/{cid}/agents",
            get(list_agents).post(create_agent),
        )
        .route("/api/companies/{cid}/agent-hires", post(create_agent))
        .route("/api/companies/{cid}/archive", post(delete_company))
        .route("/api/agents/{id}/budgets", patch(patch_agent_budget))
        .route("/api/agents/me", get(agent_me))
        .route("/api/agents/me/inbox-lite", get(agent_inbox_lite))
        .route(
            "/api/agents/{id}",
            get(get_agent).patch(patch_agent).delete(delete_agent),
        )
        .route("/api/agents/{id}/pause", post(agent_pause))
        .route("/api/agents/{id}/resume", post(agent_resume))
        .route("/api/agents/{id}/clear-error", post(agent_clear_error))
        .route("/api/agents/{id}/approve", post(agent_approve))
        .route("/api/agents/{id}/terminate", post(agent_terminate))
        .route("/api/agents/{id}/wakeup", post(agent_wakeup))
        .route("/api/agents/{id}/heartbeat/invoke", post(agent_wakeup))
        .route(
            "/api/agents/{id}/keys",
            get(list_agent_keys).post(create_agent_key),
        )
        .route("/api/agents/{id}/keys/{key_id}", delete(revoke_agent_key))
        .route(
            "/api/companies/{cid}/goals",
            get(list_goals).post(create_goal),
        )
        .route(
            "/api/goals/{id}",
            get(get_goal).patch(patch_goal).delete(delete_goal),
        )
        .route(
            "/api/companies/{cid}/projects",
            get(list_projects).post(create_project),
        )
        .route(
            "/api/projects/{id}",
            get(get_project).patch(patch_project).delete(delete_project),
        )
        .route(
            "/api/companies/{cid}/approvals",
            get(list_approvals).post(create_approval),
        )
        .route("/api/approvals/{id}", get(get_approval))
        .route("/api/approvals/{id}/approve", post(approve_approval))
        .route("/api/approvals/{id}/reject", post(reject_approval))
        .route(
            "/api/approvals/{id}/request-revision",
            post(request_revision_approval),
        )
        .route("/api/approvals/{id}/cancel", post(cancel_approval))
        .route("/api/approvals/{id}/resubmit", post(resubmit_approval))
        .route(
            "/api/companies/{cid}/heartbeat-runs",
            get(list_heartbeat_runs),
        )
        .route("/api/heartbeat-runs/{run_id}", get(get_heartbeat_run))
        .route(
            "/api/heartbeat-runs/{run_id}/events",
            get(list_heartbeat_run_events),
        )
        .route(
            "/api/heartbeat-runs/{run_id}/cancel",
            post(cancel_heartbeat_run),
        )
}

// -- helpers ---------------------------------------------------------------

fn to_json<T: Serialize>(value: &T) -> Result<Value, ApiError> {
    serde_json::to_value(value).map_err(|e| ApiError::internal(e.to_string()))
}

fn ok(value: Value) -> JsonResult {
    Ok((StatusCode::OK, Json(value)))
}

fn created(value: Value) -> JsonResult {
    Ok((StatusCode::CREATED, Json(value)))
}

/// Path UUIDs: anything unparseable is 404 (no oracle about the shape).
fn path_uuid(raw: &str) -> Result<Uuid, ApiError> {
    Uuid::parse_str(raw).map_err(|_| ApiError::not_found("resource not found"))
}

fn board_user_id(actor: &Actor) -> String {
    match actor {
        Actor::Board { user_id, .. } if !user_id.is_nil() => user_id.to_string(),
        _ => "local-board".to_owned(),
    }
}

/// Board after the company gate: cross-company agents already got 404
/// from `require_company`; same-company agents get the honest 403.
fn require_company_board(actor: &Actor, company_id: Uuid) -> Result<(), ApiError> {
    actor.require_company(company_id)?;
    actor.require_board()
}

fn require_agent_self(actor: &Actor, agent_id: Uuid) -> Result<(), ApiError> {
    match actor {
        Actor::Board { .. } => Ok(()),
        Actor::Agent { agent_id: own, .. } if *own == agent_id => Ok(()),
        Actor::Agent { .. } => Err(ApiError::forbidden("agent access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

/// H1: agent actors must not see adapter/runtime config values (env,
/// headers, commands). Replace those objects with `{}` in agent JSON;
/// board actors get the stored values unchanged.
fn strip_agent_config(actor: &Actor, value: &mut Value) {
    if !matches!(actor, Actor::Agent { .. }) {
        return;
    }
    if let Some(obj) = value.as_object_mut() {
        for key in ["adapterConfig", "runtimeConfig"] {
            if obj.contains_key(key) {
                obj.insert(key.to_owned(), json!({}));
            }
        }
    }
}

fn agent_value(actor: &Actor, agent: &paperclip_domain::Agent) -> Result<Value, ApiError> {
    let mut value = to_json(agent)?;
    strip_agent_config(actor, &mut value);
    Ok(value)
}

fn require_agent_actor(actor: &Actor) -> Result<(Uuid, Uuid), ApiError> {
    match actor {
        Actor::Agent {
            agent_id,
            company_id,
            ..
        } => Ok((*agent_id, *company_id)),
        Actor::Board { .. } => Err(ApiError::forbidden("agent access required")),
        Actor::None => Err(ApiError::unauthorized("authentication required")),
    }
}

fn object(body: &Value) -> Result<&serde_json::Map<String, Value>, ApiError> {
    body.as_object()
        .ok_or_else(|| ApiError::validation("request body must be a JSON object"))
}

fn required_str(body: &Value, field: &str) -> Result<String, ApiError> {
    match body.get(field) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        _ => Err(ApiError::validation(format!(
            "missing or invalid required field: {field}"
        ))),
    }
}

/// Present non-null string field; absent/null yields `None`.
fn opt_str(body: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a string"
        ))),
    }
}

/// `Some(inner)` when the key is present (`inner` is `None` for an
/// explicit JSON null = clear), `None` when absent.
fn present_str(body: &Value, field: &str) -> Result<Option<Option<String>>, ApiError> {
    if !object(body)?.contains_key(field) {
        return Ok(None);
    }
    Ok(Some(opt_str(body, field)?))
}

fn opt_uuid(body: &Value, field: &str) -> Result<Option<Uuid>, ApiError> {
    match opt_str(body, field)? {
        None => Ok(None),
        Some(text) => Uuid::parse_str(&text)
            .map(Some)
            .map_err(|_| ApiError::validation(format!("field {field} must be a UUID"))),
    }
}

fn present_uuid(body: &Value, field: &str) -> Result<Option<Option<Uuid>>, ApiError> {
    if !object(body)?.contains_key(field) {
        return Ok(None);
    }
    Ok(Some(opt_uuid(body, field)?))
}

fn opt_i64(body: &Value, field: &str) -> Result<Option<i64>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| ApiError::validation(format!("field {field} must be an integer")))
            .map(Some),
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be an integer"
        ))),
    }
}

fn opt_bool(body: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ApiError::validation(format!(
            "field {field} must be a boolean"
        ))),
    }
}

fn opt_enum<T>(body: &Value, field: &str) -> Result<Option<T>, ApiError>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    match opt_str(body, field)? {
        None => Ok(None),
        Some(text) => T::from_str(&text)
            .map(Some)
            .map_err(|e| ApiError::validation(format!("field {field}: {e}"))),
    }
}

async fn fetch_company(store: &Store, cid: Uuid) -> Result<paperclip_domain::Company, ApiError> {
    Ok(store.get_company(cid).await?)
}

async fn fetch_agent(store: &Store, id: Uuid) -> Result<paperclip_domain::Agent, ApiError> {
    Ok(store.get_agent(id).await?)
}

// -- companies -------------------------------------------------------------

async fn list_companies(State(state): State<AppState>, actor: Actor) -> JsonResult {
    actor.require_board()?;
    let companies = state.store.list_companies().await?;
    ok(to_json(&companies)?)
}

async fn create_company(
    State(state): State<AppState>,
    actor: Actor,
    Json(body): Json<Value>,
) -> JsonResult {
    actor.require_board()?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let prefix = opt_str(&body, "issuePrefix")?.unwrap_or_else(|| DEFAULT_ISSUE_PREFIX.to_owned());
    let company = state.store.create_company(&name, &prefix).await?;
    created(to_json(&company)?)
}

async fn get_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    let company = fetch_company(&state.store, cid).await?;
    actor.require_company(company.id)?;
    ok(to_json(&company)?)
}

async fn patch_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    let company = fetch_company(&state.store, cid).await?;
    actor.require_company(cid)?;
    if !actor.is_board() {
        // Agent actor: only the same-company CEO may patch the company.
        let (agent_id, _) = require_agent_actor(&actor)?;
        let caller = fetch_agent(&state.store, agent_id).await?;
        if caller.role != AgentRole::Ceo || caller.company_id != cid {
            return Err(ApiError::forbidden(
                "only the company CEO or board may update the company",
            ));
        }
        // H3: a CEO agent may patch only name/description.
        let obj = object(&body)?;
        for forbidden in [
            "budgetMonthlyCents",
            "status",
            "requireBoardApprovalForNewAgents",
        ] {
            if obj.contains_key(forbidden) {
                return Err(ApiError::forbidden(format!(
                    "agents may not patch company field {forbidden}"
                )));
            }
        }
    }
    object(&body)?;
    let name = opt_str(&body, "name")?;
    let description = present_str(&body, "description")?;
    let status: Option<CompanyStatus> = opt_enum(&body, "status")?;
    let budget = opt_i64(&body, "budgetMonthlyCents")?;
    if let Some(budget) = budget
        && budget < 0
    {
        return Err(ApiError::validation(
            "budgetMonthlyCents must not be negative",
        ));
    }
    let require_board = opt_bool(&body, "requireBoardApprovalForNewAgents")?;
    let updated = state
        .store
        .update_company(
            cid,
            name.as_deref(),
            description.as_ref().map(|inner| inner.as_deref()),
            status,
            budget,
            require_board,
        )
        .await?;
    let _ = company;
    ok(to_json(&updated)?)
}

async fn delete_company(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    let company = fetch_company(&state.store, cid).await?;
    require_company_board(&actor, company.id)?;
    let archived = state.store.archive_company(cid).await?;
    ok(to_json(&archived)?)
}

// -- agents ----------------------------------------------------------------

async fn list_agents(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let agents = state.store.list_agents(cid).await?;
    let mut values = Vec::with_capacity(agents.len());
    for agent in &agents {
        values.push(agent_value(&actor, agent)?);
    }
    ok(Value::Array(values))
}

/// Credential-key substrings for the write-time predicate below.
/// Server-local copy of `CREDENTIAL_KEY_PARTS` in
/// `crates/paperclip-domain/src/redaction.rs` (the domain crate is
/// frozen this phase, contract section 2 — drift note: if the
/// domain list changes, revisit this copy and the allowlist).
const ADAPTER_CONFIG_CREDENTIAL_KEY_PARTS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "authorization",
    "credential",
    "private_key",
    "access_key",
    "client_secret",
    "cookie",
    "master_key",
    "encryption_key",
    "session",
    "pwd",
    "passphrase",
];

/// Exact (lowercased) adapter-config keys vendors legitimately
/// consume as credentials, enumerated from the adapter bodies
/// before the reject was enabled (contract section 9,
/// allowlist-gated): `apiKey` (cursor_cloud, hermes_gateway),
/// `token` (hermes_gateway alias, openclaw_gateway fallback),
/// `authToken` / `deviceToken` / `password` / `sessionKey` /
/// `devicePrivateKeyPem` (openclaw_gateway config parse), and the
/// credential-shaped header names openclaw resolves from the
/// `headers` map. Any other credential-shaped key is rejected at
/// write; use company secrets for inline credentials instead.
const ADAPTER_CONFIG_CREDENTIAL_ALLOWLIST: &[&str] = &[
    "apikey",
    "token",
    "authtoken",
    "devicetoken",
    "password",
    "sessionkey",
    "deviceprivatekeypem",
    "x-openclaw-token",
    "x-openclaw-auth",
    "authorization",
];

/// First credential-shaped key carrying material in `value`
/// (recursive; walker exemptions mirror `redact_value`: null and
/// number values carry no secret material, and a blank string is
/// not material either). The key name only is reported — never
/// the value.
/// Whether `map` is a collector-valid plain `secret_ref`
/// reference: `type == "secret_ref"` with a GUID-shaped
/// string `secretId` (the collector's own untrimmed shape,
/// `parse_plain_secret_binding`). Only such an object earns
/// the S7 exemption below — a non-GUID `secretId` is inline
/// material the collector silently skips, so exempting it
/// would persist a plaintext credential in `adapterConfig`
/// with no binding row.
fn is_valid_secret_ref_object(map: &serde_json::Map<String, Value>) -> bool {
    map.get("type").and_then(Value::as_str) == Some("secret_ref")
        && map
            .get("secretId")
            .and_then(Value::as_str)
            .is_some_and(is_guid_shape)
}

fn credential_adapter_config_key(value: &Value) -> Option<String> {
    match value {
        Value::Object(map) => {
            // Phase 25 G2: a typed `secret_ref` object carries
            // an id reference, not credential material, so its
            // parent key (e.g. `env.SLACK_BOT_TOKEN` or an
            // `access.<ALIAS>` site) and its own `secretId`
            // field are not flagged here; every other field
            // still walks normally, and `user_secret_ref`
            // posture is unchanged (Phase 24 S7 pin). The
            // exemption requires a GUID-shaped `secretId`
            // (see `is_valid_secret_ref_object`): a non-GUID
            // value flags `secretId` itself and its parent key.
            let ref_object = is_valid_secret_ref_object(map);
            for (key, val) in map {
                let lower = key.to_lowercase();
                let material = !matches!(val, Value::Null | Value::Number(_))
                    && !matches!(val, Value::String(text) if text.trim().is_empty());
                let ref_value = val.as_object().is_some_and(is_valid_secret_ref_object);
                let ref_field = ref_object && key == "secretId";
                if material
                    && !ref_value
                    && !ref_field
                    && !ADAPTER_CONFIG_CREDENTIAL_ALLOWLIST.contains(&lower.as_str())
                    && ADAPTER_CONFIG_CREDENTIAL_KEY_PARTS
                        .iter()
                        .any(|part| lower.contains(part))
                {
                    return Some(key.clone());
                }
                if let Some(found) = credential_adapter_config_key(val) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(credential_adapter_config_key),
        _ => None,
    }
}

/// S7 secret-shaped `adapter_config` (contract section 9): reject
/// credential-keyed values at the agent write sites instead of
/// persisting inline secrets on the agent row. Read paths are
/// unchanged (agents already blanked on read; board plaintext
/// read remains for allowed fields).
fn reject_credential_adapter_config(value: &Value) -> Result<(), ApiError> {
    match credential_adapter_config_key(value) {
        Some(key) => Err(ApiError::validation(format!(
            "adapterConfig contains credential-shaped field {key:?}; use company secrets instead of inline credentials"
        ))),
        None => Ok(()),
    }
}

/// One parsed `user_secret_ref` binding (upstream
/// `envBindingUserSecretRefSchema`, `secret.ts:75-81`): `key`
/// trimmed to 1-120 chars of `[a-zA-Z0-9_.-]`, `version` absent /
/// `"latest"` / positive integer, `required` /
/// `allowMissingOverride` absent or bool. Any other shape is
/// invalid and the collector silently skips it (upstream
/// `safeParse` failure parity).
struct ParsedUserSecretBinding {
    key: String,
    version_selector: String,
    required: bool,
    allow_missing_override: bool,
}

fn parse_user_secret_binding(value: &Value) -> Option<ParsedUserSecretBinding> {
    let binding = value.as_object()?;
    if binding.get("type").and_then(Value::as_str) != Some("user_secret_ref") {
        return None;
    }
    let key = binding.get("key")?.as_str()?.trim();
    if key.is_empty()
        || key.len() > 120
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
    {
        return None;
    }
    let version_selector = match binding.get("version") {
        None => "latest".to_owned(),
        Some(Value::String(text)) if text == "latest" => "latest".to_owned(),
        Some(Value::Number(number)) => {
            if let Some(unsigned) = number.as_u64().filter(|version| *version > 0) {
                unsigned.to_string()
            } else if let Some(signed) = number.as_i64().filter(|version| *version > 0) {
                signed.to_string()
            } else {
                let float = number.as_f64()?;
                if float > 0.0 && float.fract() == 0.0 && float < 9_007_199_254_740_992.0 {
                    (float as i64).to_string()
                } else {
                    return None;
                }
            }
        }
        Some(_) => return None,
    };
    let required = match binding.get("required") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return None,
    };
    let allow_missing_override = match binding.get("allowMissingOverride") {
        None => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return None,
    };
    Some(ParsedUserSecretBinding {
        key: key.to_owned(),
        version_selector,
        required,
        allow_missing_override,
    })
}

/// One collected ref before definition resolution (upstream
/// `collectUserSecretRefs` output row).
struct CollectedUserSecretRef {
    definition_key: String,
    config_path: String,
    env_key: String,
    version_selector: String,
    required: bool,
    allow_missing_override: bool,
}

/// Upstream `collectUserSecretRefs` parity
/// (`agent-secret-bindings.ts:94-146`): non-record config yields
/// no refs; site A is each valid binding among the `env` record
/// entries (`env.<key>`); site B is each valid binding among the
/// remaining top-level entries (`<key>`). No deeper recursion.
/// Unknown binding fields (e.g. `label`) are dropped.
fn collect_user_secret_refs(adapter_config: &Value) -> Vec<CollectedUserSecretRef> {
    let Some(config) = adapter_config.as_object() else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    if let Some(env) = config.get("env").and_then(Value::as_object) {
        for (key, raw) in env {
            if let Some(parsed) = parse_user_secret_binding(raw) {
                refs.push(CollectedUserSecretRef {
                    definition_key: parsed.key,
                    config_path: format!("env.{key}"),
                    env_key: key.clone(),
                    version_selector: parsed.version_selector,
                    required: parsed.required,
                    allow_missing_override: parsed.allow_missing_override,
                });
            }
        }
    }
    for (key, raw) in config {
        if key == "env" {
            continue;
        }
        if let Some(parsed) = parse_user_secret_binding(raw) {
            refs.push(CollectedUserSecretRef {
                definition_key: parsed.key,
                config_path: key.clone(),
                env_key: key.clone(),
                version_selector: parsed.version_selector,
                required: parsed.required,
                allow_missing_override: parsed.allow_missing_override,
            });
        }
    }
    refs
}

/// Resolve every collected ref in collector order via the
/// company-scoped definition-by-key lookup. An unknown key
/// fails with the upstream composed 404 verbatim
/// (`secrets.ts:977-994` via `resolveUserSecretDefinition`);
/// a found definition syncs regardless of `status` (no
/// status gate at sync time).
async fn resolve_user_secret_refs(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    collected: &[CollectedUserSecretRef],
) -> Result<Vec<UserSecretDeclarationRef>, ApiError> {
    let mut refs = Vec::with_capacity(collected.len());
    for collected_ref in collected {
        let definition = store
            .get_user_secret_definition_by_key(company_id, &collected_ref.definition_key)
            .await
            .map_err(ApiError::from)?;
        let Some(definition) = definition else {
            return Err(ApiError::not_found(format!(
                "User secret definition not found for environment variable \"{}\", agent {}, definition key \"{}\"",
                collected_ref.env_key, agent_id, collected_ref.definition_key
            )));
        };
        refs.push(UserSecretDeclarationRef {
            definition_id: definition.id,
            config_path: collected_ref.config_path.clone(),
            env_key: collected_ref.env_key.clone(),
            version_selector: Some(collected_ref.version_selector.clone()),
            required: Some(collected_ref.required),
            allow_missing_override: Some(collected_ref.allow_missing_override),
            label: None,
        });
    }
    Ok(refs)
}

/// Replace-all sync of one agent target's user-secret
/// declarations (`syncUserSecretDeclarationsForTarget` parity).
async fn sync_agent_user_secret_declarations(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    refs: &[UserSecretDeclarationRef],
) -> Result<(), ApiError> {
    store
        .sync_user_secret_declarations_for_target(
            company_id,
            "agent",
            &agent_id.to_string(),
            refs,
            true,
            None,
        )
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// `SECRET_SHAPED_ACCESS_ALIAS_ERROR` verbatim (upstream
/// `packages/shared/src/validators/secret.ts:59-60`).
const SECRET_SHAPED_ACCESS_ALIAS_ERROR: &str = "Secret access alias looks like a secret or API token. Put an alias name (for example GH_TOKEN) in Alias, not the token itself.";

/// `AGENT_ACCESS_CONFIG_PATH_PREFIX` (`secrets.ts:108`).
const AGENT_ACCESS_CONFIG_PATH_PREFIX: &str = "access.";

/// `SECRET_PROJECTION_CLASSES` (`constants.ts:955`).
const SECRET_PROJECTION_CLASSES: [&str; 2] = ["unclassified", "class_3_static_lease"];

/// `CLASS3_STATIC_LEASE_ALLOWLIST` (`constants.ts:958-1001`):
/// exact `(key, targetType, configPath)` triples.
const CLASS3_STATIC_LEASE_ALLOWLIST: [(&str, &str, &str); 6] = [
    ("slack.bot_token", "agent", "env.SLACK_BOT_TOKEN"),
    ("slack.bot_token", "routine", "env.SLACK_BOT_TOKEN"),
    (
        "slack.bot_token",
        "tool_connection",
        "credentials.bot_token",
    ),
    ("discord.bot_token", "agent", "env.DISCORD_BOT_TOKEN"),
    ("discord.bot_token", "routine", "env.DISCORD_BOT_TOKEN"),
    (
        "discord.bot_token",
        "tool_connection",
        "credentials.bot_token",
    ),
];

/// True when the bytes from `start` run to the end of `text`
/// with at least `min` (and exactly `exact`, when given)
/// characters from the class — hand-rolled equivalents of
/// the anchored upstream patterns (no regex dependency).
fn suffix_run(
    text: &[u8],
    start: usize,
    min: usize,
    exact: Option<usize>,
    in_class: impl Fn(u8) -> bool,
) -> bool {
    if start > text.len() {
        return false;
    }
    let run = text[start..]
        .iter()
        .take_while(|byte| in_class(**byte))
        .count();
    start + run == text.len() && run >= min && exact.is_none_or(|want| run == want)
}

/// One dotted segment: at least `min` class chars, whole part.
fn segment_run(part: &[u8], min: usize, in_class: impl Fn(u8) -> bool) -> bool {
    part.len() >= min && part.iter().all(|byte| in_class(*byte))
}

/// `looksLikeCredentialToken` (`validators/secret.ts:31-54`):
/// the 16 `CREDENTIAL_TOKEN_PATTERNS`, trimmed first; the
/// `PRIVATE KEY` pattern is an unanchored search and the
/// `Bearer` pattern a case-insensitive prefix.
fn looks_like_credential_token(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    let text = trimmed.as_bytes();
    let alnum = |byte: u8| byte.is_ascii_alphanumeric();
    let alnum_us = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
    let dash_class = |byte: u8| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-');
    // `^gh[pousr]_[A-Za-z0-9_]{16,}$`
    if text.len() > 4
        && text.starts_with(b"gh")
        && matches!(text[2], b'p' | b'o' | b'u' | b's' | b'r')
        && text[3] == b'_'
        && suffix_run(text, 4, 16, None, alnum_us)
    {
        return true;
    }
    // `^github_pat_[A-Za-z0-9_]{16,}$`
    if text.starts_with(b"github_pat_") && suffix_run(text, 11, 16, None, alnum_us) {
        return true;
    }
    // `^sk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{12,}$` — the
    // optional prefixes are themselves in the trailing class,
    // so the plain remainder run is equivalent.
    if text.starts_with(b"sk-") && suffix_run(text, 3, 12, None, dash_class) {
        return true;
    }
    // `^(?:sk|rk)_(?:live|test)_[A-Za-z0-9]{16,}$`
    for prefix in [b"sk_live_", b"sk_test_", b"rk_live_", b"rk_test_"] {
        if text.starts_with(prefix) && suffix_run(text, prefix.len(), 16, None, alnum) {
            return true;
        }
    }
    // `^xox[baprs]-[A-Za-z0-9-]{10,}$`
    if text.len() > 5
        && text.starts_with(b"xox")
        && matches!(text[3], b'b' | b'a' | b'p' | b'r' | b's')
        && text[4] == b'-'
        && suffix_run(text, 5, 10, None, |byte| {
            byte.is_ascii_alphanumeric() || byte == b'-'
        })
    {
        return true;
    }
    // `^(?:AKIA|ASIA)[0-9A-Z]{16}$`
    if (text.starts_with(b"AKIA") || text.starts_with(b"ASIA"))
        && suffix_run(text, 4, 16, Some(16), |byte| {
            byte.is_ascii_digit() || byte.is_ascii_uppercase()
        })
    {
        return true;
    }
    // `^AIza[0-9A-Za-z\-_]{20,}$`
    if text.starts_with(b"AIza") && suffix_run(text, 4, 20, None, dash_class) {
        return true;
    }
    // `^glpat-[A-Za-z0-9_-]{16,}$`
    if text.starts_with(b"glpat-") && suffix_run(text, 6, 16, None, dash_class) {
        return true;
    }
    // `^npm_[A-Za-z0-9]{20,}$`, `^hf_...`, `^sbp_...`
    for prefix in [b"npm_".as_slice(), b"hf_", b"sbp_", b"lin_api_"] {
        if text.starts_with(prefix) && suffix_run(text, prefix.len(), 20, None, alnum) {
            return true;
        }
    }
    // `^SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}$`
    if let Some(rest) = text.strip_prefix(b"SG.".as_slice()) {
        let parts: Vec<&[u8]> = rest.split(|byte| *byte == b'.').collect();
        if parts.len() == 2
            && segment_run(parts[0], 16, dash_class)
            && segment_run(parts[1], 16, dash_class)
        {
            return true;
        }
    }
    // `^eyJ[A-Za-z0-9-_]{8,}\.[A-Za-z0-9-_]{8,}\.[A-Za-z0-9-_]{8,}$`
    if let Some(rest) = text.strip_prefix(b"eyJ") {
        let parts: Vec<&[u8]> = rest.split(|byte| *byte == b'.').collect();
        if parts.len() == 3 && parts.iter().all(|part| segment_run(part, 8, dash_class)) {
            return true;
        }
    }
    // `-----BEGIN (?:[A-Z ]+ )?PRIVATE KEY-----` (unanchored)
    if contains_private_key_header(text) {
        return true;
    }
    // `^Bearer\s+\S+/i` (prefix only)
    let lower_prefix: Vec<u8> = text.iter().take(6).map(u8::to_ascii_lowercase).collect();
    if lower_prefix == b"bearer" {
        let rest = &trimmed[6.min(trimmed.len())..];
        let mut chars = rest.chars();
        if let Some(first) = chars.next()
            && first.is_whitespace()
            && rest[first.len_utf8()..]
                .chars()
                .next()
                .is_some_and(|next| !next.is_whitespace())
        {
            return true;
        }
    }
    false
}

/// Unanchored `-----BEGIN (?:[A-Z ]+ )?PRIVATE KEY-----`.
fn contains_private_key_header(text: &[u8]) -> bool {
    let needle = b"-----BEGIN ";
    let tail = b"PRIVATE KEY-----";
    if text.len() < needle.len() + tail.len() {
        return false;
    }
    for start in 0..=text.len() - needle.len() {
        if &text[start..start + needle.len()] != needle {
            continue;
        }
        let rest = &text[start + needle.len()..];
        if rest.starts_with(tail) {
            return true;
        }
        let run = rest
            .iter()
            .take_while(|byte| byte.is_ascii_uppercase() || **byte == b' ')
            .count();
        for split in 1..=run {
            if rest[split..].starts_with(tail) {
                return true;
            }
        }
    }
    false
}

/// `ENV_VAR_NAME_RE` (`validators/secret.ts:15`).
fn is_env_var_name(text: &str) -> bool {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// `assertSafeAccessAlias` (`secrets.ts:908-915`): credential
/// shape first, then the env-name shape.
fn assert_safe_access_alias(alias: &str) -> Result<(), ApiError> {
    if looks_like_credential_token(alias) {
        return Err(ApiError::validation(SECRET_SHAPED_ACCESS_ALIAS_ERROR));
    }
    if !is_env_var_name(alias) {
        let shown = if alias.is_empty() { "(empty)" } else { alias };
        return Err(ApiError::validation(format!(
            "Invalid agent secret access alias: {shown}"
        )));
    }
    Ok(())
}

/// `assertSecretBindingConfigPath` (`secrets.ts:917-927`):
/// only `access.*` paths are checked; the non-agent arm is
/// unreachable on the agent routes but coded for parity.
fn assert_secret_binding_config_path(target_type: &str, config_path: &str) -> Result<(), ApiError> {
    let Some(alias) = config_path.strip_prefix(AGENT_ACCESS_CONFIG_PATH_PREFIX) else {
        return Ok(());
    };
    if target_type != "agent" {
        return Err(ApiError::validation(
            "API-only secret access bindings must target an agent",
        ));
    }
    assert_safe_access_alias(alias)
}

/// `assertClass3StaticLeaseAllowed` (`secrets.ts:826-854`):
/// `projection_class` `None` defaults to `unclassified`;
/// the allowlist key compares untrimmed (the collector has
/// already trimmed it, zod parity).
fn assert_class3_static_lease_allowed(
    target_type: &str,
    config_path: &str,
    projection_class: Option<&str>,
    projection_allowlist_key: Option<&str>,
) -> Result<(), ApiError> {
    if projection_class != Some("class_3_static_lease") {
        return Ok(());
    }
    let Some(key) = projection_allowlist_key.filter(|key| !key.trim().is_empty()) else {
        return Err(ApiError::validation(
            "Class-3 static lease bindings require an allowlist key",
        ));
    };
    if !CLASS3_STATIC_LEASE_ALLOWLIST.contains(&(key, target_type, config_path)) {
        return Err(ApiError::validation(
            "Class-3 static lease binding is outside the approved allowlist",
        ));
    }
    Ok(())
}

/// GUID shape (`UUID_RE` upstream): stricter than
/// `Uuid::parse_str` (no braced/urn forms).
fn is_guid_shape(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// One parsed plain `secret_ref` binding (collector-correct
/// `envBindingSecretRefSchema`, `validators/secret.ts:67-73`):
/// `secretId` is an UNTRIMMED guid, `version` absent/null
/// diverges from the plugin parser (null SKIPS here),
/// `projectionClass` null SKIPS, `projectionAllowlistKey`
/// absent/null ⇒ `None`, else trimmed 1..=160. Any other
/// shape is invalid and the collector silently skips it.
/// Deliberately NOT `parse_secret_ref_binding` reuse
/// (Phase 25 section 12 E25-9).
struct ParsedPlainSecretBinding {
    secret_id: Uuid,
    version_selector: String,
    projection_class: Option<String>,
    projection_allowlist_key: Option<String>,
}

fn parse_plain_secret_binding(value: &Value) -> Option<ParsedPlainSecretBinding> {
    let binding = value.as_object()?;
    if binding.get("type").and_then(Value::as_str) != Some("secret_ref") {
        return None;
    }
    let secret_text = binding.get("secretId")?.as_str()?;
    if !is_guid_shape(secret_text) {
        return None;
    }
    let secret_id = Uuid::parse_str(secret_text).ok()?;
    let version_selector = match binding.get("version") {
        None => "latest".to_owned(),
        Some(Value::String(text)) if text == "latest" => "latest".to_owned(),
        Some(Value::Number(number)) => {
            if let Some(unsigned) = number.as_u64().filter(|version| *version > 0) {
                unsigned.to_string()
            } else if let Some(signed) = number.as_i64().filter(|version| *version > 0) {
                signed.to_string()
            } else {
                let float = number.as_f64()?;
                if float > 0.0 && float.fract() == 0.0 && float < 9_007_199_254_740_992.0 {
                    (float as i64).to_string()
                } else {
                    return None;
                }
            }
        }
        Some(_) => return None,
    };
    let projection_class = match binding.get("projectionClass") {
        None => None,
        Some(Value::String(text)) if SECRET_PROJECTION_CLASSES.contains(&text.as_str()) => {
            Some(text.clone())
        }
        Some(_) => return None,
    };
    let projection_allowlist_key = match binding.get("projectionAllowlistKey") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() || trimmed.chars().count() > 160 {
                return None;
            }
            Some(trimmed.to_owned())
        }
        Some(_) => return None,
    };
    Some(ParsedPlainSecretBinding {
        secret_id,
        version_selector,
        projection_class,
        projection_allowlist_key,
    })
}

/// One collected plain ref before validation (upstream
/// `collectSecretRefs` output row: no `required`/`label` —
/// those hard-set `None` route→store so store defaults fire).
struct CollectedPlainSecretRef {
    secret_id: Uuid,
    config_path: String,
    version_selector: String,
    projection_class: Option<String>,
    projection_allowlist_key: Option<String>,
}

/// Upstream `collectSecretRefs` parity
/// (`agent-secret-bindings.ts:44-92`): non-record config
/// yields no refs; site A is each valid binding among the
/// `env` record entries (`env.<key>`); site B is each valid
/// binding among the remaining top-level entries (`<key>`).
/// One level, A-then-B order, parse failures skipped.
fn collect_secret_refs(adapter_config: &Value) -> Vec<CollectedPlainSecretRef> {
    let Some(config) = adapter_config.as_object() else {
        return Vec::new();
    };
    let mut refs = Vec::new();
    if let Some(env) = config.get("env").and_then(Value::as_object) {
        for (key, raw) in env {
            if let Some(parsed) = parse_plain_secret_binding(raw) {
                refs.push(CollectedPlainSecretRef {
                    secret_id: parsed.secret_id,
                    config_path: format!("env.{key}"),
                    version_selector: parsed.version_selector,
                    projection_class: parsed.projection_class,
                    projection_allowlist_key: parsed.projection_allowlist_key,
                });
            }
        }
    }
    for (key, raw) in config {
        if key == "env" {
            continue;
        }
        if let Some(parsed) = parse_plain_secret_binding(raw) {
            refs.push(CollectedPlainSecretRef {
                secret_id: parsed.secret_id,
                config_path: key.clone(),
                version_selector: parsed.version_selector,
                projection_class: parsed.projection_class,
                projection_allowlist_key: parsed.projection_allowlist_key,
            });
        }
    }
    refs
}

/// Validate + resolve every collected plain ref PRE-WRITE
/// (Phase 25 section 12 E25-9): configPath + class-3 asserts
/// for all refs first (upstream normalization order), then
/// secret existence via `get_secret` (none/deleted ⇒ 404;
/// cross-company / non-company scope ⇒ 422 verbatim). Wire
/// is message-only `ApiError` (upstream `details.code`
/// dropped, divergent-bounded); the store op re-asserts
/// defensively in-tx.
async fn resolve_secret_refs(
    store: &Store,
    company_id: Uuid,
    collected: &[CollectedPlainSecretRef],
) -> Result<Vec<SecretRef>, ApiError> {
    for collected_ref in collected {
        assert_secret_binding_config_path("agent", &collected_ref.config_path)?;
        assert_class3_static_lease_allowed(
            "agent",
            &collected_ref.config_path,
            collected_ref.projection_class.as_deref(),
            collected_ref.projection_allowlist_key.as_deref(),
        )?;
    }
    let mut refs = Vec::with_capacity(collected.len());
    for collected_ref in collected {
        let secret = store
            .get_secret(collected_ref.secret_id)
            .await
            .map_err(ApiError::from)?;
        let Some(secret) = secret.filter(|row| row.status != "deleted" && row.deleted_at.is_none())
        else {
            return Err(ApiError::not_found("Secret not found"));
        };
        if secret.company_id != company_id {
            return Err(ApiError::validation("Secret must belong to same company"));
        }
        if secret.scope != "company" {
            return Err(ApiError::validation(
                "Secret references require company-scoped secrets",
            ));
        }
        refs.push(SecretRef {
            secret_id: collected_ref.secret_id,
            config_path: collected_ref.config_path.clone(),
            version_selector: Some(collected_ref.version_selector.clone()),
            required: None,
            label: None,
            projection_class: collected_ref.projection_class.clone(),
            projection_allowlist_key: collected_ref.projection_allowlist_key.clone(),
        });
    }
    Ok(refs)
}

/// Replace-all sync of one agent target's plain secret
/// bindings (`syncSecretRefsForTarget` parity).
async fn sync_agent_secret_refs(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    refs: &[SecretRef],
) -> Result<(), ApiError> {
    store
        .sync_secret_refs_for_target(company_id, "agent", &agent_id.to_string(), refs, true)
        .await
        .map_err(ApiError::from)?;
    Ok(())
}

/// Phase 28 T1 create compensation (contract section 12
/// E28-8), generalized by Phase 29 (`label`, E29-7) for the
/// hire-approval failure paths: after either sync failure
/// on the just-created agent — or after a hire-approval
/// failure on the pending agent — terminate FIRST, then
/// purge plain bindings, then purge user declarations —
/// both sets on both branches. Every step is attempted
/// even if an earlier one fails (a terminate failure
/// counts as a compensation failure); any failure answers
/// the explicit internal 500 under `label`. The caller
/// returns the original error unchanged only when this
/// chain fully succeeds.
pub(crate) async fn compensate_create_sync_failure(
    store: &Store,
    company_id: Uuid,
    agent_id: Uuid,
    label: &str,
) -> Result<(), ApiError> {
    let terminated = store
        .terminate_agent(agent_id)
        .await
        .map_err(ApiError::from)
        .map(|_| ());
    let purged_plain = sync_agent_secret_refs(store, company_id, agent_id, &[]).await;
    let purged_user = sync_agent_user_secret_declarations(store, company_id, agent_id, &[]).await;
    for step in [terminated, purged_plain, purged_user] {
        if let Err(err) = step {
            return Err(ApiError::internal(format!("{label}: {err}")));
        }
    }
    Ok(())
}

/// Row→ref conversion for the T1 patch snapshot (E28-8):
/// `list_agent_secret_bindings` projections back into
/// `SecretRef`s over exactly the tuple fields (secretId,
/// configPath, versionSelector, required, label,
/// projectionClass, projectionAllowlistKey). A malformed
/// stored row is a loud internal error, never a guess.
fn secret_refs_from_binding_rows(rows: &[Value]) -> Result<Vec<SecretRef>, ApiError> {
    let malformed = || ApiError::internal("stored secret binding row is malformed");
    let mut refs = Vec::with_capacity(rows.len());
    for row in rows {
        let secret_id = row["secretId"]
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
            .ok_or_else(malformed)?;
        refs.push(SecretRef {
            secret_id,
            config_path: row["configPath"].as_str().ok_or_else(malformed)?.to_owned(),
            version_selector: Some(
                row["versionSelector"]
                    .as_str()
                    .ok_or_else(malformed)?
                    .to_owned(),
            ),
            required: Some(row["required"].as_bool().ok_or_else(malformed)?),
            label: row["label"].as_str().map(str::to_owned),
            projection_class: Some(
                row["projectionClass"]
                    .as_str()
                    .ok_or_else(malformed)?
                    .to_owned(),
            ),
            projection_allowlist_key: row["projectionAllowlistKey"].as_str().map(str::to_owned),
        });
    }
    Ok(refs)
}

/// Row→ref conversion for the T1 patch snapshot (E28-8):
/// declaration rows back into `UserSecretDeclarationRef`s
/// over exactly the tuple fields (definitionId, configPath,
/// envKey, versionSelector, required, allowMissingOverride,
/// label).
fn user_refs_from_declaration_rows(
    rows: &[UserSecretDeclarationRow],
) -> Vec<UserSecretDeclarationRef> {
    rows.iter()
        .map(|row| UserSecretDeclarationRef {
            definition_id: row.user_secret_definition_id,
            config_path: row.config_path.clone(),
            env_key: row.env_key.clone(),
            version_selector: Some(row.version_selector.clone()),
            required: Some(row.required),
            allow_missing_override: Some(row.allow_missing_override),
            label: row.label.clone(),
        })
        .collect()
}

async fn create_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    require_company_board(&actor, cid)?;
    let company = fetch_company(&state.store, cid).await?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let role: Option<AgentRole> = opt_enum(&body, "role")?;
    let adapter_type = match opt_str(&body, "adapterType")? {
        Some(text) => AdapterType::new(text)
            .map_err(|e| ApiError::validation(format!("field adapterType: {e}")))?,
        None => AdapterType::new("process").expect("static adapter type"),
    };
    let adapter_config = match body.get("adapterConfig") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    reject_credential_adapter_config(&adapter_config)?;
    // W1 (Phase 24 §12-W): collect + resolve every
    // `user_secret_ref` BEFORE any agent write, so an unknown
    // definition key fails pre-commit with zero writes. The
    // agent id in the composed 404 is a route-generated UUID
    // used only for that error text (no row persists here).
    let resolved_refs = resolve_user_secret_refs(
        &state.store,
        cid,
        Uuid::new_v4(),
        &collect_user_secret_refs(&adapter_config),
    )
    .await?;
    // G2 (Phase 25 section 12 E25-9): collect + validate
    // every plain `secret_ref` binding beside W1, still
    // BEFORE any agent write, so a validation/existence
    // refusal leaves zero writes.
    let plain_refs =
        resolve_secret_refs(&state.store, cid, &collect_secret_refs(&adapter_config)).await?;
    let title = present_str(&body, "title")?;
    let reports_to = present_uuid(&body, "reportsTo")?;
    let capabilities = present_str(&body, "capabilities")?;
    let budget = opt_i64(&body, "budgetMonthlyCents")?;
    let created_by = board_user_id(&actor);
    let pending = company.require_board_approval_for_new_agents;
    // Phase 29 X1 (contract section 12 E29-10/E29-11): one
    // composed store transaction — agent row + plain sync +
    // user sync (plain before user, regardless of `pending`).
    // Any failure inside rolls the whole transaction back
    // (no agent row, no bindings), so the Phase-28 create
    // compensation invocation is removed here (chaining it
    // would mask the original error); the helper stays live
    // for the hire-approval paths. The store error surfaces
    // unchanged through `?`, exactly as the create/sync
    // errors did before.
    let agent = state
        .store
        .create_agent_with_bindings(
            cid,
            &name,
            role.unwrap_or(AgentRole::General),
            &adapter_type,
            &adapter_config,
            Some(&created_by),
            pending,
            &plain_refs,
            &resolved_refs,
        )
        .await?;
    // The store's create covers the identity fields; apply the optional
    // org-chart fields through the same update path PATCH uses.
    let mut agent = agent;
    if title.is_some() || reports_to.is_some() || capabilities.is_some() || budget.is_some() {
        agent = state
            .store
            .update_agent(
                agent.id,
                AgentUpdate {
                    title,
                    reports_to,
                    capabilities,
                    budget_monthly_cents: budget,
                    ..Default::default()
                },
            )
            .await?;
    }
    if pending {
        let payload = json!({ "agentId": agent.id.to_string() });
        if let Err(err) = state
            .store
            .create_approval(
                cid,
                ApprovalType::HireAgent,
                None,
                Some(&created_by),
                &payload,
            )
            .await
        {
            // No approval, no hire: terminate the pending agent rather
            // than leaving an unreachable pending_approval row behind.
            // Phase 29 H1 (E29-5/E29-8): the E28-8 chain applies
            // here too — counted terminate, then purge both
            // binding sets (both syncs already ran above); the
            // original create_approval error returns unchanged
            // only when the whole chain succeeds, else the loud
            // internal 500 under the hire label answers.
            return Err(
                match compensate_create_sync_failure(
                    &state.store,
                    cid,
                    agent.id,
                    "agent hire compensation failed",
                )
                .await
                {
                    Ok(()) => ApiError::from(err),
                    Err(compensation_err) => compensation_err,
                },
            );
        }
    }
    created(to_json(&agent)?)
}

async fn get_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    ok(agent_value(&actor, &agent)?)
}

async fn agent_me(State(state): State<AppState>, actor: Actor) -> JsonResult {
    let (agent_id, _) = require_agent_actor(&actor)?;
    let agent = fetch_agent(&state.store, agent_id).await?;
    ok(to_json(&agent)?)
}

async fn agent_inbox_lite(State(state): State<AppState>, actor: Actor) -> JsonResult {
    let (agent_id, company_id) = require_agent_actor(&actor)?;
    let issues = state
        .store
        .list_issues(company_id, None, Some(agent_id))
        .await?;
    let first: Vec<_> = issues.into_iter().take(50).collect();
    ok(to_json(&first)?)
}

async fn patch_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    object(&body)?;
    match &actor {
        Actor::Board { .. } => {}
        Actor::Agent { agent_id: own, .. } if *own == id => {
            const SELF_FIELDS: [&str; 3] = ["name", "title", "capabilities"];
            if object(&body)?
                .keys()
                .any(|key| !SELF_FIELDS.contains(&key.as_str()))
            {
                return Err(ApiError::forbidden(
                    "agents may only patch their own name, title, and capabilities",
                ));
            }
        }
        Actor::Agent { .. } => {
            return Err(ApiError::forbidden("agent access required"));
        }
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    }
    let status: Option<AgentStatus> = opt_enum(&body, "status")?;
    // E: pending_approval is entered only via the hire gate, never PATCH.
    if status == Some(AgentStatus::PendingApproval) {
        return Err(ApiError::validation(
            "status pending_approval cannot be set via PATCH; use the hire approval flow",
        ));
    }
    if let Some(adapter_config) = body.get("adapterConfig") {
        reject_credential_adapter_config(adapter_config)?;
    }
    // W1: only an own `adapterConfig` in the body collects +
    // resolves (before the agent write, so an unknown key
    // leaves the agent unchanged); no `adapterConfig` means
    // no sync. Self-patch agents cannot send `adapterConfig`
    // (rejected above), so they never reach the sync.
    let resolved_refs = match body.get("adapterConfig") {
        Some(adapter_config) => Some(
            resolve_user_secret_refs(
                &state.store,
                agent.company_id,
                id,
                &collect_user_secret_refs(adapter_config),
            )
            .await?,
        ),
        None => None,
    };
    // G2: same pre-write resolve beside W1 — both resolves
    // run before the agent write, so a validation/existence
    // refusal leaves the agent unchanged. No `adapterConfig`
    // means no plain sync either.
    let plain_refs = match body.get("adapterConfig") {
        Some(adapter_config) => Some(
            resolve_secret_refs(
                &state.store,
                agent.company_id,
                &collect_secret_refs(adapter_config),
            )
            .await?,
        ),
        None => None,
    };
    // Phase 28 T1 snapshot (contract section 12 E28-8):
    // capture BOTH prior binding sets after the pre-write
    // resolves and BEFORE `update_agent` commits, gated on
    // `adapterConfig` present, so a second-sync failure
    // below can restore them. A snapshot failure aborts
    // here pre-write with the existing `?` posture (no
    // update, no syncs).
    let (prior_plain_refs, prior_user_refs) = if plain_refs.is_some() {
        let binding_rows = state
            .store
            .list_agent_secret_bindings(agent.company_id, id)
            .await
            .map_err(ApiError::from)?;
        let declaration_rows = state
            .store
            .list_agent_user_secret_declarations(agent.company_id, id)
            .await
            .map_err(ApiError::from)?;
        (
            secret_refs_from_binding_rows(&binding_rows)?,
            user_refs_from_declaration_rows(&declaration_rows),
        )
    } else {
        (Vec::new(), Vec::new())
    };
    let upd = AgentUpdate {
        name: opt_str(&body, "name")?,
        title: present_str(&body, "title")?,
        role: opt_enum(&body, "role")?,
        status,
        reports_to: present_uuid(&body, "reportsTo")?,
        capabilities: present_str(&body, "capabilities")?,
        adapter_config: body.get("adapterConfig").cloned(),
        runtime_config: body.get("runtimeConfig").cloned(),
        budget_monthly_cents: opt_i64(&body, "budgetMonthlyCents")?,
    };
    let updated = state.store.update_agent(id, upd).await?;
    // G2 then W1: replace-all syncs right after the update
    // commit, plain before user. A first-sync failure
    // restores nothing (per-sync tx rollback already leaves
    // both prior sets) while the agent row keeps the new
    // adapterConfig (E24-2 divergence). A second-sync
    // failure runs the T1 restore (contract section 12
    // E28-8): re-sync BOTH snapshots, plain then user, every
    // step attempted; the original error returns unchanged
    // only when both restores succeed, else the explicit
    // internal 500.
    if let Some(refs) = &plain_refs {
        sync_agent_secret_refs(&state.store, agent.company_id, id, refs).await?;
    }
    if let Some(refs) = &resolved_refs
        && let Err(err) =
            sync_agent_user_secret_declarations(&state.store, agent.company_id, id, refs).await
    {
        let plain_restored =
            sync_agent_secret_refs(&state.store, agent.company_id, id, &prior_plain_refs).await;
        let user_restored = sync_agent_user_secret_declarations(
            &state.store,
            agent.company_id,
            id,
            &prior_user_refs,
        )
        .await;
        return Err(match (plain_restored, user_restored) {
            (Ok(()), Ok(())) => err,
            (Err(restore_err), _) => ApiError::internal(format!(
                "agent secret binding restore failed: {restore_err}"
            )),
            (_, Err(restore_err)) => ApiError::internal(format!(
                "agent secret declaration restore failed: {restore_err}"
            )),
        });
    }
    ok(to_json(&updated)?)
}

/// D: board-only agent budget PATCH (`monthlyCents >= 0`).
async fn patch_agent_budget(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    object(&body)?;
    let monthly_cents = opt_i64(&body, "monthlyCents")?
        .ok_or_else(|| ApiError::validation("missing or invalid required field: monthlyCents"))?;
    if monthly_cents < 0 {
        return Err(ApiError::validation("monthlyCents must not be negative"));
    }
    let updated = state
        .store
        .update_agent(
            id,
            AgentUpdate {
                budget_monthly_cents: Some(monthly_cents),
                ..Default::default()
            },
        )
        .await?;
    // Phase 9 B1 additive side-write: also upsert the agent policy
    // row. Response is unchanged; a failed side-write is loud.
    state
        .store
        .upsert_budget_policy(
            agent.company_id,
            "agent",
            &id.to_string(),
            "month",
            monthly_cents,
            80,
            monthly_cents > 0,
        )
        .await?;
    ok(to_json(&updated)?)
}

async fn delete_agent(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    let terminated = state.store.terminate_agent(id).await?;
    ok(to_json(&terminated)?)
}

async fn transition_agent(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    allowed_from: &[AgentStatus],
    target: AgentStatus,
) -> JsonResult {
    let id = path_uuid(raw_id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(actor, agent.company_id)?;
    if !allowed_from.is_empty() && !allowed_from.contains(&agent.status) {
        return Err(ApiError::conflict(format!(
            "agent {id} in status {} cannot transition to {}",
            agent.status, target
        )));
    }
    let updated = state
        .store
        .update_agent(
            id,
            AgentUpdate {
                status: Some(target),
                ..Default::default()
            },
        )
        .await?;
    ok(to_json(&updated)?)
}

async fn agent_pause(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    // Pause is available from any live status; terminated is refused by
    // the empty-allowed-from path below via an explicit check.
    let uuid = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, uuid).await?;
    require_company_board(&actor, agent.company_id)?;
    if agent.status == AgentStatus::Terminated {
        return Err(ApiError::conflict("agent is terminated"));
    }
    transition_agent(&state, &actor, &id, &[], AgentStatus::Paused).await
}

async fn agent_resume(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    transition_agent(
        &state,
        &actor,
        &id,
        &[AgentStatus::Paused, AgentStatus::Error],
        AgentStatus::Idle,
    )
    .await
}

async fn agent_clear_error(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    transition_agent(
        &state,
        &actor,
        &id,
        &[AgentStatus::Paused, AgentStatus::Error],
        AgentStatus::Idle,
    )
    .await
}

async fn agent_approve(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    transition_agent(
        &state,
        &actor,
        &id,
        &[AgentStatus::PendingApproval],
        AgentStatus::Idle,
    )
    .await
}

async fn agent_terminate(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    let terminated = state.store.terminate_agent(id).await?;
    ok(to_json(&terminated)?)
}

async fn agent_wakeup(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    body: Option<Json<Value>>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    actor.require_company(agent.company_id)?;
    require_agent_self(&actor, id)?;
    let empty = Value::Object(serde_json::Map::new());
    let body = body.as_ref().map(|Json(v)| v).unwrap_or(&empty);
    object(body)?;
    let issue_id = opt_uuid(body, "issueId")?;
    let source = opt_str(body, "source")?.unwrap_or_else(|| "manual".to_owned());
    let idempotency_key = opt_str(body, "idempotencyKey")?;
    let (actor_type, actor_id) = match &actor {
        Actor::Board { .. } => ("board", board_user_id(&actor)),
        Actor::Agent { agent_id, .. } => ("agent", agent_id.to_string()),
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    };
    let payload = json!({ "issueId": issue_id.map(|u| u.to_string()) });
    let run = state
        .store
        .enqueue_wakeup(
            agent.company_id,
            id,
            issue_id,
            &source,
            None,
            &payload,
            idempotency_key.as_deref(),
            Some(actor_type),
            Some(&actor_id),
        )
        .await?;
    Ok((StatusCode::ACCEPTED, Json(to_json(&run)?)))
}

async fn list_agent_keys(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    let keys = state.store.list_agent_keys(id).await?;
    ok(Value::Array(keys))
}

async fn create_agent_key(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let responsible = required_str(&body, "responsibleUserId")?;
    // Phase 1 entropy: two v4 UUIDs (122 random bits each from
    // getrandom), hex-encoded — 256 bits of key material behind the
    // "pc_" prefix. Only the SHA-256 hash is stored; the plaintext is
    // returned exactly once, in this response.
    let raw_key = format!("pc_{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let key_hash = hash_agent_key(&raw_key);
    let key_id = state
        .store
        .insert_agent_key(id, agent.company_id, &name, &key_hash, &responsible)
        .await?;
    created(json!({
        "id": key_id.to_string(),
        "key": raw_key,
        "name": name,
    }))
}

async fn revoke_agent_key(
    State(state): State<AppState>,
    actor: Actor,
    Path((id, key_id)): Path<(String, String)>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let key_id = path_uuid(&key_id)?;
    let agent = fetch_agent(&state.store, id).await?;
    require_company_board(&actor, agent.company_id)?;
    let keys = state.store.list_agent_keys(id).await?;
    let owned = keys
        .iter()
        .any(|key| key.get("id").and_then(Value::as_str) == Some(key_id.to_string().as_str()));
    if !owned {
        return Err(ApiError::not_found("resource not found"));
    }
    state.store.revoke_agent_key(key_id).await?;
    ok(json!({ "id": key_id.to_string(), "revoked": true }))
}

// -- goals -----------------------------------------------------------------

async fn list_goals(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let goals = state.store.list_goals(cid).await?;
    ok(to_json(&goals)?)
}

async fn create_goal(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    object(&body)?;
    let title = required_str(&body, "title")?;
    let level: Option<GoalLevel> = opt_enum(&body, "level")?;
    let parent_id = opt_uuid(&body, "parentId")?;
    let owner_agent_id = opt_uuid(&body, "ownerAgentId")?;
    let description = opt_str(&body, "description")?;
    let goal = state
        .store
        .create_goal(
            cid,
            &title,
            level.unwrap_or(GoalLevel::Company),
            parent_id,
            owner_agent_id,
        )
        .await?;
    let goal = match description {
        Some(text) => {
            state
                .store
                .update_goal(goal.id, None, Some(Some(text.as_str())), None, None)
                .await?
        }
        None => goal,
    };
    created(to_json(&goal)?)
}

async fn get_goal(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let goal = state.store.get_goal(id).await?;
    actor.require_company(goal.company_id)?;
    ok(to_json(&goal)?)
}

async fn patch_goal(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let goal = state.store.get_goal(id).await?;
    actor.require_company(goal.company_id)?;
    object(&body)?;
    let title = opt_str(&body, "title")?;
    let description = present_str(&body, "description")?;
    let status: Option<GoalStatus> = opt_enum(&body, "status")?;
    let level: Option<GoalLevel> = opt_enum(&body, "level")?;
    let updated = state
        .store
        .update_goal(
            id,
            title.as_deref(),
            description.as_ref().map(|inner| inner.as_deref()),
            status,
            level,
        )
        .await?;
    ok(to_json(&updated)?)
}

async fn delete_goal(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let goal = state.store.get_goal(id).await?;
    actor.require_company(goal.company_id)?;
    let cancelled = state.store.delete_goal(id).await?;
    ok(to_json(&cancelled)?)
}

// -- projects --------------------------------------------------------------

async fn list_projects(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let projects = state.store.list_projects(cid).await?;
    ok(to_json(&projects)?)
}

async fn create_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    object(&body)?;
    let name = required_str(&body, "name")?;
    let goal_id = opt_uuid(&body, "goalId")?;
    let lead_agent_id = opt_uuid(&body, "leadAgentId")?;
    let description = opt_str(&body, "description")?;
    let project = state
        .store
        .create_project(cid, goal_id, &name, lead_agent_id)
        .await?;
    let project = match description {
        Some(text) => {
            state
                .store
                .update_project(
                    project.id,
                    None,
                    Some(Some(text.as_str())),
                    None,
                    None,
                    None,
                )
                .await?
        }
        None => project,
    };
    created(to_json(&project)?)
}

async fn get_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let project = state.store.get_project(id).await?;
    actor.require_company(project.company_id)?;
    ok(to_json(&project)?)
}

async fn patch_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let project = state.store.get_project(id).await?;
    actor.require_company(project.company_id)?;
    object(&body)?;
    // sourceTrust writer gate (Phase 11 S1.5, D2 board-only):
    // `executionWorkspacePolicy` present (any value incl. null)
    // from an agent answers 403 before any mutation; board values
    // validate the trust subtree here and apply after the update.
    // Null clears via the widened setter (S1.6.2).
    let policy_value = body.get("executionWorkspacePolicy").cloned();
    if policy_value.is_some() {
        if matches!(actor, Actor::Agent { .. }) {
            return Err(ApiError::forbidden(
                "executionWorkspacePolicy can only be set by board users",
            ));
        }
        match &policy_value {
            Some(Value::Null) => {}
            Some(value @ Value::Object(_)) => {
                crate::services::trust_preset::validate_trust_policy(value).map_err(|reason| {
                    ApiError::validation(format!("invalid executionWorkspacePolicy: {reason}"))
                })?;
            }
            Some(_) => {
                return Err(ApiError::validation(
                    "field executionWorkspacePolicy must be an object or null",
                ));
            }
            None => unreachable!("presence checked above"),
        }
    }
    let name = opt_str(&body, "name")?;
    let description = present_str(&body, "description")?;
    let status: Option<ProjectStatus> = opt_enum(&body, "status")?;
    let goal_id = present_uuid(&body, "goalId")?;
    let lead_agent_id = present_uuid(&body, "leadAgentId")?;
    let updated = state
        .store
        .update_project(
            id,
            name.as_deref(),
            description.as_ref().map(|inner| inner.as_deref()),
            status,
            goal_id,
            lead_agent_id,
        )
        .await?;
    if let Some(policy) = &policy_value {
        state
            .store
            .set_project_execution_policy(project.company_id, id, policy)
            .await?;
    }
    let mut value = to_json(&updated)?;
    if policy_value.is_some()
        && let Some(map) = value.as_object_mut()
    {
        let read_back = state
            .store
            .get_project_execution_policy(id)
            .await?
            .unwrap_or(Value::Null);
        map.insert("executionWorkspacePolicy".to_owned(), read_back);
    }
    ok(value)
}

async fn delete_project(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let project = state.store.get_project(id).await?;
    actor.require_company(project.company_id)?;
    let archived = state.store.delete_project(id).await?;
    ok(to_json(&archived)?)
}

// -- approvals -------------------------------------------------------------

async fn list_approvals(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let status_filter = match query.get("status") {
        None => None,
        Some(text) => Some(
            ApprovalStatus::from_str(text)
                .map_err(|e| ApiError::validation(format!("query status: {e}")))?,
        ),
    };
    let approvals = state.store.list_approvals(cid, status_filter).await?;
    ok(to_json(&approvals)?)
}

async fn create_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Json(body): Json<Value>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    object(&body)?;
    let approval_type: ApprovalType = match opt_str(&body, "type")? {
        Some(text) => ApprovalType::from_str(&text)
            .map_err(|e| ApiError::validation(format!("field type: {e}")))?,
        None => {
            return Err(ApiError::validation(
                "missing or invalid required field: type",
            ));
        }
    };
    // M2: agents may request board approval only; every other approval
    // type (hire_agent, strategy, budget) is board-created.
    if matches!(actor, Actor::Agent { .. }) && approval_type != ApprovalType::RequestBoardApproval {
        return Err(ApiError::forbidden(
            "agents may only create request_board_approval approvals",
        ));
    }
    let payload = match body.get("payload") {
        None | Some(Value::Null) => json!({}),
        Some(value) => value.clone(),
    };
    // M2: payload refs, when present, must belong to this company.
    if let Some(raw) = payload.get("agentId").filter(|v| !v.is_null()) {
        let agent_ref = raw
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
            .ok_or_else(|| ApiError::validation("payload.agentId must be a UUID"))?;
        match state.store.get_agent(agent_ref).await {
            Ok(target) if target.company_id == cid => {}
            Ok(_) => {
                return Err(ApiError::validation(
                    "payload.agentId belongs to another company",
                ));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("payload.agentId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    if let Some(raw) = payload.get("issueId").filter(|v| !v.is_null()) {
        let issue_ref = raw
            .as_str()
            .and_then(|text| Uuid::parse_str(text).ok())
            .ok_or_else(|| ApiError::validation("payload.issueId must be a UUID"))?;
        match state.store.get_issue(issue_ref).await {
            Ok(target) if target.company_id == cid => {}
            Ok(_) => {
                return Err(ApiError::validation(
                    "payload.issueId belongs to another company",
                ));
            }
            Err(paperclip_db::StoreError::NotFound(_)) => {
                return Err(ApiError::validation("payload.issueId not found"));
            }
            Err(err) => return Err(ApiError::from(err)),
        }
    }
    let body_requested_by = opt_uuid(&body, "requestedByAgentId")?;
    let (requested_by_agent, requested_by_user) = match &actor {
        Actor::Agent { agent_id, .. } => (Some(*agent_id), None),
        Actor::Board { .. } => (body_requested_by, Some(board_user_id(&actor))),
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    };
    let approval = state
        .store
        .create_approval(
            cid,
            approval_type,
            requested_by_agent,
            requested_by_user.as_deref(),
            &payload,
        )
        .await?;
    created(to_json(&approval)?)
}

async fn get_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    let id = path_uuid(&id)?;
    let approval = state.store.get_approval(id).await?;
    actor.require_company(approval.company_id)?;
    ok(to_json(&approval)?)
}

async fn decide(
    state: &AppState,
    actor: &Actor,
    raw_id: &str,
    decision: ApprovalStatus,
    board_only: bool,
) -> JsonResult {
    let id = path_uuid(raw_id)?;
    let approval = state.store.get_approval(id).await?;
    actor.require_company(approval.company_id)?;
    if board_only {
        actor.require_board()?;
    }
    let decided_by = match actor {
        Actor::Board { .. } => board_user_id(actor),
        Actor::Agent { agent_id, .. } => agent_id.to_string(),
        Actor::None => {
            return Err(ApiError::unauthorized("authentication required"));
        }
    };
    let decided = match state
        .store
        .decide_approval(id, decision, &decided_by, None)
        .await
    {
        Ok(decided) => decided,
        Err(paperclip_db::StoreError::Conflict(conflict)) => {
            // B: a concurrent decider (or a prior crash between the
            // decision write and its hook) can leave the approval
            // decided but the hire hook unrun. Recover idempotently:
            // re-run the hook when it is still needed, then return the
            // durable approval instead of surfacing the conflict.
            let current = state.store.get_approval(id).await?;
            if current.approval_type == ApprovalType::HireAgent
                && matches!(
                    current.status,
                    ApprovalStatus::Approved | ApprovalStatus::Rejected
                )
            {
                apply_hire_hook(state, &current).await;
                return ok(to_json(&current)?);
            }
            return Err(ApiError::conflict(conflict));
        }
        Err(err) => return Err(ApiError::from(err)),
    };
    // Hire gate hook (upstream routes hire approvals into the agent
    // lifecycle): approve activates the pending agent, reject terminates
    // it. The decision itself is already durable; a hook failure is
    // logged loudly but does not un-decide the approval.
    apply_hire_hook(state, &decided).await;
    // C: an approved budget override resumes the requesting agent.
    if decided.approval_type == ApprovalType::BudgetOverrideRequired
        && decided.status == ApprovalStatus::Approved
        && let Some(agent_id) = decided.requested_by_agent_id
    {
        let upd = AgentUpdate {
            status: Some(AgentStatus::Idle),
            ..Default::default()
        };
        if let Err(err) = state.store.update_agent(agent_id, upd).await {
            tracing::error!(%err, %agent_id, "budget override approved but agent resume failed");
        }
    }
    let _ = approval;
    ok(to_json(&decided)?)
}

/// Hire lifecycle hook for a decided approval: Approved activates a
/// still-pending agent, Rejected terminates a not-yet-terminated one.
/// Idempotent, so the Conflict-recovery path in `decide` can re-run it.
async fn apply_hire_hook(state: &AppState, approval: &paperclip_domain::Approval) {
    if approval.approval_type != ApprovalType::HireAgent {
        return;
    }
    let Some(agent_id) = approval
        .payload
        .get("agentId")
        .and_then(Value::as_str)
        .and_then(|s| Uuid::parse_str(s).ok())
    else {
        return;
    };
    let current_status = match state.store.get_agent(agent_id).await {
        Ok(agent) => agent.status,
        Err(err) => {
            tracing::error!(%err, %agent_id, "hire approval hook: agent fetch failed");
            return;
        }
    };
    let (needed, target) = match approval.status {
        ApprovalStatus::Approved => (
            current_status == AgentStatus::PendingApproval,
            AgentStatus::Idle,
        ),
        ApprovalStatus::Rejected => (
            current_status != AgentStatus::Terminated,
            AgentStatus::Terminated,
        ),
        _ => (false, AgentStatus::Idle),
    };
    if !needed {
        return;
    }
    let upd = AgentUpdate {
        status: Some(target),
        ..Default::default()
    };
    if let Err(err) = state.store.update_agent(agent_id, upd).await {
        tracing::error!(%err, %agent_id, "hire approval decided but agent activation failed");
    }
}

async fn approve_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::Approved, true).await
}

async fn reject_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::Rejected, true).await
}

async fn request_revision_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::RevisionRequested, true).await
}

async fn cancel_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    decide(&state, &actor, &id, ApprovalStatus::Cancelled, true).await
}

async fn resubmit_approval(
    State(state): State<AppState>,
    actor: Actor,
    Path(id): Path<String>,
) -> JsonResult {
    // Only sensible from revision_requested; the store's CAS
    // (pending/revision_requested may transition) governs the rest.
    // M2: only board or the original requesting agent may resubmit.
    let uuid = path_uuid(&id)?;
    let approval = state.store.get_approval(uuid).await?;
    actor.require_company(approval.company_id)?;
    match &actor {
        Actor::Board { .. } => {}
        Actor::Agent { agent_id, .. } if approval.requested_by_agent_id == Some(*agent_id) => {}
        Actor::Agent { .. } => {
            return Err(ApiError::forbidden(
                "only the board or the original requester may resubmit this approval",
            ));
        }
        Actor::None => return Err(ApiError::unauthorized("authentication required")),
    }
    decide(&state, &actor, &id, ApprovalStatus::Pending, false).await
}

// -- heartbeat runs (read + board cancel) ----------------------------------

async fn list_heartbeat_runs(
    State(state): State<AppState>,
    actor: Actor,
    Path(cid): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> JsonResult {
    let cid = path_uuid(&cid)?;
    actor.require_company(cid)?;
    let _company = fetch_company(&state.store, cid).await?;
    let limit: i64 = query
        .get("limit")
        .and_then(|text| text.parse().ok())
        .unwrap_or(50)
        .clamp(1, 500);
    let runs = state.store.list_runs(cid, limit).await?;
    ok(to_json(&runs)?)
}

async fn get_heartbeat_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    let run = state.store.get_run(run_id).await?;
    actor.require_company(run.company_id)?;
    ok(to_json(&run)?)
}

async fn list_heartbeat_run_events(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    let run = state.store.get_run(run_id).await?;
    actor.require_company(run.company_id)?;
    let events = state.store.list_run_events(run_id).await?;
    ok(Value::Array(events))
}

async fn cancel_heartbeat_run(
    State(state): State<AppState>,
    actor: Actor,
    Path(run_id): Path<String>,
) -> JsonResult {
    let run_id = path_uuid(&run_id)?;
    let run = state.store.get_run(run_id).await?;
    require_company_board(&actor, run.company_id)?;
    // A: signal any in-process executor first (false when no live
    // executor is registered here; the durable cancel below still runs).
    let _signalled = crate::services::heartbeat::signal_cancel(&run_id);
    let cancelled = state.store.cancel_run(run_id).await?;
    ok(to_json(&cancelled)?)
}
